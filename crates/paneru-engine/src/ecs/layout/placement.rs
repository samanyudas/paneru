use std::cell::RefCell;
use std::time::Duration;

use bevy::app::{App, Plugin, Update};
use bevy::ecs::change_detection::{DetectChanges, DetectChangesMut, Ref};
use bevy::ecs::component::Component;
use bevy::ecs::entity::{Entity, EntityHashMap, EntityHashSet};
use bevy::ecs::hierarchy::ChildOf;
use bevy::ecs::lifecycle::RemovedComponents;
use bevy::ecs::message::MessageReader;
use bevy::ecs::query::{Changed, Has, Or, QueryData, With, Without};
use bevy::ecs::resource::Resource;
use bevy::ecs::schedule::IntoScheduleConfigs as _;
use bevy::ecs::schedule::common_conditions::{not, resource_exists};
use bevy::ecs::system::{
    Commands, EntityCommands, Local, ParamSet, Populated, Query, Res, ResMut, SystemParam,
};
use bevy::math::{IRect, IVec2};
use bevy::time::{Time, Timer, TimerMode};
use tracing::{Level, debug, instrument, trace};

use super::{
    Column, ColumnSizing, ColumnWidthSource, FALLBACK_TOP_BAR_HEIGHT, LayoutStrip,
    StripSizingSource,
};
use crate::config::{Config, StackLayout};
use crate::ecs::drag::DragState;
use crate::ecs::focus::PendingFocusLayout;
use crate::ecs::params::Windows;
use crate::ecs::shared_edge::{EdgeSlice, Hold, PhotoWait, Slide};
use crate::ecs::workspace::{PreviousStripPosition, RestoreFocusMarker, SnapStripMarker};
use crate::ecs::{
    ActiveWorkspaceMarker, Bounds, DockPosition, EnsureVisibleMarker, FocusedMarker, Initializing,
    LayoutPosition, ManualStripOffset, MaximumHeight, MinimumHeight, MouseHeldMarker,
    OversizedWidth, PendingWidthSettlement, PlaceAfterArrival, Position, PresentedOrigin,
    RefitAfterRemoval, RepositionMarker, ReshuffleAroundMarker, ResizeMarker, Scrolling,
    SelectedVirtualMarker, SkipReshuffle, SpawnCommandsExt, TopBarHeight, TopBarRetry, Unmanaged,
    UpdateSet, VerifyWindowSize, ViewportMoved, WidthAnchor, WidthLimits, WidthRun,
};
use crate::events::Event;
use crate::manager::{Display, Margins, Origin, Size, Window, WindowManager};
use crate::types::commands::Side;
use crate::util::round_px;

/// How long to wait before reading a top bar again after Accessibility first
/// failed to read it. Each further failure doubles the wait, up to
/// [`TOP_BAR_RETRY_LIMIT`].
const TOP_BAR_RETRY_FIRST: Duration = Duration::from_secs(1);
const TOP_BAR_RETRY_LIMIT: Duration = Duration::from_secs(30);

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
pub(super) fn strip_destination(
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
    pub(crate) selected: Has<SelectedVirtualMarker>,
    pub(crate) has_previous_position: Has<PreviousStripPosition>,
    pub(crate) has_manual_offset: Has<ManualStripOffset>,
}

/// Every strip with the placement state needed to compensate its origin after
/// removing a column left of focus.
pub(crate) type RemovableStrips<'w, 's> = Query<'w, 's, RemovableStrip, Without<Window>>;

