use bevy::app::{App, Plugin, Update};
use bevy::ecs::change_detection::DetectChangesMut;
use bevy::ecs::component::Component;
use bevy::ecs::entity::{Entity, EntityHashMap, EntityHashSet};
use bevy::ecs::hierarchy::ChildOf;
use bevy::ecs::lifecycle::RemovedComponents;
use bevy::ecs::message::MessageReader;
use bevy::ecs::query::{Changed, Has, Or, QueryData, With, Without};
use bevy::ecs::schedule::IntoScheduleConfigs as _;
use bevy::ecs::schedule::common_conditions::{not, resource_exists};
use bevy::ecs::system::{
    Commands, EntityCommands, Local, ParamSet, Populated, Query, Res, SystemParam,
};
use bevy::math::{IRect, IVec2};
use bevy::time::{Time, Timer, TimerMode};
use serde::{Deserialize, Serialize};
use std::cell::RefCell;
use std::collections::VecDeque;
use std::time::Duration;
use stdext::function_name;
use tracing::{Level, debug, instrument, trace};

use crate::config::{Config, StackLimit};
use crate::ecs::drag::DragState;
use crate::ecs::focus::PendingFocusLayout;
use crate::ecs::params::Windows;
use crate::ecs::shared_edge::{EdgeSlice, Hold, PhotoWait, Slide};
use crate::ecs::workspace::{PreviousStripPosition, RestoreFocusMarker, SnapStripMarker};
use crate::ecs::{
    ActiveWorkspaceMarker, Bounds, DockPosition, EnsureVisibleMarker, FocusedMarker, Initializing,
    LayoutPosition, ManualStripOffset, MaximumHeight, MinimumHeight, MouseHeldMarker,
    OversizedWidth, PlaceAfterArrival, Position, PresentedOrigin, RefitAfterRemoval,
    RepositionMarker, ReshuffleAroundMarker, ResizeMarker, Scrolling, SelectedVirtualMarker,
    SkipReshuffle, SpawnCommandsExt, TopBarHeight, TopBarRetry, Unmanaged, VerifyWindowSize,
    ViewportMoved, WidthAnchor, WidthLimits, WidthRun,
};
use crate::errors::{Error, Result};
use crate::events::Event;
use crate::manager::{Display, Margins, Origin, Size, Window, WindowManager};
use crate::platform::WorkspaceId;
use crate::types::commands::Side;
use crate::util::round_px;

/// Read-only width-sizing inputs for measuring columns in a [`LayoutStrip`].
pub trait ColumnWidthSource {
    fn window_frame(&self, entity: Entity) -> Option<IRect>;

    fn width_limits(&self, _entity: Entity) -> WidthLimits {
        WidthLimits::default()
    }

    fn allow_oversized(&self, _entity: Entity) -> bool {
        false
    }
}

/// Read-only layout-sizing inputs for laying out all windows in a [`LayoutStrip`].
pub trait StripSizingSource: ColumnWidthSource {
    fn minimum_height(&self, _entity: Entity) -> Option<i32> {
        None
    }

    fn maximum_height(&self, _entity: Entity) -> Option<i32> {
        None
    }

    fn top_bar_height(&self, _entity: Entity) -> i32 {
        FALLBACK_TOP_BAR_HEIGHT
    }
}

/// Read-only window geometry and width-constraint queries for [`LayoutStrip`]
/// sizing calculations.
#[derive(SystemParam)]
pub struct ColumnSizing<'w, 's> {
    pub windows: Windows<'w, 's>,
    width_limits: Query<'w, 's, &'static WidthLimits>,
    oversized: Query<'w, 's, (), With<OversizedWidth>>,
}

impl ColumnSizing<'_, '_> {
    pub fn width_limits(&self, entity: Entity) -> WidthLimits {
        self.width_limits.get(entity).copied().unwrap_or_default()
    }

    pub fn allows_oversized(&self, entity: Entity) -> bool {
        self.oversized.contains(entity)
    }
}

impl ColumnWidthSource for ColumnSizing<'_, '_> {
    fn window_frame(&self, entity: Entity) -> Option<IRect> {
        self.windows.moving_frame(entity)
    }

    fn width_limits(&self, entity: Entity) -> WidthLimits {
        self.width_limits(entity)
    }

    fn allow_oversized(&self, entity: Entity) -> bool {
        self.allows_oversized(entity)
    }
}

#[cfg(test)]
struct ClosureWidthSource<'a, W, L, O> {
    frame: &'a W,
    limits: L,
    oversized: O,
}

#[cfg(test)]
impl<W, L, O> ColumnWidthSource for ClosureWidthSource<'_, W, L, O>
where
    W: Fn(Entity) -> Option<IRect>,
    L: Fn(Entity) -> WidthLimits,
    O: Fn(Entity) -> bool,
{
    fn window_frame(&self, entity: Entity) -> Option<IRect> {
        (self.frame)(entity)
    }

    fn width_limits(&self, entity: Entity) -> WidthLimits {
        (self.limits)(entity)
    }

    fn allow_oversized(&self, entity: Entity) -> bool {
        (self.oversized)(entity)
    }
}

#[cfg(any(test, feature = "test-support"))]
struct ClosureStripSizing<'a, W, M, X, T, L, O> {
    frame: &'a W,
    min_h: &'a M,
    max_h: &'a X,
    top_bar: &'a T,
    limits: &'a L,
    oversized: &'a O,
}

#[cfg(any(test, feature = "test-support"))]
impl<W, M, X, T, L, O> ColumnWidthSource for ClosureStripSizing<'_, W, M, X, T, L, O>
where
    W: Fn(Entity) -> Option<IRect>,
    L: Fn(Entity) -> WidthLimits,
    O: Fn(Entity) -> bool,
{
    fn window_frame(&self, entity: Entity) -> Option<IRect> {
        (self.frame)(entity)
    }

    fn width_limits(&self, entity: Entity) -> WidthLimits {
        (self.limits)(entity)
    }

    fn allow_oversized(&self, entity: Entity) -> bool {
        (self.oversized)(entity)
    }
}

#[cfg(any(test, feature = "test-support"))]
impl<W, M, X, T, L, O> StripSizingSource for ClosureStripSizing<'_, W, M, X, T, L, O>
where
    W: Fn(Entity) -> Option<IRect>,
    M: Fn(Entity) -> Option<i32>,
    X: Fn(Entity) -> Option<i32>,
    T: Fn(Entity) -> i32,
    L: Fn(Entity) -> WidthLimits,
    O: Fn(Entity) -> bool,
{
    fn minimum_height(&self, entity: Entity) -> Option<i32> {
        (self.min_h)(entity)
    }

    fn maximum_height(&self, entity: Entity) -> Option<i32> {
        (self.max_h)(entity)
    }

    fn top_bar_height(&self, entity: Entity) -> i32 {
        (self.top_bar)(entity)
    }
}

/// The floor every window in a column is packed against. Heights that would
/// starve a sibling below it make [`binpack_heights`] fall back to averaging.
pub(crate) const MIN_WINDOW_HEIGHT: i32 = 200;

/// The top bar kept visible for a window whose top bar Accessibility cannot
/// measure, in points.
pub const FALLBACK_TOP_BAR_HEIGHT: i32 = 52;

/// How long to wait before reading a top bar again after Accessibility first
/// failed to read it. Each further failure doubles the wait, up to
/// [`TOP_BAR_RETRY_LIMIT`].
const TOP_BAR_RETRY_FIRST: Duration = Duration::from_secs(1);
const TOP_BAR_RETRY_LIMIT: Duration = Duration::from_secs(30);

/// How many windows a stack may hold in a column `column_height` tall: the
/// configured limit, capped at how many fit at [`MIN_WINDOW_HEIGHT`], and
/// never below one.
#[must_use]
pub fn effective_stack_limit(config: &Config, column_height: i32) -> usize {
    let fit = usize::try_from(column_height / MIN_WINDOW_HEIGHT)
        .unwrap_or(0)
        .max(1);
    match config.stack_limit() {
        StackLimit::Count(count) => count.get().min(fit),
        StackLimit::Fit => fit,
    }
}

pub struct LayoutEventsPlugin;

/// How much of a hidden virtual workspace stays on its own display. Hiding a
/// workspace parks its strip this many pixels inside the display's bottom-right
/// corner, which keeps a small sliver on screen: macOS reassigns a window whose
/// frame has left the display entirely to whichever display it landed on.
pub const PARKED_STRIP_SLIVER: i32 = 10;

/// A strip, its entity, origin, display, the offset it is animating or
/// settling toward if a move is already in flight, and whether it carries a
/// saved position waiting to be restored by
/// [`crate::ecs::workspace::show_active_workspace`].
/// Shared by [`reshuffle_layout_strip`] and [`ensure_visible_in_strip`].
type StripPlacements<'w, 's> = Query<
    'w,
    's,
    (
        &'static LayoutStrip,
        Entity,
        &'static Position,
        &'static ChildOf,
        Option<&'static RepositionMarker>,
        Option<&'static Scrolling>,
        Has<PreviousStripPosition>,
        Option<&'static crate::ecs::strip_cover::CoverSlide>,
    ),
>;

/// Where a strip is headed: the target of an animation in flight or of a
/// slide under the picture cover, else the offset a swipe is settling on,
/// else where it is now.
fn strip_destination(
    position: &Position,
    reposition: Option<&RepositionMarker>,
    scrolling: Option<&Scrolling>,
    cover: Option<&crate::ecs::strip_cover::CoverSlide>,
) -> Origin {
    if let Some(heading) = cover.and_then(crate::ecs::strip_cover::CoverSlide::heading) {
        return heading;
    }
    reposition.map_or_else(
        || {
            scrolling
                .and_then(|scrolling| scrolling.settle)
                .map_or(position.0, |x| position.0.with_x(round_px(x)))
        },
        |reposition| reposition.0,
    )
}

/// Displays paired with the Dock's current edge, which is what turns a display's
/// raw bounds into the usable viewport.
pub(crate) type DisplayViewports<'w, 's> =
    Query<'w, 's, (&'static Display, Option<&'static DockPosition>)>;

/// Query data for removing windows from a [`LayoutStrip`] while keeping the
/// focused window stationary on screen when a column to its left disappears.
#[derive(QueryData)]
#[query_data(mutable)]
pub(crate) struct RemovableStrip {
    pub(crate) entity: Entity,
    pub(crate) strip: &'static mut LayoutStrip,
    pub(crate) position: Option<&'static mut Position>,
    pub(crate) reposition: Option<&'static mut RepositionMarker>,
    pub(crate) scrolling: Option<&'static mut Scrolling>,
    pub(crate) child_of: Option<&'static ChildOf>,
    pub(crate) active: Has<ActiveWorkspaceMarker>,
    pub(crate) has_previous_position: Has<PreviousStripPosition>,
    pub(crate) has_manual_offset: Has<ManualStripOffset>,
}

/// Every strip with the placement state needed to compensate its origin after
/// removing a column left of focus.
pub(crate) type RemovableStrips<'w, 's> = Query<'w, 's, RemovableStrip, Without<Window>>;

type ReshuffleRequests<'w, 's> = Query<
    'w,
    's,
    (
        Entity,
        Option<&'static LayoutPosition>,
        Has<RefitAfterRemoval>,
        Option<&'static PlaceAfterArrival>,
        Option<&'static WidthRun>,
    ),
    With<ReshuffleAroundMarker>,
>;

/// A strip, its entity, its own scroll position, whether it's mid-swipe, and
/// its parent display. Used by [`position_layout_windows`] to build each
/// window's [`StripWindowContext`].
type StripsForWindowPositioning<'w, 's> = Query<
    'w,
    's,
    (
        Entity,
        &'static LayoutStrip,
        &'static Position,
        Option<&'static RepositionMarker>,
        Has<Scrolling>,
        &'static ChildOf,
    ),
    // A strip swiped under the picture cover keeps its windows where they
    // are until the swipe lands.
    (
        With<LayoutStrip>,
        Without<crate::ecs::strip_cover::CoverSwipe>,
    ),
>;

/// Windows whose size or target size changed this tick — the strip holding them
/// has to re-run its layout.
type ResizedWindows<'w, 's> =
    Populated<'w, 's, Entity, (Or<(Changed<Bounds>, Changed<ResizeMarker>)>, With<Window>)>;

/// Window frames as the layout writes them: the current origin, the size and
/// slot the layout pass is free to overwrite, and any in-flight resize target.
type WindowFrames<'w, 's> = Query<
    'w,
    's,
    (
        &'static Position,
        &'static mut Bounds,
        &'static mut LayoutPosition,
        Option<&'static ResizeMarker>,
    ),
    (Without<LayoutStrip>, With<Window>),
>;

/// Windows the layout just assigned a new slot or size to, with the frame
/// fields that slot has to be translated into.
type RepositionedWindows<'w, 's> = Populated<
    'w,
    's,
    (
        Entity,
        &'static Window,
        &'static LayoutPosition,
        &'static mut Position,
        &'static mut Bounds,
        Option<&'static ResizeMarker>,
        Option<&'static EdgeSlice>,
        Option<&'static Slide>,
        Option<&'static RepositionMarker>,
    ),
    (
        Or<(Changed<LayoutPosition>, Changed<Bounds>)>,
        With<Window>,
        Without<LayoutStrip>,
    ),
>;

/// Strips whose position or target offset changed this tick.
type MovedStrips<'w, 's> =
    Populated<'w, 's, &'static LayoutStrip, Or<(Changed<Position>, Changed<RepositionMarker>)>>;

/// Computes the adjusted strip `x` after removing a column of `removed_width`
/// strictly left of the focused column.
///
/// When `clamp_left` is `true` (neither `auto_center` nor `ManualStripOffset`
/// is active), the result is capped at `viewport_min_x.max(origin_x)` so
/// off-screen columns to the left slide in to fill the gap without opening a
/// new blank gap on the left edge (while never yanking leftward if the strip
/// was already scrolled past `viewport_min_x` via continuous swipe).
#[must_use]
pub(crate) fn shift_origin_after_left_removal(
    origin_x: i32,
    removed_width: i32,
    viewport_min_x: i32,
    clamp_left: bool,
) -> i32 {
    let shifted = origin_x.saturating_add(removed_width);
    if clamp_left {
        shifted.min(viewport_min_x.max(origin_x))
    } else {
        shifted
    }
}

/// Removes `entity` from `strip`, returning the removed column's index and
/// width when removing `entity` dropped a whole column strictly to the left of
/// `focused`.
pub(crate) fn remove_left_column_width(
    strip: &mut LayoutStrip,
    entity: Entity,
    focused: Option<Entity>,
    windows: &Windows,
) -> Option<(usize, i32)> {
    let left_removed = focused.and_then(|focused| {
        let removed_idx = strip.index_of(entity).ok()?;
        let focused_idx = strip.index_of(focused).ok()?;
        if removed_idx >= focused_idx {
            return None;
        }
        let width = strip
            .get(removed_idx)
            .ok()?
            .window_iter()
            .filter_map(|member| windows.moving_frame(member))
            .map(|frame| frame.width())
            .max()
            .filter(|&width| width > 0)?;
        Some((removed_idx, width))
    });
    let len_before = strip.len();
    strip.remove(entity);
    (strip.len() < len_before).then_some(left_removed).flatten()
}

/// Shifts an active strip's origin (and any in-flight reposition/scroll state)
/// rightward by `removed_width` so windows at or right of the focused column
/// stay at the same screen `x`. When `shift_settle` is false (a window-landing
/// settle targets a column left of the removed one, so its slot did not move),
/// `scrolling.settle` is kept and the ease retargets from the shifted position.
#[expect(
    clippy::too_many_arguments,
    reason = "Bevy ECS system or helper passes explicit queries and resources"
)]
pub(crate) fn compensate_left_removal(
    removed_width: i32,
    shift_settle: bool,
    position: &mut Position,
    reposition: Option<&mut RepositionMarker>,
    scrolling: Option<&mut Scrolling>,
    has_manual_offset: bool,
    viewport_min_x: i32,
    config: &Config,
) {
    let clamp_left = !config.auto_center() && !has_manual_offset;
    position.0.x =
        shift_origin_after_left_removal(position.0.x, removed_width, viewport_min_x, clamp_left);
    if let Some(reposition) = reposition {
        reposition.0.x = shift_origin_after_left_removal(
            reposition.0.x,
            removed_width,
            viewport_min_x,
            clamp_left,
        );
    }
    if let Some(scrolling) = scrolling {
        let shift_f64 = |x: f64| {
            let shifted = x + f64::from(removed_width);
            if clamp_left {
                shifted.min(f64::from(viewport_min_x).max(x))
            } else {
                shifted
            }
        };
        let old_pos = scrolling.position;
        let old_settle = scrolling.settle;
        scrolling.position = shift_f64(old_pos);
        scrolling.anchor = shift_f64(scrolling.anchor);
        scrolling.origin = shift_f64(scrolling.origin);
        if shift_settle && let Some(settle) = &mut scrolling.settle {
            *settle = shift_f64(*settle);
        }
        if let (Some(old_target), Some(new_target)) = (old_settle, scrolling.settle) {
            if let Some(ease) = &mut scrolling.ease {
                crate::ecs::scroll::retarget_settle_ease(
                    ease,
                    old_pos,
                    old_target,
                    scrolling.position,
                    new_target,
                    config,
                );
            } else if (new_target - scrolling.position).abs() < 0.5
                && ((scrolling.position - old_pos) - (new_target - old_target)).abs() >= 1e-6
            {
                scrolling.ease = Some(crate::ecs::SettleEase {
                    from: new_target,
                    start: 1.0,
                    elapsed: 0.0,
                    animation_speed: config.animation_speed(),
                    flick: None,
                });
            }
        } else {
            scrolling.ease = None;
        }
    }
}

impl RemovableStripItem<'_, '_> {
    /// Removes `entity` from this strip, shifting the strip's origin when a
    /// whole column left of `focused` disappears from an active, non-parked
    /// strip so the focused window stays at the same screen `x`.
    pub(crate) fn remove_preserving_focus(
        &mut self,
        entity: Entity,
        focused: Option<Entity>,
        windows: &Windows,
        displays: &DisplayViewports,
        config: &Config,
    ) {
        let effective_focused = (self.active && !self.has_previous_position)
            .then_some(focused)
            .flatten();
        if let Some((removed_idx, removed_width)) =
            remove_left_column_width(&mut self.strip, entity, effective_focused, windows)
            && let Some(position) = self.position.as_deref_mut()
            && let Some(viewport_min_x) = self
                .child_of
                .and_then(|parent| displays.get(parent.parent()).ok())
                .map(|(display, dock)| display.actual_display_bounds(dock, config).min.x)
        {
            // A pending settle whose destination column sits before the removed
            // column did not shift in slot coordinates; keep its target and
            // retarget the ease from the compensated position.
            let shift_settle = self
                .scrolling
                .as_deref()
                .and_then(|scrolling| scrolling.landing_focus)
                .and_then(|dest| self.strip.index_of(dest).ok())
                .is_none_or(|dest_idx| dest_idx >= removed_idx);
            compensate_left_removal(
                removed_width,
                shift_settle,
                position,
                self.reposition.as_deref_mut(),
                self.scrolling.as_deref_mut(),
                self.has_manual_offset,
                viewport_min_x,
                config,
            );
        }
    }
}

/// Clamp a window origin to the range where it still touches both viewport
/// edges. For an oversized window this range is reversed: from right-aligned
/// to left-aligned, which lets the strip pan across the hidden content.
pub(crate) fn clamp_origin_to_viewport(origin: Origin, size: Size, viewport: IRect) -> Origin {
    let far_edge = viewport.max - size;
    let minimum = viewport.min.min(far_edge);
    let maximum = viewport.min.max(far_edge);
    origin.clamp(minimum, maximum)
}

fn fitting_origin_x(
    target: i32,
    content: std::ops::Range<i32>,
    viewport: std::ops::Range<i32>,
) -> Option<i32> {
    let minimum = viewport.start - content.start;
    let maximum = viewport.end - content.end;
    (minimum <= maximum).then(|| target.clamp(minimum, maximum))
}

/// For a strip wider than its viewport, the origin closest to `target` that
/// leaves no empty space past either end, when `target` would leave some.
/// A column that leaves a strip keeps the strip's scroll, so the strip moves
/// only to close a gap at an end.
fn closing_end_gap_x(
    target: i32,
    content: std::ops::Range<i32>,
    viewport: std::ops::Range<i32>,
) -> Option<i32> {
    let right_end_on_edge = viewport.end - content.end;
    let left_end_on_edge = viewport.start - content.start;
    let clamped = target.clamp(right_end_on_edge, left_end_on_edge);
    (clamped != target).then_some(clamped)
}

/// How far a stored width may drift before a [`ManualStripOffset`] counts as
/// stale. `window_frame_update` writes back the OS geometry, which can
/// land a pixel or two off the size the layout asked for.
const SIGNATURE_WIDTH_TOLERANCE: i32 = 2;

/// Fingerprints the shape of a strip for [`ManualStripOffset`]: the ordered
/// column tops with the widths they are heading for.
///
/// Column tops only, so promoting a tab or a stacked window to the front of its
/// column — which happens on every focus event — is not a layout change. Widths
/// from `moving_frame`, so a resize counts once it is requested rather than
/// once per animation frame. Neither depends on the strip's offset, which is
/// the point: scrolling must not invalidate a deliberate placement.
pub(crate) fn strip_signature(strip: &LayoutStrip, windows: &Windows) -> Vec<(Entity, i32)> {
    strip
        .all_columns()
        .into_iter()
        .filter_map(|entity| {
            windows
                .moving_frame(entity)
                .map(|frame| (entity, frame.width()))
        })
        .collect()
}

fn signature_matches(current: &[(Entity, i32)], stored: &[(Entity, i32)]) -> bool {
    current.len() == stored.len()
        && current.iter().zip(stored).all(|(now, before)| {
            now.0 == before.0 && (now.1 - before.1).abs() <= SIGNATURE_WIDTH_TOLERANCE
        })
}

/// The strip offset that shows all of a window sitting at `layout` within the
/// strip, starting from `origin` and moving no further than the window's
/// shortfall past a viewport edge. Returns `origin` unchanged when the window
/// already fits.
pub(crate) fn origin_exposing(
    layout: Origin,
    size: Size,
    origin: Origin,
    viewport: IRect,
) -> Origin {
    clamp_origin_to_viewport(layout + origin, size, viewport) - layout
}

impl Plugin for LayoutEventsPlugin {
    fn build(&self, app: &mut App) {
        app.add_systems(
            Update,
            (
                // Wait for finish_setup before tiling: until then every window
                // sits in the active strip regardless of its real display.
                (
                    refresh_top_bars.run_if(top_bars_need_refresh),
                    layout_sizes_changed,
                    relayout_on_edge_padding_change,
                    relayout_on_viewport_move,
                    layout_strip_changed,
                    reshuffle_layout_strip,
                    expose_focused_survivor_after_removal,
                    ensure_visible_in_strip,
                    position_layout_strips,
                    position_layout_windows,
                )
                    .chain()
                    .in_set(super::UpdateSet::Layout)
                    .run_if(not(resource_exists::<Initializing>)),
            ),
        );
    }
}

#[derive(Component)]
pub(super) struct ExposeFocusedSurvivorAfterRemoval;

#[expect(
    clippy::too_many_arguments,
    clippy::type_complexity,
    reason = "Bevy ECS system parameters; Bevy query filter tuple"
)]
fn expose_focused_survivor_after_removal(
    pending: Populated<
        (
            Entity,
            &LayoutStrip,
            Has<ActiveWorkspaceMarker>,
            Has<SelectedVirtualMarker>,
            Has<PreviousStripPosition>,
            Has<Scrolling>,
        ),
        With<ExposeFocusedSurvivorAfterRemoval>,
    >,
    focused: Query<
        (Entity, Has<PendingFocusLayout>),
        (With<Window>, With<FocusedMarker>, Without<Unmanaged>),
    >,
    mouse_held: Query<(), With<MouseHeldMarker>>,
    drag: Option<Res<DragState>>,
    restored: Query<&RestoreFocusMarker>,
    skip_reshuffle: Res<SkipReshuffle>,
    strips: StripPlacements,
    displays: DisplayViewports,
    windows: Windows,
    config: Res<Config>,
    window_manager: Res<WindowManager>,
    mut commands: Commands,
) {
    for (strip_entity, strip, active, selected, previous_position, scrolling) in pending {
        let survivor = focused.single().ok().filter(|(entity, _)| {
            active
                && !previous_position
                && strip.contains(*entity)
                && !restored.iter().any(|marker| marker.entity == *entity)
        });
        if let Some((entity, new_focus)) = survivor {
            if scrolling
                || !mouse_held.is_empty()
                || drag.as_ref().is_some_and(|drag| {
                    drag.holds_window() || drag.settling_window() == Some(entity)
                })
            {
                continue;
            }
            // Left-of-focus removals already keep the focused column stationary
            // via `remove_preserving_focus`, so do not yank a scrolled-away
            // viewport back to focus. Only rescue the display when closes left
            // it showing nothing more than slivers; bring the focused survivor
            // back on screen so keyboard focus does not stay off-screen.
            if !new_focus
                && !skip_reshuffle.0
                && column_to_show(
                    strip_entity,
                    &strips,
                    &displays,
                    &windows,
                    &config,
                    &window_manager,
                )
                .is_some()
            {
                commands.ensure_visible(entity);
            }
        } else if selected && !previous_position {
            // Focus is elsewhere, such as on another display, so nothing above
            // scrolls this strip. Its display must not be left showing only
            // slivers while its other windows sit off screen.
            if scrolling
                || !mouse_held.is_empty()
                || drag.as_ref().is_some_and(|drag| drag.holds_window())
            {
                continue;
            }
            if let Some(column) = column_to_show(
                strip_entity,
                &strips,
                &displays,
                &windows,
                &config,
                &window_manager,
            ) {
                commands.ensure_visible(column);
            }
        }
        commands
            .entity(strip_entity)
            .try_remove::<ExposeFocusedSurvivorAfterRemoval>();
    }
}

/// The column of strip `strip_entity` nearest its display, when the display
/// shows that strip's native Space and no column shows more than a sliver
/// there once the strip settles. `None` while any column still shows.
fn column_to_show(
    strip_entity: Entity,
    strips: &StripPlacements,
    displays: &DisplayViewports,
    windows: &Windows,
    config: &Config,
    window_manager: &WindowManager,
) -> Option<Entity> {
    let (strip, _, _, child, ..) = strips.get(strip_entity).ok()?;
    let (display, _) = displays.get(child.parent()).ok()?;
    if window_manager.active_display_space(display.id()).ok()? != strip.id() {
        return None;
    }
    let columns = strip.all_columns();
    let ctx = resolve_strip_scroll_context(*columns.first()?, strips, displays, config)?;
    let viewport = ctx.display_bounds.min.x..ctx.display_bounds.max.x;
    let mut nearest = None;
    for column in columns {
        let (Some(layout), Some(frame)) = (
            windows.layout_position(column),
            windows.moving_frame(column),
        ) else {
            continue;
        };
        let start = layout.x + ctx.strip_target.x;
        let end = start + frame.width();
        let shown = end.min(viewport.end) - start.max(viewport.start);
        if shown > config.sliver_width() {
            return None;
        }
        let distance = (viewport.start - end).max(start - viewport.end);
        if nearest.is_none_or(|(_, best)| distance < best) {
            nearest = Some((column, distance));
        }
    }
    nearest.map(|(column, _)| column)
}

/// Represents an item within a stack, which can either be a single window or a group of tabs.
#[derive(Clone, Debug, PartialEq)]
pub enum StackItem {
    /// A single window within the stack.
    Single(Entity),
    /// A group of tabs within the stack.
    Tabs(Vec<Entity>),
}

impl StackItem {
    /// Returns the top window entity in the item.
    pub fn top(&self) -> Option<Entity> {
        match self {
            StackItem::Single(id) => Some(*id),
            StackItem::Tabs(tabs) => tabs.first().copied(),
        }
    }

    /// Returns true if the item contains the specified entity.
    pub fn contains(&self, entity: Entity) -> bool {
        match self {
            StackItem::Single(id) => *id == entity,
            StackItem::Tabs(tabs) => tabs.contains(&entity),
        }
    }

    /// Returns an iterator over all window entities in this stack item.
    pub fn window_iter(&self) -> StackItemIter<'_> {
        match self {
            StackItem::Single(entity) => StackItemIter::Single(std::iter::once(*entity)),
            StackItem::Tabs(tabs) => StackItemIter::Tabs(tabs.iter().copied()),
        }
    }

    /// The column this item forms on its own.
    fn into_column(self) -> Column {
        match self {
            StackItem::Single(id) => Column::Single(id),
            StackItem::Tabs(tabs) => Column::Tabs(tabs),
        }
    }
}

pub enum StackItemIter<'a> {
    Single(std::iter::Once<Entity>),
    Tabs(std::iter::Copied<std::slice::Iter<'a, Entity>>),
}

impl Iterator for StackItemIter<'_> {
    type Item = Entity;

    fn next(&mut self) -> Option<Self::Item> {
        match self {
            StackItemIter::Single(iter) => iter.next(),
            StackItemIter::Tabs(iter) => iter.next(),
        }
    }
}

impl DoubleEndedIterator for StackItemIter<'_> {
    fn next_back(&mut self) -> Option<Self::Item> {
        match self {
            StackItemIter::Single(iter) => iter.next_back(),
            StackItemIter::Tabs(iter) => iter.next_back(),
        }
    }
}

/// A length as a share of the same length of the strip viewport, so it
/// carries over to a viewport of another size.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct ViewportShare(f64);

impl ViewportShare {
    #[must_use]
    pub fn of(length: i32, viewport: i32) -> Self {
        Self(f64::from(length) / f64::from(viewport.max(1)))
    }

    #[must_use]
    pub fn of_viewport(self, viewport: i32) -> i32 {
        round_px(self.0 * f64::from(viewport))
    }
}

/// Where a column stood in the viewport: flush against one of its edges, or
/// around a point.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub enum ViewportAnchor {
    Left,
    Right,
    /// The column's centre, as a share of the viewport width from its left.
    Center(ViewportShare),
}

impl ViewportAnchor {
    /// The anchor of a column at `frame` in `viewport`, with whether it is
    /// the strip's `first` and `last` column. The same rule a width change
    /// keeps a column by.
    pub(crate) fn of(
        frame: IRect,
        viewport: IRect,
        first: bool,
        last: bool,
        auto_center: bool,
    ) -> Self {
        if !auto_center && first && frame.min.x == viewport.min.x {
            Self::Left
        } else if !auto_center && last && frame.max.x == viewport.max.x {
            Self::Right
        } else {
            Self::Center(ViewportShare::of(
                frame.center().x - viewport.min.x,
                viewport.width(),
            ))
        }
    }

    pub(crate) fn in_viewport(self, viewport: IRect) -> WidthAnchor {
        match self {
            Self::Left => WidthAnchor::Left,
            Self::Right => WidthAnchor::Right,
            Self::Center(share) => {
                WidthAnchor::Center(viewport.min.x + share.of_viewport(viewport.width()))
            }
        }
    }
}

/// A maximized window's size and place just before it was maximized.
#[derive(Clone, Debug, PartialEq)]
pub struct Before {
    width: ViewportShare,
    height: ViewportShare,
    anchor: ViewportAnchor,
    home: Option<StackHome>,
}

impl Before {
    pub(crate) fn new(width: ViewportShare, height: ViewportShare, anchor: ViewportAnchor) -> Self {
        Self {
            width,
            height,
            anchor,
            home: None,
        }
    }

    pub(crate) fn width(&self) -> ViewportShare {
        self.width
    }

    pub(crate) fn height(&self) -> ViewportShare {
        self.height
    }

    pub(crate) fn anchor(&self) -> ViewportAnchor {
        self.anchor
    }

    /// The windows that stayed in the stack the window left, top to bottom,
    /// and its place among them.
    pub(crate) fn stack_home(&self) -> Option<(&[Entity], usize)> {
        self.home
            .as_ref()
            .map(|home| (home.mates.as_slice(), home.slot))
    }

    /// The same, returning to its place `slot` among stack `mates`. Without
    /// a mate it returns to a column of its own.
    pub(crate) fn with_stack_home(mut self, mates: Vec<Entity>, slot: usize) -> Self {
        self.home = StackHome::new(mates, slot);
        self
    }
}

/// Where a window goes when it is restored.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RestoreTo {
    /// Back to its place in the stack it left, when one of the windows that
    /// stayed there is in a column with fewer than `limit` items. Otherwise
    /// where it stands.
    Home { limit: usize },
    /// Where it stands, a column of its own. An action that moves the window
    /// on, such as a stack command or a drop, decides where it goes from
    /// the layout the user sees.
    Here,
    /// Where it stands, as `Here`, but at its earlier height too: the window
    /// leaves the layout to float, so no column sets its height.
    Float,
}

/// The stack a maximized window left: the windows that stayed in it, top to
/// bottom, and the window's place among them.
#[derive(Clone, Debug, PartialEq)]
struct StackHome {
    mates: Vec<Entity>,
    slot: usize,
}

impl StackHome {
    /// `None` without a mate: a stack of one is not a stack to go back to.
    fn new(mates: Vec<Entity>, slot: usize) -> Option<Self> {
        (!mates.is_empty()).then_some(Self { mates, slot })
    }
}

/// A maximized window, or native tab group. The layout gives it the whole
/// strip viewport, and nothing can join it. Only [`LayoutStrip`] builds one,
/// so it always has a [`Before`] to restore.
#[derive(Clone, Debug, PartialEq)]
pub struct MaximizedColumn {
    item: StackItem,
    before: Before,
}

impl MaximizedColumn {
    pub(crate) fn before(&self) -> &Before {
        &self.before
    }
}

/// The size a restored window takes, as shares of the strip viewport: its
/// earlier width, and its earlier height when it went back into its stack
/// or is to float. `anchor` is where its column stood before it was maximized.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Restored {
    pub width: ViewportShare,
    pub height: Option<ViewportShare>,
    pub anchor: ViewportAnchor,
}

/// Represents a single panel within a `LayoutStrip`, which can either hold a single window, a stack of items, or a group of tabs.
#[derive(Clone, Debug, PartialEq)]
pub enum Column {
    /// A panel containing a single window, identified by its `Entity`.
    Single(Entity),
    /// A panel containing a stack of items (windows or tabs), ordered from top to bottom.
    Stack(Vec<StackItem>),
    /// A panel containing a group of native tabs.
    Tabs(Vec<Entity>),
    Fullscreen(Entity),
    Maximized(MaximizedColumn),
}

impl Column {
    /// Returns the top window entity in the panel.
    /// For a `Single` panel, it's the contained window.
    /// For a `Stack` or `Tabs`, it's the first window in the vector.
    pub fn top(&self) -> Option<Entity> {
        match self {
            Column::Single(id) | Column::Fullscreen(id) => Some(*id),
            Column::Stack(stack) => stack.first().and_then(StackItem::top),
            Column::Tabs(tabs) => tabs.first().copied(),
            Column::Maximized(maximized) => maximized.item.top(),
        }
    }