type ReshuffleRequests<'w, 's> = Populated<
    'w,
    's,
    (
        Entity,
        Option<&'static LayoutPosition>,
        Has<RefitAfterRemoval>,
        Option<&'static PlaceAfterArrival>,
        Option<&'static WidthRun>,
        Option<Ref<'static, ResizeMarker>>,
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

/// Parameters describing how a left-of-focus column removal shifts strip state.
#[derive(Clone, Copy)]
pub(crate) struct LeftRemovalShift {
    pub removed_width: i32,
    pub shift_settle: bool,
    pub has_manual_offset: bool,
    pub display_bounds: IRect,
    pub viewport_min_x: i32,
}

/// Shifts an active strip's origin (and any in-flight reposition/scroll state)
/// rightward by `shift.removed_width` so windows at or right of the focused
/// column stay at the same screen `x`. When `shift.shift_settle` is false (a
/// window-landing settle targets a column left of the removed one, so its slot
/// did not move), `scrolling.settle` is kept and the ease retargets from the
/// shifted position.
pub(crate) fn compensate_left_removal(
    shift: LeftRemovalShift,
    position: &mut Position,
    reposition: Option<&mut RepositionMarker>,
    scrolling: Option<&mut Scrolling>,
    config: &Config,
) {
    let clamp_left = !config.auto_center_for(shift.display_bounds) && !shift.has_manual_offset;
    position.0.x = shift_origin_after_left_removal(
        position.0.x,
        shift.removed_width,
        shift.viewport_min_x,
        clamp_left,
    );
    if let Some(reposition) = reposition {
        reposition.0.x = shift_origin_after_left_removal(
            reposition.0.x,
            shift.removed_width,
            shift.viewport_min_x,
            clamp_left,
        );
    }
    if let Some(scrolling) = scrolling {
        let shift_f64 = |x: f64| {
            let shifted = x + f64::from(shift.removed_width);
            if clamp_left {
                shifted.min(f64::from(shift.viewport_min_x).max(x))
            } else {
                shifted
            }
        };
        let old_pos = scrolling.position;
        let old_settle = scrolling.settle;
        scrolling.position = shift_f64(old_pos);
        scrolling.anchor = shift_f64(scrolling.anchor);
        scrolling.origin = shift_f64(scrolling.origin);
        if shift.shift_settle
            && let Some(settle) = &mut scrolling.settle
        {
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
            && let Some((display_bounds, viewport_min_x)) = self
                .child_of
                .and_then(|parent| displays.get(parent.parent()).ok())
                .map(|(display, dock)| {
                    (
                        display.bounds(),
                        display.actual_display_bounds(dock, config).min.x,
                    )
                })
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
                LeftRemovalShift {
                    removed_width,
                    shift_settle,
                    has_manual_offset: self.has_manual_offset,
                    display_bounds,
                    viewport_min_x,
                },
                position,
                self.reposition.as_deref_mut(),
                self.scrolling.as_deref_mut(),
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

pub(super) fn fitting_origin_x(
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
pub(super) fn closing_end_gap_x(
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

pub(super) fn signature_matches(current: &[(Entity, i32)], stored: &[(Entity, i32)]) -> bool {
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
        app.init_resource::<StackLayoutMorphs>();
        app.add_systems(
            Update,
            (
                // Wait for finish_setup before tiling: until then every window
                // sits in the active strip regardless of its real display.
                (
                    refresh_top_bars.run_if(top_bars_need_refresh),
                    layout_sizes_changed,
                    relayout_on_edge_padding_change.run_if(config_initialized_or_changed),
                    relayout_on_stack_layout_change.run_if(config_initialized_or_changed),
                    relayout_on_viewport_move,
                    layout_strip_changed,
                    reshuffle_layout_strip,
                    expose_focused_survivor_after_removal,
                    ensure_visible_in_strip,
                    position_layout_strips,
                    position_layout_windows,
                )
                    .chain()
                    .in_set(UpdateSet::Layout)
                    .run_if(not(resource_exists::<Initializing>)),
            ),
        );
    }
}

#[derive(Component)]
pub(in crate::ecs) struct ExposeFocusedSurvivorAfterRemoval;

type PendingSurvivorExpose<'w, 's> = Populated<
    'w,
    's,
    (
        Entity,
        &'static LayoutStrip,
        Has<ActiveWorkspaceMarker>,
        Has<SelectedVirtualMarker>,
        Has<PreviousStripPosition>,
        Has<Scrolling>,
    ),
    With<ExposeFocusedSurvivorAfterRemoval>,
>;

type FocusedSurvivorQuery<'w, 's> = Query<
    'w,
    's,
    (Entity, Has<PendingFocusLayout>),
    (With<Window>, With<FocusedMarker>, Without<Unmanaged>),
>;

#[derive(SystemParam)]
struct ExposeSurvivorParams<'w, 's> {
    focused: FocusedSurvivorQuery<'w, 's>,
    mouse_held: Query<'w, 's, (), With<MouseHeldMarker>>,
    drag: Option<Res<'w, DragState>>,
    restored: Query<'w, 's, &'static RestoreFocusMarker>,
    skip_reshuffle: Res<'w, SkipReshuffle>,
    strips: StripPlacements<'w, 's>,
    displays: DisplayViewports<'w, 's>,
    windows: Windows<'w, 's>,
    config: Res<'w, Config>,
    window_manager: Res<'w, WindowManager>,
}

fn expose_focused_survivor_after_removal(
    pending: PendingSurvivorExpose,
    params: ExposeSurvivorParams,
    mut commands: Commands,
) {
    for (strip_entity, strip, active, selected, previous_position, scrolling) in pending {
        let survivor = params.focused.single().ok().filter(|(entity, _)| {
            active
                && !previous_position
                && strip.contains(*entity)
                && !params
                    .restored
                    .iter()
                    .any(|marker| marker.entity == *entity)
        });
        if let Some((entity, new_focus)) = survivor {
            if scrolling
                || !params.mouse_held.is_empty()
                || params.drag.as_ref().is_some_and(|drag| {
                    drag.holds_window() || drag.settling_window() == Some(entity)
                })
            {
                continue;
            }
            if !new_focus
                && !params.skip_reshuffle.0
                && column_to_show(
                    strip_entity,
                    &params.strips,
                    &params.displays,
                    &params.windows,
                    &params.config,
                    &params.window_manager,
                )
                .is_some()
            {
                commands.ensure_visible(entity);
            }
        } else if selected && !previous_position {
            if scrolling
                || !params.mouse_held.is_empty()
                || params.drag.as_ref().is_some_and(|drag| drag.holds_window())
            {
                continue;
            }
            if let Some(column) = column_to_show(
                strip_entity,
                &params.strips,
                &params.displays,
                &params.windows,
                &params.config,
                &params.window_manager,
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
pub(super) fn column_to_show(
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

/// Watches for size changes to windows and if they are changed, signals to the layout strip.
#[instrument(level = Level::DEBUG, skip_all)]
pub(in crate::ecs) fn layout_sizes_changed(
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

pub(super) fn strip_has_changed_window(
    strip: &LayoutStrip,
    changed_entities: &EntityHashSet,
) -> bool {
    strip
        .columns
        .iter()
        .any(|column| column_has_changed_window(column, changed_entities))
}

pub(super) fn column_has_changed_window(column: &Column, changed_entities: &EntityHashSet) -> bool {
    column
        .window_iter()
        .any(|entity| changed_entities.contains(&entity))
}

pub(super) fn top_bars_need_refresh(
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
pub(super) fn refresh_top_bars(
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

/// Stacked windows whose height eases smoothly via [`ResizeMarker`] after a
/// `[options].stack_layout` toggle (`Split` <-> `FullHeight`).
///
/// `pending` is populated by [`relayout_on_stack_layout_change`] and consumed
/// by [`layout_strip_changed`] in the same tick. `active` holds windows whose
/// height morph is still in flight so [`LayoutPassSizing`] reads their target
/// height rather than intermediate animated heights, preventing split-row
/// drift across frames and mid-flight reversals.
#[derive(Default, Resource)]
pub(in crate::ecs) struct StackLayoutMorphs {
    pending: EntityHashSet,
    active: EntityHashSet,
}

impl StackLayoutMorphs {
    /// Whether a stack layout change resizes `entity` now.
    pub(in crate::ecs) fn eases(&self, entity: Entity) -> bool {
        self.active.contains(&entity)
    }
}

#[derive(SystemParam)]
pub(in crate::ecs) struct LayoutStripChangedEnv<'w, 's> {
    size_limits: SizeLimits<'w, 's>,
    top_bars: TopBarQueries<'w, 's>,
    displays: DisplayViewports<'w, 's>,
    config: Res<'w, Config>,
    morphs: Option<ResMut<'w, StackLayoutMorphs>>,
}

struct LayoutPassSizing<'a, 'w1, 's1, 'w2, 's2, 'w3, 's3> {
    windows: &'a WindowFrames<'w1, 's1>,
    size_limits: &'a SizeLimits<'w2, 's2>,
    top_bars: &'a TopBarQueries<'w3, 's3>,
    measured: &'a RefCell<MeasuredTopBars>,
    full_height_stacks: bool,
    active_morphs: Option<&'a EntityHashSet>,
}

impl ColumnWidthSource for LayoutPassSizing<'_, '_, '_, '_, '_, '_, '_> {
    fn window_frame(&self, entity: Entity) -> Option<IRect> {
        self.windows
            .get(entity)
            .map(|(position, bounds, _, resize)| {
                // Width changes reserve their final column slot immediately.
                // Stack-layout morphs reserve their target height so mid-flight
                // passes keep even split proportions; other vertical resizes
                // follow the animated height so native windows can grow before
                // their bottom edge moves upward.
                let size = match resize {
                    Some(resize) if self.active_morphs.is_some_and(|set| set.contains(&entity)) => {
                        resize.0
                    }
                    Some(resize) => bounds.0.with_x(resize.0.x),
                    None => bounds.0,
                };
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

    fn full_height_stacks(&self) -> bool {
        self.full_height_stacks
    }
}

#[instrument(level = Level::DEBUG, skip_all)]
pub(in crate::ecs) fn layout_strip_changed(
    mut changed_strips: Populated<(&mut LayoutStrip, &ChildOf), Changed<LayoutStrip>>,
    mut windows: WindowFrames,
    mut env: LayoutStripChangedEnv,
    mut commands: Commands,
) {
    if let Some(morphs) = env.morphs.as_deref_mut() {
        morphs.active.retain(|&entity| {
            windows
                .get(entity)
                .is_ok_and(|(_, _, _, resize)| resize.is_some())
        });
    }
    let measured = RefCell::new(Vec::new());
    let mut changed = Vec::new();
    {
        let sizing = LayoutPassSizing {
            windows: &windows,
            size_limits: &env.size_limits,
            top_bars: &env.top_bars,
            measured: &measured,
            full_height_stacks: env.config.stack_layout() == StackLayout::FullHeight,
            active_morphs: env.morphs.as_deref().map(|morphs| &morphs.active),
        };
        for (mut layout_strip, child_of) in &mut changed_strips {
            if layout_strip.is_fullscreen() {
                continue;
            }
            let Ok((display, dock)) = env.displays.get(child_of.parent()) else {
                continue;
            };
            let viewport = display.actual_display_bounds(dock, &env.config).size();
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
        let morph_pending = env
            .morphs
            .as_deref_mut()
            .is_some_and(|morphs| morphs.pending.remove(&entity));
        if let Ok((_, mut bounds, mut layout_position, resize)) = windows.get_mut(entity) {
            // Marked as changed even at the same place, because a window that
            // came from another strip still sits where that one had it.
            layout_position.0 = frame.min;
            if resize.is_none()
                && env.size_limits.get(entity).is_ok_and(|(_, _, _, o)| o)
                && frame.width() <= viewport_width
            {
                commands.set_oversized_width(entity, false);
            }
            if morph_pending {
                let target = frame.size();
                if bounds.0 != target {
                    if let Ok(mut entity_commands) = commands.get_entity(entity) {
                        entity_commands.try_insert(ResizeMarker(target));
                        if frame.height() < bounds.0.y || frame.width() != bounds.0.x {
                            entity_commands.try_insert(VerifyWindowSize::default());
                        }
                    }
                    if let Some(morphs) = env.morphs.as_deref_mut() {
                        morphs.active.insert(entity);
                    }
                } else if resize.is_some()
                    && let Ok(mut entity_commands) = commands.get_entity(entity)
                {
                    entity_commands.try_remove::<ResizeMarker>();
                    if let Some(morphs) = env.morphs.as_deref_mut() {
                        morphs.active.remove(&entity);
                    }
                }
            } else if resize.is_none() && bounds.0 != frame.size() {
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
    if let Some(morphs) = env.morphs.as_deref_mut() {
        morphs.pending.clear();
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

/// Runs once after `Initializing` clears so `Local` baselines are seeded, then
/// only when [`Config`] changes.
fn config_initialized_or_changed(
    config: Res<Config>,
    initializing: Option<Res<Initializing>>,
    mut seeded: Local<bool>,
) -> bool {
    if initializing.is_some() {
        return false;
    }
    if !*seeded {
        *seeded = true;
        return true;
    }
    config.is_changed()
}

/// Lays every strip out again when the display edge padding changes, as a
/// config reload can do: the viewport, and with it every maximized window,
/// depends on it.
pub(super) fn relayout_on_edge_padding_change(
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

/// Lays every strip with stacks out again when `[options].stack_layout`
/// changes, as a config reload can do. Switching back to `Split` marks each
/// stack for an even split so full-height windows divide the column cleanly.
/// When animations are enabled, each display's shown stacks morph their heights
/// via [`ResizeMarker`] in lockstep with their vertical repositioning.
pub(super) fn relayout_on_stack_layout_change(
    config: Res<Config>,
    mut last: Local<Option<StackLayout>>,
    mut strips: Query<(&mut LayoutStrip, Has<SelectedVirtualMarker>)>,
    mut morphs: ResMut<StackLayoutMorphs>,
) {
    let current = config.stack_layout();
    let Some(previous) = last.replace(current).filter(|old| *old != current) else {
        return;
    };
    let animate = crate::ecs::ease::animates(crate::ecs::ease::duration(&config));
    for (mut strip, shown) in &mut strips {
        if strip.is_fullscreen() || !strip.has_stacks() {
            continue;
        }
        if animate && shown {
            for column in strip.columns() {
                if let Column::Stack(items) = column
                    && items.len() > 1
                {
                    morphs.pending.extend(column.window_iter());
                }
            }
        }
        if previous == StackLayout::FullHeight && current == StackLayout::Split {
            strip.mark_stacks_even_split();
        } else {
            strip.set_changed();
        }
    }
}

/// Lays a display's strips out again when its usable area changed, such as
/// when its Dock moved.
pub(super) fn relayout_on_viewport_move(
    moved: Populated<(Entity, &ViewportMoved)>,
    config: Res<Config>,
    mut strips: ViewportStrips,
    displays: DisplayViewports,
    sizing: ColumnSizing,
    mut commands: Commands,
) {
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
pub(super) fn follow_viewport(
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
pub(super) fn origin_filling_viewport(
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

pub(super) fn overflowing_arrival_x(content: std::ops::Range<i32>, viewport: IRect) -> Option<i32> {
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
            scrolling.is_user_swiping
                && crate::ecs::scroll::lands_on_window(config, scrolling.input)
        }),
    })
}

struct ReshuffleInput<'a> {
    entity: Entity,
    slot: Origin,
    frame: IRect,
    refit: bool,
    arrival: Option<&'a PlaceAfterArrival>,
    width_run: Option<&'a WidthRun>,
    resize_replaced: bool,
}

fn compute_reshuffled_origin(
    input: &ReshuffleInput<'_>,
    ctx: &StripScrollContext<'_>,
    content: Option<std::ops::Range<i32>>,
    windows: &Windows,
    config: &Config,
) -> Option<Origin> {
    let size = input.frame.size();
    let resizing = windows.is_resizing(input.entity);
    let projected_min = input.slot + ctx.strip_target;
    let projected_frame = IRect::from_corners(projected_min, projected_min + size);
    let display_bounds = ctx.display_bounds;

    let auto_center = config.auto_center_for(ctx.raw_display_bounds);
    let mut desired_min = if input.arrival.is_some() {
        input.frame.min
    } else {
        projected_min
    };
    if let Some(run) = input.width_run {
        desired_min.x = anchored_origin(run.anchor, input.frame, size, display_bounds).x;
    } else if auto_center && !input.refit && input.arrival.is_none() {
        desired_min.x = ctx.raw_display_bounds.center().x - size.x / 2;
    } else if resizing
        && !input.refit
        && input.arrival.is_none()
        && let Some(current_frame) = windows.frame(input.entity)
    {
        // A resize during a strip animation keeps the center where the window
        // is sliding to; a resize replacing one still running keeps the
        // center on screen because the width is also still changing.
        let anchor_origin = if input.resize_replaced {
            current_frame.min
        } else {
            input.frame.min
        };
        let anchor_frame = IRect::from_corners(anchor_origin, anchor_origin + current_frame.size());
        desired_min.x = IRect::from_center_size(anchor_frame.center(), size).min.x;
    }
    let clamped_min = clamp_origin_to_viewport(desired_min, size, display_bounds);
    let mut strip_position = (clamped_min - input.slot).with_y(display_bounds.min.y);

    if !auto_center
        && (!config.continuous_swipe()
            || input.arrival.is_some_and(|arrival| {
                arrival.destination == ctx.strip_entity && arrival.at_crossed_edge
            }))
        && let Some(total_strip_width) = content.as_ref().map(|range| range.end)
    {
        strip_position.x = if display_bounds.width() < total_strip_width {
            let right_aligned = display_bounds.max.x - total_strip_width;
            strip_position.x.clamp(right_aligned, display_bounds.min.x)
        } else {
            display_bounds.min.x
        };
    }

    let refitted_x = if input.refit && !auto_center {
        content.and_then(|range| {
            let target = if config.continuous_swipe() {
                ctx.strip_target.x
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
        strip_position = ctx.strip_target.with_x(x);
    }

    if !resizing
        && input.width_run.is_none()
        && refitted_x.is_none()
        && ctx.strip.maximized(input.entity).is_none()
        && is_mostly_visible(
            projected_frame,
            display_bounds,
            (ctx.strip_origin.x - strip_position.x).abs(),
            config,
        )
    {
        return None;
    }

    (strip_position != ctx.strip_target || strip_position != ctx.strip_origin)
        .then_some(strip_position)
}

#[instrument(level = Level::DEBUG, skip_all)]
pub(in crate::ecs) fn reshuffle_layout_strip(
    markers: ReshuffleRequests,
    strips: StripPlacements,
    manual_offsets: Query<&ManualStripOffset>,
    displays: DisplayViewports,
    windows: Windows,
    config: Res<Config>,
    mut commands: Commands,
) {
    for (entity, slot, refit, arrival, width_run, resize_marker) in markers {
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
        let content = strip_content_range(ctx.strip, &windows);
        if arrival.is_some_and(|arrival| arrival.destination == ctx.strip_entity)
            && !config.auto_center_for(ctx.raw_display_bounds)
            && ctx
                .strip
                .last()
                .is_ok_and(|last| last.position_of(entity).is_some())
            && let Some(x) = content
                .clone()
                .and_then(|range| overflowing_arrival_x(range, ctx.display_bounds))
        {
            if let Ok(mut cmd) = commands.get_entity(ctx.strip_entity) {
                cmd.try_remove::<ManualStripOffset>();
            }
            commands.reposition_entity(ctx.strip_entity, Origin::new(x, ctx.display_bounds.min.y));
            continue;
        }

        if let Ok(manual) = manual_offsets.get(ctx.strip_entity) {
            let current = strip_signature(ctx.strip, &windows);
            let projected = slot.0 + ctx.strip_target;
            if !windows.is_resizing(entity)
                && signature_matches(&current, &manual.signature)
                && clamp_origin_to_viewport(projected, frame.size(), ctx.display_bounds)
                    == projected
            {
                trace!(
                    "reshuffle_layout_strip: keeping manual offset on {}",
                    ctx.strip_entity
                );
                continue;
            }
            trace!(
                "reshuffle_layout_strip: manual offset on {} is stale",
                ctx.strip_entity
            );
            if let Ok(mut cmd) = commands.get_entity(ctx.strip_entity) {
                cmd.try_remove::<ManualStripOffset>();
            }
        }

        let input = ReshuffleInput {
            entity,
            slot: slot.0,
            frame,
            refit,
            arrival,
            width_run,
            resize_replaced: resize_marker
                .as_ref()
                .is_some_and(|marker| marker.added() != marker.last_changed()),
        };
        if let Some(strip_position) =
            compute_reshuffled_origin(&input, &ctx, content, &windows, &config)
        {
            trace!(
                "reshuffle_layout_strip: triggered for entity {entity}, offset {strip_position}"
            );
            commands.reposition_entity(ctx.strip_entity, strip_position);
        }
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
type StripPositionParam<'w, 's> = ParamSet<
    'w,
    's,
    (
        StripPlacements<'static, 'static>,
        Query<'static, 'static, &'static mut Position, (With<LayoutStrip>, Without<Window>)>,
    ),
>;

#[instrument(level = Level::DEBUG, skip_all)]
pub(crate) fn ensure_visible_in_strip(
    mut markers: Populated<(
        Entity,
        &LayoutPosition,
        &EnsureVisibleMarker,
        Option<&mut PendingWidthSettlement>,
    )>,
    mut strip_params: StripPositionParam,
    displays: DisplayViewports,
    windows: Windows,
    config: Res<Config>,
    mut commands: Commands,
) {
    for (entity, layout_position, marker, pending_width) in &mut markers {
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
        if let Some(mut pending) = pending_width
            && pending.strip == strip_entity
            && pending.expected_strip_x.is_some()
        {
            pending.expected_strip_x = Some(scroll_to.x);
        }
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
        for entity in strip.window_iter() {
            if let Ok(mut position) = windows.get_mut(entity) {
                position.set_changed();
            }
        }
    }
}

#[derive(Clone, Copy)]
pub(super) struct StripWindowContext {
    pub(super) strip_position: Origin,
    pub(super) swiping: bool,
    pub(super) display_entity: Entity,
    pub(super) stacked: bool,
    /// See [`crate::ecs::workspace::SnapStripMarker`]: forces this window to
    /// snap directly to its target in `position_layout_windows`, bypassing
    /// the offscreen/parking magnitude heuristic.
    pub(super) snap_settling: bool,
}

pub(super) fn insert_strip_window_contexts(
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
pub(super) struct PositionScratch {
    strip_contexts: EntityHashMap<StripWindowContext>,
    scrolls: EntityHashMap<i32>,
}

#[derive(SystemParam)]
pub(super) struct PositionWindowParams<'w, 's> {
    workspaces: StripsForWindowPositioning<'w, 's>,
    snap_guards: Query<'w, 's, &'static SnapStripMarker>,
    displays: DisplayViewports<'w, 's>,
    drag: Option<Res<'w, crate::ecs::drag::DragState>>,
    morphs: Option<Res<'w, StackLayoutMorphs>>,
    config: Res<'w, Config>,
}

impl PositionWindowParams<'_, '_> {
    /// How far `entity` may move vertically before the move counts as one off
    /// screen. A low row of a tall stack crosses most of the display when the
    /// stack layout changes, so a window still easing to its height after that
    /// has no limit.
    fn move_threshold(
        &self,
        viewport: IRect,
        entity: Entity,
        resize: Option<&ResizeMarker>,
    ) -> Option<u32> {
        let morphing =
            resize.is_some() && (self.morphs.as_deref()).is_some_and(|morphs| morphs.eases(entity));
        if morphing {
            return Some(u32::MAX);
        }
        u32::try_from(viewport.height() * 8 / 10).ok()
    }
}

struct WindowMotionTarget {
    entity: Entity,
    frame_min: Origin,
    park_row: i32,
    vertical_move_threshold: u32,
    context: StripWindowContext,
}

fn populate_position_scratch(
    workspaces: &StripsForWindowPositioning,
    snap_guards: &Query<&SnapStripMarker>,
    scratch: &mut PositionScratch,
) {
    scratch.strip_contexts.clear();
    scratch.scrolls.clear();
    for (strip_entity, layout_strip, Position(strip_position), reposition, swiping, child_of) in
        workspaces
    {
        if layout_strip.is_fullscreen() {
            continue;
        }
        let snap_settling = snap_guards.iter().any(|guard| guard.strip == strip_entity);
        let strip_target = reposition.map_or(*strip_position, |target| target.0);
        let scroll_delta = strip_target.x - strip_position.x;
        for entity in layout_strip.columns().flat_map(Column::window_iter) {
            scratch.scrolls.insert(entity, scroll_delta);
        }
        insert_strip_window_contexts(
            &mut scratch.strip_contexts,
            layout_strip,
            strip_target,
            swiping,
            child_of.parent(),
            snap_settling,
        );
    }
}

fn apply_window_motion(
    target: &WindowMotionTarget,
    position: &mut bevy::ecs::world::Mut<'_, Position>,
    pending: Option<&RepositionMarker>,
    config: &Config,
    commands: &mut Commands,
) {
    if position.0 == target.frame_min && !pending.is_some_and(|to| to.0 != target.frame_min) {
        return;
    }
    let parking = target.frame_min.y >= target.park_row || position.0.y >= target.park_row;
    let offscreen_move =
        parking || position.0.y.abs_diff(target.frame_min.y) > target.vertical_move_threshold;
    if target.context.swiping
        || target.context.snap_settling
        || offscreen_move && !config.virtual_workspace_animations()
    {
        position.0 = target.frame_min;
        if let Ok(mut entity_commands) = commands.get_entity(target.entity) {
            entity_commands.try_remove::<RepositionMarker>();
        }
    } else {
        commands.reposition_entity(target.entity, target.frame_min);
    }
}

fn held_drag_group(
    drag: Option<&crate::ecs::drag::DragState>,
    workspaces: &StripsForWindowPositioning,
) -> Vec<Entity> {
    drag.and_then(crate::ecs::drag::DragState::held_window)
        .map(|held| {
            workspaces
                .iter()
                .find_map(|(_, strip, _, _, _, _)| strip.tab_group(held))
                .unwrap_or_else(|| vec![held])
        })
        .unwrap_or_default()
}

/// Reacts to changes of logical window layout in the strip and any have been changed, reposition
/// the layout strip against the current display viewport.
#[instrument(level = Level::DEBUG, skip_all)]
pub(super) fn position_layout_windows(
    positioned_windows: RepositionedWindows,
    params: PositionWindowParams,
    mut commands: Commands,
    mut scratch: Local<PositionScratch>,
) {
    let offscreen_sliver_width = params.config.sliver_width();
    populate_position_scratch(&params.workspaces, &params.snap_guards, &mut scratch);
    let held_group = held_drag_group(params.drag.as_deref(), &params.workspaces);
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
        let Some(&context) = scratch.strip_contexts.get(&entity) else {
            continue;
        };
        let Ok((display, dock)) = params.displays.get(context.display_entity) else {
            continue;
        };
        let viewport = display.actual_display_bounds(dock, &params.config);
        let Some(vertical_move_threshold) = params.move_threshold(viewport, entity, resize) else {
            continue;
        };

        let margins = window.margins();
        let target_size = resize.map_or(bounds.0, |resize| bounds.0.with_x(resize.0.x));
        let mut frame = IRect::from_corners(layout_position.0, layout_position.0 + target_size);
        frame.min += context.strip_position;
        frame.max += context.strip_position;

        let row = RowPlace {
            to: frame.min.x,
            now: frame.min.x - scratch.scrolls.get(&entity).copied().unwrap_or_default(),
        };
        let mut frame = hidden_frame(frame, viewport, margins, &context, &params.config);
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
            &params.displays,
            offscreen_sliver_width,
            margins,
        );
        if resize.is_none() && bounds.0 != frame.size() {
            bounds.0 = frame.size();
        }
        let slides = if context.swiping || context.snap_settling {
            Slides::None
        } else if params.config.shared_edge_slices() {
            Slides::All
        } else {
            Slides::Out
        };
        if let Ok(mut entity_commands) = commands.get_entity(entity) {
            entity_commands.try_insert(PresentedOrigin(frame.min));
            let shown = shown_at(
                position.0,
                frame,
                margins,
                park_row,
                display,
                dock,
                &params.displays,
            );
            if present_tuck(
                &mut entity_commands,
                slice.map(|slice| Hold::of(slice, margins)),
                tucked.map(|tucked| Hold::of(*tucked, margins)),
                sliding,
                slides,
                shown,
                row,
            ) {
                continue;
            }
        }
        apply_window_motion(
            &WindowMotionTarget {
                entity,
                frame_min: frame.min,
                park_row,
                vertical_move_threshold,
                context,
            },
            &mut position,
            pending,
            &params.config,
            &mut commands,
        );
    }
}

/// The left edge of a window's frame at its place in the row, before a
/// hidden window is held at its sliver: `to` with its strip where it heads,
/// and `now` with its strip where it is now.
#[derive(Clone, Copy, Debug)]
pub(super) struct RowPlace {
    pub(super) to: i32,
    pub(super) now: i32,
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
pub(super) enum Slides {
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
pub(super) fn present_tuck(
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
pub(super) fn hidden_frame(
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

pub(crate) fn overlap_area(a: IRect, b: IRect) -> i64 {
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
pub(super) fn favors_other(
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
pub(super) fn shown_at(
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
pub(super) fn other_footprints(
    own: &Display,
    displays: &DisplayViewports,
) -> Vec<DisplayFootprint> {
    let own_bounds = own.physical_bounds();
    displays
        .iter()
        .filter(|(other, _)| other.id() != own.id() && other.physical_bounds() != own_bounds)
        .map(|(other, dock)| DisplayFootprint::of(other, dock))
        .collect()
}

/// `frame`, or its bottom tuck when macOS would assign it to another of
/// `displays`. A tuck also returns the slice `frame` would show.
pub(super) fn keep_on_own_display(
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

/// Points of a window that macOS keeps above the bottom edge of its display.
/// It lifts a window placed lower back up to this height.
const MACOS_BOTTOM_KEEP: i32 = 32;

/// `frame` tucked below the bottom edge of `own`, with `sliver` points of the
/// window showing above that edge, or [`MACOS_BOTTOM_KEEP`] when that is
/// more: a lower tuck would not stay where the engine put it, which
/// `WindowConflictGuard` reads as another app moving the window. It hangs past the first free bottom
/// corner of `own` with 1 point showing, trying the side it hangs past
/// first. A corner is free when no other display's full physical bounds
/// (including its menu bar row) overlap the vertical band from the physical
/// top of `own` down through the tucked frame (macOS clamps tucked windows
/// upward toward the top of `own`, which would push a window hanging under a
/// shorter side-by-side display onto that display). With neither corner free
/// it shows flush inside the side it hangs past. `None` when a display below
/// `own` takes most of that flush frame.
pub(super) fn bottom_tuck(
    frame: IRect,
    own: IRect,
    own_footprint: DisplayFootprint,
    sliver: i32,
    margins: Margins,
    others: &[DisplayFootprint],
) -> Option<IRect> {
    let size = frame.size();
    let y = own.max.y - sliver.max(MACOS_BOTTOM_KEEP) - margins.min.y;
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
    use bevy::app::{App, Update};

    #[test]
    fn config_initialized_or_changed_waits_for_initializing_before_seeding() {
        #[derive(Resource, Default)]
        struct Runs(usize);
        fn bump(mut runs: ResMut<Runs>) {
            runs.0 += 1;
        }

        let mut app = App::new();
        app.insert_resource(Config::default())
            .insert_resource(Initializing)
            .init_resource::<Runs>()
            .add_systems(
                Update,
                (bump.run_if(config_initialized_or_changed),)
                    .run_if(not(resource_exists::<Initializing>)),
            );

        // Multiple startup ticks while `Initializing` exists must not mark seeded.
        app.update();
        app.update();
        assert_eq!(app.world().resource::<Runs>().0, 0);

        // First post-`Initializing` tick seeds the baseline.
        app.world_mut().remove_resource::<Initializing>();
        app.update();
        assert_eq!(app.world().resource::<Runs>().0, 1);

        // Subsequent idle ticks stay skipped.
        app.update();
        app.update();
        assert_eq!(app.world().resource::<Runs>().0, 1);

        // First config change triggers relayout.
        app.insert_resource(Config::default());
        app.update();
        assert_eq!(app.world().resource::<Runs>().0, 2);
    }
}