    /// Returns an iterator over all window entities in this column
    pub fn window_iter(&self) -> ColumnWindowIter<'_> {
        match self {
            Column::Single(entity) | Column::Fullscreen(entity) => {
                ColumnWindowIter::Single(std::iter::once(*entity))
            }
            Column::Tabs(tabs) => ColumnWindowIter::Tabs(tabs.iter().copied()),
            Column::Stack(items) => {
                ColumnWindowIter::Stack(items.iter().flat_map(StackItem::window_iter))
            }
            Column::Maximized(maximized) => {
                ColumnWindowIter::Maximized(maximized.item.window_iter())
            }
        }
    }

    /// The widest current member frame width across this column's windows
    /// (used when reading settled columns, widening siblings, and checking
    /// width settlement).
    pub fn width<W>(&self, get_window_frame: &W) -> Option<i32>
    where
        W: Fn(Entity) -> Option<IRect>,
    {
        self.window_iter()
            .filter_map(get_window_frame)
            .map(|frame| frame.width())
            .max()
    }

    /// The horizontal width `self` occupies when laid out with `sizing`:
    /// `viewport_width` for a maximized column, otherwise the widest rendered
    /// member after clamping non-oversized, non-fullscreen columns to
    /// `viewport_width` (when `viewport_width > 0`), applying [`column_width`],
    /// and per-member maximum width caps. Returns `None` when no top member
    /// has a frame.
    pub(crate) fn effective_width_with(
        &self,
        viewport_width: i32,
        sizing: &impl ColumnWidthSource,
    ) -> Option<i32> {
        match self {
            Column::Maximized(_) => Some(viewport_width),
            Column::Single(entity) | Column::Fullscreen(entity) => {
                let width = sizing.window_frame(*entity)?.width();
                let limits = sizing.width_limits(*entity);
                let cap = if matches!(self, Column::Fullscreen(_)) {
                    0
                } else {
                    viewport_width
                };
                let base = clamp_column_base_width(width, cap, sizing.allow_oversized(*entity));
                let col_w = base.max(limits.min.unwrap_or(0));
                Some(limits.max.map_or(col_w, |max| max.min(col_w)))
            }
            Column::Tabs(tabs) => {
                let top = *tabs.first()?;
                let width = sizing.window_frame(top)?.width();
                let oversized = tabs.iter().any(|entity| sizing.allow_oversized(*entity));
                let base = clamp_column_base_width(width, viewport_width, oversized);
                let col_w = tabs
                    .iter()
                    .filter_map(|entity| sizing.width_limits(*entity).min)
                    .fold(base, i32::max);
                Some(
                    sizing
                        .width_limits(top)
                        .max
                        .map_or(col_w, |max| max.min(col_w)),
                )
            }
            Column::Stack(items) => {
                let col_w = column_width(items, viewport_width, sizing)?;
                items
                    .iter()
                    .filter_map(StackItem::top)
                    .filter(|entity| sizing.window_frame(*entity).is_some())
                    .map(|entity| {
                        sizing
                            .width_limits(entity)
                            .max
                            .map_or(col_w, |max| max.min(col_w))
                    })
                    .max()
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn effective_width<W, L, O>(
        &self,
        viewport_width: i32,
        get_window_frame: &W,
        get_width_limits: &L,
        allow_oversized: &O,
    ) -> Option<i32>
    where
        W: Fn(Entity) -> Option<IRect>,
        L: Fn(Entity) -> WidthLimits,
        O: Fn(Entity) -> bool,
    {
        self.effective_width_with(
            viewport_width,
            &ClosureWidthSource {
                frame: get_window_frame,
                limits: get_width_limits,
                oversized: allow_oversized,
            },
        )
    }

    /// Returns the entity at the given index, or the last entity if the index exceeds the size.
    pub fn at_or_last(&self, index: usize) -> Option<Entity> {
        match self {
            Column::Single(id) | Column::Fullscreen(id) => Some(*id),
            Column::Stack(stack) => stack
                .get(index)
                .or_else(|| stack.last())
                .and_then(StackItem::top),
            Column::Tabs(tabs) => tabs.first().copied(),
            Column::Maximized(maximized) => maximized.item.top(),
        }
    }

    /// Returns the position of an entity within this column (0 for Single/Tabs, index for Stack).
    pub fn position_of(&self, entity: Entity) -> Option<usize> {
        match self {
            Column::Single(id) | Column::Fullscreen(id) => (*id == entity).then_some(0),
            Column::Stack(stack) => stack.iter().position(|item| item.contains(entity)),
            Column::Tabs(tabs) => tabs.contains(&entity).then_some(0),
            Column::Maximized(maximized) => maximized.item.contains(entity).then_some(0),
        }
    }

    /// The stack items this column holds, or `None` for a fullscreen or
    /// maximized column, which nothing can join.
    fn stack_items(&self) -> Option<Vec<StackItem>> {
        match self {
            Column::Single(id) => Some(vec![StackItem::Single(*id)]),
            Column::Tabs(tabs) => Some(vec![StackItem::Tabs(tabs.clone())]),
            Column::Stack(items) => Some(items.clone()),
            Column::Fullscreen(_) | Column::Maximized(_) => None,
        }
    }

    /// Moves the specified entity to the front of stack-local ordering.
    /// Native tab ordering is stable; the focused tab is tracked by `FocusedMarker`.
    /// Returns whether the column changed, so a caller can leave change
    /// detection alone when `entity` was already in front.
    pub fn move_to_front(&mut self, entity: Entity) -> bool {
        let tabs = match self {
            Column::Stack(stack) => match stack.iter_mut().find(|item| item.contains(entity)) {
                Some(StackItem::Tabs(tabs)) => tabs,
                _ => return false,
            },
            Column::Tabs(tabs)
            | Column::Maximized(MaximizedColumn {
                item: StackItem::Tabs(tabs),
                ..
            }) => tabs,
            Column::Single(_) | Column::Fullscreen(_) | Column::Maximized(_) => return false,
        };
        match tabs.iter().position(|&e| e == entity) {
            Some(pos) if pos > 0 => {
                tabs.swap(0, pos);
                true
            }
            _ => false,
        }
    }
}

pub enum ColumnWindowIter<'a> {
    Single(std::iter::Once<Entity>),
    Tabs(std::iter::Copied<std::slice::Iter<'a, Entity>>),
    Stack(
        std::iter::FlatMap<
            std::slice::Iter<'a, StackItem>,
            StackItemIter<'a>,
            fn(&'a StackItem) -> StackItemIter<'a>,
        >,
    ),
    Maximized(StackItemIter<'a>),
}

impl Iterator for ColumnWindowIter<'_> {
    type Item = Entity;

    fn next(&mut self) -> Option<Self::Item> {
        match self {
            Self::Single(iter) => iter.next(),
            Self::Tabs(iter) => iter.next(),
            Self::Stack(iter) => iter.next(),
            Self::Maximized(iter) => iter.next(),
        }
    }
}

/// A column taken whole out of one strip by [`LayoutStrip::take_column`], or
/// copied by [`LayoutStrip::copy_column`], to go into another with
/// [`LayoutStrip::insert_column`]. It keeps its stack order, native tabs,
/// maximized state, and tabbed display.
#[derive(Clone, Debug, PartialEq)]
pub struct DetachedColumn {
    column: Column,
    tabbed: bool,
}

impl DetachedColumn {
    /// Every window of the column, top to bottom.
    pub(crate) fn windows(&self) -> Vec<Entity> {
        self.column.window_iter().collect()
    }

    /// The top window, whose frame stands for the column's width.
    pub(crate) fn top(&self) -> Option<Entity> {
        self.column.top()
    }

    /// The column with only the windows `keep` accepts, collapsed as
    /// [`LayoutStrip::remove`] collapses a column that loses those windows.
    /// `None` when no window is kept.
    pub(crate) fn retain(self, keep: impl Fn(Entity) -> bool) -> Option<Self> {
        let dropped = self
            .column
            .window_iter()
            .filter(|window| !keep(*window))
            .collect::<Vec<_>>();
        let mut strip = LayoutStrip::default();
        strip.insert_column(0, self);
        for window in dropped {
            strip.remove(window);
        }
        strip.take_column(0)
    }
}

/// `LayoutStrip` manages a horizontal strip of `Panel`s, where each panel can contain a single window or a stack of windows.
/// It provides methods for manipulating the arrangement and access to windows within the pane.
#[derive(Clone, Component, Debug, Default)]
pub struct LayoutStrip {
    id: WorkspaceId,
    pub virtual_index: u32,
    columns: VecDeque<Column>,
    /// Entities belonging to a `Column::Stack` currently displayed as tabs (one visible, sharing
    /// the full column rect) instead of split heights. Membership, not a `Column` variant — a Stack
    /// is "tabbed" iff any of its member entities is in this set; the invariant that either all or
    /// none of one Stack's members are present is maintained by `toggle_tabbed_display`, by
    /// `stack`, and by the cleanup in `detach_item`/`collapse_stack`. This is deliberately
    /// independent of `Column::Tabs`/`StackItem::Tabs` (native-OS-tab detection, see
    /// `tabbed`/`tab_group` below) and of `LayoutStrip::tabbed()`, which callers like
    /// `apply_window_positions`/`give_away_focus` already key off for that unrelated feature.
    tabbed_stacks: EntityHashSet,
    /// Windows whose column splits its height evenly at the next layout,
    /// because a stack item joined or left that column.
    even_splits: EntityHashSet,
}

impl LayoutStrip {
    pub fn new(id: WorkspaceId, virtual_index: u32) -> Self {
        Self {
            id,
            virtual_index,
            columns: VecDeque::new(),
            tabbed_stacks: EntityHashSet::default(),
            even_splits: EntityHashSet::default(),
        }
    }

    pub fn fullscreen(id: WorkspaceId, entity: Entity) -> Self {
        let mut columns = VecDeque::new();
        columns.push_back(Column::Fullscreen(entity));
        Self {
            id,
            virtual_index: 0,
            columns,
            tabbed_stacks: EntityHashSet::default(),
            even_splits: EntityHashSet::default(),
        }
    }

    /// Finds the index of a window within the pane.
    /// If the window is part of a stack, it returns the index of the panel containing the stack.
    ///
    /// # Arguments
    ///
    /// * `entity` - Entity of the window to find.
    ///
    /// # Returns
    ///
    /// `Ok(usize)` with the index if found, otherwise `Err(Error)`.
    pub fn index_of(&self, entity: Entity) -> Result<usize> {
        self.columns
            .iter()
            .position(|column| column.position_of(entity).is_some())
            .ok_or(Error::NotFound(format!(
                "{}: can not find window {entity} in the current pane.",
                function_name!()
            )))
    }

    /// Returns `true` if the strip contains the given entity.
    pub fn contains(&self, entity: Entity) -> bool {
        self.columns
            .iter()
            .any(|column| column.position_of(entity).is_some())
    }

    /// Returns whether `self` and `other` have the exact same column arrangement
    /// and tabbed-stack membership (ignoring transient `even_splits` flags).
    pub(crate) fn same_arrangement(&self, other: &Self) -> bool {
        self.columns == other.columns && self.tabbed_stacks == other.tabbed_stacks
    }

    /// Inserts a window ID into the pane at a specified position.
    /// The new window will be placed as a `Single` panel.
    ///
    /// # Arguments
    ///
    /// * `after` - The index at which to insert the window. If `after` is greater than or equal to the entity length,
    ///   the window is appended to the end.
    /// * `entity` - Entity of the window to insert.
    pub fn insert_at(&mut self, index: usize, entity: Entity) {
        if index >= self.len() {
            self.columns.push_back(Column::Single(entity));
        } else {
            self.columns.insert(index, Column::Single(entity));
        }
    }

    /// Appends a window ID as a `Single` panel to the end of the pane.
    ///
    /// # Arguments
    ///
    /// * `entity` - Entity of the window to append.
    pub fn append(&mut self, entity: Entity) {
        if self.contains(entity) {
            return;
        }
        self.columns.push_back(Column::Single(entity));
    }

    pub(crate) fn append_strip(&mut self, other: &mut Self) {
        self.columns.append(&mut other.columns);
        self.tabbed_stacks.extend(other.tabbed_stacks.drain());
    }

    /// Extracts all windows in `moved` from `self` and appends them to `target`,
    /// preserving column, stack, and tab structure for any column whose members
    /// all move together.
    pub(crate) fn extract_windows_into(&mut self, moved: &EntityHashSet, target: &mut Self) {
        let mut index = 0;
        while index < self.columns.len() {
            let all_moving = self.columns[index]
                .window_iter()
                .all(|entity| moved.contains(&entity));
            if all_moving {
                if let Some(column) = self.columns.remove(index) {
                    for entity in column.window_iter() {
                        if self.tabbed_stacks.remove(&entity) {
                            target.tabbed_stacks.insert(entity);
                        }
                    }
                    target.columns.push_back(column);
                }
                continue;
            }

            let moving_in_col = self.columns[index]
                .window_iter()
                .filter(|entity| moved.contains(entity))
                .collect::<Vec<_>>();
            if moving_in_col.is_empty() {
                index += 1;
                continue;
            }

            for entity in moving_in_col {
                if !self.contains(entity) {
                    continue;
                }
                let group = self
                    .tab_group(entity)
                    .unwrap_or_else(|| vec![entity])
                    .into_iter()
                    .filter(|member| moved.contains(member))
                    .collect::<Vec<_>>();
                for member in &group {
                    self.remove(*member);
                }
                target.append_tab_group(&group);
            }
            index += 1;
        }
    }

    pub fn append_tab_group(&mut self, entities: &[Entity]) {
        let group = dedup_entities(entities);
        if group.is_empty() {
            return;
        }

        // Re-grouping existing members keeps them at their lowest current index;
        // a foreign group lands at the end.
        let index = group
            .iter()
            .filter_map(|entity| self.index_of(*entity).ok())
            .min()
            .unwrap_or(self.len());

        self.insert_tab_group_at(index, &group);
    }

    /// Inserts `entities` as a single column at `index` (clamped to the column
    /// count), after removing any existing occurrences. A one-element group
    /// becomes a `Single` column, more than one a `Tabs` column.
    pub fn insert_tab_group_at(&mut self, index: usize, entities: &[Entity]) {
        let group = dedup_entities(entities);
        if group.is_empty() {
            return;
        }

        for entity in &group {
            self.remove(*entity);
        }

        let index = index.min(self.len());
        if group.len() == 1 {
            self.insert_at(index, group[0]);
        } else if index >= self.len() {
            self.columns.push_back(Column::Tabs(group));
        } else {
            self.columns.insert(index, Column::Tabs(group));
        }
    }

    /// Converts a column containing `leader` to a `Tabs` column and adds `follower`.
    pub fn convert_to_tabs(&mut self, leader: Entity, follower: Entity) -> Result<()> {
        self.remove(follower);
        let index = self.index_of(leader)?;
        let Some(column) = self.columns.remove(index) else {
            return Err(Error::NotFound(format!(
                "{}: column at index {index} missing.",
                function_name!()
            )));
        };
        match column {
            Column::Single(id) | Column::Fullscreen(id) => {
                self.columns.insert(index, Column::Tabs(vec![follower, id]));
            }
            Column::Stack(mut items) => {
                if let Some(pos) = items.iter().position(|item| item.contains(leader)) {
                    match &mut items[pos] {
                        StackItem::Single(id) => {
                            let id = *id;
                            items[pos] = StackItem::Tabs(vec![follower, id]);
                        }
                        StackItem::Tabs(tabs) => {
                            if !tabs.contains(&follower) {
                                tabs.insert(0, follower);
                            }
                        }
                    }
                }
                self.columns.insert(index, Column::Stack(items));
            }
            Column::Tabs(mut tabs) => {
                if !tabs.contains(&follower) {
                    tabs.insert(0, follower);
                }
                self.columns.insert(index, Column::Tabs(tabs));
            }
            Column::Maximized(MaximizedColumn { item, before }) => {
                let item = match item {
                    StackItem::Single(id) => StackItem::Tabs(vec![follower, id]),
                    StackItem::Tabs(mut tabs) => {
                        if !tabs.contains(&follower) {
                            tabs.insert(0, follower);
                        }
                        StackItem::Tabs(tabs)
                    }
                };
                self.columns
                    .insert(index, Column::Maximized(MaximizedColumn { item, before }));
            }
        }
        Ok(())
    }

    /// Removes a window ID from the pane.
    /// If the window is part of a stack or tabs, it is removed from the vector.
    /// If the collection becomes empty or contains only one window, the panel type adjusts accordingly.
    ///
    /// # Arguments
    ///
    /// * `entity` - Entity of the window to remove.
    pub fn remove(&mut self, entity: Entity) {
        let removed = self
            .index_of(entity)
            .ok()
            .and_then(|index| self.columns.remove(index).zip(Some(index)));

        if let Some((column, index)) = removed {
            match column {
                Column::Single(_) | Column::Fullscreen(_) => {
                    // Already removed from self.columns.
                }
                Column::Stack(mut stack) => {
                    self.tabbed_stacks.remove(&entity);
                    let items_before = stack.len();
                    for item in &mut stack {
                        match item {
                            StackItem::Single(_) => {}
                            StackItem::Tabs(tabs) => {
                                tabs.retain(|id| *id != entity);
                            }
                        }
                    }
                    stack.retain(|item| match item {
                        StackItem::Single(id) => *id != entity,
                        StackItem::Tabs(tabs) => !tabs.is_empty(),
                    });
                    // Only a whole item leaving changes the split: a closed
                    // native tab leaves its item, and the heights, in place.
                    if stack.len() < items_before {
                        self.even_splits
                            .extend(stack.first().and_then(StackItem::top));
                    }
                    if let Some(rest) = self.collapse_stack(stack) {
                        self.columns.insert(index, rest);
                    }
                }
                Column::Tabs(mut tabs) => {
                    tabs.retain(|id| *id != entity);
                    if tabs.len() > 1 {
                        self.columns.insert(index, Column::Tabs(tabs));
                    } else if let Some(remaining_id) = tabs.first() {
                        self.columns.insert(index, Column::Single(*remaining_id));
                    }
                }
                Column::Maximized(MaximizedColumn { item, before }) => {
                    let item = match item {
                        StackItem::Single(_) => None,
                        StackItem::Tabs(mut tabs) => {
                            tabs.retain(|id| *id != entity);
                            match tabs.as_slice() {
                                [] => None,
                                [remaining] => Some(StackItem::Single(*remaining)),
                                _ => Some(StackItem::Tabs(tabs)),
                            }
                        }
                    };
                    if let Some(item) = item {
                        self.columns
                            .insert(index, Column::Maximized(MaximizedColumn { item, before }));
                    }
                }
            }
        }
    }

    /// Retrieves the `Panel` at a specified index in the pane.
    ///
    /// # Arguments
    ///
    /// * `at` - The index from which to retrieve the panel.
    ///
    /// # Returns
    ///
    /// `Ok(Panel)` with the panel if the index is valid, otherwise `Err(Error)`.
    pub fn get(&self, at: usize) -> Result<Column> {
        self.columns
            .get(at)
            .cloned()
            .ok_or(Error::InvalidInput(format!(
                "{}: {at} out of bounds",
                function_name!()
            )))
    }

    /// Swaps the positions of two panels within the pane.
    ///
    /// # Arguments
    ///
    /// * `left` - The index of the first panel.
    /// * `right` - The index of the second panel.
    pub fn swap(&mut self, left: usize, right: usize) {
        self.columns.swap(left, right);
    }

    /// Returns the number of panels in the pane.
    ///
    /// # Returns
    ///
    /// The number of panels as `usize`.
    pub fn len(&self) -> usize {
        self.columns.len()
    }

    pub fn is_empty(&self) -> bool {
        self.columns.is_empty()
    }

    /// Returns the first `Panel` in the pane.
    ///
    /// # Returns
    ///
    /// `Ok(Panel)` with the first panel, otherwise `Err(Error)` if the pane is empty.
    pub fn first(&self) -> Result<Column> {
        self.columns.front().cloned().ok_or(Error::NotFound(format!(
            "{}: can not find first element.",
            function_name!()
        )))
    }

    /// Returns the last `Panel` in the pane.
    ///
    /// # Returns
    ///
    /// `Ok(Panel)` with the last panel, otherwise `Err(Error)` if the pane is empty.
    pub fn last(&self) -> Result<Column> {
        self.columns.back().cloned().ok_or(Error::NotFound(format!(
            "{}: can not find last element.",
            function_name!()
        )))
    }

    pub fn right_neighbour(&self, entity: Entity) -> Option<Entity> {
        let index = self.index_of(entity).ok()?;
        let stack_pos = self.columns.get(index)?.position_of(entity)?;
        (index < self.columns.len())
            .then_some(index + 1)
            .and_then(|i| self.columns.get(i))
            .and_then(|col| col.at_or_last(stack_pos))
    }

    pub fn left_neighbour(&self, entity: Entity) -> Option<Entity> {
        let index = self.index_of(entity).ok()?;
        let stack_pos = self.columns.get(index)?.position_of(entity)?;
        (index > 0)
            .then(|| index - 1)
            .and_then(|i| self.columns.get(i))
            .and_then(|col| col.at_or_last(stack_pos))
    }

    /// The index of the column next to `index` on `side`, if there is one.
    fn neighbour_index(&self, index: usize, side: Side) -> Option<usize> {
        match side {
            Side::West => index.checked_sub(1),
            Side::East => Some(index + 1).filter(|next| *next < self.len()),
        }
    }

    /// Moves the stack item holding `entity` (the window, or the native tab
    /// group it belongs to) to the bottom of the neighbouring column on
    /// `side`. The rest of its old column stays in place. A no-op when there
    /// is no neighbour on that side or either column is fullscreen.
    ///
    /// # Errors
    ///
    /// Returns `Err(Error)` if the window is not in the strip.
    pub fn stack(&mut self, entity: Entity, side: Side) -> Result<()> {
        let source = self.index_of(entity)?;
        let Some(target) = self.neighbour_index(source, side) else {
            return Ok(());
        };
        let Some(mut joined) = self.columns.get(target).and_then(Column::stack_items) else {
            return Ok(());
        };
        let mate = self.column_mate(entity);
        let Some((item, source_kept)) = self.detach_item(source, entity) else {
            return Ok(());
        };
        // The column the item joined, and the one it left, split evenly.
        self.even_splits.insert(entity);
        if source_kept {
            self.even_splits.extend(mate);
        }
        let target = if source_kept || target < source {
            target
        } else {
            target - 1
        };

        // Joining a tabbed stack makes the newcomer tabbed too, so the stack
        // never mixes tabbed and split members (see `tabbed_stacks`).
        if joined
            .iter()
            .flat_map(StackItem::window_iter)
            .any(|e| self.tabbed_stacks.contains(&e))
        {
            self.tabbed_stacks.extend(item.window_iter());
        }
        joined.push(item);
        if let Some(column) = self.columns.get_mut(target) {
            *column = Column::Stack(joined);
        }
        Ok(())
    }

    /// [`Self::stack`], unless the neighbouring column on `side` already
    /// holds `limit` stack items. Then the item leaves its own stack for a
    /// new column between the two instead, and a window that is already its
    /// own column stays put.
    ///
    /// # Errors
    ///
    /// Returns `Err(Error)` if the window is not in the strip.
    pub fn stack_within_limit(&mut self, entity: Entity, side: Side, limit: usize) -> Result<()> {
        let source = self.index_of(entity)?;
        let target_len = self
            .neighbour_index(source, side)
            .and_then(|target| self.columns.get(target))
            .and_then(Column::stack_items)
            .map(|items| items.len());
        if target_len.is_some_and(|len| len >= limit) {
            self.unstack(entity, side)
        } else {
            self.stack(entity, side)
        }
    }

    /// Consumes the column to the right of `entity`'s column into it. The
    /// column survives at its own position; its own item(s) stay on top and
    /// the consumed column's item(s) join the bottom. A no-op if there is no
    /// column to the right, or if either column cannot be stacked (such as
    /// `Column::Fullscreen` or `Column::Maximized`), checked before removing
    /// anything from `self.columns`.
    ///
    /// # Errors
    ///
    /// Returns `Err(Error)` if the window is not in the strip.
    pub fn consume(&mut self, entity: Entity) -> Result<()> {
        let index = self.index_of(entity)?;
        let Some(own_items) = self.columns.get(index).and_then(Column::stack_items) else {
            return Ok(());
        };
        let Some(neighbor_items) = self.columns.get(index + 1).and_then(Column::stack_items) else {
            return Ok(());
        };

        self.columns.remove(index);
        self.columns.remove(index);
        self.even_splits.insert(entity);

        if own_items
            .iter()
            .flat_map(StackItem::window_iter)
            .any(|e| self.tabbed_stacks.contains(&e))
        {
            self.tabbed_stacks
                .extend(neighbor_items.iter().flat_map(StackItem::window_iter));
        } else {
            for member in neighbor_items.iter().flat_map(StackItem::window_iter) {
                self.tabbed_stacks.remove(&member);
            }
        }

        self.columns
            .insert(index, Column::Stack([own_items, neighbor_items].concat()));
        Ok(())
    }

    /// Moves the stack item holding `entity` out of its stack into a new
    /// column on `side` of the stack. A no-op if the window is not stacked.
    ///
    /// # Errors
    ///
    /// Returns `Err(Error)` if the window is not in the strip.
    pub fn unstack(&mut self, entity: Entity, side: Side) -> Result<()> {
        let index = self.index_of(entity)?;
        if !matches!(self.columns.get(index), Some(Column::Stack(_))) {
            return Ok(());
        }
        let mate = self.column_mate(entity);
        let Some((item, source_kept)) = self.detach_item(index, entity) else {
            return Ok(());
        };
        if source_kept {
            self.even_splits.extend(mate);
        }
        let at = match side {
            Side::West => index,
            Side::East => index + usize::from(source_kept),
        };
        self.columns.insert(at, item.into_column());
        Ok(())
    }

    /// Moves the stack item holding `entity` into the column at `column`, so
    /// it sits `slot` items from the top among that column's other items.
    /// `column` counts the columns as they are before the move. A drop into
    /// the item's own stack reorders it. A no-op for a fullscreen column on
    /// either end, or a `column` past the end.
    ///
    /// # Errors
    ///
    /// Returns `Err(Error)` if the window is not in the strip.
    pub fn insert_into_column(&mut self, entity: Entity, column: usize, slot: usize) -> Result<()> {
        let source = self.index_of(entity)?;
        if self
            .columns
            .get(column)
            .and_then(Column::stack_items)
            .is_none()
        {
            return Ok(());
        }
        let mate = self.column_mate(entity);
        // A reorder keeps a tabbed stack tabbed, even one of two windows,
        // whose lone survivor loses the membership while the item is out.
        let tabbed_reorder = column == source && self.is_tabbed_display(entity);
        let Some((item, source_kept)) = self.detach_item(source, entity) else {
            return Ok(());
        };
        // The column the item joined, and the one it left, split evenly.
        self.even_splits.insert(entity);
        if source_kept {
            self.even_splits.extend(mate);
        }
        if !source_kept && column == source {
            // Its own lone column: nothing else to join, so it goes back.
            self.columns.insert(source, item.into_column());
            return Ok(());
        }
        let target = if source_kept || column < source {
            column
        } else {
            column - 1
        };
        let Some(joined) = self.columns.get(target).and_then(Column::stack_items) else {
            return Ok(());
        };
        self.join_items(target, joined, item, slot, tabbed_reorder);
        Ok(())
    }

    /// Puts `windows`, which come from another strip, into column `column`
    /// as one stack item, `slot` items from the top. `windows` is one window,
    /// or the native tab group it belongs to. The column splits its height
    /// evenly.
    ///
    /// # Errors
    ///
    /// Returns `Err(Error)` if `windows` is empty, or if there is no column
    /// `column` or it is fullscreen. The strip is then unchanged.
    pub fn join_column(&mut self, windows: &[Entity], column: usize, slot: usize) -> Result<()> {
        let item = match windows {
            [] => {
                return Err(Error::InvalidInput(format!(
                    "{}: no window to join column {column}",
                    function_name!()
                )));
            }
            [window] => StackItem::Single(*window),
            tabs => StackItem::Tabs(tabs.to_vec()),
        };
        let Some(joined) = self.columns.get(column).and_then(Column::stack_items) else {
            return Err(Error::InvalidInput(format!(
                "{}: column {column} can not take another window",
                function_name!()
            )));
        };
        self.even_splits.extend(item.top());
        self.join_items(column, joined, item, slot, false);
        Ok(())
    }

    fn join_items(
        &mut self,
        target: usize,
        mut joined: Vec<StackItem>,
        item: StackItem,
        slot: usize,
        tabbed_reorder: bool,
    ) {
        // Joining a tabbed stack makes the newcomer tabbed too, so the stack
        // never mixes tabbed and split members (see `tabbed_stacks`).
        if tabbed_reorder
            || joined
                .iter()
                .flat_map(StackItem::window_iter)
                .any(|e| self.tabbed_stacks.contains(&e))
        {
            self.tabbed_stacks.extend(item.window_iter());
            self.tabbed_stacks
                .extend(joined.iter().flat_map(StackItem::window_iter));
        }
        joined.insert(slot.min(joined.len()), item);
        if let Some(column) = self.columns.get_mut(target) {
            *column = Column::Stack(joined);
        }
    }

    /// Moves the stack item holding `entity` into a new column of its own at
    /// gap `index`, where gap 0 is before the first column. `index` counts
    /// the columns as they are before the move. A no-op for a fullscreen
    /// source column.
    ///
    /// # Errors
    ///
    /// Returns `Err(Error)` if the window is not in the strip.
    pub fn insert_as_column(&mut self, entity: Entity, index: usize) -> Result<()> {
        let source = self.index_of(entity)?;
        if matches!(self.columns.get(source), Some(Column::Maximized(_))) {
            // The whole column moves, so the window stays maximized.
            let at = if index <= source { index } else { index - 1 };
            if let Some(column) = self.columns.remove(source) {
                self.columns.insert(at.min(self.len()), column);
            }
            return Ok(());
        }
        let mate = self.column_mate(entity);
        let Some((item, source_kept)) = self.detach_item(source, entity) else {
            return Ok(());
        };
        if source_kept {
            self.even_splits.extend(mate);
        }
        let at = if source_kept || index <= source {
            index
        } else {
            index - 1
        };
        self.columns.insert(at.min(self.len()), item.into_column());
        Ok(())
    }

    /// Takes column `index` out of the strip whole. `None` when there is no
    /// column `index`.
    pub fn take_column(&mut self, index: usize) -> Option<DetachedColumn> {
        let column = self.columns.remove(index)?;
        let mut tabbed = false;
        for entity in column.window_iter() {
            tabbed |= self.tabbed_stacks.remove(&entity);
            self.even_splits.remove(&entity);
        }
        Some(DetachedColumn { column, tabbed })
    }

    /// A copy of column `index`, as [`Self::take_column`] would detach it,
    /// leaving the strip unchanged. `None` when there is no column `index`,
    /// and for a native fullscreen column, which macOS owns.
    pub(crate) fn copy_column(&self, index: usize) -> Option<DetachedColumn> {
        let column = self
            .columns
            .get(index)
            .filter(|column| !matches!(column, Column::Fullscreen(_)))?
            .clone();
        let tabbed = column
            .window_iter()
            .any(|entity| self.tabbed_stacks.contains(&entity));
        Some(DetachedColumn { column, tabbed })
    }

    /// Whether column `index` is exactly `column`: the same windows in the
    /// same order, with the same tabs, maximized state, and tabbed display.
    pub(crate) fn column_is(&self, index: usize, column: &DetachedColumn) -> bool {
        self.copy_column(index).as_ref() == Some(column)
    }

    /// Puts `detached` into the strip as a new column at gap `index`, where
    /// gap 0 is before the first column, clamped to the column count. A
    /// stack splits its new height evenly, as after any change to its
    /// membership.
    pub fn insert_column(&mut self, index: usize, detached: DetachedColumn) {
        let DetachedColumn { column, tabbed } = detached;
        if tabbed {
            self.tabbed_stacks.extend(column.window_iter());
        }
        self.even_splits.extend(column.top());
        let index = index.min(self.len());
        self.columns.insert(index, column);
    }

    /// Takes the stack item holding `entity` out of column `index`, and
    /// returns it with whether any of the column remains. Leaves the strip
    /// untouched and returns `None` for a fullscreen column. An item taken
    /// from a maximized column is no longer maximized.
    fn detach_item(&mut self, index: usize, entity: Entity) -> Option<(StackItem, bool)> {
        let position = match self.columns.get(index)? {
            Column::Fullscreen(_) => return None,
            column => column.position_of(entity)?,
        };
        let item = match self.columns.remove(index)? {
            Column::Single(id) | Column::Fullscreen(id) => StackItem::Single(id),
            Column::Tabs(tabs) => StackItem::Tabs(tabs),
            Column::Maximized(MaximizedColumn { item, .. }) => item,
            Column::Stack(mut items) => {
                let item = items.remove(position);
                // The item no longer shares a column with its former
                // stack-mates, so it can't remain part of a tabbed display.
                for e in item.window_iter() {
                    self.tabbed_stacks.remove(&e);
                }
                if let Some(rest) = self.collapse_stack(items) {
                    self.columns.insert(index, rest);
                    return Some((item, true));
                }
                item
            }
        };
        Some((item, false))
    }

    /// The column a stack's remaining `items` form: none when empty, the
    /// lone item as its own column, otherwise a stack. A lone item has
    /// nothing to switch between, so it also loses tabbed membership.
    fn collapse_stack(&mut self, mut items: Vec<StackItem>) -> Option<Column> {
        match items.len() {
            0 => None,
            1 => {
                let item = items.remove(0);
                for e in item.window_iter() {
                    self.tabbed_stacks.remove(&e);
                }
                Some(item.into_column())
            }
            _ => Some(Column::Stack(items)),
        }
    }

    /// Returns a vector of all window IDs present in all panels within the pane, maintaining their order.
    /// For stacked panels, all windows in the stack are included.
    ///
    /// # Returns
    ///
    /// A `Vec<Entity>` containing all window IDs.
    pub fn all_windows(&self) -> Vec<Entity> {
        self.columns.iter().flat_map(Column::window_iter).collect()
    }

    pub fn get_column_mut(&mut self, index: usize) -> Option<&mut Column> {
        self.columns.get_mut(index)
    }

    pub fn all_columns(&self) -> Vec<Entity> {
        self.columns.iter().filter_map(Column::top).collect()
    }

    pub fn id(&self) -> WorkspaceId {
        self.id
    }

    pub fn columns(&self) -> impl DoubleEndedIterator<Item = &Column> {
        self.columns.iter()
    }

    /// Resolves a value for `column` by preferring its `top()` entity and
    /// falling back to the first member in `column` for which `resolve`
    /// returns `Some`.
    pub fn resolve_column<T>(
        column: &Column,
        mut resolve: impl FnMut(Entity) -> Option<T>,
    ) -> Option<T> {
        column
            .top()
            .and_then(&mut resolve)
            .or_else(|| column.window_iter().find_map(resolve))
    }

    #[cfg(test)]
    pub fn relative_positions<W>(
        &self,
        viewport: Size,
        get_window_frame: &W,
    ) -> impl Iterator<Item = (Entity, IRect)>
    where
        W: Fn(Entity) -> Option<IRect>,
    {
        self.relative_positions_with_minimums(
            viewport,
            get_window_frame,
            &|_| None,
            &|_| None,
            &|_| FALLBACK_TOP_BAR_HEIGHT,
            &|_| WidthLimits::default(),
            &|_| false,
        )
        .into_iter()
    }

    /// Lays out every window in `self` relative to the strip origin using
    /// `sizing`. A maximized column takes the whole `viewport`, whatever its
    /// window's frame. Non-fullscreen columns that have not opted into an
    /// oversized width are capped at `viewport.x` before per-window minimum
    /// widths apply.
    #[expect(
        clippy::too_many_lines,
        reason = "sequential state-machine or test logic kept cohesive in one function"
    )]
    #[instrument(level = Level::TRACE, skip_all, fields(viewport))]
    pub fn relative_positions_with(
        &self,
        viewport: Size,
        sizing: &impl StripSizingSource,
    ) -> Vec<(Entity, IRect)> {
        let layout_strip_height = viewport.y;
        let mut output = Vec::with_capacity(self.columns.len());
        let mut position = 0;
        for column in self.columns() {
            // Zero-allocation fast path for single-window columns when the height floor fits
            // the viewport (falls back to the general row solver for extreme short viewports
            // without eagerly reading the window's top bar).
            if let Column::Single(entity) | Column::Fullscreen(entity) = column {
                let max_h = sizing.maximum_height(*entity).filter(|&max| max > 0);
                let raw_min_h = sizing.minimum_height(*entity).unwrap_or(0);
                let min_h = max_h.map_or(raw_min_h, |max| raw_min_h.min(max));
                let floor = min_h.max(MIN_WINDOW_HEIGHT);
                let effective_floor = max_h.map_or(floor, |max| floor.min(max));
                if effective_floor <= layout_strip_height {
                    if let Some(mut frame) = sizing.window_frame(*entity) {
                        let limits = sizing.width_limits(*entity);
                        let cap = if matches!(column, Column::Fullscreen(_)) {
                            0
                        } else {
                            viewport.x
                        };
                        let base = clamp_column_base_width(
                            frame.width(),
                            cap,
                            sizing.allow_oversized(*entity),
                        );
                        // Apply minimum first (matching `column_width`), then maximum cap.
                        let col_w = base.max(limits.min.unwrap_or(0));
                        let width = limits.max.map_or(col_w, |max| max.min(col_w));
                        let height = max_h
                            .map_or(layout_strip_height, |max| layout_strip_height.min(max))
                            .max(min_h);
                        frame.min.x = position;
                        frame.max.x = position + width;
                        frame.min.y = 0;
                        frame.max.y = height;
                        output.push((*entity, frame));
                        position += width;
                    }
                    continue;
                }
            }
            let items: Vec<StackItem> = match column {
                Column::Single(entity) | Column::Fullscreen(entity) => {
                    vec![StackItem::Single(*entity)]
                }
                Column::Stack(stack) => stack.clone(),
                Column::Tabs(tabs) => vec![StackItem::Tabs(tabs.clone())],
                Column::Maximized(maximized) => {
                    let frame = IRect::new(position, 0, position + viewport.x, viewport.y);
                    output.extend(maximized.item.window_iter().map(|e| (e, frame)));
                    position += viewport.x;
                    continue;
                }
            };

            // A tabbed display shares one frame across every member, sidestepping
            // `binpack_heights`'s `MIN_WINDOW_HEIGHT` capacity limit.
            let is_tabbed_column = matches!(column, Column::Stack(_))
                && items
                    .iter()
                    .flat_map(StackItem::window_iter)
                    .any(|e| self.tabbed_stacks.contains(&e));
            let splits_evenly = items
                .iter()
                .flat_map(StackItem::window_iter)
                .any(|entity| self.even_splits.contains(&entity));
            let items: Vec<StackItem> = items
                .into_iter()
                .filter(|item| {
                    item.top()
                        .and_then(|entity| sizing.window_frame(entity))
                        .is_some()
                })
                .collect();
            if items.is_empty() {
                continue;
            }

            let minimums = items
                .iter()
                .map(|item| {
                    item.top()
                        .and_then(|entity| sizing.minimum_height(entity))
                        .unwrap_or(0)
                })
                .collect::<Vec<_>>();
            let maximums = items
                .iter()
                .map(|item| {
                    item.top()
                        .and_then(|entity| sizing.maximum_height(entity))
                        .filter(|&maximum| maximum > 0)
                })
                .collect::<Vec<_>>();
            // Cap each minimum at its window's maximum so contradictory
            // constraints never push a capped window past its maximum.
            let minimums = minimums
                .into_iter()
                .zip(&maximums)
                .map(|(minimum, maximum)| {
                    maximum.map_or(minimum, |maximum| minimum.min(maximum))
                })
                .collect::<Vec<_>>();
            // A window that cannot be resized needs only its own height,
            // even below the minimum window height.
            let floors = minimums
                .iter()
                .zip(&maximums)
                .map(|(minimum, maximum)| {
                    let floor = (*minimum).max(MIN_WINDOW_HEIGHT);
                    maximum.map_or(floor, |maximum| floor.min(maximum))
                })
                .collect::<Vec<_>>();

            let rows = if is_tabbed_column {
                vec![
                    Row {
                        y: 0,
                        height: layout_strip_height
                    };
                    items.len()
                ]
            } else if floors.iter().sum::<i32>() > layout_strip_height {
                let top_bars = items
                    .iter()
                    .map(|item| {
                        item.top().map_or(FALLBACK_TOP_BAR_HEIGHT, |entity| {
                            sizing.top_bar_height(entity)
                        })
                    })
                    .collect::<Vec<_>>();
                // A window with no known minimum may shrink below the
                // minimum window height to its top bar. One that refuses
                // records its minimum, and the next layout decides again.
                let real_floors = minimums
                    .iter()
                    .zip(&maximums)
                    .zip(&top_bars)
                    .map(|((minimum, maximum), top_bar)| {
                        let floor = (*minimum).max(*top_bar);
                        maximum.map_or(floor, |maximum| floor.min(maximum))
                    })
                    .collect::<Vec<_>>();
                if real_floors.iter().sum::<i32>() > layout_strip_height {
                    overlapping_rows(layout_strip_height, &floors, &top_bars)
                } else {
                    let mut heights = even_heights(items.len(), layout_strip_height);
                    hold_maximum_heights(&mut heights, &maximums);
                    hold_minimum_heights(&mut heights, &real_floors, 0, layout_strip_height);
                    stacked_rows(&heights)
                }
            } else {
                let mut current_heights = items
                    .iter()
                    .filter_map(|item| item.top().and_then(|entity| sizing.window_frame(entity)))
                    .map(|frame| {
                        if splits_evenly {
                            layout_strip_height
                        } else {
                            frame.height()
                        }
                    })
                    .collect::<Vec<_>>();
                // A refused height arrives as a current height above its
                // share. Taking the extra evenly from the others first
                // keeps binpack from taking it all from the last window.
                if !splits_evenly && minimums.iter().any(|minimum| *minimum > 0) {
                    hold_minimum_heights(
                        &mut current_heights,
                        &minimums,
                        MIN_WINDOW_HEIGHT,
                        layout_strip_height,
                    );
                }
                // Binpack gives up when the heights it keeps leave too
                // little for the rest, though every floor fits an even split.
                let mut heights =
                    binpack_heights(&current_heights, MIN_WINDOW_HEIGHT, layout_strip_height)
                        .unwrap_or_else(|| {
                            even_heights(current_heights.len(), layout_strip_height)
                        });
                // Capped first, so the spare height reaches the windows
                // that can use it before any minimum takes its share.
                hold_maximum_heights(&mut heights, &maximums);
                hold_minimum_heights(
                    &mut heights,
                    &minimums,
                    MIN_WINDOW_HEIGHT,
                    layout_strip_height,
                );
                stacked_rows(&heights)
            };

            let cap = if matches!(column, Column::Fullscreen(_)) {
                0
            } else {
                viewport.x
            };
            let Some(column_width) = column_width(&items, cap, sizing) else {
                continue;
            };

            let mut rendered_width: Option<i32> = None;
            for (item, row) in items.into_iter().zip(rows) {
                let Some(entity) = item.top() else {
                    continue;
                };
                let Some(mut frame) = sizing.window_frame(entity) else {
                    continue;
                };
                let width = sizing
                    .width_limits(entity)
                    .max
                    .map_or(column_width, |max| max.min(column_width));
                frame.min.x = position;
                frame.max.x = frame.min.x + width;
                rendered_width = Some(rendered_width.map_or(width, |w| w.max(width)));

                frame.min.y = row.y;
                frame.max.y = row.y + row.height;

                output.extend(item.window_iter().map(|e| (e, frame)));
            }
            if let Some(width) = rendered_width {
                position += width;
            }
        }
        output
    }

    #[cfg(any(test, feature = "test-support"))]
    #[expect(
        clippy::too_many_arguments,
        reason = "Bevy ECS system or helper passes explicit queries and resources"
    )]
    pub fn relative_positions_with_minimums<W, M, X, T, L, O>(
        &self,
        viewport: Size,
        get_window_frame: &W,
        get_minimum_height: &M,
        get_maximum_height: &X,
        get_top_bar_height: &T,
        get_width_limits: &L,
        allow_oversized: &O,
    ) -> Vec<(Entity, IRect)>
    where
        W: Fn(Entity) -> Option<IRect>,
        M: Fn(Entity) -> Option<i32>,
        X: Fn(Entity) -> Option<i32>,
        T: Fn(Entity) -> i32,
        L: Fn(Entity) -> WidthLimits,
        O: Fn(Entity) -> bool,
    {
        self.relative_positions_with(
            viewport,
            &ClosureStripSizing {
                frame: get_window_frame,
                min_h: get_minimum_height,
                max_h: get_maximum_height,
                top_bar: get_top_bar_height,
                limits: get_width_limits,
                oversized: allow_oversized,
            },
        )
    }

    /// Each column with its left edge, laid edge to edge with `sizing` so
    /// every column's slot width matches [`Self::relative_positions_with`].
    /// A maximized column is `viewport_width` wide.
    #[instrument(level = Level::TRACE, skip_all)]
    pub fn column_positions<'a, S: ColumnWidthSource>(
        &'a self,
        viewport_width: i32,
        sizing: &'a S,
    ) -> impl Iterator<Item = (&'a Column, i32)> + 'a {
        let mut left_edge = 0;

        self.columns().filter_map(move |column| {
            let width = column.effective_width_with(viewport_width, sizing)?;
            let position = left_edge;
            left_edge += width;
            Some((column, position))
        })
    }

    #[cfg(test)]
    pub fn column_positions_with_limits<'a, W, L, O>(
        &'a self,
        get_window_frame: &'a W,
        viewport_width: i32,
        get_width_limits: L,
        allow_oversized: O,
    ) -> impl Iterator<Item = (&'a Column, i32)> + 'a
    where
        W: Fn(Entity) -> Option<IRect>,
        L: Fn(Entity) -> WidthLimits + 'a,
        O: Fn(Entity) -> bool + 'a,
    {
        let sizing = ClosureWidthSource {
            frame: get_window_frame,
            limits: get_width_limits,
            oversized: allow_oversized,
        };
        let mut left_edge = 0;

        self.columns().filter_map(move |column| {
            let width = column.effective_width_with(viewport_width, &sizing)?;
            let position = left_edge;
            left_edge += width;
            Some((column, position))
        })
    }

    pub fn above(&self, entity: Entity) -> Option<Entity> {
        let index = self.index_of(entity).ok()?;
        let column = self.get(index).ok()?;
        match column {
            Column::Single(_) | Column::Tabs(_) | Column::Fullscreen(_) | Column::Maximized(_) => {
                None
            }
            Column::Stack(items) => {
                let pos = items.iter().position(|item| item.contains(entity))?;
                (pos > 0).then(|| items[pos - 1].top()).flatten()
            }
        }
    }

    pub fn tabbed(&self, entity: Entity) -> bool {
        self.index_of(entity)
            .and_then(|idx| self.get(idx))
            .map(|col| match col {
                Column::Tabs(tabs)
                | Column::Maximized(MaximizedColumn {
                    item: StackItem::Tabs(tabs),
                    ..
                }) => tabs.contains(&entity),
                Column::Stack(items) => items.iter().any(|item| {
                    if let StackItem::Tabs(tabs) = item {
                        tabs.contains(&entity)
                    } else {
                        false
                    }
                }),
                Column::Single(_) | Column::Fullscreen(_) | Column::Maximized(_) => false,
            })
            .is_ok_and(|t| t)
    }

    pub fn tab_group(&self, entity: Entity) -> Option<Vec<Entity>> {
        self.columns.iter().find_map(|column| match column {
            Column::Tabs(tabs)
            | Column::Maximized(MaximizedColumn {
                item: StackItem::Tabs(tabs),
                ..
            }) if tabs.contains(&entity) && tabs.len() > 1 => Some(tabs.clone()),
            Column::Stack(items) => items.iter().find_map(|item| match item {
                StackItem::Tabs(tabs) if tabs.contains(&entity) && tabs.len() > 1 => {
                    Some(tabs.clone())
                }
                StackItem::Single(_) | StackItem::Tabs(_) => None,
            }),
            Column::Single(_) | Column::Fullscreen(_) | Column::Tabs(_) | Column::Maximized(_) => {
                None
            }
        })
    }

    pub fn is_fullscreen(&self) -> bool {
        self.columns
            .front()
            .is_some_and(|column| matches!(column, Column::Fullscreen(_)))
    }

    /// Toggles tabbed display (one window visible at a time, sharing the
    /// full column rect) for the `Column::Stack` containing `entity`.
    /// Returns `None` — not applicable, nothing changed — unless `entity` is
    /// in a `Stack` with more than one item; matches niri, where the toggle
    /// is only meaningful on a column that actually holds multiple windows.
    /// `None` is distinct from `Some(false)` (successfully toggled *off*) so
    /// callers can tell "did nothing" from "turned tabs off" instead of
    /// reporting both the same way.
    ///
    /// Returns `Some(is_tabbed)` — whether the column is tabbed after the
    /// call — when the toggle actually applied.
    pub fn toggle_tabbed_display(&mut self, entity: Entity) -> Option<bool> {
        let index = self.index_of(entity).ok()?;
        let Column::Stack(items) = self.get(index).ok()? else {
            return None;
        };
        if items.len() < 2 {
            return None;
        }
        let members: Vec<Entity> = items.iter().flat_map(StackItem::window_iter).collect();
        let now_tabbed = !members.iter().any(|e| self.tabbed_stacks.contains(e));
        if now_tabbed {
            self.tabbed_stacks.extend(members);
        } else {
            for member in members {
                self.tabbed_stacks.remove(&member);
            }
        }
        Some(now_tabbed)
    }

    /// Clears the record of columns waiting for an even split, once the
    /// layout has applied it.
    pub fn take_even_splits(&mut self) {
        self.even_splits.clear();
    }

    /// What maximized window `entity` returns to, or `None` when it is not
    /// maximized.
    pub fn maximized(&self, entity: Entity) -> Option<&Before> {
        self.columns.iter().find_map(|column| match column {
            Column::Maximized(maximized) if maximized.item.contains(entity) => {
                Some(&maximized.before)
            }
            _ => None,
        })
    }

    /// Maximizes the column holding `entity`. A window or native tab group
    /// in a stack first leaves it for a column of its own on `side` of the
    /// stack, and remembers its place there. Returns `Ok(false)` when it is
    /// already maximized.
    ///
    /// # Errors
    ///
    /// Returns `Err(Error)` if the window is not in the strip, or is in a
    /// fullscreen column.
    pub fn maximize(&mut self, entity: Entity, side: Side, mut before: Before) -> Result<bool> {
        let index = self.index_of(entity)?;
        let item = match self.columns.get(index) {
            Some(Column::Maximized(_)) => return Ok(false),
            Some(Column::Stack(items)) => {
                let slot = items
                    .iter()
                    .position(|item| item.contains(entity))
                    .unwrap_or_default();
                let mates = items
                    .iter()
                    .filter(|item| !item.contains(entity))
                    .flat_map(StackItem::window_iter)
                    .collect();
                before.home = StackHome::new(mates, slot);
                let mate = self.column_mate(entity);
                let Some((item, kept)) = self.detach_item(index, entity) else {
                    return Ok(false);
                };
                if kept {
                    self.even_splits.extend(mate);
                }
                let at = match side {
                    Side::West => index,
                    Side::East => index + usize::from(kept),
                };
                self.columns
                    .insert(at, Column::Maximized(MaximizedColumn { item, before }));
                return Ok(true);
            }
            Some(Column::Single(id)) => StackItem::Single(*id),
            Some(Column::Tabs(tabs)) => StackItem::Tabs(tabs.clone()),
            Some(Column::Fullscreen(_)) | None => {
                return Err(Error::InvalidInput(format!(
                    "{}: window {entity} can not be maximized",
                    function_name!()
                )));
            }
        };
        self.columns[index] = Column::Maximized(MaximizedColumn { item, before });
        Ok(true)
    }

    /// Makes the column of `entity`, a window or native tab group that is
    /// its own column, maximized with `before` to restore. Returns whether
    /// it did.
    pub fn adopt_maximized(&mut self, entity: Entity, before: Before) -> bool {
        let Ok(index) = self.index_of(entity) else {
            return false;
        };
        let item = match &self.columns[index] {
            Column::Single(id) => StackItem::Single(*id),
            Column::Tabs(tabs) => StackItem::Tabs(tabs.clone()),
            Column::Stack(_) | Column::Fullscreen(_) | Column::Maximized(_) => return false,
        };
        self.columns[index] = Column::Maximized(MaximizedColumn { item, before });
        true
    }

    /// Ends maximize for the column holding `entity`, which goes where `to`
    /// says. Returns `None` when it is not maximized.
    pub(crate) fn unmaximize(&mut self, entity: Entity, to: RestoreTo) -> Option<Restored> {
        let index = self.index_of(entity).ok()?;
        let Column::Maximized(maximized) = self.columns.get(index)? else {
            return None;
        };
        let MaximizedColumn { item, before } = maximized.clone();
        self.columns.remove(index);
        let home = match (to, before.home.as_ref()) {
            (RestoreTo::Home { limit }, Some(home)) => home.mates.iter().find_map(|mate| {
                let column = self.index_of(*mate).ok()?;
                let items = self.columns.get(column)?.stack_items()?;
                (items.len() < limit).then_some((column, items, home.slot))
            }),
            _ => None,
        };
        let height = if let Some((column, items, slot)) = home {
            self.join_items(column, items, item, slot, false);
            Some(before.height)
        } else {
            self.columns
                .insert(index.min(self.len()), item.into_column());
            (to == RestoreTo::Float).then_some(before.height)
        };
        Some(Restored {
            width: before.width,
            height,
            anchor: before.anchor,
        })
    }

    /// A window in the same column as `entity` that is not in `entity`'s own
    /// stack item, so it stays behind when that item moves to another column.
    fn column_mate(&self, entity: Entity) -> Option<Entity> {
        let column = self
            .index_of(entity)
            .and_then(|index| self.get(index))
            .ok()?;
        let Column::Stack(items) = column else {
            return None;
        };
        items
            .iter()
            .find(|item| !item.contains(entity))
            .and_then(StackItem::top)
    }

    /// Whether `entity` belongs to a `Column::Stack` currently displayed as
    /// tabs. Independent of `tabbed()` (native-OS-tab detection).
    pub fn is_tabbed_display(&self, entity: Entity) -> bool {
        self.tabbed_stacks.contains(&entity)
    }

    /// Given `entity` in a tabbed `Column::Stack`, returns the next tab,
    /// falling back to the previous one when `entity` is last. Used only by
    /// the close-active-tab focus fallback — normal cycling reuses
    /// `Operation::Focus` North/South directly.
    pub fn tab_display_sibling(&self, entity: Entity) -> Option<Entity> {
        let index = self.index_of(entity).ok()?;
        let Column::Stack(items) = self.get(index).ok()? else {
            return None;
        };
        let pos = items.iter().position(|item| item.contains(entity))?;
        items
            .get(pos + 1)
            .or_else(|| pos.checked_sub(1).and_then(|p| items.get(p)))
            .and_then(StackItem::top)
    }
}

impl std::fmt::Display for LayoutStrip {
    /// Formats the `LayoutStrip` for display, showing the arrangement of its panels.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let out = self
            .columns
            .iter()
            .map(|column| format!("{column:?}"))
            .collect::<Vec<_>>();
        write!(f, "[{}]", out.join(", "))
    }
}

/// Caps `width` at `viewport_width` when `viewport_width > 0` and the column
/// has not opted into an oversized width.
fn clamp_column_base_width(width: i32, viewport_width: i32, allow_oversized: bool) -> i32 {
    if viewport_width > 0 && !allow_oversized {
        width.min(viewport_width)
    } else {
        width
    }
}

/// The width every window in a column shares: the master's (top item's), so a
/// window stacked onto a master of a different width resizes to match it
/// instead of keeping its own width. [`Column::effective_width_with`] and
/// [`LayoutStrip::relative_positions_with`] advance the strip by the widest
/// rendered member after applying this width and per-member maximum caps. A
/// member at the widest width it accepts does not set the column width, and
/// keeps its own width at the left edge, leaving the rest of the column empty.
/// Non-oversized columns are capped at `viewport_width` (when positive) before
/// folding member minimums, so a member that refused anything narrower widens
/// the column to its minimum.
fn column_width(
    items: &[StackItem],
    viewport_width: i32,
    sizing: &impl ColumnWidthSource,
) -> Option<i32> {
    let widths = items
        .iter()
        .filter_map(StackItem::top)
        .filter_map(|entity| {
            let width = sizing.window_frame(entity)?.width();
            let at_widest = sizing
                .width_limits(entity)
                .max
                .is_some_and(|max| width >= max);
            Some((entity, width, at_widest))
        })
        .collect::<Vec<_>>();
    let (width_owner, width) = widths
        .iter()
        .find(|(_, _, at_widest)| !at_widest)
        .or_else(|| widths.first())
        .map(|(entity, width, _)| (*entity, *width))?;
    let oversized = items
        .iter()
        .find(|item| item.top() == Some(width_owner))
        .is_some_and(|item| item.window_iter().any(|e| sizing.allow_oversized(e)));
    let base = clamp_column_base_width(width, viewport_width, oversized);
    Some(
        items
            .iter()
            .filter(|item| {
                item.top()
                    .and_then(|entity| sizing.window_frame(entity))
                    .is_some()
            })
            .flat_map(StackItem::window_iter)
            .filter_map(|entity| sizing.width_limits(entity).min)
            .fold(base, i32::max),
    )
}

/// Deduplicates `entities`, preserving first-seen order.
fn dedup_entities(entities: &[Entity]) -> Vec<Entity> {
    let mut seen = EntityHashSet::default();
    entities
        .iter()
        .copied()
        .filter(|entity| seen.insert(*entity))
        .collect()
}

fn binpack_heights(heights: &[i32], min_height: i32, total_height: i32) -> Option<Vec<i32>> {
    if heights.is_empty() {
        return Some(vec![]);
    }
    if total_height <= 0 || min_height <= 0 || heights.iter().any(|&h| h <= 0) {
        return None;
    }
    let mut count = heights.len();
    let mut output = vec![];

    loop {
        let mut idx = 0;

        let mut remaining = total_height;
        while idx < count {
            let remaining_windows = heights.len() - idx;

            if heights[idx] < remaining {
                if idx + 1 == count {
                    output.push(remaining);
                } else {
                    output.push(heights[idx]);
                }
                remaining -= heights[idx];
            } else if remaining >= min_height * i32::try_from(remaining_windows).ok()? {
                output.push(remaining);
                remaining = 0;
            } else {
                break;
            }
            idx += 1;
        }

        if idx == count {
            break;
        }
        count -= 1;
        output.clear();
    }

    let remaining = i32::try_from(heights.len() - count).ok()?;
    if remaining > 0 {
        if count == 0 {
            return None;
        }
        count -= 1;
        output.truncate(count);
        let sum = output.iter().sum::<i32>();
        let slots = remaining + 1;
        let leftover = total_height - sum;
        // Distribute remainder pixels (+1 px to the first `rem` slots) so
        // equalized slots fill `total_height` exactly without overshooting.
        let avg_height = leftover / slots;
        if avg_height < min_height {
            return None;
        }
        let mut rem = leftover % slots;

        while count < heights.len() {
            let extra = i32::from(rem > 0);
            rem -= extra;
            output.push(avg_height + extra);
            count += 1;
        }
    }

    Some(output)
}

/// Where one window of a column sits: its distance from the column's top and
/// its height.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Row {
    pub y: i32,
    pub height: i32,
}

/// Rows for windows that fit, each starting where the one above ends.
fn stacked_rows(heights: &[i32]) -> Vec<Row> {
    let mut y = 0;
    heights
        .iter()
        .map(|height| {
            let row = Row { y, height: *height };
            y += height;
            row
        })
        .collect()
}

/// `total` split into `count` heights, the last taking the rounding.
fn even_heights(count: usize, total: i32) -> Vec<i32> {
    let Some(rest) = count.checked_sub(1) else {
        return vec![];
    };
    let share = total / i32::try_from(count).unwrap_or(i32::MAX);
    let mut heights = vec![share; rest];
    heights.push(total - share * i32::try_from(rest).unwrap_or(0));
    heights
}

/// Rows for a stack whose `floors` (each window's minimum height, at least
/// `MIN_WINDOW_HEIGHT`) exceed `column_height`.
///
/// Each lower window overlaps the window above it, but only below that
/// window's top bar, given by `top_bars`. The last window ends at the column
/// bottom, and the space it leaves above is shared evenly between the upper
/// windows' visible strips. A window starts no lower than lets it fit above the
/// column bottom at its floor. A window extends past the bottom only when the
/// top bars above it and its own floor exceed the column.
///
/// Every window reaches down to the column bottom, so the focused window,
/// raised in front of the stack, shows as much of itself as the column holds.
/// The rows do not depend on focus: focus changes only the window order.
pub(crate) fn overlapping_rows(column_height: i32, floors: &[i32], top_bars: &[i32]) -> Vec<Row> {
    let Some(last) = floors.len().checked_sub(1) else {
        return vec![];
    };
    let upper_bars = top_bars[..last].iter().sum::<i32>();
    let leftover = (column_height - floors[last] - upper_bars).max(0);
    let upper_count = i32::try_from(last).unwrap_or(i32::MAX).max(1);
    let (share, remainder) = (leftover / upper_count, leftover % upper_count);
    let mut latest = floors
        .iter()
        .map(|floor| column_height - floor)
        .collect::<Vec<_>>();
    for index in (0..last).rev() {
        latest[index] = latest[index].min(latest[index + 1] - top_bars[index]);
    }

    let mut rows = Vec::with_capacity(floors.len());
    // Where the even share would put the next window, and where the top bar of
    // the window above lets it start at the earliest.
    let (mut target, mut earliest) = (0, 0);
    for (index, floor) in floors.iter().enumerate() {
        let y = earliest.max(target.min(latest[index]));
        rows.push(Row {
            y,
            height: (*floor).max(column_height - y),
        });
        let extra = share + i32::from(i32::try_from(index).unwrap_or(i32::MAX) < remainder);
        target += top_bars[index] + extra;
        earliest = y + top_bars[index];
    }
    rows
}

/// Raises every stacked height below its window's minimum to that minimum,
/// and takes the extra from the tallest of the other windows first, none going
/// below its own minimum or `floor`. Windows that give end up level, so a
/// window with a smaller minimum keeps an even share. Minimums that cannot all
/// fit are left for [`overlapping_rows`], which the layout uses instead.
pub(crate) fn hold_minimum_heights(heights: &mut [i32], minimums: &[i32], floor: i32, total: i32) {
    for (height, minimum) in heights.iter_mut().zip(minimums) {
        *height = (*height).max(*minimum);
    }
    let floor = |index: usize| minimums[index].max(floor);
    let mut excess = heights.iter().sum::<i32>() - total;
    // Water-fill from the tallest windows down in O(k^2) steps (bit-identical to subtracting
    // 1 px at a time from the tallest eligible window, tie-breaking by lowest index).
    while excess > 0 {
        let mut max_h = i32::MIN;
        let mut second_h = i32::MIN;
        let mut count_max = 0_i32;
        let mut min_slack_at_max = i32::MAX;
        for (index, &h) in heights.iter().enumerate() {
            let f = floor(index);
            if h <= f {
                continue;
            }
            if h > max_h {
                second_h = max_h;
                max_h = h;
                count_max = 1;
                min_slack_at_max = h - f;
            } else if h == max_h {
                count_max += 1;
                min_slack_at_max = min_slack_at_max.min(h - f);
            } else if h > second_h {
                second_h = h;
            }
        }
        if count_max == 0 {
            return;
        }
        let step_cap = if second_h == i32::MIN {
            min_slack_at_max
        } else {
            min_slack_at_max.min(max_h - second_h)
        };
        let full_layers = (excess / count_max).min(step_cap);
        if full_layers > 0 {
            for (index, h) in heights.iter_mut().enumerate() {
                if *h == max_h && *h > floor(index) {
                    *h -= full_layers;
                }
            }
            excess -= full_layers * count_max;
        } else {
            // Remaining excess < count_max: subtract 1 from the first `excess` tallest windows.
            for (index, h) in heights.iter_mut().enumerate() {
                if excess == 0 {
                    break;
                }
                if *h == max_h && *h > floor(index) {
                    *h -= 1;
                    excess -= 1;
                }
            }
        }
    }
}

/// Caps each height at its window's maximum and gives the spare height evenly
/// to the windows without one, the last taking the rounding. With no such
/// window, the spare height stays empty below the last window.
fn hold_maximum_heights(heights: &mut [i32], maximums: &[Option<i32>]) {
    let mut spare = 0;
    for (height, maximum) in heights.iter_mut().zip(maximums) {
        if let Some(maximum) = maximum
            && *height > *maximum
        {
            spare += *height - maximum;
            *height = *maximum;
        }
    }
    let takers = (0..heights.len())
        .filter(|index| maximums[*index].is_none())
        .collect::<Vec<_>>();
    if spare == 0 || takers.is_empty() {
        return;
    }
    for (index, share) in takers.iter().zip(even_heights(takers.len(), spare)) {
        heights[*index] += share;
    }
}

/// Watches for size changes to windows and if they are changed, signals to the layout strip.
#[instrument(level = Level::DEBUG, skip_all)]
pub(super) fn layout_sizes_changed(
    changed_sizes: ResizedWindows,
    workspaces: Query<&mut LayoutStrip>,
) {
    let changed_entities = changed_sizes.iter().collect::<EntityHashSet>();
    workspaces.into_iter().for_each(|mut strip| {
        if !strip.is_fullscreen() && strip_has_changed_window(&strip, &changed_entities) {
            strip.set_changed();
        }
    });
}

fn strip_has_changed_window(strip: &LayoutStrip, changed_entities: &EntityHashSet) -> bool {
    strip
        .columns
        .iter()
        .any(|column| column_has_changed_window(column, changed_entities))
}

fn column_has_changed_window(column: &Column, changed_entities: &EntityHashSet) -> bool {
    column
        .window_iter()
        .any(|entity| changed_entities.contains(&entity))
}

fn top_bars_need_refresh(
    mut messages: MessageReader<Event>,
    mut lost: RemovedComponents<FocusedMarker>,
    retries: Query<Entity, With<TopBarRetry>>,
) -> bool {
    let resized = messages
        .read()
        .filter(|event| matches!(event, Event::WindowResized { .. }))
        .count()
        > 0;
    let lost_focus = lost.read().count() > 0;
    resized || lost_focus || !retries.is_empty()
}

/// Measures a top bar again when it may have changed, and relays out the
/// strip that holds the window when it did. Only windows an overlapping stack
/// has measured before, or failed to, are measured.
///
/// - A window that loses focus goes back behind the window below it, so its
///   top bar is measured then. Its app can change the top bar only while it
///   is focused or as it resizes, such as when a browser shows its bookmarks
///   bar, so this finds such a change before the top bar is covered.
/// - A window that resizes may lay out its top bar again.
/// - A top bar Accessibility could not read is read again when its
///   [`TopBarRetry`] timer finishes.
///
/// A failed read keeps the last measurement and schedules a retry, waiting
/// twice as long after each failure, so a busy app is not asked every frame.
#[instrument(level = Level::DEBUG, skip_all)]
fn refresh_top_bars(
    mut messages: MessageReader<Event>,
    mut lost: RemovedComponents<FocusedMarker>,
    retries: Query<Entity, With<TopBarRetry>>,
    mut windows: Query<(
        Entity,
        &Window,
        Option<&mut TopBarHeight>,
        Option<&mut TopBarRetry>,
    )>,
    mut strips: Query<&mut LayoutStrip>,
    time: Res<Time>,
    mut commands: Commands,
) {
    let mut stale = lost.read().collect::<EntityHashSet>();
    let resized = messages
        .read()
        .filter_map(|event| match event {
            Event::WindowResized { window_id } => Some(*window_id),
            _ => None,
        })
        .collect::<Vec<_>>();
    if !resized.is_empty() {
        for (entity, window, _, _) in &windows {
            if resized.contains(&window.id()) {
                stale.insert(entity);
            }
        }
    }
    for entity in &retries {
        if let Ok((_, _, _, Some(mut retry))) = windows.get_mut(entity)
            && retry.0.tick(time.delta()).is_finished()
        {
            stale.insert(entity);
        }
    }

    for entity in stale {
        let Ok((_, window, top_bar, retry)) = windows.get_mut(entity) else {
            continue;
        };
        if top_bar.is_none() && retry.is_none() {
            // No overlapping stack has needed this top bar yet.
            continue;
        }
        if retry.as_ref().is_some_and(|retry| !retry.0.is_finished()) {
            continue;
        }
        let Ok(mut entity_commands) = commands.get_entity(entity) else {
            continue;
        };
        let height = match window.top_bar_height() {
            Ok(height) => height.unwrap_or(FALLBACK_TOP_BAR_HEIGHT),
            Err(err) => {
                debug!("top bar of window {} unreadable: {err}", window.id());
                match retry {
                    Some(mut retry) => {
                        let wait = (retry.0.duration() * 2).min(TOP_BAR_RETRY_LIMIT);
                        retry.0 = Timer::new(wait, TimerMode::Once);
                    }
                    None => {
                        entity_commands.try_insert(TopBarRetry(Timer::new(
                            TOP_BAR_RETRY_FIRST,
                            TimerMode::Once,
                        )));
                    }
                }
                continue;
            }
        };
        if retry.is_some() {
            entity_commands.try_remove::<TopBarRetry>();
        }
        match top_bar {
            Some(top_bar) if top_bar.0 == height => continue,
            Some(mut top_bar) => top_bar.0 = height,
            None => {
                entity_commands.try_insert(TopBarHeight(height));
            }
        }
        for mut strip in &mut strips {
            if strip.contains(entity) {
                strip.set_changed();
            }
        }
    }
}

type SizeLimits<'w, 's> = Query<
    'w,
    's,
    (
        Option<&'static MinimumHeight>,
        Option<&'static MaximumHeight>,
        Option<&'static WidthLimits>,
        Has<OversizedWidth>,
    ),
>;

type TopBarQueries<'w, 's> = Query<
    'w,
    's,
    (
        &'static Window,
        Option<&'static TopBarHeight>,
        Has<TopBarRetry>,
    ),
>;

type MeasuredTopBars = Vec<(Entity, Option<Option<i32>>)>;

struct LayoutPassSizing<'a, 'w1, 's1, 'w2, 's2, 'w3, 's3> {
    windows: &'a WindowFrames<'w1, 's1>,
    size_limits: &'a SizeLimits<'w2, 's2>,
    top_bars: &'a TopBarQueries<'w3, 's3>,
    measured: &'a RefCell<MeasuredTopBars>,
}

impl ColumnWidthSource for LayoutPassSizing<'_, '_, '_, '_, '_, '_, '_> {
    fn window_frame(&self, entity: Entity) -> Option<IRect> {
        self.windows
            .get(entity)
            .map(|(position, bounds, _, resize)| {
                // Width changes reserve their final column slot immediately.
                // Stack rows follow the animated height so the native window
                // can grow before its bottom edge moves upward.
                let size = resize.map_or(bounds.0, |resize| bounds.0.with_x(resize.0.x));
                IRect::from_corners(position.0, position.0 + size)
            })
            .ok()
    }

    fn width_limits(&self, entity: Entity) -> WidthLimits {
        self.size_limits
            .get(entity)
            .ok()
            .and_then(|(_, _, limits, _)| limits.copied())
            .unwrap_or_default()
    }

    fn allow_oversized(&self, entity: Entity) -> bool {
        self.size_limits
            .get(entity)
            .is_ok_and(|(_, _, _, oversized)| oversized)
    }
}

impl StripSizingSource for LayoutPassSizing<'_, '_, '_, '_, '_, '_, '_> {
    fn minimum_height(&self, entity: Entity) -> Option<i32> {
        self.size_limits
            .get(entity)
            .ok()
            .and_then(|(m, _, _, _)| m.map(|m| m.0))
    }

    fn maximum_height(&self, entity: Entity) -> Option<i32> {
        self.size_limits
            .get(entity)
            .ok()
            .and_then(|(_, m, _, _)| m.map(|m| m.0))
    }

    fn top_bar_height(&self, entity: Entity) -> i32 {
        // A window waiting to retry an unreadable top bar keeps the fallback
        // until `refresh_top_bars` reads it.
        match self.top_bars.get(entity) {
            Ok((_, Some(top_bar), _)) => top_bar.0,
            Ok((window, None, false)) => {
                let height = window.top_bar_height();
                self.measured
                    .borrow_mut()
                    .push((entity, height.as_ref().ok().copied()));
                height.ok().flatten().unwrap_or(FALLBACK_TOP_BAR_HEIGHT)
            }
            Ok((_, None, true)) | Err(_) => FALLBACK_TOP_BAR_HEIGHT,
        }
    }
}

#[instrument(level = Level::DEBUG, skip_all)]
pub(super) fn layout_strip_changed(
    mut changed_strips: Populated<(&mut LayoutStrip, &ChildOf), Changed<LayoutStrip>>,
    mut windows: WindowFrames,
    size_limits: SizeLimits,
    top_bars: TopBarQueries,
    displays: DisplayViewports,
    config: Res<Config>,
    mut commands: Commands,
) {
    let measured = RefCell::new(Vec::new());
    let mut changed = Vec::new();
    {
        let sizing = LayoutPassSizing {
            windows: &windows,
            size_limits: &size_limits,
            top_bars: &top_bars,
            measured: &measured,
        };
        for (mut layout_strip, child_of) in &mut changed_strips {
            if layout_strip.is_fullscreen() {
                continue;
            }
            let Ok((display, dock)) = displays.get(child_of.parent()) else {
                continue;
            };
            let viewport = display.actual_display_bounds(dock, &config).size();
            changed.extend(
                layout_strip
                    .relative_positions_with(viewport, &sizing)
                    .into_iter()
                    .map(|(entity, frame)| (entity, frame, viewport.x)),
            );
            // Applied now, so later passes keep the heights it set. Clearing it
            // is bookkeeping, not a layout change.
            layout_strip.bypass_change_detection().take_even_splits();
        }
    }

    for (entity, height) in measured.into_inner() {
        if let Ok(mut entity_commands) = commands.get_entity(entity) {
            match height {
                Some(height) => entity_commands
                    .try_insert(TopBarHeight(height.unwrap_or(FALLBACK_TOP_BAR_HEIGHT))),
                None => entity_commands.try_insert(TopBarRetry(Timer::new(
                    TOP_BAR_RETRY_FIRST,
                    TimerMode::Once,
                ))),
            };
        }
    }

    for (entity, frame, viewport_width) in changed {
        if let Ok((_, mut bounds, mut layout_position, resize)) = windows.get_mut(entity) {
            if layout_position.0 != frame.min {
                layout_position.0 = frame.min;
            }
            if resize.is_none()
                && size_limits.get(entity).is_ok_and(|(_, _, _, o)| o)
                && frame.width() <= viewport_width
            {
                commands.set_oversized_width(entity, false);
            }
            if resize.is_none() && bounds.0 != frame.size() {
                // A smaller height is checked once the window settles, so an
                // app that refuses it has its minimum recorded. Growth is not
                // checked here: a window that cannot grow gets the height it
                // has, and checking would relayout it forever. A width either
                // way is checked, because the recorded limit keeps the next
                // pass from asking for it again.
                if (frame.height() < bounds.0.y || frame.width() != bounds.0.x)
                    && let Ok(mut entity_commands) = commands.get_entity(entity)
                {
                    entity_commands.try_insert(VerifyWindowSize::default());
                }
                bounds.0 = frame.size();
            }
        }
    }
}

type ViewportStrips<'w, 's> = Query<
    'w,
    's,
    (
        Entity,
        &'static mut LayoutStrip,
        &'static ChildOf,
        &'static Position,
        Option<&'static RepositionMarker>,
        Option<&'static Scrolling>,
        Has<SelectedVirtualMarker>,
        Has<PreviousStripPosition>,
        Option<&'static crate::ecs::strip_cover::CoverSlide>,
    ),
>;

/// Lays every strip out again when the display edge padding changes, as a
/// config reload can do: the viewport, and with it every maximized window,
/// depends on it.
fn relayout_on_edge_padding_change(
    config: Res<Config>,
    mut last: Local<Option<(i32, i32, i32, i32)>>,
    mut strips: ViewportStrips,
    displays: DisplayViewports,
    sizing: ColumnSizing,
    mut commands: Commands,
) {
    let padding = config.edge_padding();
    let Some(old) = last.replace(padding).filter(|old| *old != padding) else {
        return;
    };
    let (top, _, _, left) = padding;
    let (old_top, _, _, old_left) = old;
    let shift = IVec2::new(left - old_left, top - old_top);
    follow_viewport(
        &mut strips,
        |_| Some(shift),
        &displays,
        &config,
        &sizing,
        &mut commands,
    );
}

/// Lays a display's strips out again when its usable area changed, such as
/// when its Dock moved.
fn relayout_on_viewport_move(
    moved: Query<(Entity, &ViewportMoved)>,
    config: Res<Config>,
    mut strips: ViewportStrips,
    displays: DisplayViewports,
    sizing: ColumnSizing,
    mut commands: Commands,
) {
    if moved.is_empty() {
        return;
    }
    let shift = |display| moved.get(display).ok().map(|(_, moved)| moved.0);
    follow_viewport(
        &mut strips,
        shift,
        &displays,
        &config,
        &sizing,
        &mut commands,
    );
    for (display, _) in &moved {
        if let Ok(mut entity_commands) = commands.get_entity(display) {
            entity_commands.try_remove::<ViewportMoved>();
        }
    }
}

/// Lays out again each strip whose display's viewport moved by
/// `shift(display)`. Each strip in view moves with its viewport, so it keeps
/// where the user scrolled it, unless the column the user sees there is
/// maximized: then that column is placed to fill the new viewport.
fn follow_viewport(
    strips: &mut ViewportStrips,
    shift: impl Fn(Entity) -> Option<IVec2>,
    displays: &DisplayViewports,
    config: &Config,
    sizing: &ColumnSizing,
    commands: &mut Commands,
) {
    let focused = sizing.windows.focused().map(|(_, entity)| entity);
    for (entity, mut strip, child, position, reposition, scrolling, selected, parked, cover) in
        strips
    {
        let Some(shift) = shift(child.parent()) else {
            continue;
        };
        strip.set_changed();
        if !selected || parked {
            continue;
        }
        let destination = strip_destination(position, reposition, scrolling, cover);
        let target = displays
            .get(child.parent())
            .ok()
            .and_then(|(display, dock)| {
                let viewport = display.actual_display_bounds(dock, config);
                origin_filling_viewport(
                    &strip,
                    destination,
                    display.bounds(),
                    viewport,
                    focused,
                    sizing,
                )
            })
            .unwrap_or(destination + shift);
        if target != destination {
            commands.reposition_entity(entity, target);
        }
    }
}

/// The origin that puts the column the user sees in `strip` at the origin
/// of `viewport`, if that column is maximized. The column seen is the one
/// with the focused window, or else the one most on `display` with the strip
/// at `destination`. Columns are placed at the width of `viewport`, since a
/// maximized column before the one seen changes its place.
fn origin_filling_viewport(
    strip: &LayoutStrip,
    destination: Origin,
    display: IRect,
    viewport: IRect,
    focused: Option<Entity>,
    sizing: &ColumnSizing,
) -> Option<Origin> {
    let anchor = focused
        .filter(|entity| strip.contains(*entity))
        .or_else(|| {
            strip
                .columns()
                .filter_map(Column::top)
                .filter_map(|entity| {
                    let min = sizing.windows.layout_position(entity)?.0 + destination;
                    let size = sizing.window_frame(entity)?.size();
                    let shown = IRect::from_corners(min, min + size).intersect(display);
                    (shown.width() > 0).then_some((entity, shown.width()))
                })
                .max_by_key(|(_, shown)| *shown)
                .map(|(entity, _)| entity)
        })?;
    let (column, x) = strip
        .column_positions(viewport.width(), sizing)
        .find(|(column, _)| column.position_of(anchor).is_some())?;
    matches!(column, Column::Maximized(_)).then(|| Origin::new(viewport.min.x - x, viewport.min.y))
}

pub(crate) fn strip_content_range(
    strip: &LayoutStrip,
    windows: &Windows,
) -> Option<std::ops::Range<i32>> {
    let start = strip.columns().find_map(|column| {
        LayoutStrip::resolve_column(column, |entity| {
            windows.layout_position(entity).map(|pos| pos.x)
        })
    })?;
    let end = strip.columns().rev().find_map(|column| {
        LayoutStrip::resolve_column(column, |entity| {
            windows
                .layout_position(entity)
                .zip(windows.moving_frame(entity))
                .map(|(pos, frame)| pos.x + frame.width())
        })
    })?;
    Some(start..end)
}

fn overflowing_arrival_x(content: std::ops::Range<i32>, viewport: IRect) -> Option<i32> {
    (content.end - content.start > viewport.width()).then_some(viewport.max.x - content.end)
}

/// Resolved owning strip and display viewport for a window entity participating
/// in [`reshuffle_layout_strip`] or [`ensure_visible_in_strip`].
struct StripScrollContext<'a> {
    strip: &'a LayoutStrip,
    strip_entity: Entity,
    strip_origin: Origin,
    strip_target: Origin,
    display_bounds: IRect,
    raw_display_bounds: IRect,
    is_new_activation: bool,
    /// Fingers on the trackpad drive a window-landing swipe of the strip.
    user_swiping: bool,
}

fn resolve_strip_scroll_context<'a>(
    entity: Entity,
    strips: &'a StripPlacements,
    displays: &DisplayViewports,
    config: &Config,
) -> Option<StripScrollContext<'a>> {
    let (
        strip,
        strip_entity,
        strip_position,
        child,
        strip_reposition,
        strip_scrolling,
        has_previous_position,
        strip_cover,
    ) = strips.into_iter().find(|strip| strip.0.contains(entity))?;
    let (display, dock) = displays.get(child.parent()).ok()?;
    let strip_target = strip_destination(
        strip_position,
        strip_reposition,
        strip_scrolling,
        strip_cover,
    );
    Some(StripScrollContext {
        strip,
        strip_entity,
        strip_origin: strip_position.0,
        strip_target,
        display_bounds: display.actual_display_bounds(dock, config),
        raw_display_bounds: display.bounds(),
        // A strip with `PreviousStripPosition` is either parked off-screen or
        // on the first tick of activation (before `show_active_workspace`
        // removes the component), so layout reshuffles must not pull it onto
        // the visible viewport.
        is_new_activation: has_previous_position,
        user_swiping: strip_scrolling.is_some_and(|scrolling| {
            scrolling.is_user_swiping && super::scroll::lands_on_window(config, scrolling.input)
        }),
    })
}

#[expect(
    clippy::too_many_lines,
    reason = "sequential state-machine or test logic kept cohesive in one function"
)]
#[instrument(level = Level::DEBUG, skip_all)]
pub(super) fn reshuffle_layout_strip(
    markers: ReshuffleRequests,
    strips: StripPlacements,
    manual_offsets: Query<&ManualStripOffset>,
    displays: DisplayViewports,
    windows: Windows,
    config: Res<Config>,
    mut commands: Commands,
) {
    for (entity, slot, refit, arrival, width_run) in markers {
        if let Ok(mut cmd) = commands.get_entity(entity) {
            cmd.try_remove::<(ReshuffleAroundMarker, RefitAfterRemoval, PlaceAfterArrival)>();
        }
        let Some(slot) = slot else {
            continue;
        };
        let Some(ctx) = resolve_strip_scroll_context(entity, &strips, &displays, &config) else {
            continue;
        };
        if ctx.is_new_activation {
            trace!(
                "reshuffle_layout_strip: skipping newly active workspace {}",
                ctx.strip_entity
            );
            continue;
        }
        let Some(frame) = windows.moving_frame(entity) else {
            continue;
        };
        let strip = ctx.strip;
        let strip_entity = ctx.strip_entity;
        let strip_target = ctx.strip_target;
        let display_bounds = ctx.display_bounds;
        let size = frame.size();
        let resizing = windows.is_resizing(entity);
        let projected_min = slot.0 + strip_target;
        let projected_frame = IRect::from_corners(projected_min, projected_min + size);

        let content = strip_content_range(strip, &windows);
        if arrival.is_some_and(|arrival| arrival.destination == strip_entity)
            && !config.auto_center()
            && strip
                .last()
                .is_ok_and(|last| last.position_of(entity).is_some())
            && let Some(x) = content
                .clone()
                .and_then(|range| overflowing_arrival_x(range, display_bounds))
        {
            if let Ok(mut cmd) = commands.get_entity(strip_entity) {
                cmd.try_remove::<ManualStripOffset>();
            }
            commands.reposition_entity(strip_entity, Origin::new(x, display_bounds.min.y));
            continue;
        }

        // A deliberate offset (center, snap) outranks the derived one, but only
        // while the window this reshuffle is about is still fully on screen: a
        // focus event for a window scrolled past an edge has to bring it back,
        // and at that point the placement is stale. Project against the strip's
        // *target* offset — mid-animation the window's own frame is a tick
        // behind a strip that is still moving.
        if let Ok(manual) = manual_offsets.get(strip_entity) {
            // The offset only ever meant "the user placed *this* layout here",
            // so a strip that has since gained, lost, reordered or resized a
            // column no longer has a placement to keep.
            let current = strip_signature(strip, &windows);
            let projected = slot.0 + strip_target;
            if !resizing
                && signature_matches(&current, &manual.signature)
                && clamp_origin_to_viewport(projected, size, display_bounds) == projected
            {
                trace!("reshuffle_layout_strip: keeping manual offset on {strip_entity}");
                continue;
            }
            trace!("reshuffle_layout_strip: manual offset on {strip_entity} is stale");
            if let Ok(mut cmd) = commands.get_entity(strip_entity) {
                cmd.try_remove::<ManualStripOffset>();
            }
        }

        // A refit keeps the strip's scroll, so the columns past the one that
        // left slide into its space instead of holding their pushed place.
        let mut desired_min = if arrival.is_some() {
            frame.min
        } else {
            projected_min
        };
        if let Some(run) = width_run {
            desired_min.x = anchored_origin(run.anchor, frame, size, display_bounds).x;
        } else if config.auto_center() && !refit && arrival.is_none() {
            desired_min.x = ctx.raw_display_bounds.center().x - size.x / 2;
        } else if resizing
            && !refit
            && arrival.is_none()
            && let Some(current_frame) = windows.frame(entity)
        {
            desired_min.x = IRect::from_center_size(current_frame.center(), size).min.x;
        }
        let clamped_min = clamp_origin_to_viewport(desired_min, size, display_bounds);
        let mut strip_position = (clamped_min - slot.0).with_y(display_bounds.min.y);

        // Enforce the edge invariant when auto-center is off: the leftmost
        // window must touch the left edge and the rightmost the right edge
        // if more than 1 windows in workspace. Continuous swipe lets a swipe
        // leave the strip anywhere, but a strip that a plain step brought a
        // column into from the display beside gets the invariant too
        // (miri#430).
        if !config.auto_center()
            && (!config.continuous_swipe()
                || arrival.is_some_and(|arrival| {
                    arrival.destination == strip_entity && arrival.at_crossed_edge
                }))
            && let Some(total_strip_width) = content.as_ref().map(|range| range.end)
        {
            strip_position.x = if display_bounds.width() < total_strip_width {
                let right_aligned = display_bounds.max.x - total_strip_width;
                strip_position.x.clamp(right_aligned, display_bounds.min.x)
            } else {
                // Strip fits entirely: pin the leftmost window to the left edge.
                display_bounds.min.x
            };
        }

        let refitted_x = if refit && !config.auto_center() {
            content.and_then(|range| {
                let target = if config.continuous_swipe() {
                    strip_target.x
                } else {
                    strip_position.x
                };
                let viewport = display_bounds.min.x..display_bounds.max.x;
                fitting_origin_x(target, range.clone(), viewport.clone())
                    .or_else(|| closing_end_gap_x(target, range, viewport))
            })
        } else {
            None
        };
        if let Some(x) = refitted_x {
            strip_position = strip_target.with_x(x);
        }

        // Check how much of the window is hidden. Slivers don't count as
        // meaningfully visible, so subtract sliver_width from the visible
        // portion. If the hidden fraction is within the allowed ratio, skip.
        // A maximized window always fills the display, so it never stays
        // partly hidden.
        if !resizing
            && width_run.is_none()
            && refitted_x.is_none()
            && strip.maximized(entity).is_none()
            && is_mostly_visible(
                projected_frame,
                display_bounds,
                (ctx.strip_origin.x - strip_position.x).abs(),
                &config,
            )
        {
            continue;
        }

        // A strip that rests where it heads has no move to make. A marker
        // for it would still count as a strip move, and end a swipe or the
        // picture cover over it.
        if strip_position == strip_target && strip_position == ctx.strip_origin {
            continue;
        }
        trace!("reshuffle_layout_strip: triggered for entity {entity}, offset {strip_position}");
        commands.reposition_entity(strip_entity, strip_position);
    }
}

/// Whether `frame` is already visible enough inside `viewport` (ignoring edge
/// slivers) that a strip scroll of `strip_movement` pixels can be skipped under
/// `config.window_hidden_ratio()`.
pub(crate) fn is_mostly_visible(
    frame: IRect,
    viewport: IRect,
    strip_movement: i32,
    config: &Config,
) -> bool {
    let hidden_ratio = config.window_hidden_ratio();
    if hidden_ratio <= 0.0 {
        return false;
    }
    let visible_width = viewport.intersect(frame).width();
    let meaningful = (visible_width - config.sliver_width()).max(0);
    let visible_fraction = f64::from(meaningful) / f64::from(frame.width().max(1));
    meaningful > 0
        && 1.0 - visible_fraction <= hidden_ratio
        && frame.width() - visible_width >= strip_movement
}

/// Scrolls the strip the minimum amount needed to keep `EnsureVisibleMarker`
/// entities on-screen at their new layout position. If the entity already fits
/// inside the viewport with the strip where it is, the strip is left alone and
/// the per-window animator slides the entity into its slot. Only when the new
/// slot would fall past an edge does the strip translate, and only by the
/// shortfall — never to anchor the entity to a particular position.
#[expect(clippy::type_complexity, reason = "Bevy ECS query filter tuple")]
#[instrument(level = Level::DEBUG, skip_all)]
pub(crate) fn ensure_visible_in_strip(
    markers: Query<(Entity, &LayoutPosition, &EnsureVisibleMarker)>,
    mut strip_params: ParamSet<(
        StripPlacements,
        Query<&mut Position, (With<LayoutStrip>, Without<Window>)>,
    )>,
    displays: DisplayViewports,
    windows: Windows,
    config: Res<Config>,
    mut commands: Commands,
) {
    for (entity, layout_position, marker) in markers {
        if let Ok(mut cmd) = commands.get_entity(entity) {
            cmd.try_remove::<EnsureVisibleMarker>();
        }
        // Each marker is independent, and its own marker was already consumed
        // above: bailing out of the loop would silently drop the rest.
        // Copied out of the `StripPlacements` borrow so it can be dropped
        // before the `&mut Position` query below is touched — Bevy treats
        // the two queries as conflicting system params even though they're
        // never live at the same time here.
        let Some((strip_entity, strip_target, viewport, is_new_activation, user_swiping)) =
            resolve_strip_scroll_context(entity, &strip_params.p0(), &displays, &config).map(
                |ctx| {
                    (
                        ctx.strip_entity,
                        ctx.strip_target,
                        ctx.display_bounds,
                        ctx.is_new_activation,
                        ctx.user_swiping,
                    )
                },
            )
        else {
            continue;
        };
        // Fingers on the trackpad own the strip. A focus that a swipe's landing
        // asked for can arrive after the next swipe began, and scrolling to it
        // then would fight the fingers; that swipe lands and focuses itself.
        if user_swiping {
            continue;
        }

        if is_new_activation {
            trace!("ensure_visible_in_strip: skipping newly active workspace {strip_entity}");
            continue;
        }
        let Some(size) = windows.moving_frame(entity).map(|frame| frame.size()) else {
            continue;
        };

        // Where the entity would appear once the strip settles. Mid-animation
        // the strip's current position is on its way somewhere else, so the
        // target offset is what the window's slot will actually be measured
        // against - the same projection `reshuffle_layout_strip` makes.
        let scroll_to = origin_exposing(layout_position.0, size, strip_target, viewport);
        if scroll_to == strip_target {
            continue;
        }
        trace!("ensure_visible_in_strip: entity {entity}, scroll strip to {scroll_to}");
        // Scrolling to expose a window overrides whatever the user placed here.
        if let Ok(mut cmd) = commands.get_entity(strip_entity) {
            cmd.try_remove::<ManualStripOffset>();
        }
        if marker.snap {
            // This correction is standing in for the virtual-workspace
            // restore itself (deferred one tick past its `is_added` guard —
            // see `show_active_workspace`), so it must respect
            // `virtual_workspace_animations` the same way the restore did,
            // not always animate like an ordinary reshuffle correction.
            if let Ok(mut position) = strip_params.p1().get_mut(strip_entity) {
                position.0 = scroll_to;
            }
            if let Ok(mut cmd) = commands.get_entity(strip_entity) {
                cmd.try_remove::<RepositionMarker>();
            }
        } else {
            commands.reposition_entity(strip_entity, scroll_to);
        }
    }
}

/// Reacts to changes in the position or target offset of the `LayoutStrip`, and
/// marks all the windows in the strip as requiring re-positioning.
#[instrument(level = Level::DEBUG, skip_all)]
pub(crate) fn position_layout_strips(
    moved_strips: MovedStrips,
    mut windows: Query<&mut LayoutPosition, (With<Window>, Without<LayoutStrip>)>,
) {
    for strip in moved_strips {
        if strip.is_fullscreen() {
            continue;
        }
        for entity in strip.all_windows() {
            if let Ok(mut position) = windows.get_mut(entity) {
                position.set_changed();
            }
        }
    }
}

#[derive(Clone, Copy)]
struct StripWindowContext {
    strip_position: Origin,
    swiping: bool,
    display_entity: Entity,
    stacked: bool,
    /// See [`crate::ecs::workspace::SnapStripMarker`]: forces this window to
    /// snap directly to its target in `position_layout_windows`, bypassing
    /// the offscreen/parking magnitude heuristic.
    snap_settling: bool,
}

fn insert_strip_window_contexts(
    contexts: &mut EntityHashMap<StripWindowContext>,
    strip: &LayoutStrip,
    strip_position: Origin,
    swiping: bool,
    display_entity: Entity,
    snap_settling: bool,
) {
    for column in &strip.columns {
        let context = StripWindowContext {
            strip_position,
            swiping,
            display_entity,
            stacked: matches!(column, Column::Stack(_)),
            snap_settling,
        };
        for entity in column.window_iter() {
            contexts.insert(entity, context);
        }
    }
}

#[derive(Default)]
struct PositionScratch {
    strip_contexts: EntityHashMap<StripWindowContext>,
    scrolls: EntityHashMap<i32>,
}

/// Reacts to changes of logical window layout in the strip and any have been changed, reposition
/// the layout strip against the current display viewport.
#[instrument(level = Level::DEBUG, skip_all)]
#[expect(
    clippy::too_many_lines,
    clippy::too_many_arguments,
    reason = "cohesive sequential logic; Bevy ECS system parameters"
)]
fn position_layout_windows(
    positioned_windows: RepositionedWindows,
    workspaces: StripsForWindowPositioning,
    snap_guards: Query<&SnapStripMarker>,
    displays: DisplayViewports,
    drag: Option<Res<crate::ecs::drag::DragState>>,
    config: Res<Config>,
    mut commands: Commands,
    mut scratch: Local<PositionScratch>,
) {
    let offscreen_sliver_width = config.sliver_width();
    let PositionScratch {
        strip_contexts,
        scrolls,
    } = &mut *scratch;
    strip_contexts.clear();
    scrolls.clear();
    for (strip_entity, layout_strip, Position(strip_position), reposition, swiping, child_of) in
        &workspaces
    {
        if layout_strip.is_fullscreen() {
            continue;
        }
        let snap_settling = snap_guards.iter().any(|guard| guard.strip == strip_entity);
        let strip_target = reposition.map_or(*strip_position, |target| target.0);
        let scroll_delta = strip_target.x - strip_position.x;
        for entity in layout_strip.columns().flat_map(Column::window_iter) {
            scrolls.insert(entity, scroll_delta);
        }
        insert_strip_window_contexts(
            strip_contexts,
            layout_strip,
            strip_target,
            swiping,
            child_of.parent(),
            snap_settling,
        );
    }

    let held = drag.as_ref().and_then(|drag| drag.held_window());
    let held_group = held
        .map(|held| {
            workspaces
                .iter()
                .find_map(|(_, strip, _, _, _, _)| strip.tab_group(held))
                .unwrap_or_else(|| vec![held])
        })
        .unwrap_or_default();
    for (
        entity,
        window,
        layout_position,
        mut position,
        mut bounds,
        resize,
        tucked,
        sliding,
        pending,
    ) in positioned_windows
    {
        if held_group.contains(&entity) {
            continue;
        }
        let Some(context) = strip_contexts.get(&entity) else {
            continue;
        };
        let Ok((display, dock)) = displays.get(context.display_entity) else {
            continue;
        };
        let viewport = display.actual_display_bounds(dock, &config);
        // Gets 80% of the display height as threshold.
        let Ok(vertical_move_threshold) = u32::try_from(viewport.height() * 8 / 10) else {
            continue;
        };

        let margins = window.margins();
        let target_size = resize.map_or(bounds.0, |resize| bounds.0.with_x(resize.0.x));
        let mut frame = IRect::from_corners(layout_position.0, layout_position.0 + target_size);
        frame.min += context.strip_position;
        frame.max += context.strip_position;

        let row = RowPlace {
            to: frame.min.x,
            now: frame.min.x - scrolls.get(&entity).copied().unwrap_or_default(),
        };
        let mut frame = hidden_frame(frame, viewport, margins, context, &config);

        // Keep the window anchored to its own display. The parked strip origin
        // only accounts for the first window: everything sitting below it in a
        // stack picks up that offset on top of the corner and lands past the
        // bottom edge, fully inside the display underneath. macOS then adopts
        // the window onto that display, and showing the workspace again brings
        // it back there instead of here. Park those at the corner as well.
        let park_row = viewport.max.y - PARKED_STRIP_SLIVER;
        if frame.min.y > park_row {
            let height = frame.height();
            frame.min.y = park_row;
            frame.max.y = park_row + height;
        }

        let (frame, slice) = keep_on_own_display(
            frame,
            display,
            dock,
            context.display_entity,
            &displays,
            offscreen_sliver_width,
            margins,
        );

        if resize.is_none() && bounds.0 != frame.size() {
            bounds.0 = frame.size();
        }
        let slides = if context.swiping || context.snap_settling {
            Slides::None
        } else if config.shared_edge_slices() {
            Slides::All
        } else {
            Slides::Out
        };
        if let Ok(mut entity_commands) = commands.get_entity(entity) {
            entity_commands.try_insert(PresentedOrigin(frame.min));
            if present_tuck(
                &mut entity_commands,
                slice.map(|slice| Hold::of(slice, margins)),
                tucked.map(|tucked| Hold::of(*tucked, margins)),
                sliding,
                slides,
                shown_at(
                    position.0, frame, margins, park_row, display, dock, &displays,
                ),
                row,
            ) {
                continue;
            }
        }

        // A window pacing held short of its last target can already sit at
        // the new one, with the move to the old one still pending.
        if position.0 != frame.min || pending.is_some_and(|to| to.0 != frame.min) {
            // Direct-assign (snap) when:
            //   - The user is actively swiping: windows must track the finger in lockstep.
            //   - A workspace switch just moved the strip vertically: jumping the full off-screen
            //   distance should be instantaneous.
            // Otherwise (programmatic strip animation, or pure layout change), animate toward the
            // new position so layout changes (swap/add/remove) slide instead of teleport. When the
            // strip is also being animated, the per-window target is recomputed each tick from the
            // strip's current position, so the two motions compose: e.g., on swap, the focused
            // window's target converges back to its old visual position as the strip settles, while
            // the other window slides past.
            // Parking and un-parking have to snap as one move. The clamp above
            // leaves the lower stack members a short hop from their visible
            // slot, which the distance threshold alone reads as an ordinary
            // layout change - they would slide across the screen while the
            // window above them teleports.
            let parking = frame.min.y >= park_row || position.0.y >= park_row;
            let offscreen_move =
                parking || position.0.y.abs_diff(frame.min.y) > vertical_move_threshold;
            // `snap_settling`: a strip restore only fixes the strip's own
            // offset instantly - a member window (a lower stack member
            // especially) can still need a correction that neither
            // `parking` nor the distance threshold recognizes as
            // restore-driven, since its last position can land close enough
            // to its target. See `SnapStripMarker`.
            if context.swiping
                || context.snap_settling
                || offscreen_move && !config.virtual_workspace_animations()
            {
                position.0 = frame.min;
                if let Ok(mut entity_commands) = commands.get_entity(entity) {
                    entity_commands.try_remove::<RepositionMarker>();
                }
            } else {
                commands.reposition_entity(entity, frame.min);
            }
        }
    }
}

/// The left edge of a window's frame at its place in the row, before a
/// hidden window is held at its sliver: `to` with its strip where it heads,
/// and `now` with its strip where it is now.
#[derive(Clone, Copy, Debug)]
struct RowPlace {
    to: i32,
    now: i32,
}

impl RowPlace {
    /// Where a slide from `from` starts: the window's place in the row now,
    /// held at `from` like its photo, while its strip scrolls. A layout
    /// change that does not scroll gives no earlier place, so it starts at
    /// `from`.
    fn start(self, from: Hold) -> Origin {
        let x = match from.slice.side {
            _ if self.now == self.to => from.origin.x,
            Side::West => self.now.min(from.origin.x),
            Side::East => self.now.max(from.origin.x),
        };
        from.origin.with_x(x)
    }
}

/// Which slides a window at an edge shared with another display may make.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Slides {
    /// None: a swipe or a strip restore moves every window at once.
    None,
    /// Out to the edge only: with the switch off, no photo slides on past
    /// it or back in.
    Out,
    /// Out and in, with photos.
    All,
}

/// Writes a window's tuck: `slice` when its new frame is tucked, else none.
/// As `slides` allows, a window that tucks from `shown_at`, where it shows on
/// its display now, slides out, one that leaves its tuck `tucked` slides in,
/// and a tucked one whose slice moves slides to it. Each starts from its
/// place in the `row`. A slide in progress keeps going, or turns back.
/// Returns whether the slide moves or holds the window, which leaves its
/// `Position` to the slide.
fn present_tuck(
    entity_commands: &mut EntityCommands,
    slice: Option<Hold>,
    tucked: Option<Hold>,
    sliding: Option<&Slide>,
    slides: Slides,
    shown_at: Option<Origin>,
    row: RowPlace,
) -> bool {
    if let Some(slice) = slice {
        let to = slice.origin.with_x(row.to);
        let leaving = |at, wait| Slide::Leaving {
            at,
            to,
            slice,
            wait,
        };
        let tucking = |at, hold: Hold, until| Slide::Tucking {
            at,
            to,
            hold: hold.further_out(slice),
            slice: slice.slice,
            until,
        };
        let out = match sliding.copied() {
            Some(Slide::Moving { at, from }) => Some(tucking(at, from, Duration::ZERO)),
            Some(Slide::Tucking {
                at, hold, until, ..
            }) => Some(tucking(at, hold, until)),
            Some(Slide::Leaving { at, wait, .. }) => Some(leaving(at, wait)),
            Some(Slide::Landing { .. }) => shown_at.map(|at| leaving(at, PhotoWait::Unasked)),
            None => match tucked {
                None => shown_at.map(|at| leaving(at, PhotoWait::Unasked)),
                Some(tucked)
                    if tucked.slice != slice.slice && tucked.slice.size == slice.slice.size =>
                {
                    Some(tucking(row.start(tucked), tucked, Duration::ZERO))
                }
                Some(_) => None,
            },
        };
        let allowed = |out: &Slide| match slides {
            Slides::None => false,
            Slides::Out => matches!(out, Slide::Leaving { .. }),
            Slides::All => true,
        };
        if let Some(out) = out.filter(allowed) {
            entity_commands
                .try_insert(out)
                .try_remove::<RepositionMarker>();
            return true;
        }
        entity_commands
            .try_insert(slice.slice)
            .try_remove::<Slide>();
        return false;
    }
    let moving = match (sliding.copied(), tucked) {
        (Some(Slide::Moving { .. }), _) | (Some(Slide::Landing { .. }), Some(_)) => return true,
        (Some(Slide::Tucking { at, hold, .. }), Some(_)) => Slide::Moving { at, from: hold },
        (None, Some(tucked)) => Slide::Moving {
            at: row.start(tucked),
            from: tucked,
        },
        _ => {
            entity_commands.try_remove::<(Slide, EdgeSlice)>();
            return false;
        }
    };
    if slides != Slides::All {
        entity_commands.try_remove::<(Slide, EdgeSlice)>();
        return false;
    }
    entity_commands
        .try_insert(moving)
        .try_remove::<RepositionMarker>();
    true
}

/// `frame` placed to show its sliver at the side of `viewport` it is hidden
/// past, or `frame` when it is not hidden.
fn hidden_frame(
    mut frame: IRect,
    viewport: IRect,
    margins: Margins,
    context: &StripWindowContext,
    config: &Config,
) -> IRect {
    // The window shows inside its frame by its margins, so they are
    // taken off here for the window to land exactly sliver_width pixels
    // from the screen edge.
    let sliver = config.sliver_width();
    let (_, pad_right, _, pad_left) = config.edge_padding();
    let width = frame.width();
    let mut offscreen = false;
    if frame.max.x <= viewport.min.x + margins.max.x {
        // Window hidden to the left — position so exactly
        // sliver_width CG pixels are visible from the real
        // display edge. The right margin can leave a window just
        // inside the viewport edge while its CG frame is fully
        // past it.
        frame.min.x = viewport.min.x - width + sliver - pad_left + margins.max.x;
        offscreen = true;
    } else if frame.min.x >= viewport.max.x - margins.min.x {
        // Window hidden to the right — mirror of above.
        frame.min.x = viewport.max.x - sliver + pad_right - margins.min.x;
        offscreen = true;
    }
    frame.max.x = frame.min.x + width;

    // During swipe, keep full height. The vertical sliver inset only
    // applies to horizontally off-screen windows, so they expose just
    // a `sliver_height` fraction of their height at the viewport's
    // vertical center.
    if !context.swiping && offscreen {
        // Don't compress stacked windows vertically when off-screen.
        // The height reduction corrupts their proportions: when the
        // column scrolls back on-screen, binpack_heights makes the
        // last window absorb all remaining space.
        if !context.stacked {
            let inset =
                round_px(f64::from(viewport.height()) * (1.0 - config.sliver_height()) / 2.0);
            frame.min.y += inset;
            frame.max.y += inset;
        }
    }
    frame
}

fn overlap_area(a: IRect, b: IRect) -> i64 {
    let shared = a.intersect(b);
    if shared.is_empty() {
        0
    } else {
        i64::from(shared.width()) * i64::from(shared.height())
    }
}

/// A display's full-screen rectangle, macOS work area, and backing scale
/// factor, matching what `AppKit` compares when deciding which display owns or
/// constrains a window across a shared edge.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DisplayFootprint {
    pub bounds: IRect,
    pub visible: IRect,
    pub scale: f64,
}

impl DisplayFootprint {
    #[must_use]
    pub fn of(display: &Display, dock: Option<&DockPosition>) -> Self {
        Self {
            bounds: display.physical_bounds(),
            visible: display.os_visible_bounds(dock),
            scale: display.backing_scale(),
        }
    }

    fn pixel_area(self, shown: IRect) -> f64 {
        #[expect(
            clippy::cast_precision_loss,
            reason = "screen coordinates and counts fit well within floating-point precision"
        )]
        let points = overlap_area(shown, self.bounds) as f64;
        points * self.scale * self.scale
    }
}

/// Whether `rect` has more point area or backing-pixel area
/// (`points * backing_scale^2`) on `other` than on `own`. When `break_tie` is
/// true, or when `other` has a higher backing scale, exact ties break toward
/// `other` so the engine stays on the safe side regardless of which display is
/// primary.
fn favors_other(
    rect: IRect,
    own: DisplayFootprint,
    other: DisplayFootprint,
    break_tie: bool,
) -> bool {
    let other_points = overlap_area(rect, other.bounds);
    if other_points == 0 {
        return false;
    }
    let home = overlap_area(rect, own.bounds);
    if other_points > home || (break_tie && other_points == home) {
        return true;
    }
    let home_pixels = own.pixel_area(rect);
    let other_pixels = other.pixel_area(rect);
    other_pixels > home_pixels
        || ((break_tie || other.scale > own.scale) && other_pixels >= home_pixels)
}

/// Whether `shown`, the frame a window shows, has its center, more point area,
/// or more backing-pixel area (`points * backing_scale^2`) on another display
/// than on `own` - or has its top edge (titlebar) mostly on another display
/// whose macOS work area would constrain `shown` (shrinking and lifting a
/// taller window into that display, or pushing its titlebar out of that
/// display's menu bar or Dock). macOS (`NSWindow.screen`, `constrainFrameRect`,
/// and `WindowServer`) then moves, lifts, or refiles the window onto that
/// display.
#[must_use]
pub fn lies_mostly_elsewhere(
    shown: IRect,
    own: DisplayFootprint,
    others: &[DisplayFootprint],
) -> bool {
    let top_edge = IRect::new(
        shown.min.x,
        shown.min.y,
        shown.max.x,
        (shown.min.y + 1).min(shown.max.y),
    );
    others.iter().any(|other| {
        if other.bounds.contains(shown.center()) || favors_other(shown, own, *other, false) {
            return true;
        }
        let other_would_constrain = shown.height() > other.visible.height()
            || shown.min.y < other.visible.min.y
            || shown.min.y >= other.visible.max.y;
        other_would_constrain && favors_other(top_edge, own, *other, true)
    })
}

/// `origin` when a window with the size of `frame` there shows on `display`
/// now: above the park row, and where macOS shows it on that display.
fn shown_at(
    origin: Origin,
    frame: IRect,
    margins: Margins,
    park_row: i32,
    display: &Display,
    dock: Option<&DockPosition>,
    displays: &DisplayViewports,
) -> Option<Origin> {
    let own = display.bounds();
    let shown = margins.shown(IRect::from_corners(origin, origin + frame.size()));
    (origin.y < park_row
        && !shown.intersect(own).is_empty()
        && !lies_mostly_elsewhere(
            shown,
            DisplayFootprint::of(display, dock),
            &other_footprints(display, displays),
        ))
    .then_some(origin)
}

/// The full-screen footprint of each of `displays` other than `own` (and any
/// mirrored display sharing `own`'s physical bounds).
fn other_footprints(own: &Display, displays: &DisplayViewports) -> Vec<DisplayFootprint> {
    let own_bounds = own.physical_bounds();
    displays
        .iter()
        .filter(|(other, _)| other.id() != own.id() && other.physical_bounds() != own_bounds)
        .map(|(other, dock)| DisplayFootprint::of(other, dock))
        .collect()
}

/// `frame`, or its bottom tuck when macOS would assign it to another of
/// `displays`. A tuck also returns the slice `frame` would show.
fn keep_on_own_display(
    frame: IRect,
    display: &Display,
    dock: Option<&DockPosition>,
    display_entity: Entity,
    displays: &DisplayViewports,
    sliver: i32,
    margins: Margins,
) -> (IRect, Option<EdgeSlice>) {
    let own = display.bounds();
    let own_footprint = DisplayFootprint::of(display, dock);
    let others = other_footprints(display, displays);
    let shown = margins.shown(frame);
    if !lies_mostly_elsewhere(shown, own_footprint, &others) {
        return (frame, None);
    }
    match bottom_tuck(frame, own, own_footprint, sliver, margins, &others) {
        Some(tucked) => (tucked, EdgeSlice::new(shown, own, display_entity)),
        None => (frame, None),
    }
}

/// `frame` tucked below the bottom edge of `own`, with `sliver` points of the
/// window showing above that edge. It hangs past the first free bottom
/// corner of `own` with 1 point showing, trying the side it hangs past
/// first. A corner is free when no other display's full physical bounds
/// (including its menu bar row) overlap the vertical band from the physical
/// top of `own` down through the tucked frame (macOS clamps tucked windows
/// upward toward the top of `own`, which would push a window hanging under a
/// shorter side-by-side display onto that display). With neither corner free
/// it shows flush inside the side it hangs past. `None` when a display below
/// `own` takes most of that flush frame.
fn bottom_tuck(
    frame: IRect,
    own: IRect,
    own_footprint: DisplayFootprint,
    sliver: i32,
    margins: Margins,
    others: &[DisplayFootprint],
) -> Option<IRect> {
    let size = frame.size();
    let y = own.max.y - sliver - margins.min.y;
    let past_left = own.min.x - size.x + 1 + margins.max.x;
    let past_right = own.max.x - 1 - margins.min.x;
    let (corners, flush) = if frame.center().x < own.center().x {
        ([past_left, past_right], own.min.x - margins.min.x)
    } else {
        ([past_right, past_left], own.max.x - size.x + margins.max.x)
    };
    let at = |x: i32| IRect::from_corners(IVec2::new(x, y), IVec2::new(x, y) + size);
    if let Some(corner) = corners.into_iter().map(at).find(|corner| {
        let shown = margins.shown(*corner);
        let vertical_band = IRect::new(
            shown.min.x,
            shown.min.y.min(own_footprint.bounds.min.y),
            shown.max.x,
            shown.max.y,
        );
        others
            .iter()
            .all(|other| overlap_area(vertical_band, other.bounds) == 0)
    }) {
        return Some(corner);
    }
    let flush = at(flush);
    (!lies_mostly_elsewhere(margins.shown(flush), own_footprint, others)).then_some(flush)
}

/// Where a column of `size` goes for `anchor`, kept inside `viewport`.
pub(crate) fn anchored_origin(
    anchor: WidthAnchor,
    frame: IRect,
    size: Size,
    viewport: IRect,
) -> Origin {
    let center = match anchor {
        WidthAnchor::Center(x) => Origin::new(x, frame.center().y),
        WidthAnchor::Left | WidthAnchor::Right => frame.center(),
    };
    let mut origin =
        clamp_origin_to_viewport(IRect::from_center_size(center, size).min, size, viewport);
    match anchor {
        WidthAnchor::Left => origin.x = viewport.min.x,
        WidthAnchor::Right => origin.x = viewport.max.x - size.x,
        WidthAnchor::Center(_) => {}
    }
    origin
}

#[cfg(test)]
mod tests {
    use super::*;
    use bevy::prelude::*;

    fn harness_with_orphaned_display() -> crate::tests::TestHarness {
        use std::time::Duration;

        use crate::events::Event;
        use crate::tests::{
            EXT_DISPLAY_HEIGHT, EXT_DISPLAY_ID, EXT_DISPLAY_WIDTH, EXT_WORKSPACE_ID,
            TEST_DISPLAY_HEIGHT, TEST_DISPLAY_ID, TEST_DISPLAY_WIDTH, TEST_WORKSPACE_ID,
            TestHarness,
        };

        let mut harness = TestHarness::new()
            .with_display(
                EXT_DISPLAY_ID,
                IRect::new(0, -EXT_DISPLAY_HEIGHT, EXT_DISPLAY_WIDTH, 0),
                vec![EXT_WORKSPACE_ID],
            )
            .with_workspace_window(100, EXT_WORKSPACE_ID, |_| {})
            .with_window(0, |_| {});
        // Make the external display active, matching a disconnection while
        // one of its windows is focused.
        harness.mock_state.remove_display(TEST_DISPLAY_ID);
        harness.mock_state.remove_display(EXT_DISPLAY_ID);
        harness.mock_state.add_display(
            EXT_DISPLAY_ID,
            IRect::new(0, -EXT_DISPLAY_HEIGHT, EXT_DISPLAY_WIDTH, 0),
            vec![EXT_WORKSPACE_ID],
        );
        harness.mock_state.add_display(
            TEST_DISPLAY_ID,
            IRect::new(0, 0, TEST_DISPLAY_WIDTH, TEST_DISPLAY_HEIGHT),
            vec![TEST_WORKSPACE_ID],
        );
        harness.advance(Duration::from_millis(500));

        harness.mock_state.remove_display(EXT_DISPLAY_ID);
        harness
            .world()
            .write_message::<Event>(Event::DisplayRemoved {
                display_id: EXT_DISPLAY_ID,
            });
        harness.advance(Duration::from_millis(650));
        harness
    }

    #[test]
    fn orphaned_window_does_not_block_other_display_positions() {
        use bevy::ecs::change_detection::DetectChangesMut;

        use crate::tests::{EXT_WORKSPACE_ID, TEST_WORKSPACE_ID, find_window_entity};

        let mut harness = harness_with_orphaned_display();

        // Keep one system instance so its Changed<LayoutPosition> filter sees
        // only the changes below, as it would in the normal schedule.
        let layout_system = harness.world().register_system(position_layout_windows);
        harness.world().run_system(layout_system).unwrap();

        let orphan = find_window_entity(100, harness.world());
        let survivor = find_window_entity(0, harness.world());
        let survivor_strip = harness
            .world()
            .query::<(&LayoutStrip, Entity)>()
            .iter(harness.world())
            .find(|(strip, _)| strip.id() == TEST_WORKSPACE_ID)
            .unwrap()
            .1;
        harness
            .world()
            .get_mut::<Position>(survivor_strip)
            .unwrap()
            .0
            .x += 80;
        harness
            .world()
            .entity_mut(survivor)
            .remove::<RepositionMarker>();
        harness
            .world()
            .get_mut::<LayoutPosition>(orphan)
            .unwrap()
            .set_changed();
        harness
            .world()
            .get_mut::<LayoutPosition>(survivor)
            .unwrap()
            .set_changed();
        harness.world().run_system(layout_system).unwrap();

        assert_eq!(
            harness
                .world()
                .get::<RepositionMarker>(survivor)
                .map(|marker| marker.0),
            Some(Origin::new(80, 20)),
            "an orphaned window must not stop another display's layout update"
        );

        // A strip may also retain a parent whose display entity is no longer
        // available while reconciliation is in flight.
        let orphan_strip = harness
            .world()
            .query::<(&LayoutStrip, Entity)>()
            .iter(harness.world())
            .find(|(strip, _)| strip.id() == EXT_WORKSPACE_ID)
            .unwrap()
            .1;
        let stale_parent = harness.world().spawn_empty().id();
        harness
            .world()
            .entity_mut(orphan_strip)
            .insert(ChildOf(stale_parent));
        harness
            .world()
            .get_mut::<Position>(survivor_strip)
            .unwrap()
            .0
            .x += 40;
        harness
            .world()
            .entity_mut(survivor)
            .remove::<RepositionMarker>();
        harness
            .world()
            .get_mut::<LayoutPosition>(orphan)
            .unwrap()
            .set_changed();
        harness
            .world()
            .get_mut::<LayoutPosition>(survivor)
            .unwrap()
            .set_changed();
        harness.world().run_system(layout_system).unwrap();

        assert_eq!(
            harness
                .world()
                .get::<RepositionMarker>(survivor)
                .map(|marker| marker.0),
            Some(Origin::new(120, 20)),
            "a stale display parent must not stop another display's layout update"
        );
    }

    #[test]
    fn top_bar_refresh_stays_idle_without_changes() {
        let mut harness = crate::tests::TestHarness::new().with_windows(1);
        harness.settle();
        harness.advance(Duration::from_secs(2));
        let system_type = refresh_top_bars.system_type_id();
        let last_run = |world: &World| {
            world
                .resource::<bevy::ecs::schedule::Schedules>()
                .get(Update)
                .unwrap()
                .systems()
                .unwrap()
                .find(|(_, system)| system.system_type() == system_type)
                .unwrap()
                .1
                .get_last_run()
        };
        let before = last_run(harness.world());
        harness.advance(Duration::from_millis(200));
        assert_eq!(last_run(harness.world()), before);
    }

    #[test]
    fn fitting_origin_moves_only_to_the_nearest_fitting_edge() {
        assert_eq!(fitting_origin_x(-500, 0..1906, 4..2044), Some(4));
        assert_eq!(fitting_origin_x(500, 0..1906, 4..2044), Some(138));
        assert_eq!(fitting_origin_x(100, 0..1906, 4..2044), Some(100));
        assert_eq!(fitting_origin_x(-2500, 20..1926, -2044..-4), Some(-2064));
        assert_eq!(fitting_origin_x(100, 0..2040, 4..2044), Some(4));
        assert_eq!(fitting_origin_x(100, 0..2041, 4..2044), None);
    }

    #[test]
    fn signature_tolerates_pixel_drift_but_not_a_reshape() {
        let mut world = World::new();
        let first = world.spawn_empty().id();
        let second = world.spawn_empty().id();
        let stored = vec![(first, 400), (second, 400)];

        assert!(signature_matches(&[(first, 401), (second, 399)], &stored));
        assert!(!signature_matches(&[(first, 420), (second, 400)], &stored));
        assert!(!signature_matches(&[(second, 400), (first, 400)], &stored));
        assert!(!signature_matches(&[(first, 400)], &stored));
    }

    #[test]
    fn origin_exposing_moves_only_by_the_shortfall() {
        let viewport = IRect::new(0, 0, 1000, 800);
        let size = Size::new(400, 700);

        // Window at layout x 0 with the strip scrolled 600px to the left sits
        // entirely off-screen; the strip has to come back to 0.
        assert_eq!(
            origin_exposing(Origin::new(0, 0), size, Origin::new(-600, 0), viewport),
            Origin::new(0, 0)
        );

        // A window past the right edge only moves by what hangs over it.
        assert_eq!(
            origin_exposing(Origin::new(800, 0), size, Origin::ZERO, viewport),
            Origin::new(-200, 0)
        );

        // Already fully visible: the offset is left alone.
        assert_eq!(
            origin_exposing(Origin::new(100, 0), size, Origin::new(50, 0), viewport),
            Origin::new(50, 0)
        );
    }

    #[test]
    fn clamp_origin_supports_oversized_windows() {
        let viewport = IRect::new(0, 20, 1024, 768);
        let size = Size::new(2048, 748);

        assert_eq!(
            clamp_origin_to_viewport(Origin::new(300, 20), size, viewport),
            Origin::new(0, 20)
        );
        assert_eq!(
            clamp_origin_to_viewport(Origin::new(-1600, 20), size, viewport),
            Origin::new(-1024, 20)
        );
        assert_eq!(
            clamp_origin_to_viewport(Origin::new(-600, 20), size, viewport),
            Origin::new(-600, 20)
        );
    }

    #[test]
    fn clamp_origin_keeps_regular_windows_inside_viewport() {
        let viewport = IRect::new(0, 20, 1024, 768);
        let size = Size::new(400, 300);

        assert_eq!(
            clamp_origin_to_viewport(Origin::new(-100, 900), size, viewport),
            Origin::new(0, 468)
        );
    }

    fn setup_world_and_strip() -> (World, LayoutStrip, Vec<Entity>) {
        let mut world = World::new();
        let entities = world.spawn_batch(vec![(), (), ()]).collect::<Vec<Entity>>();

        let mut strip = LayoutStrip::default();
        strip.append(entities[0]);
        strip.append(entities[1]);
        strip.append(entities[2]);

        (world, strip, entities)
    }

    /// Renders the strip with each window named by its letter in `names`:
    /// `A | [B, {C D}] | !E`, where `[..]` is a stack, `{..}` native tabs and
    /// `!` a fullscreen column.
    fn render(strip: &LayoutStrip, names: &[Entity]) -> String {
        let name = |entity: &Entity| {
            let index = names.iter().position(|e| e == entity).unwrap();
            char::from(b'A' + u8::try_from(index).unwrap()).to_string()
        };
        let tabs = |tabs: &[Entity]| {
            format!(
                "{{{}}}",
                tabs.iter().map(name).collect::<Vec<_>>().join(" ")
            )
        };
        strip
            .columns()
            .map(|column| match column {
                Column::Single(entity) => name(entity),
                Column::Fullscreen(entity) => format!("!{}", name(entity)),
                Column::Tabs(entities) => tabs(entities),
                Column::Maximized(maximized) => match &maximized.item {
                    StackItem::Single(entity) => format!("^{}", name(entity)),
                    StackItem::Tabs(entities) => format!("^{}", tabs(entities)),
                },
                Column::Stack(items) => format!(
                    "[{}]",
                    items
                        .iter()
                        .map(|item| match item {
                            StackItem::Single(entity) => name(entity),
                            StackItem::Tabs(entities) => tabs(entities),
                        })
                        .collect::<Vec<_>>()
                        .join(", ")
                ),
            })
            .collect::<Vec<_>>()
            .join(" | ")
    }

    fn strip_of(count: usize) -> (World, LayoutStrip, Vec<Entity>) {
        let mut world = World::new();
        let entities = world
            .spawn_batch(std::iter::repeat_n((), count))
            .collect::<Vec<Entity>>();
        let mut strip = LayoutStrip::default();
        for entity in &entities {
            strip.append(*entity);
        }
        (world, strip, entities)
    }

    /// What a window half the viewport wide and tall restores to.
    fn half() -> Before {
        Before::new(ViewportShare(0.5), ViewportShare(0.5), ViewportAnchor::Left)
    }

    #[test]
    fn a_maximized_column_takes_the_viewport_whatever_its_bounds() {
        let (_world, mut strip, e) = strip_of(3);
        strip.maximize(e[1], Side::East, half()).unwrap();
        let frame = |_| Some(IRect::new(0, 0, 300, 500));

        let frames = strip
            .relative_positions(Size::new(1000, 700), &frame)
            .collect::<Vec<_>>();
        assert_eq!(
            frames,
            vec![
                (e[0], IRect::new(0, 0, 300, 700)),
                (e[1], IRect::new(300, 0, 1300, 700)),
                (e[2], IRect::new(1300, 0, 1600, 700)),
            ]
        );
    }

    #[test]
    fn maximizing_twice_changes_nothing() {
        let (_world, mut strip, e) = strip_of(2);
        assert!(strip.maximize(e[0], Side::East, half()).unwrap());
        assert!(!strip.maximize(e[0], Side::East, half()).unwrap());
        assert_eq!(render(&strip, &e), "^A | B");
        assert_eq!(strip.maximized(e[0]), Some(&half()));
    }

    #[test]
    fn a_stacked_window_maximizes_beside_its_stack_and_restores_into_it() {
        let (_world, mut strip, e) = strip_of(4);
        strip.stack(e[1], Side::West).unwrap();
        strip.stack(e[2], Side::West).unwrap();
        assert_eq!(render(&strip, &e), "[A, B, C] | D");

        strip.maximize(e[1], Side::East, half()).unwrap();
        assert_eq!(render(&strip, &e), "[A, C] | ^B | D");
        strip.maximize(e[3], Side::West, half()).unwrap();
        assert_eq!(render(&strip, &e), "[A, C] | ^B | ^D");

        let restored = strip.unmaximize(e[1], home(3)).unwrap();
        assert_eq!(render(&strip, &e), "[A, B, C] | ^D");
        assert_eq!(restored.height, Some(ViewportShare(0.5)));
        assert_eq!(strip.unmaximize(e[1], home(3)), None, "no longer maximized");
    }

    fn home(limit: usize) -> RestoreTo {
        RestoreTo::Home { limit }
    }

    #[test]
    fn a_window_restored_here_stays_a_column_where_it_stands() {
        let (_world, mut strip, e) = strip_of(3);
        strip.stack(e[1], Side::West).unwrap();
        strip.maximize(e[1], Side::East, half()).unwrap();
        let restored = strip.unmaximize(e[1], RestoreTo::Here).unwrap();
        assert_eq!(render(&strip, &e), "A | B | C");
        assert_eq!(restored.height, None);
    }

    #[test]
    fn a_restored_window_stays_a_column_when_its_stack_is_gone_or_full() {
        let (_world, mut strip, e) = strip_of(3);
        strip.stack(e[1], Side::West).unwrap();
        strip.maximize(e[1], Side::East, half()).unwrap();
        strip.remove(e[0]);
        let restored = strip.unmaximize(e[1], home(3)).unwrap();
        assert_eq!(render(&strip, &e), "B | C");
        assert_eq!(restored.height, None);
    }

    /// Window A, B's mate, moves into C's column while B is maximized.
    fn a_mate_moved_away() -> (World, LayoutStrip, Vec<Entity>) {
        let (world, mut strip, e) = strip_of(4);
        strip.stack(e[1], Side::West).unwrap();
        strip.maximize(e[1], Side::East, half()).unwrap();
        strip.insert_as_column(e[0], 3).unwrap();
        strip.stack(e[0], Side::West).unwrap();
        assert_eq!(render(&strip, &e), "^B | [C, A] | D");
        (world, strip, e)
    }

    #[test]
    fn a_restored_window_goes_back_to_a_mate_that_moved() {
        let (_world, mut strip, e) = a_mate_moved_away();
        strip.unmaximize(e[1], home(3));
        assert_eq!(render(&strip, &e), "[C, B, A] | D");
    }

    #[test]
    fn a_restored_window_stays_a_column_when_its_mates_column_is_full() {
        let (_world, mut strip, e) = a_mate_moved_away();
        strip.unmaximize(e[1], home(2));
        assert_eq!(render(&strip, &e), "B | [C, A] | D");
    }

    #[test]
    fn nothing_joins_a_maximized_column() {
        let (_world, mut strip, e) = strip_of(3);
        strip.maximize(e[1], Side::East, half()).unwrap();
        strip.stack(e[0], Side::East).unwrap();
        strip.stack(e[2], Side::West).unwrap();
        assert_eq!(render(&strip, &e), "A | ^B | C");
        assert!(strip.join_column(&[e[0]], 1, 0).is_err());
    }

    #[test]
    fn a_reorder_keeps_a_column_maximized() {
        let (_world, mut strip, e) = strip_of(3);
        strip.maximize(e[1], Side::East, half()).unwrap();
        strip.insert_as_column(e[1], 3).unwrap();
        assert_eq!(render(&strip, &e), "A | C | ^B");
        strip.insert_as_column(e[1], 0).unwrap();
        assert_eq!(render(&strip, &e), "^B | A | C");
        assert_eq!(strip.maximized(e[1]), Some(&half()));
    }

    #[test]
    fn an_adopted_window_restores_what_it_carried() {
        let (_world, mut strip, e) = strip_of(2);
        assert!(strip.adopt_maximized(e[1], half()));
        assert_eq!(render(&strip, &e), "A | ^B");
        let restored = strip.unmaximize(e[1], home(3)).unwrap();
        assert_eq!(restored.width, ViewportShare(0.5));
        assert_eq!(render(&strip, &e), "A | B");
    }

    #[test]
    fn a_column_anchor_carries_to_another_viewport() {
        let small = IRect::new(0, 0, 1000, 700);
        let large = IRect::new(1000, 0, 3000, 1200);
        let middle = ViewportAnchor::of(IRect::new(400, 0, 600, 700), small, false, false, false);
        assert_eq!(middle.in_viewport(large), WidthAnchor::Center(2000));
        let left = ViewportAnchor::of(IRect::new(0, 0, 600, 700), small, true, false, false);
        assert_eq!(left.in_viewport(large), WidthAnchor::Left);
    }

    #[test]
    fn stacking_next_to_a_fullscreen_column_keeps_every_window() {
        let (_world, mut strip, e) = strip_of(3);
        *strip.get_column_mut(1).unwrap() = Column::Fullscreen(e[1]);

        strip.stack(e[1], Side::West).unwrap();
        assert_eq!(render(&strip, &e), "A | !B | C");

        strip.stack(e[2], Side::West).unwrap();
        assert_eq!(render(&strip, &e), "A | !B | C");

        strip.stack(e[0], Side::East).unwrap();
        assert_eq!(render(&strip, &e), "A | !B | C");
    }

    #[test]
    fn stacking_west_moves_only_the_window_one_column_per_press() {
        let (_world, mut strip, e) = strip_of(4);

        strip.stack(e[3], Side::West).unwrap();
        assert_eq!(render(&strip, &e), "A | B | [C, D]");
        strip.stack(e[3], Side::West).unwrap();
        assert_eq!(render(&strip, &e), "A | [B, D] | C");
        strip.stack(e[3], Side::West).unwrap();
        assert_eq!(render(&strip, &e), "[A, D] | B | C");
        strip.stack(e[3], Side::West).unwrap();
        assert_eq!(render(&strip, &e), "[A, D] | B | C");
    }

    #[test]
    fn stacking_east_moves_only_the_window_one_column_per_press() {
        let (_world, mut strip, e) = strip_of(4);

        strip.stack(e[0], Side::East).unwrap();
        assert_eq!(render(&strip, &e), "[B, A] | C | D");
        strip.stack(e[0], Side::East).unwrap();
        assert_eq!(render(&strip, &e), "B | [C, A] | D");
        strip.stack(e[0], Side::East).unwrap();
        assert_eq!(render(&strip, &e), "B | C | [D, A]");
        strip.stack(e[0], Side::East).unwrap();
        assert_eq!(render(&strip, &e), "B | C | [D, A]");
    }

    #[test]
    fn stacking_from_inside_a_stack_leaves_the_rest_in_place() {
        let (_world, mut strip, e) = strip_of(4);
        strip.stack(e[2], Side::West).unwrap();
        strip.stack(e[3], Side::West).unwrap();
        assert_eq!(render(&strip, &e), "A | [B, C, D]");

        strip.stack(e[2], Side::West).unwrap();
        assert_eq!(render(&strip, &e), "[A, C] | [B, D]");

        strip.stack(e[1], Side::West).unwrap();
        assert_eq!(render(&strip, &e), "[A, C, B] | D");

        strip.stack(e[2], Side::East).unwrap();
        assert_eq!(render(&strip, &e), "[A, B] | [D, C]");
    }

    #[test]
    fn stacking_a_native_tab_moves_its_whole_tab_group() {
        let (_world, mut strip, e) = strip_of(4);
        strip.stack(e[2], Side::West).unwrap();
        strip.convert_to_tabs(e[2], e[3]).unwrap();
        assert_eq!(render(&strip, &e), "A | [B, {D C}]");

        strip.stack(e[2], Side::West).unwrap();
        assert_eq!(render(&strip, &e), "[A, {D C}] | B");
    }

    /// A strip holding only `column`.
    fn strip_with(column: DetachedColumn) -> LayoutStrip {
        let mut strip = LayoutStrip::default();
        strip.insert_column(0, column);
        strip
    }

    #[test]
    fn a_copied_column_arrives_as_a_taken_one_would() {
        let (_world, mut strip, e) = strip_of(3);
        strip.stack(e[2], Side::West).unwrap();
        strip.toggle_tabbed_display(e[1]);

        let copy = strip.copy_column(1).unwrap();
        assert_eq!(render(&strip, &e), "A | [B, C]", "the source is unchanged");
        assert!(strip.column_is(1, &copy));

        let arrived = strip_with(copy);
        assert_eq!(render(&arrived, &e), "[B, C]");
        assert!(arrived.is_tabbed_display(e[1]));
        assert!(arrived.is_tabbed_display(e[2]));
    }

    #[test]
    fn a_column_is_its_copy_only_while_unchanged() {
        let (_world, mut strip, e) = strip_of(3);
        strip.stack(e[2], Side::West).unwrap();
        let copy = strip.copy_column(1).unwrap();

        assert!(!strip.column_is(0, &copy));
        assert!(!strip.column_is(2, &copy), "no column 2");
        strip.toggle_tabbed_display(e[1]);
        assert!(!strip.column_is(1, &copy), "now tabbed");
        strip.toggle_tabbed_display(e[1]);
        strip.insert_into_column(e[2], 1, 0).unwrap();
        assert_eq!(render(&strip, &e), "A | [C, B]");
        assert!(!strip.column_is(1, &copy), "reordered");
    }

    #[test]
    fn a_fullscreen_column_has_no_copy() {
        let mut world = World::new();
        let window = world.spawn_empty().id();
        assert!(LayoutStrip::fullscreen(1, window).copy_column(0).is_none());
    }

    #[test]
    fn a_stack_that_keeps_one_window_becomes_its_column() {
        let (_world, mut strip, e) = strip_of(2);
        strip.stack(e[1], Side::West).unwrap();
        strip.toggle_tabbed_display(e[0]);
        let column = strip.copy_column(0).unwrap();

        let kept = strip_with(column.retain(|window| window == e[0]).unwrap());
        assert_eq!(render(&kept, &e), "A");
        assert!(!kept.is_tabbed_display(e[0]));
    }

    #[test]
    fn a_kept_stack_keeps_its_order_and_native_tabs() {
        let (_world, mut strip, e) = strip_of(4);
        strip.stack(e[1], Side::West).unwrap();
        strip.stack(e[2], Side::West).unwrap();
        strip.convert_to_tabs(e[2], e[3]).unwrap();
        assert_eq!(render(&strip, &e), "[A, B, {D C}]");
        let column = strip.copy_column(0).unwrap();

        let without_top = column.clone().retain(|window| window != e[0]).unwrap();
        assert_eq!(render(&strip_with(without_top), &e), "[B, {D C}]");

        let without_tab = column.retain(|window| window != e[2]).unwrap();
        strip.remove(e[2]);
        assert_eq!(
            render(&strip_with(without_tab), &e),
            render(&strip, &e),
            "a closed tab leaves the copy as it leaves the strip"
        );
    }

    #[test]
    fn a_maximized_column_stays_maximized_while_it_keeps_a_window() {
        let (_world, mut strip, e) = strip_of(2);
        strip.convert_to_tabs(e[0], e[1]).unwrap();
        strip.maximize(e[0], Side::East, half()).unwrap();
        let column = strip.copy_column(0).unwrap();
        assert_eq!(render(&strip_with(column.clone()), &e), "^{B A}");

        let kept = strip_with(column.clone().retain(|window| window == e[0]).unwrap());
        assert_eq!(render(&kept, &e), "^A");
        assert_eq!(kept.maximized(e[0]), Some(&half()));
        assert!(column.retain(|_| false).is_none());
    }

    #[test]
    fn unstacking_opens_a_column_on_the_chosen_side() {
        let (_world, mut strip, e) = strip_of(4);
        strip.stack(e[1], Side::West).unwrap();
        strip.stack(e[2], Side::West).unwrap();
        assert_eq!(render(&strip, &e), "[A, B, C] | D");

        strip.unstack(e[1], Side::West).unwrap();
        assert_eq!(render(&strip, &e), "B | [A, C] | D");

        strip.unstack(e[2], Side::East).unwrap();
        assert_eq!(render(&strip, &e), "B | A | C | D");

        strip.unstack(e[2], Side::West).unwrap();
        assert_eq!(render(&strip, &e), "B | A | C | D");
    }

    #[test]
    fn a_drop_into_a_column_lands_at_the_slot() {
        let (_world, mut strip, e) = strip_of(4);

        strip.insert_into_column(e[3], 0, 0).unwrap();
        assert_eq!(render(&strip, &e), "[D, A] | B | C");
        strip.insert_into_column(e[2], 0, 1).unwrap();
        assert_eq!(render(&strip, &e), "[D, C, A] | B");
        strip.insert_into_column(e[1], 0, 3).unwrap();
        assert_eq!(render(&strip, &e), "[D, C, A, B]");
    }

    #[test]
    fn a_drop_into_a_column_right_of_a_vanishing_column_finds_it() {
        let (_world, mut strip, e) = strip_of(3);

        strip.insert_into_column(e[0], 2, 0).unwrap();
        assert_eq!(render(&strip, &e), "B | [A, C]");
    }

    #[test]
    fn a_slot_past_the_bottom_makes_the_bottom_window() {
        let (_world, mut strip, e) = strip_of(3);

        strip.insert_into_column(e[2], 0, 9).unwrap();
        assert_eq!(render(&strip, &e), "[A, C] | B");
    }

    #[test]
    fn a_drop_into_its_own_stack_reorders_it() {
        let (_world, mut strip, e) = strip_of(4);
        strip.stack(e[1], Side::West).unwrap();
        strip.stack(e[2], Side::West).unwrap();
        assert_eq!(render(&strip, &e), "[A, B, C] | D");

        strip.insert_into_column(e[0], 0, 2).unwrap();
        assert_eq!(render(&strip, &e), "[B, C, A] | D");
        strip.insert_into_column(e[0], 0, 0).unwrap();
        assert_eq!(render(&strip, &e), "[A, B, C] | D");
        strip.insert_into_column(e[2], 0, 1).unwrap();
        assert_eq!(render(&strip, &e), "[A, C, B] | D");
    }

    #[test]
    fn a_drop_out_of_a_stack_leaves_the_rest_in_place() {
        let (_world, mut strip, e) = strip_of(3);
        strip.stack(e[1], Side::West).unwrap();
        assert_eq!(render(&strip, &e), "[A, B] | C");

        strip.insert_into_column(e[1], 1, 0).unwrap();
        assert_eq!(render(&strip, &e), "A | [B, C]");
        assert!(strip.even_splits.contains(&e[0]), "the column it left");
        assert!(strip.even_splits.contains(&e[1]), "the column it joined");
    }

    #[test]
    fn a_dropped_native_tab_moves_its_whole_tab_group() {
        let (_world, mut strip, e) = strip_of(4);
        strip.stack(e[2], Side::West).unwrap();
        strip.convert_to_tabs(e[2], e[3]).unwrap();
        assert_eq!(render(&strip, &e), "A | [B, {D C}]");

        strip.insert_into_column(e[2], 0, 0).unwrap();
        assert_eq!(render(&strip, &e), "[{D C}, A] | B");
    }

    #[test]
    fn a_fullscreen_column_takes_no_drop() {
        let (_world, mut strip, e) = strip_of(3);
        *strip.get_column_mut(1).unwrap() = Column::Fullscreen(e[1]);

        strip.insert_into_column(e[0], 1, 0).unwrap();
        assert_eq!(render(&strip, &e), "A | !B | C");
        strip.insert_into_column(e[1], 0, 0).unwrap();
        assert_eq!(render(&strip, &e), "A | !B | C");
        strip.insert_as_column(e[1], 0).unwrap();
        assert_eq!(render(&strip, &e), "A | !B | C");
    }

    #[test]
    fn a_drop_into_a_tabbed_stack_joins_its_tabs() {
        let (_world, mut strip, e) = strip_of(4);
        strip.stack(e[2], Side::West).unwrap();
        assert_eq!(strip.toggle_tabbed_display(e[1]), Some(true));

        strip.insert_into_column(e[3], 1, 1).unwrap();
        assert_eq!(render(&strip, &e), "A | [B, D, C]");
        assert!(strip.is_tabbed_display(e[3]));
    }

    #[test]
    fn reordering_a_tabbed_stack_of_two_keeps_it_tabbed() {
        let (_world, mut strip, e) = strip_of(2);
        strip.stack(e[1], Side::West).unwrap();
        assert_eq!(strip.toggle_tabbed_display(e[0]), Some(true));

        strip.insert_into_column(e[1], 0, 0).unwrap();
        assert_eq!(render(&strip, &e), "[B, A]");
        assert!(strip.is_tabbed_display(e[0]));
        assert!(strip.is_tabbed_display(e[1]));
    }

    #[test]
    fn a_drop_between_columns_opens_a_column_there() {
        let (_world, mut strip, e) = strip_of(3);

        strip.insert_as_column(e[0], 3).unwrap();
        assert_eq!(render(&strip, &e), "B | C | A");
        strip.insert_as_column(e[0], 0).unwrap();
        assert_eq!(render(&strip, &e), "A | B | C");
        strip.insert_as_column(e[0], 2).unwrap();
        assert_eq!(render(&strip, &e), "B | A | C");
    }

    #[test]
    fn a_drop_between_columns_takes_a_window_out_of_its_stack() {
        let (_world, mut strip, e) = strip_of(4);
        strip.stack(e[1], Side::West).unwrap();
        strip.convert_to_tabs(e[2], e[3]).unwrap();
        assert_eq!(render(&strip, &e), "[A, B] | {D C}");

        strip.insert_as_column(e[1], 0).unwrap();
        assert_eq!(render(&strip, &e), "B | A | {D C}");
        assert!(strip.even_splits.contains(&e[0]), "the column it left");

        strip.stack(e[0], Side::West).unwrap();
        strip.insert_as_column(e[0], 2).unwrap();
        assert_eq!(render(&strip, &e), "B | {D C} | A");

        strip.insert_as_column(e[2], 0).unwrap();
        assert_eq!(render(&strip, &e), "{D C} | B | A");
    }

    #[test]
    fn stacking_carries_tabbed_display_membership_with_the_stack() {
        let (_world, mut strip, e) = strip_of(5);
        strip.stack(e[2], Side::West).unwrap();
        strip.stack(e[3], Side::West).unwrap();
        assert_eq!(strip.toggle_tabbed_display(e[1]), Some(true));

        strip.stack(e[4], Side::West).unwrap();
        assert_eq!(render(&strip, &e), "A | [B, C, D, E]");
        assert!(strip.is_tabbed_display(e[4]), "joining a tabbed stack");

        strip.stack(e[1], Side::West).unwrap();
        assert_eq!(render(&strip, &e), "[A, B] | [C, D, E]");
        assert!(!strip.is_tabbed_display(e[0]));
        assert!(!strip.is_tabbed_display(e[1]), "leaving a tabbed stack");
        assert!(strip.is_tabbed_display(e[2]));

        strip.stack(e[2], Side::West).unwrap();
        strip.stack(e[3], Side::West).unwrap();
        assert_eq!(render(&strip, &e), "[A, B, C, D] | E");
        assert!(!strip.is_tabbed_display(e[3]), "joining a split stack");
        assert!(!strip.is_tabbed_display(e[4]), "a lone survivor");
    }

    #[test]
    fn strip_has_changed_window_matches_nested_entities() {
        let (mut world, mut strip, entities) = setup_world_and_strip();
        strip.stack(entities[1], Side::West).unwrap();
        strip.convert_to_tabs(entities[0], entities[1]).unwrap();

        let mut changed = EntityHashSet::default();
        changed.insert(entities[1]);

        assert!(strip_has_changed_window(&strip, &changed));

        changed.clear();
        changed.insert(world.spawn_empty().id());

        assert!(!strip_has_changed_window(&strip, &changed));
    }

    #[test]
    fn strip_window_contexts_capture_stack_membership_once() {
        let (mut world, mut strip, entities) = setup_world_and_strip();
        strip.stack(entities[1], Side::West).unwrap();
        let display_entity = world.spawn_empty().id();
        let strip_position = Origin::new(10, 20);
        let mut contexts = EntityHashMap::default();

        insert_strip_window_contexts(
            &mut contexts,
            &strip,
            strip_position,
            true,
            display_entity,
            false,
        );

        let stacked_leader = contexts.get(&entities[0]).unwrap();
        let stacked_follower = contexts.get(&entities[1]).unwrap();
        let single_window = contexts.get(&entities[2]).unwrap();

        assert_eq!(stacked_leader.strip_position, strip_position);
        assert_eq!(stacked_leader.display_entity, display_entity);
        assert!(stacked_leader.swiping);
        assert!(stacked_leader.stacked);
        assert!(stacked_follower.stacked);
        assert!(!single_window.stacked);
    }

    #[test]
    fn test_window_pane_index_of() {
        let (_world, strip, entities) = setup_world_and_strip();
        assert_eq!(strip.index_of(entities[0]).unwrap(), 0);
        assert_eq!(strip.index_of(entities[1]).unwrap(), 1);
        assert_eq!(strip.index_of(entities[2]).unwrap(), 2);
    }

    #[test]
    fn test_window_pane_swap() {
        let (_world, mut strip, entities) = setup_world_and_strip();
        strip.swap(0, 2);
        assert_eq!(strip.index_of(entities[2]).unwrap(), 0);
        assert_eq!(strip.index_of(entities[0]).unwrap(), 2);
    }

    #[test]
    fn test_window_pane_stack_and_unstack() {
        let (_world, mut strip, entities) = setup_world_and_strip();

        // Stack [1] onto [0]
        strip.stack(entities[1], Side::West).unwrap();
        assert_eq!(strip.len(), 2);
        assert_eq!(strip.index_of(entities[0]).unwrap(), 0);
        assert_eq!(strip.index_of(entities[1]).unwrap(), 0); // Both in the same panel

        // Check internal structure
        match strip.get(0).unwrap() {
            Column::Stack(stack) => {
                assert_eq!(stack.len(), 2);
                assert_eq!(stack[0], StackItem::Single(entities[0]));
                assert_eq!(stack[1], StackItem::Single(entities[1]));
            }
            Column::Single(_) | Column::Fullscreen(_) | Column::Tabs(_) | Column::Maximized(_) => {
                panic!("Expected a stack")
            }
        }

        // Unstack [0]
        strip.unstack(entities[0], Side::East).unwrap();
        assert_eq!(strip.len(), 3);
        assert_eq!(strip.index_of(entities[1]).unwrap(), 0);
        assert_eq!(strip.index_of(entities[0]).unwrap(), 1);
        assert_eq!(strip.index_of(entities[2]).unwrap(), 2);
    }

    /// A short window that cannot be resized counts at its own height when
    /// deciding whether a stack fits, not at the minimum window height.
    #[test]
    fn a_short_fixed_height_counts_at_its_height_when_fitting() {
        let (_world, mut strip, e) = strip_of(2);
        strip.stack(e[1], Side::West).unwrap();
        let frame = |entity| {
            let height = if entity == e[0] { 100 } else { 700 };
            Some(IRect::new(0, 0, 400, height))
        };
        let minimum = |entity| Some(if entity == e[0] { 100 } else { 700 });
        let maximum = |entity| (entity == e[0]).then_some(100);
        let frames = strip.relative_positions_with_minimums(
            Size::new(1000, 848),
            &frame,
            &minimum,
            &maximum,
            &|_| FALLBACK_TOP_BAR_HEIGHT,
            &|_| WidthLimits::default(),
            &|_| false,
        );
        let rows = frames
            .iter()
            .map(|(_, frame)| (frame.min.y, frame.height()))
            .collect::<Vec<_>>();
        assert_eq!(rows, vec![(0, 100), (100, 748)]);
    }

    #[test]
    fn minimum_heights_take_room_evenly_from_the_other_windows() {
        let mut heights = vec![423, 423, 424];
        hold_minimum_heights(&mut heights, &[0, 0, 500], MIN_WINDOW_HEIGHT, 1270);
        assert_eq!(heights, vec![385, 385, 500]);

        // A window already at the floor gives nothing.
        let mut heights = vec![200, 500, 570];
        hold_minimum_heights(&mut heights, &[0, 0, 700], MIN_WINDOW_HEIGHT, 1270);
        assert_eq!(heights, vec![200, 370, 700]);

        // A window with a smaller minimum above its share keeps an even share.
        let mut heights = vec![426, 426, 426];
        hold_minimum_heights(&mut heights, &[308, 628, 0], MIN_WINDOW_HEIGHT, 1278);
        assert_eq!(heights, vec![325, 628, 325]);

        // Minimums that cannot all fit overflow instead of overlapping.
        let mut heights = vec![400, 400];
        hold_minimum_heights(&mut heights, &[600, 600], MIN_WINDOW_HEIGHT, 800);
        assert_eq!(heights, vec![600, 600]);
    }

    fn rows(rows: &[(i32, i32)]) -> Vec<Row> {
        rows.iter().map(|&(y, height)| Row { y, height }).collect()
    }

    /// The last window ends at the column bottom, and the upper windows share
    /// what it leaves above evenly, each strip at least its top bar. Every
    /// window reaches the column bottom.
    #[test]
    fn overlapping_rows_share_the_space_above_the_last_window() {
        // 548 above the last window: 260 of top bars and 288 shared, 57 each
        // with the 3 left over going to the first windows.
        assert_eq!(
            overlapping_rows(748, &[200; 6], &[52; 6]),
            rows(&[
                (0, 748),
                (110, 638),
                (220, 528),
                (330, 418),
                (439, 309),
                (548, 200),
            ])
        );
    }

    /// A window starts high enough to fit above the column bottom at its
    /// floor, which leaves the window above it a smaller strip.
    #[test]
    fn overlapping_rows_fit_a_tall_window_above_the_bottom() {
        assert_eq!(
            overlapping_rows(1270, &[200, 900, 200], &[60, 40, 52]),
            rows(&[(0, 1270), (370, 900), (1070, 200)])
        );
    }

    /// Top bars that leave no room to share sit back to back.
    #[test]
    fn overlapping_rows_stack_top_bars_when_nothing_is_left() {
        assert_eq!(
            overlapping_rows(1270, &[1200; 3], &[52; 3]),
            rows(&[(0, 1270), (52, 1218), (104, 1200)])
        );
    }

    /// The stack runs past the column bottom only from the window whose top
    /// bars above it and floor no longer fit.
    #[test]
    fn overlapping_rows_spill_only_when_top_bars_do_not_fit() {
        let spilled = overlapping_rows(500, &[200; 8], &[52; 8]);
        assert_eq!(
            spilled.iter().map(|row| row.y).collect::<Vec<_>>(),
            vec![0, 52, 104, 156, 208, 260, 312, 364]
        );
        let bottoms = spilled
            .iter()
            .map(|row| row.y + row.height)
            .collect::<Vec<_>>();
        assert_eq!(bottoms, vec![500, 500, 500, 500, 500, 500, 512, 564]);
    }

    #[test]
    fn overlapping_rows_give_a_lone_window_its_floor() {
        assert_eq!(overlapping_rows(700, &[900], &[52]), rows(&[(0, 900)]));
        assert_eq!(overlapping_rows(700, &[], &[]), vec![]);
    }

    /// Binpack gives up on these heights, though an even split fits every
    /// floor. The column is still laid out instead of being left out.
    #[test]
    fn a_stack_binpack_gives_up_on_is_split_evenly() {
        assert_eq!(
            binpack_heights(&[900, 50, 50], MIN_WINDOW_HEIGHT, 1000),
            None
        );

        let mut world = World::new();
        let entities = world.spawn_batch(vec![(), (), ()]).collect::<Vec<Entity>>();
        let mut strip = LayoutStrip::default();
        for &entity in &entities {
            strip.append(entity);
        }
        strip.stack(entities[1], Side::West).unwrap();
        strip.stack(entities[2], Side::West).unwrap();
        strip.take_even_splits();
        let heights = [900, 50, 50];
        let frame = |entity: Entity| {
            let index = entities.iter().position(|e| *e == entity)?;
            Some(IRect::new(0, 0, 300, heights[index]))
        };

        let out = strip
            .relative_positions(Size::new(1000, 1000), &frame)
            .collect::<Vec<_>>();
        assert_eq!(
            out.iter()
                .map(|(_, frame)| (frame.min.y, frame.height()))
                .collect::<Vec<_>>(),
            vec![(0, 333), (333, 333), (666, 334)]
        );
    }

    /// Windows too many for the minimum window height shrink below it, with
    /// no known minimum of their own, instead of leaving the layout.
    #[test]
    fn a_stack_too_tall_for_the_minimum_window_height_is_laid_out() {
        let mut world = World::new();
        let entities = world
            .spawn_batch(vec![(), (), (), ()])
            .collect::<Vec<Entity>>();
        let mut strip = LayoutStrip::default();
        for &entity in &entities {
            strip.append(entity);
        }
        for &entity in &entities[1..] {
            strip.stack(entity, Side::West).unwrap();
        }
        let frame = |_| Some(IRect::new(0, 0, 300, 300));

        let out = strip
            .relative_positions(Size::new(1000, 700), &frame)
            .collect::<Vec<_>>();
        assert_eq!(
            out.iter()
                .map(|(_, frame)| (frame.min.y, frame.height()))
                .collect::<Vec<_>>(),
            vec![(0, 175), (175, 175), (350, 175), (525, 175)]
        );
    }

    #[test]
    fn test_binpack() {
        const MIN_HEIGHT: i32 = 100;
        let heights = [300, 300, 300, 300];

        let out = binpack_heights(&heights, MIN_HEIGHT, 1500).unwrap();
        assert_eq!(out, vec![300, 300, 300, 600]);

        let out = binpack_heights(&heights, MIN_HEIGHT, 1024).unwrap();
        assert_eq!(out, vec![300, 300, 300, 124]);

        let out = binpack_heights(&heights, MIN_HEIGHT, 800).unwrap();
        assert_eq!(out, vec![300, 300, 100, 100]);

        let out = binpack_heights(&heights, MIN_HEIGHT, 440).unwrap();
        assert_eq!(out, vec![110, 110, 110, 110]);

        let out = binpack_heights(&heights, MIN_HEIGHT, 390);
        assert_eq!(out, None);
    }

    #[test]
    fn test_layout_positioning() {
        let mut world = World::new();
        let entities = world
            .spawn_batch(vec![(), (), (), ()])
            .collect::<Vec<Entity>>();
        let sizes = [
            IRect::new(0, 0, 300, 300),
            IRect::new(0, 0, 300, 300),
            IRect::new(0, 0, 300, 300),
            IRect::new(0, 0, 300, 300),
        ];

        let mut strip = LayoutStrip::default();
        strip.append(entities[0]);
        strip.append(entities[1]);
        strip.append(entities[2]);
        strip.append(entities[3]);

        _ = strip.stack(entities[2], Side::West);
        let get_window_frame = |_| Some(sizes[0]);
        let out = strip
            .relative_positions(Size::new(1000, 500), &get_window_frame)
            .collect::<Vec<_>>();

        let xpos = out.iter().map(|(_, frame)| frame.min.x).collect::<Vec<_>>();
        assert_eq!(xpos, vec![0, 300, 300, 600]);

        let height = out
            .iter()
            .map(|(_, frame)| frame.height())
            .collect::<Vec<_>>();
        // The window that joined the stack splits the column evenly.
        assert_eq!(height, vec![500, 250, 250, 500]);
    }

    /// Every single-column window must fill the full viewport height.
    #[test]
    fn test_layout_singles_get_full_viewport_height() {
        let mut world = World::new();
        let entities = world.spawn_batch(vec![(), (), ()]).collect::<Vec<Entity>>();

        let mut strip = LayoutStrip::default();
        for &e in &entities {
            strip.append(e);
        }

        let get_window_frame = |_| Some(IRect::new(0, 0, 300, 400));
        let out: Vec<_> = strip
            .relative_positions(Size::new(1000, 800), &get_window_frame)
            .collect();

        assert_eq!(out.len(), 3);
        for (_, f) in &out {
            assert_eq!(f.height(), 800, "single window should fill viewport height");
            assert_eq!(f.min.y, 0);
        }
        // x positions: 0, 300, 600
        let xs: Vec<_> = out.iter().map(|(_, f)| f.min.x).collect();
        assert_eq!(xs, vec![0, 300, 600]);
    }

    /// Stacked windows share the viewport height; all use the top window's width.
    #[test]
    fn test_layout_stack_shares_height_and_width() {
        let mut world = World::new();
        let entities = world
            .spawn_batch(vec![(), (), (), ()])
            .collect::<Vec<Entity>>();

        let mut strip = LayoutStrip::default();
        for &e in &entities {
            strip.append(e);
        }
        // Stack e1, e2 onto e0: [Stack(e0, e1, e2), Single(e3)]
        strip.stack(entities[1], Side::West).unwrap();
        strip.stack(entities[2], Side::West).unwrap();

        // Give the master (e0) a distinct width so we can verify children
        // adopt it. Here e0 is 500px while its stacked children are 300px;
        // children must widen to the master's 500, not keep their own width.
        let get_window_frame = |e: Entity| {
            if e == entities[0] {
                Some(IRect::new(0, 0, 500, 200))
            } else if e == entities[1] || e == entities[2] {
                Some(IRect::new(0, 0, 300, 200))
            } else {
                Some(IRect::new(0, 0, 400, 500))
            }
        };

        let out: Vec<_> = strip
            .relative_positions(Size::new(1000, 600), &get_window_frame)
            .collect();
        assert_eq!(out.len(), 4);

        // Every window in the stacked column must adopt the master's width.
        for e in [entities[0], entities[1], entities[2]] {
            let frame = out.iter().find(|(entity, _)| *entity == e).unwrap().1;
            assert_eq!(
                frame.width(),
                500,
                "stacked window must share the master's (top) width"
            );
        }

        // Stacked heights should sum to viewport height.
        let stack_heights: i32 = out
            .iter()
            .filter(|(e, _)| *e != entities[3])
            .map(|(_, f)| f.height())
            .sum();
        assert_eq!(stack_heights, 600, "stack heights must sum to viewport");

        // Stacked y positions should be contiguous from 0.
        let stack_frames: Vec<_> = out
            .iter()
            .filter(|(e, _)| *e != entities[3])
            .map(|(_, f)| *f)
            .collect();
        assert_eq!(stack_frames[0].min.y, 0);
        assert_eq!(stack_frames[0].max.y, stack_frames[1].min.y);
        assert_eq!(stack_frames[1].max.y, stack_frames[2].min.y);
        assert_eq!(stack_frames[2].max.y, 600);

        // e3 (single) gets full viewport height.
        let e3_frame = out.iter().find(|(e, _)| *e == entities[3]).unwrap().1;
        assert_eq!(e3_frame.height(), 600);
    }

    #[test]
    fn test_toggle_tabbed_display_marks_and_unmarks_all_stack_members() {
        let mut world = World::new();
        let entities = world.spawn_batch(vec![(), (), ()]).collect::<Vec<Entity>>();

        let mut strip = LayoutStrip::default();
        for &e in &entities {
            strip.append(e);
        }
        strip.stack(entities[1], Side::West).unwrap();
        strip.stack(entities[2], Side::West).unwrap();

        assert!(entities.iter().all(|&e| !strip.is_tabbed_display(e)));

        let now_tabbed = strip.toggle_tabbed_display(entities[1]);
        assert_eq!(now_tabbed, Some(true));
        assert!(entities.iter().all(|&e| strip.is_tabbed_display(e)));

        let now_tabbed = strip.toggle_tabbed_display(entities[0]);
        assert_eq!(now_tabbed, Some(false));
        assert!(entities.iter().all(|&e| !strip.is_tabbed_display(e)));
    }

    #[test]
    fn test_toggle_tabbed_display_noop_on_single_column() {
        let mut world = World::new();
        let entity = world.spawn_empty().id();

        let mut strip = LayoutStrip::default();
        strip.append(entity);

        assert_eq!(
            strip.toggle_tabbed_display(entity),
            None,
            "toggling a lone Single column must be a no-op, not report 'off'"
        );
        assert!(!strip.is_tabbed_display(entity));
    }

    #[test]
    fn test_tabbed_stack_shares_full_column_frame() {
        let mut world = World::new();
        let entities = world.spawn_batch(vec![(), (), ()]).collect::<Vec<Entity>>();

        let mut strip = LayoutStrip::default();
        for &e in &entities {
            strip.append(e);
        }
        strip.stack(entities[1], Side::West).unwrap();
        strip.stack(entities[2], Side::West).unwrap();
        strip.toggle_tabbed_display(entities[1]);

        let get_window_frame = |_| Some(IRect::new(0, 0, 400, 300));
        let out: Vec<_> = strip
            .relative_positions(Size::new(1000, 700), &get_window_frame)
            .collect();

        assert_eq!(out.len(), 3);
        for (_, frame) in &out {
            assert_eq!(frame.min.y, 0, "every tab must start at the column's top");
            assert_eq!(
                frame.height(),
                700,
                "every tab must fill the full column height"
            );
            assert_eq!(frame.width(), 400);
        }
        // All three must be at the identical x too (same column slot).
        let xs: std::collections::HashSet<_> = out.iter().map(|(_, f)| f.min.x).collect();
        assert_eq!(xs.len(), 1, "every tab must share the same column x");
    }

    #[test]
    fn test_tabbed_stack_untoggle_restores_split_heights() {
        let mut world = World::new();
        let entities = world.spawn_batch(vec![(), (), ()]).collect::<Vec<Entity>>();

        let mut strip = LayoutStrip::default();
        for &e in &entities {
            strip.append(e);
        }
        strip.stack(entities[1], Side::West).unwrap();
        strip.stack(entities[2], Side::West).unwrap();

        let get_window_frame = |_| Some(IRect::new(0, 0, 400, 200));

        strip.toggle_tabbed_display(entities[1]);
        strip.toggle_tabbed_display(entities[1]);

        let out: Vec<_> = strip
            .relative_positions(Size::new(1000, 600), &get_window_frame)
            .collect();
        let heights: Vec<_> = out.iter().map(|(_, f)| f.height()).collect();
        assert_eq!(
            heights.iter().sum::<i32>(),
            600,
            "heights must fill the viewport"
        );
        assert!(
            heights.iter().any(|&h| h != 600),
            "split display must not leave every window at full column height"
        );
    }

    /// Regression: an earlier version of tabbed-display support reordered
    /// the outer `Vec<StackItem>` on every focus change (mirroring how
    /// native-tab `Column::move_to_front` reorders `StackItem::Tabs`), so
    /// `Column::top()` would track the active tab. That broke cycling:
    /// `get_window_in_direction`'s North/South arms walk the stack purely by
    /// stable index, so reordering it out from under them made focus jump
    /// unpredictably instead of advancing. Tabbed-display columns must never
    /// reorder — `Column::top()` intentionally stays whatever the first item
    /// was, and the true "active tab" is tracked only by `FocusedMarker`.
    #[test]
    fn test_toggle_tabbed_display_never_reorders_the_stack() {
        let mut world = World::new();
        let entities = world.spawn_batch(vec![(), (), ()]).collect::<Vec<Entity>>();

        let mut strip = LayoutStrip::default();
        for &e in &entities {
            strip.append(e);
        }
        strip.stack(entities[1], Side::West).unwrap();
        strip.stack(entities[2], Side::West).unwrap();
        strip.toggle_tabbed_display(entities[1]);

        let index = strip.index_of(entities[2]).unwrap();
        let Column::Stack(items) = strip.get(index).unwrap() else {
            panic!("expected a Stack column");
        };
        let order: Vec<_> = items.iter().filter_map(StackItem::top).collect();
        assert_eq!(
            order, entities,
            "toggling tabbed display must not reorder the stack"
        );
    }

    #[test]
    fn test_tab_display_sibling_falls_back_at_ends() {
        let mut world = World::new();
        let entities = world.spawn_batch(vec![(), (), ()]).collect::<Vec<Entity>>();

        let mut strip = LayoutStrip::default();
        for &e in &entities {
            strip.append(e);
        }
        strip.stack(entities[1], Side::West).unwrap();
        strip.stack(entities[2], Side::West).unwrap();
        strip.toggle_tabbed_display(entities[1]);

        assert_eq!(strip.tab_display_sibling(entities[0]), Some(entities[1]));
        assert_eq!(strip.tab_display_sibling(entities[1]), Some(entities[2]));
        // Last item falls back to the previous one instead of wrapping.
        assert_eq!(strip.tab_display_sibling(entities[2]), Some(entities[1]));
    }

    #[test]
    fn test_removing_from_tabbed_stack_collapsing_to_single_clears_membership() {
        let mut world = World::new();
        let entities = world.spawn_batch(vec![(), ()]).collect::<Vec<Entity>>();

        let mut strip = LayoutStrip::default();
        for &e in &entities {
            strip.append(e);
        }
        strip.stack(entities[1], Side::West).unwrap();
        strip.toggle_tabbed_display(entities[1]);
        assert!(strip.is_tabbed_display(entities[0]));

        strip.remove(entities[1]);

        assert!(
            !strip.is_tabbed_display(entities[0]),
            "a lone surviving window can't remain a tabbed display"
        );
        let index = strip.index_of(entities[0]).unwrap();
        assert!(matches!(strip.get(index).unwrap(), Column::Single(_)));
    }

    #[test]
    fn a_column_mate_is_outside_the_native_tab_group() {
        let mut world = World::new();
        let e1 = world.spawn_empty().id();
        let e2 = world.spawn_empty().id();
        let e4 = world.spawn_empty().id();

        let mut strip = LayoutStrip::default();
        strip.append(e1);
        strip.append(e2);
        strip.stack(e2, Side::West).unwrap();
        strip.convert_to_tabs(e1, e4).unwrap();
        // [Stack([Tabs([e4, e1]), Single(e2)])]

        assert_eq!(strip.column_mate(e1), Some(e2));
        assert_eq!(strip.column_mate(e4), Some(e2));
        assert_eq!(strip.column_mate(e2), Some(e4));
    }

    #[test]
    fn only_a_whole_stack_item_leaving_splits_the_column_evenly() {
        let mut world = World::new();
        let e1 = world.spawn_empty().id();
        let e2 = world.spawn_empty().id();
        let e3 = world.spawn_empty().id();
        let e4 = world.spawn_empty().id();

        let mut strip = LayoutStrip::default();
        strip.append(e1);
        strip.append(e2);
        strip.append(e3);
        strip.stack(e2, Side::West).unwrap();
        strip.stack(e3, Side::West).unwrap();
        strip.convert_to_tabs(e1, e4).unwrap();
        // [Stack([Tabs([e4, e1]), Single(e2), Single(e3)])]
        strip.take_even_splits();

        // A closed native tab leaves its item in place.
        strip.remove(e4);
        assert!(strip.even_splits.is_empty());

        // A whole item leaving does not.
        strip.remove(e3);
        assert!(!strip.even_splits.is_empty());
    }

    #[test]
    fn test_tabs_in_stack() {
        let mut world = World::new();
        let e1 = world.spawn_empty().id();
        let e2 = world.spawn_empty().id();
        let e3 = world.spawn_empty().id();
        let e4 = world.spawn_empty().id();

        let mut strip = LayoutStrip::default();
        strip.append(e1);
        strip.append(e2);
        strip.append(e3);

        // [Single(e1), Single(e2), Single(e3)]
        strip.stack(e2, Side::West).unwrap();
        // [Stack([Single(e1), Single(e2)]), Single(e3)]

        // Convert e1 (in stack) to tabs with e4
        strip.convert_to_tabs(e1, e4).unwrap();
        // [Stack([Tabs([e1, e4]), Single(e2)]), Single(e3)]

        assert_eq!(strip.len(), 2);
        match strip.get(0).unwrap() {
            Column::Stack(items) => {
                assert_eq!(items.len(), 2);
                match &items[0] {
                    StackItem::Tabs(tabs) => assert_eq!(tabs, &vec![e4, e1]),
                    StackItem::Single(_) => panic!("Expected Tabs in stack"),
                }
            }
            _ => panic!("Expected Stack"),
        }

        // relative_positions should yield e1, e4 (same frame) and e2
        let get_window_frame = |_| Some(IRect::new(0, 0, 100, 100));
        let out: Vec<_> = strip
            .relative_positions(Size::new(1000, 400), &get_window_frame)
            .collect();

        // We expect e1, e4, e2 from the first column, and e3 from the second.
        assert_eq!(out.len(), 4);

        let e1_frame = out.iter().find(|(e, _)| *e == e1).unwrap().1;
        let e4_frame = out.iter().find(|(e, _)| *e == e4).unwrap().1;
        let e2_frame = out.iter().find(|(e, _)| *e == e2).unwrap().1;

        assert_eq!(e1_frame, e4_frame);
        assert_eq!(e1_frame.max.y, e2_frame.min.y);
    }

    /// Unstacking a window from a stack gives it its own column with full height.
    #[test]
    fn test_layout_unstack_gives_full_height() {
        let mut world = World::new();
        let entities = world.spawn_batch(vec![(), (), ()]).collect::<Vec<Entity>>();

        let mut strip = LayoutStrip::default();
        for &e in &entities {
            strip.append(e);
        }
        // [Stack(e0, e1), Single(e2)]
        strip.stack(entities[1], Side::West).unwrap();

        let get_window_frame = |_| Some(IRect::new(0, 0, 300, 250));

        // Before unstack: e0 and e1 share 500px height.
        let out: Vec<_> = strip
            .relative_positions(Size::new(1000, 500), &get_window_frame)
            .collect();
        let e1_height = out
            .iter()
            .find(|(e, _)| *e == entities[1])
            .unwrap()
            .1
            .height();
        assert!(e1_height < 500, "stacked e1 should not have full height");

        // Unstack e1: [Single(e0), Single(e1), Single(e2)]
        strip.unstack(entities[1], Side::East).unwrap();
        assert_eq!(strip.len(), 3);

        let out: Vec<_> = strip
            .relative_positions(Size::new(1000, 500), &get_window_frame)
            .collect();
        for (_, f) in &out {
            assert_eq!(
                f.height(),
                500,
                "after unstack every single column gets full viewport height"
            );
        }
    }

    /// Re-stacking after unstack restores shared height distribution.
    #[test]
    fn test_layout_restack_restores_shared_heights() {
        let mut world = World::new();
        let entities = world.spawn_batch(vec![(), ()]).collect::<Vec<Entity>>();

        let mut strip = LayoutStrip::default();
        strip.append(entities[0]);
        strip.append(entities[1]);

        let get_window_frame = |_| Some(IRect::new(0, 0, 300, 250));

        // Stack: [Stack(e0, e1)]
        strip.stack(entities[1], Side::West).unwrap();
        let out: Vec<_> = strip
            .relative_positions(Size::new(1000, 500), &get_window_frame)
            .collect();
        let heights: Vec<_> = out.iter().map(|(_, f)| f.height()).collect();
        assert_eq!(heights.iter().sum::<i32>(), 500);
        assert_eq!(heights.len(), 2);

        // Unstack: [Single(e0), Single(e1)]
        strip.unstack(entities[1], Side::East).unwrap();
        let out: Vec<_> = strip
            .relative_positions(Size::new(1000, 500), &get_window_frame)
            .collect();
        for (_, f) in &out {
            assert_eq!(f.height(), 500);
        }

        // Re-stack: [Stack(e0, e1)] — e1 stacks onto left neighbor e0
        strip.stack(entities[1], Side::West).unwrap();
        let out: Vec<_> = strip
            .relative_positions(Size::new(1000, 500), &get_window_frame)
            .collect();
        let heights: Vec<_> = out.iter().map(|(_, f)| f.height()).collect();
        assert_eq!(heights.iter().sum::<i32>(), 500);
        assert_eq!(heights.len(), 2);
    }

    /// When window frames include padding (logical frame is wider than the visual
    /// window), columns must be placed edge-to-edge using the full logical width.
    /// This ensures the visual gap between windows equals the sum of their padding.
    #[test]
    fn test_column_positions_with_padded_frames() {
        let mut world = World::new();
        let entities = world.spawn_batch(vec![(), (), ()]).collect::<Vec<Entity>>();

        let mut strip = LayoutStrip::default();
        for &e in &entities {
            strip.append(e);
        }

        // Simulate windows with padding=8: logical width = OS_width + 2*8.
        // Window 0: OS width 284, logical width 300
        // Window 1: OS width 384, logical width 400
        // Window 2: OS width 484, logical width 500
        let padded_frames = [
            IRect::new(0, 0, 300, 600), // logical frame with padding included
            IRect::new(0, 0, 400, 600),
            IRect::new(0, 0, 500, 600),
        ];

        let get_window_frame = |e: Entity| {
            if e == entities[0] {
                Some(padded_frames[0])
            } else if e == entities[1] {
                Some(padded_frames[1])
            } else {
                Some(padded_frames[2])
            }
        };

        let out: Vec<_> = strip
            .relative_positions(Size::new(1000, 600), &get_window_frame)
            .collect();
        assert_eq!(out.len(), 3);

        // Columns must be edge-to-edge: each column starts where the previous ends.
        let xs: Vec<_> = out.iter().map(|(_, f)| f.min.x).collect();
        assert_eq!(
            xs,
            vec![0, 300, 700],
            "columns must be edge-to-edge using logical widths"
        );

        // Right edge of each window must equal left edge of the next.
        for i in 0..out.len() - 1 {
            assert_eq!(
                out[i].1.max.x,
                out[i + 1].1.min.x,
                "window {} right edge must equal window {} left edge",
                i,
                i + 1
            );
        }
    }

    /// Frames with no padding (padding=0) should still produce edge-to-edge layout.
    #[test]
    fn test_column_positions_no_padding() {
        let mut world = World::new();
        let entities = world.spawn_batch(vec![(), (), ()]).collect::<Vec<Entity>>();

        let mut strip = LayoutStrip::default();
        for &e in &entities {
            strip.append(e);
        }

        let get_window_frame = |_| Some(IRect::new(0, 0, 300, 600));

        let out: Vec<_> = strip
            .relative_positions(Size::new(1000, 600), &get_window_frame)
            .collect();
        let xs: Vec<_> = out.iter().map(|(_, f)| f.min.x).collect();
        assert_eq!(xs, vec![0, 300, 600]);

        // No gaps or overlaps.
        for i in 0..out.len() - 1 {
            assert_eq!(out[i].1.max.x, out[i + 1].1.min.x);
        }
    }

    #[test]
    fn test_convert_to_tabs() {
        let mut world = World::new();
        let e1 = world.spawn_empty().id();
        let e2 = world.spawn_empty().id();
        let e3 = world.spawn_empty().id();

        let mut strip = LayoutStrip::default();
        strip.append(e1);
        strip.append(e3);

        // Convert e1 to a tab group with follower e2
        strip.convert_to_tabs(e1, e2).unwrap();

        assert_eq!(strip.len(), 2);
        match strip.get(0).unwrap() {
            Column::Tabs(tabs) => {
                assert_eq!(tabs, vec![e2, e1]);
            }
            _ => panic!("Expected Tabs column"),
        }

        // Add another tab e4
        let e4 = world.spawn_empty().id();
        strip.convert_to_tabs(e1, e4).unwrap();
        assert_eq!(strip.len(), 2);
        match strip.get(0).unwrap() {
            Column::Tabs(tabs) => {
                assert_eq!(tabs, vec![e4, e2, e1]);
            }
            _ => panic!("Expected Tabs column"),
        }
    }

    #[test]
    fn test_remove_from_tabs() {
        let mut world = World::new();
        let e1 = world.spawn_empty().id();
        let e2 = world.spawn_empty().id();
        let e3 = world.spawn_empty().id();

        let mut strip = LayoutStrip::default();
        strip.append(e1);
        strip.convert_to_tabs(e1, e2).unwrap();
        strip.convert_to_tabs(e1, e3).unwrap();

        assert_eq!(strip.len(), 1);

        // Remove e2 (follower)
        strip.remove(e2);
        assert_eq!(strip.len(), 1);
        match strip.get(0).unwrap() {
            Column::Tabs(tabs) => assert_eq!(tabs, vec![e3, e1]),
            _ => panic!(),
        }

        // Remove e1 (leader)
        strip.remove(e1);
        assert_eq!(strip.len(), 1);
        // Should convert back to Single since only e3 remains
        match strip.get(0).unwrap() {
            Column::Single(id) => assert_eq!(id, e3),
            _ => panic!("Expected Single column after removing all but one tab"),
        }
    }

    #[test]
    fn test_tab_group_returns_all_siblings() {
        let mut world = World::new();
        let e1 = world.spawn_empty().id();
        let e2 = world.spawn_empty().id();
        let e3 = world.spawn_empty().id();

        let mut strip = LayoutStrip::default();
        strip.append(e1);
        strip.convert_to_tabs(e1, e2).unwrap();
        strip.append(e3);

        assert_eq!(strip.tab_group(e1), Some(vec![e2, e1]));
        assert_eq!(strip.tab_group(e2), Some(vec![e2, e1]));
        assert_eq!(strip.tab_group(e3), None);
    }

    #[test]
    fn test_append_tab_group_merges_existing_members_without_duplicate_columns() {
        let mut world = World::new();
        let e1 = world.spawn_empty().id();
        let e2 = world.spawn_empty().id();
        let e3 = world.spawn_empty().id();

        let mut strip = LayoutStrip::default();
        strip.append(e2);
        strip.append(e3);

        strip.append_tab_group(&[e1, e2]);

        assert_eq!(strip.len(), 2);
        match strip.get(0).unwrap() {
            Column::Tabs(tabs) => assert_eq!(tabs, vec![e1, e2]),
            _ => panic!("Expected merged Tabs column"),
        }
        assert_eq!(strip.index_of(e1).unwrap(), 0);
        assert_eq!(strip.index_of(e2).unwrap(), 0);
        assert_eq!(strip.index_of(e3).unwrap(), 1);
        assert_eq!(strip.all_windows(), vec![e1, e2, e3]);
    }

    #[test]
    fn test_tab_relative_positions_use_stable_slot_representative() {
        let mut world = World::new();
        let e1 = world.spawn_empty().id();
        let e2 = world.spawn_empty().id();

        let mut strip = LayoutStrip::default();
        strip.append(e1);
        strip.convert_to_tabs(e1, e2).unwrap();
        strip
            .get_column_mut(0)
            .expect("tab column")
            .move_to_front(e2);

        let get_window_frame = |entity| {
            if entity == e1 {
                Some(IRect::new(0, 0, 300, 600))
            } else {
                Some(IRect::new(900, 0, 1200, 400))
            }
        };

        let out = strip
            .relative_positions(Size::new(1000, 600), &get_window_frame)
            .collect::<Vec<_>>();

        assert_eq!(out.len(), 2);
        assert!(
            out.iter()
                .all(|(_, frame)| *frame == IRect::new(0, 0, 300, 600))
        );
    }

    #[test]
    fn test_overlapping_frame_strategy_simulation() {
        let mut world = World::new();
        let e1 = world.spawn_empty().id();
        let e2 = world.spawn_empty().id();

        let mut strip = LayoutStrip::default();
        strip.append(e1);

        // Simulate detection logic from spawn_window_trigger
        let leader_match = Some(e1); // Mocked match from frame comparison

        if let Some(leader) = leader_match {
            strip.convert_to_tabs(leader, e2).unwrap();
        } else {
            strip.append(e2);
        }

        assert_eq!(strip.len(), 1);
        match strip.get(0).unwrap() {
            Column::Tabs(tabs) => assert_eq!(tabs, vec![e2, e1]),
            _ => panic!(),
        }
    }

    // Mirrors the real `detect_tabbed_windows` flow: spawn_window_trigger
    // appends the new window to the strip first, and only then does the
    // tab detector merge it into the leader's column. Before the fix, the
    // follower was left in both columns, and right_neighbour from the
    // duplicated entity would self-loop because index_of returned the Tabs
    // column index, while the column at the next index was the orphaned
    // Single(follower).
    #[test]
    fn test_convert_to_tabs_removes_pre_existing_follower_column() {
        let mut world = World::new();
        let leader = world.spawn_empty().id();
        let follower = world.spawn_empty().id();

        let mut strip = LayoutStrip::default();
        strip.append(leader);
        strip.append(follower);

        strip.convert_to_tabs(leader, follower).unwrap();

        assert_eq!(
            strip.len(),
            1,
            "follower must not remain in its own column after being tabbed onto leader",
        );
        match strip.get(0).unwrap() {
            Column::Tabs(tabs) => assert_eq!(tabs, vec![follower, leader]),
            other => panic!("expected Tabs column, got {other:?}"),
        }
    }

    #[test]
    fn test_convert_to_tabs_no_self_loop_on_neighbour() {
        let mut world = World::new();
        let a = world.spawn_empty().id();
        let leader = world.spawn_empty().id();
        let follower = world.spawn_empty().id();
        let b = world.spawn_empty().id();

        let mut strip = LayoutStrip::default();
        strip.append(a);
        strip.append(leader);
        strip.append(follower);
        strip.append(b);

        strip.convert_to_tabs(leader, follower).unwrap();

        // Both leader-as-focus and follower-as-focus must navigate to `b`
        // east, not back onto themselves.
        assert_eq!(strip.right_neighbour(leader), Some(b));
        assert_eq!(strip.right_neighbour(follower), Some(b));
        assert_eq!(strip.left_neighbour(leader), Some(a));
        assert_eq!(strip.left_neighbour(follower), Some(a));
    }

    #[test]
    fn test_convert_to_tabs_handles_follower_left_of_leader() {
        let mut world = World::new();
        let follower = world.spawn_empty().id();
        let leader = world.spawn_empty().id();
        let b = world.spawn_empty().id();

        let mut strip = LayoutStrip::default();
        strip.append(follower);
        strip.append(leader);
        strip.append(b);

        strip.convert_to_tabs(leader, follower).unwrap();

        assert_eq!(strip.len(), 2);
        match strip.get(0).unwrap() {
            Column::Tabs(tabs) => assert_eq!(tabs, vec![follower, leader]),
            other => panic!("expected Tabs column, got {other:?}"),
        }
        assert_eq!(strip.right_neighbour(leader), Some(b));
        assert_eq!(strip.right_neighbour(follower), Some(b));
    }

    #[test]
    fn test_resolve_column_skips_stale_members() {
        let mut world = World::new();
        let stack_stale = world.spawn_empty().id();
        let stack_live = world.spawn_empty().id();
        let native_stale = world.spawn_empty().id();
        let native_live = world.spawn_empty().id();
        let single_stale = world.spawn_empty().id();

        let mut strip = LayoutStrip::default();
        strip.append(stack_stale);
        strip.append(stack_live);
        strip.stack(stack_live, Side::West).unwrap();
        strip.append_tab_group(&[native_stale, native_live]);
        strip.append(single_stale);

        let columns: Vec<_> = strip.columns().collect();

        // Plain stack: falls back to a lower member when `top()` is stale.
        let resolved =
            LayoutStrip::resolve_column(columns[0], |entity| (entity == stack_live).then_some(250));
        assert_eq!(resolved, Some(250));

        // Native tab group: falls back to a surviving tab when `top()` is stale.
        let resolved = LayoutStrip::resolve_column(columns[1], |entity| {
            (entity == native_live).then_some(300)
        });
        assert_eq!(resolved, Some(300));

        // Single stale column: resolves to None so callers skip it.
        assert_eq!(
            LayoutStrip::resolve_column(columns[2], |_| Option::<i32>::None),
            None
        );
    }

    #[test]
    fn test_shift_origin_after_left_removal() {
        // Enough off-screen left strip: shifts by the full removed width.
        assert_eq!(shift_origin_after_left_removal(-800, 500, 0, true), -300);
        // Partial off-screen left strip in edge-invariant mode: clamps at viewport min x.
        assert_eq!(shift_origin_after_left_removal(-200, 500, 0, true), 0);
        // Leftmost column closed when clamped: stays pinned at viewport min x.
        assert_eq!(shift_origin_after_left_removal(0, 500, 0, true), 0);
        // Strip already scrolled past viewport min x (e.g. continuous swipe): neither snaps left nor widens the gap.
        assert_eq!(shift_origin_after_left_removal(150, 500, 0, true), 150);
        // Unclamped (auto_center or ManualStripOffset): preserves exact screen x.
        assert_eq!(shift_origin_after_left_removal(-238, 500, 0, false), 262);
        // Secondary displays with non-zero viewport origins clamp to their own min x.
        assert_eq!(shift_origin_after_left_removal(1600, 500, 1920, true), 1920);
        assert_eq!(
            shift_origin_after_left_removal(-2420, 500, -1920, true),
            -1920
        );
    }

    #[test]
    #[expect(
        clippy::too_many_lines,
        reason = "sequential state-machine or test logic kept cohesive in one function"
    )]
    fn test_compensate_left_removal_preserves_and_retargets_settle_ease() {
        let config: Config = (
            crate::config::MainOptions {
                auto_center: Some(false),
                animation_speed: Some(14.0),
                ..Default::default()
            },
            vec![],
        )
            .into();

        // Case 1: unclamped translation shifts `from` and `settle` identically,
        // preserving `elapsed`, `start`, and `flick` untouched.
        let mut pos = Position(Origin::new(-900, 0));
        let mut scrolling = Scrolling {
            velocity: 0.0,
            position: -900.0,
            is_user_swiping: false,
            last_event: Duration::ZERO,
            moved_at: Duration::ZERO,
            input: crate::ecs::ScrollInput::Gesture,
            anchor: -800.0,
            settle: Some(-1100.0),
            ease: Some(crate::ecs::SettleEase {
                from: -800.0,
                start: 0.1,
                elapsed: 0.04,
                animation_speed: 14.0,
                flick: Some(-1200.0),
            }),
            detent: None,
            origin: -800.0,
            landing_focus: None,
            focus_at_start: None,
            start: None,
            fingers_down: false,
            lifted_at: None,
            caught: None,
            slope: 1.0,
            excess: None,
        };
        compensate_left_removal(
            400,
            true,
            &mut pos,
            None,
            Some(&mut scrolling),
            false,
            0,
            &config,
        );
        let ease = scrolling.ease.expect("unclamped ease must be preserved");
        assert_eq!(ease.from, -400.0);
        assert_eq!(ease.elapsed, 0.04);
        assert_eq!(ease.flick, Some(-1200.0));
        assert_eq!(scrolling.settle, Some(-700.0));

        // Case 2: clamping changes the remaining distance (`position` clamps at 0
        // while `settle` shifts freely), so the ease retargets from the shifted
        // position carrying the in-flight velocity rather than starting from rest.
        let mut pos = Position(Origin::new(-100, 0));
        let mut scrolling = Scrolling {
            position: -100.0,
            settle: Some(-600.0),
            ease: Some(crate::ecs::SettleEase {
                from: -50.0,
                start: 0.0,
                elapsed: 0.05,
                animation_speed: 14.0,
                flick: None,
            }),
            ..scrolling
        };
        compensate_left_removal(
            400,
            true,
            &mut pos,
            None,
            Some(&mut scrolling),
            false,
            0,
            &config,
        );
        let ease = scrolling.ease.expect("clamped ease must retarget");
        assert_eq!(scrolling.position, 0.0);
        assert_eq!(scrolling.settle, Some(-200.0));
        assert_eq!(ease.from, 0.0);
        assert_eq!(ease.elapsed, 0.0);
        assert!(
            ease.start > 0.0,
            "retargeted ease must carry positive curve entry for in-flight velocity, got {}",
            ease.start
        );

        // Case 3: clamping puts both current position and settle target at the
        // same edge (zero remaining distance), so the ease finishes immediately
        // on the next settle pass rather than delaying landing_focus for ~237 ms.
        let mut pos = Position(Origin::new(-100, 0));
        let mut scrolling = Scrolling {
            position: -100.0,
            settle: Some(-200.0),
            ease: Some(crate::ecs::SettleEase {
                from: -50.0,
                start: 0.0,
                elapsed: 0.02,
                animation_speed: 14.0,
                flick: None,
            }),
            ..scrolling
        };
        compensate_left_removal(
            400,
            true,
            &mut pos,
            None,
            Some(&mut scrolling),
            false,
            0,
            &config,
        );
        let ease = scrolling.ease.expect("zero-distance settle marks finished");
        assert_eq!(scrolling.position, 0.0);
        assert_eq!(scrolling.settle, Some(0.0));
        assert_eq!(ease.start, 1.0);
        assert_eq!(ease.flick, None);
    }

    #[test]
    fn binpack_heights_distributes_remainder_and_handles_count_zero() {
        assert_eq!(
            binpack_heights(&[600, 600, 600], MIN_WINDOW_HEIGHT, 800),
            Some(vec![267, 267, 266])
        );
        assert_eq!(
            binpack_heights(&[800, 800, 800], MIN_WINDOW_HEIGHT, 800),
            Some(vec![267, 267, 266])
        );
        assert_eq!(
            binpack_heights(&[100, 600, 600, 600], MIN_WINDOW_HEIGHT, 800),
            Some(vec![100, 234, 233, 233])
        );
        assert_eq!(binpack_heights(&[400, 400, 400, 400], 100, 390), None);
        assert_eq!(binpack_heights(&[350, 350], MIN_WINDOW_HEIGHT, 350), None);
        assert_eq!(binpack_heights(&[], MIN_WINDOW_HEIGHT, 800), Some(vec![]));
    }

    #[test]
    fn short_non_overflowing_stack_with_capped_window_keeps_all_windows() {
        let (_world, mut strip, e) = strip_of(2);
        strip.stack(e[1], Side::West).unwrap();
        strip.take_even_splits();

        let frame = |entity| {
            let h = if entity == e[0] { 100 } else { 350 };
            Some(IRect::new(0, 0, 400, h))
        };
        let min_h = |entity| (entity == e[0]).then_some(100);
        let max_h = |entity| (entity == e[0]).then_some(100);

        let frames = strip.relative_positions_with_minimums(
            Size::new(1000, 350),
            &frame,
            &min_h,
            &max_h,
            &|_| FALLBACK_TOP_BAR_HEIGHT,
            &|_| WidthLimits::default(),
            &|_| false,
        );
        let heights: Vec<_> = frames.iter().map(|(_, f)| f.height()).collect();
        assert_eq!(heights, vec![100, 250]);
    }

    fn assert_positions_match_frames(
        strip: &LayoutStrip,
        widths: &std::collections::HashMap<Entity, i32>,
        limits: &std::collections::HashMap<Entity, WidthLimits>,
        expected_positions: &[i32],
    ) -> std::collections::HashMap<Entity, IRect> {
        let get_frame = |entity| widths.get(&entity).map(|&w| IRect::new(0, 0, w, 600));
        let get_limits = |entity| limits.get(&entity).copied().unwrap_or_default();
        let positions: Vec<_> = strip
            .column_positions_with_limits(&get_frame, 1200, get_limits, |_| false)
            .map(|(_, x)| x)
            .collect();
        assert_eq!(positions, expected_positions);
        strip
            .relative_positions_with_minimums(
                Size::new(1200, 800),
                &get_frame,
                &|_| None,
                &|_| None,
                &|_| FALLBACK_TOP_BAR_HEIGHT,
                &get_limits,
                &|_| false,
            )
            .into_iter()
            .collect()
    }

    #[test]
    fn column_positions_and_relative_positions_match_across_width_limits() {
        let (_world, mut strip, e) = strip_of(3);
        strip.stack(e[1], Side::West).unwrap();
        let base_widths = std::collections::HashMap::from([(e[0], 350), (e[1], 650), (e[2], 400)]);

        // Wider uncapped under narrower uncapped -> master width (350).
        let frames = assert_positions_match_frames(
            &strip,
            &base_widths,
            &std::collections::HashMap::new(),
            &[0, 350],
        );
        assert_eq!(
            (
                frames[&e[0]].max.x,
                frames[&e[1]].max.x,
                frames[&e[2]].min.x
            ),
            (350, 350, 350)
        );

        // Max-capped narrow top above uncapped wide sibling -> next column at 512.
        let capped_widths =
            std::collections::HashMap::from([(e[0], 300), (e[1], 512), (e[2], 400)]);
        let capped_limits = std::collections::HashMap::from([(
            e[0],
            WidthLimits {
                min: None,
                max: Some(300),
            },
        )]);
        let frames =
            assert_positions_match_frames(&strip, &capped_widths, &capped_limits, &[0, 512]);
        assert_eq!(
            (
                frames[&e[0]].max.x,
                frames[&e[1]].max.x,
                frames[&e[2]].min.x
            ),
            (300, 512, 512)
        );

        // Min-width widening in Stack -> both widened to 500, next column at 500.
        let min_limits = std::collections::HashMap::from([(
            e[1],
            WidthLimits {
                min: Some(500),
                max: None,
            },
        )]);
        let frames = assert_positions_match_frames(&strip, &base_widths, &min_limits, &[0, 500]);
        assert_eq!(
            (
                frames[&e[0]].max.x,
                frames[&e[1]].max.x,
                frames[&e[2]].min.x
            ),
            (500, 500, 500)
        );

        // All-capped stack -> column advances by widest capped member (350).
        let all_capped_widths =
            std::collections::HashMap::from([(e[0], 500), (e[1], 500), (e[2], 400)]);
        let all_capped_limits = std::collections::HashMap::from([
            (
                e[0],
                WidthLimits {
                    min: None,
                    max: Some(300),
                },
            ),
            (
                e[1],
                WidthLimits {
                    min: None,
                    max: Some(350),
                },
            ),
        ]);
        let frames = assert_positions_match_frames(
            &strip,
            &all_capped_widths,
            &all_capped_limits,
            &[0, 350],
        );
        assert_eq!(
            (
                frames[&e[0]].max.x,
                frames[&e[1]].max.x,
                frames[&e[2]].min.x
            ),
            (300, 350, 350)
        );
    }

    #[test]
    fn single_column_positions_match_relative_positions_across_width_limits() {
        let (_world2, single_strip, s) = strip_of(2);
        let frames = assert_positions_match_frames(
            &single_strip,
            &std::collections::HashMap::from([(s[0], 300), (s[1], 400)]),
            &std::collections::HashMap::from([(
                s[0],
                WidthLimits {
                    min: Some(400),
                    max: None,
                },
            )]),
            &[0, 400],
        );
        assert_eq!((frames[&s[0]].max.x, frames[&s[1]].min.x), (400, 400));

        let frames = assert_positions_match_frames(
            &single_strip,
            &std::collections::HashMap::from([(s[0], 500), (s[1], 400)]),
            &std::collections::HashMap::from([(
                s[0],
                WidthLimits {
                    min: None,
                    max: Some(300),
                },
            )]),
            &[0, 300],
        );
        assert_eq!((frames[&s[0]].max.x, frames[&s[1]].min.x), (300, 300));
    }

    #[test]
    fn stack_with_missing_top_frame_aligns_rows_and_column_width() {
        const DISPLAY_WIDTH: i32 = 1024;
        const DISPLAY_HEIGHT: i32 = 768;

        let mut world = World::new();
        let s: Vec<Entity> = (0..4).map(|_| world.spawn_empty().id()).collect();
        // Build stack [s[0], s[1], s[2]] in column 0 followed by s[3] in column 1.
        let mut ordered = LayoutStrip::new(0, 0);
        ordered.insert_at(0, s[0]);
        ordered.insert_at(1, s[1]);
        ordered.stack(s[1], Side::West).unwrap();
        ordered.insert_at(1, s[2]);
        ordered.stack(s[2], Side::West).unwrap();
        ordered.insert_at(1, s[3]);

        // s[0] has no frame yet (None) with a 700px minimum (Sol R2 S3), s[1] is capped at 300,
        // s[2] is 512 uncapped, s[3] is 400.
        let widths = std::collections::HashMap::from([(s[1], 300), (s[2], 512), (s[3], 400)]);
        let limits = std::collections::HashMap::from([
            (
                s[0],
                WidthLimits {
                    min: Some(700),
                    max: None,
                },
            ),
            (
                s[1],
                WidthLimits {
                    min: None,
                    max: Some(300),
                },
            ),
        ]);
        let get_frame = |e: Entity| {
            widths
                .get(&e)
                .map(|w| IRect::new(0, 0, *w, DISPLAY_HEIGHT / 3))
        };
        let get_limits = |e: Entity| limits.get(&e).copied().unwrap_or_default();

        let frames: std::collections::HashMap<Entity, IRect> = ordered
            .relative_positions_with_minimums(
                IVec2::new(DISPLAY_WIDTH, DISPLAY_HEIGHT),
                &get_frame,
                &|_| None,
                &|_| None,
                &|_| 30,
                &get_limits,
                &|_| false,
            )
            .into_iter()
            .collect();
        let positions: Vec<(i32, i32)> = ordered
            .column_positions_with_limits(&get_frame, DISPLAY_WIDTH, get_limits, |_| false)
            .map(|(col, x)| {
                (
                    x,
                    col.effective_width(DISPLAY_WIDTH, &get_frame, &get_limits, &|_| false)
                        .unwrap(),
                )
            })
            .collect();

        assert!(frames.contains_key(&s[1]));
        assert!(
            frames.contains_key(&s[2]),
            "third window with frame must still be placed"
        );
        assert_eq!(frames[&s[1]].width(), 300);
        assert_eq!(frames[&s[2]].width(), 512);
        assert_eq!(positions, vec![(0, 512), (512, 400)]);
        assert_eq!(frames[&s[3]].min.x, 512);
    }

    #[test]
    fn layout_clamps_non_oversized_columns_to_viewport_before_minimums() {
        const VIEWPORT_W: i32 = 1914;
        const VIEWPORT_H: i32 = 1044;

        let mut world = World::new();
        let e: Vec<Entity> = (0..6).map(|_| world.spawn_empty().id()).collect();

        // col 0: Single(e[0]) oversized (2042) -> clamps to 1914
        // col 1: Stack([e[1], e[2]]) oversized (2042) -> clamps to 1914
        // col 2: Single(e[3]) oversized with WidthLimits.min = 2000 -> widens to 2000
        // col 3: Single(e[4]) oversized with allow_oversized = true -> stays 2400
        // col 4: Fullscreen(e[5]) at 2048 -> stays 2048 (native fullscreen)
        let mut strip = LayoutStrip::new(0, 0);
        strip.append(e[0]);
        strip.append(e[1]);
        strip.append(e[2]);
        strip.stack(e[2], Side::West).unwrap();
        strip.append(e[3]);
        strip.append(e[4]);
        strip.append(e[5]);
        *strip.get_column_mut(4).unwrap() = Column::Fullscreen(e[5]);

        let widths = std::collections::HashMap::from([
            (e[0], 2042),
            (e[1], 2042),
            (e[2], 2042),
            (e[3], 2000),
            (e[4], 2400),
            (e[5], 2048),
        ]);
        let limits = std::collections::HashMap::from([(
            e[3],
            WidthLimits {
                min: Some(2000),
                max: None,
            },
        )]);
        let get_frame = |entity: Entity| {
            widths
                .get(&entity)
                .map(|w| IRect::new(0, 0, *w, VIEWPORT_H / 2))
        };
        let get_limits = |entity: Entity| limits.get(&entity).copied().unwrap_or_default();
        let allow_oversized = |entity: Entity| entity == e[4];

        let frames: std::collections::HashMap<Entity, IRect> = strip
            .relative_positions_with_minimums(
                Size::new(VIEWPORT_W, VIEWPORT_H),
                &get_frame,
                &|_| None,
                &|_| None,
                &|_| FALLBACK_TOP_BAR_HEIGHT,
                &get_limits,
                &allow_oversized,
            )
            .into_iter()
            .collect();
        let col_widths: Vec<i32> = strip
            .columns()
            .map(|col| {
                col.effective_width(VIEWPORT_W, &get_frame, &get_limits, &allow_oversized)
                    .unwrap()
            })
            .collect();

        assert_eq!(frames[&e[0]].width(), VIEWPORT_W);
        assert_eq!(frames[&e[1]].width(), VIEWPORT_W);
        assert_eq!(frames[&e[2]].width(), VIEWPORT_W);
        assert_eq!(frames[&e[3]].width(), 2000);
        assert_eq!(frames[&e[4]].width(), 2400);
        assert_eq!(frames[&e[5]].width(), 2048);
        assert_eq!(col_widths, vec![VIEWPORT_W, VIEWPORT_W, 2000, 2400, 2048]);
    }

    #[test]
    fn contradictory_min_exceeding_max_height_respects_maximum() {
        // Both the single-window fast path and the stacked path must cap
        // contradictory MinimumHeight > MaximumHeight at MaximumHeight,
        // and ignore non-positive MaximumHeight.
        let (_world, single_strip, single_e) = strip_of(2);
        let frame = |_| Some(IRect::new(0, 0, 400, 400));
        let single_min = |entity| (entity == single_e[0]).then_some(350);
        let single_max = |entity| {
            if entity == single_e[0] {
                Some(150)
            } else {
                Some(0)
            }
        };
        let single_frames: std::collections::HashMap<Entity, IRect> = single_strip
            .relative_positions_with_minimums(
                Size::new(1000, 800),
                &frame,
                &single_min,
                &single_max,
                &|_| FALLBACK_TOP_BAR_HEIGHT,
                &|_| WidthLimits::default(),
                &|_| false,
            )
            .into_iter()
            .collect();
        assert_eq!(single_frames[&single_e[0]].height(), 150);
        assert_eq!(single_frames[&single_e[1]].height(), 800);

        let (_world, mut strip, e) = strip_of(2);
        strip.stack(e[1], Side::West).unwrap();
        // Window 0 reports contradictory MinimumHeight(350) > MaximumHeight(150).
        let min_h = |entity| (entity == e[0]).then_some(350);
        let max_h = |entity| (entity == e[0]).then_some(150);

        let frames: std::collections::HashMap<Entity, IRect> = strip
            .relative_positions_with_minimums(
                Size::new(1000, 800),
                &frame,
                &min_h,
                &max_h,
                &|_| FALLBACK_TOP_BAR_HEIGHT,
                &|_| WidthLimits::default(),
                &|_| false,
            )
            .into_iter()
            .collect();
        assert_eq!(frames[&e[0]].height(), 150);
        assert_eq!(frames[&e[1]].height(), 650);
        assert_eq!(frames[&e[0]].max.y, frames[&e[1]].min.y);
    }

    #[test]
    fn binpack_heights_rejects_non_positive_inputs() {
        assert_eq!(binpack_heights(&[-50, 500], MIN_WINDOW_HEIGHT, 800), None);
        assert_eq!(binpack_heights(&[0, 500], MIN_WINDOW_HEIGHT, 800), None);
        assert_eq!(binpack_heights(&[300, 300], MIN_WINDOW_HEIGHT, 0), None);
        assert_eq!(binpack_heights(&[300, 300], 0, 800), None);
        assert_eq!(binpack_heights(&[], MIN_WINDOW_HEIGHT, 800), Some(vec![]));
    }

    #[expect(
        clippy::too_many_lines,
        reason = "randomized stack height constraint property test"
    )]
    #[test]
    fn prop_constrained_stack_height_invariants() {
        let multiplier = std::env::var("PANERU_PROP_MULTIPLIER")
            .ok()
            .and_then(|raw| raw.parse::<u64>().ok())
            .map_or(1, |value| value.clamp(1, 100));
        let mut state: u64 = 0x4249_4E50_4143;
        let next_u64 = |state: &mut u64| {
            *state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
            let mut z = *state;
            z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
            z ^ (z >> 31)
        };
        let range_i32 = |state: &mut u64, lo: i32, hi: i32| {
            let span = u64::try_from(i64::from(hi) - i64::from(lo) + 1).unwrap();
            lo + i32::try_from(next_u64(state) % span).unwrap()
        };

        for seed in 0..(200 * multiplier) {
            let count = usize::try_from(1 + (next_u64(&mut state) % 7)).unwrap();
            let total_height = range_i32(&mut state, 150, 2200);
            let raw_heights: Vec<i32> = (0..count)
                .map(|_| range_i32(&mut state, -20, 1400))
                .collect();
            let min_height = range_i32(&mut state, 0, 300);

            if let Some(packed) = binpack_heights(&raw_heights, min_height, total_height) {
                assert_eq!(packed.len(), count, "seed={seed}: packed length mismatch");
                assert_eq!(
                    packed.iter().sum::<i32>(),
                    total_height,
                    "seed={seed}: binpack_heights sum must equal total_height"
                );
                for &h in &packed {
                    assert!(
                        h > 0,
                        "seed={seed}: binpack_heights produced non-positive height {h}"
                    );
                }
            }

            // Constrained hold_maximum_heights + hold_minimum_heights invariants.
            let maximums: Vec<Option<i32>> = (0..count)
                .map(|_| ((next_u64(&mut state) % 3) == 0).then(|| range_i32(&mut state, 40, 900)))
                .collect();
            let raw_mins: Vec<i32> = (0..count)
                .map(|_| {
                    if (next_u64(&mut state) % 2) == 0 {
                        range_i32(&mut state, 0, 600)
                    } else {
                        0
                    }
                })
                .collect();
            let effective_mins: Vec<i32> = raw_mins
                .iter()
                .zip(&maximums)
                .map(|(&min_v, &max_v)| max_v.map_or(min_v, |m| min_v.min(m)))
                .collect();
            let top_bars: Vec<i32> = (0..count).map(|_| range_i32(&mut state, 24, 96)).collect();

            if effective_mins.iter().sum::<i32>() <= total_height {
                let mut h = even_heights(count, total_height);
                hold_maximum_heights(&mut h, &maximums);
                hold_minimum_heights(&mut h, &effective_mins, 0, total_height);
                for (i, &height) in h.iter().enumerate() {
                    assert!(
                        height >= effective_mins[i],
                        "seed={seed}: window {i} height {height} < effective min {}",
                        effective_mins[i]
                    );
                    if let Some(max_h) = maximums[i] {
                        assert!(
                            height <= max_h,
                            "seed={seed}: window {i} height {height} > max {max_h}"
                        );
                    }
                }
                if maximums.iter().any(Option::is_none) {
                    assert_eq!(
                        h.iter().sum::<i32>(),
                        total_height,
                        "seed={seed}: stack with uncapped window must fill total_height"
                    );
                } else {
                    assert!(
                        h.iter().sum::<i32>() <= total_height,
                        "seed={seed}: all-capped stack must not exceed total_height"
                    );
                }
            }

            // Overlapping rows invariants when floors exceed column height.
            let floors: Vec<i32> = effective_mins
                .iter()
                .zip(&maximums)
                .map(|(&m, &max_v)| {
                    let f = m.max(MIN_WINDOW_HEIGHT);
                    max_v.map_or(f, |cap| f.min(cap))
                })
                .collect();
            let rows = overlapping_rows(total_height, &floors, &top_bars);
            assert_eq!(rows.len(), count);
            for (i, row) in rows.iter().enumerate() {
                assert!(
                    row.height >= floors[i],
                    "seed={seed}: overlapping row {i} height {} < floor {}",
                    row.height,
                    floors[i]
                );
                if i > 0 {
                    assert!(
                        row.y >= rows[i - 1].y + top_bars[i - 1],
                        "seed={seed}: overlapping row {i} covered row {}'s top bar",
                        i - 1
                    );
                }
            }
        }
    }
}
