use bevy::app::{App, Plugin, PreUpdate};
use bevy::ecs::change_detection::DetectChangesMut;
use bevy::ecs::component::Component;
use bevy::ecs::entity::Entity;
use bevy::ecs::hierarchy::ChildOf;
use bevy::ecs::lifecycle::Add;
use bevy::ecs::message::MessageReader;
use bevy::ecs::observer::On;
use bevy::ecs::query::{Has, With};
use bevy::ecs::schedule::IntoScheduleConfigs;
use bevy::ecs::system::{Commands, NonSend, Query, Res, SystemParam};
use bevy::ecs::world::World;
use bevy::math::{IRect, IVec2};
use bevy::platform::collections::HashSet;
use bevy::time::{Time, Timer, TimerMode};
use objc2_core_graphics::CGDirectDisplayID;
use std::collections::HashMap;
use std::pin::Pin;
use std::time::Duration;
use tracing::{Level, debug, error, instrument, warn};

use crate::config::Config;
use crate::ecs::display_homes::{DisplayHomes, Pass};
use crate::ecs::layout::{Before, Column, LayoutStrip, PARKED_STRIP_SLIVER};
use crate::ecs::overview::Overview;
use crate::ecs::workspace::PreviousStripPosition;
use crate::ecs::workspace::focus_hold::FocusHold;
use crate::ecs::workspace::space_switch::SpaceSwitch;
use crate::ecs::{
    ActiveDisplayMarker, ActiveWorkspaceMarker, Bounds, DockPosition, EnsureVisibleMarker,
    FocusedMarker, LayoutPosition, ManualStripOffset, MaximumHeight, MinimumHeight,
    NativeFullscreenMarker, Position, ReadDisplayProperties, RefreshWindowSizeOnFocus,
    RepositionMarker, ResizeMarker, Scrolling, SelectedVirtualMarker, SendMessageTrigger, SetDock,
    SpawnCommandsExt, Timeout, Unmanaged, VerifyWindowPosition, ViewportMoved, WidthRatio,
};
use crate::events::Event;
use crate::manager::{Display, Origin, Size, Window, WindowManager};
use crate::platform::{PlatformCallbacks, WorkspaceId};
use crate::util::round_px;
use bevy::ecs::entity::{EntityHashMap, EntityHashSet};
use bevy::ecs::resource::Resource;
use bevy::ecs::system::ResMut;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Placement {
    /// A new column after the last one.
    Append,
    /// A new column at gap `index`, where gap 0 is before the first column.
    Column(usize),
    /// Into column `column`, `slot` items from the top, as `Into(column, slot)`.
    Into(usize, usize),
}

pub struct DisplayMove {
    /// The strip the window joined. `None` when the display shows no strip,
    /// which only an [`Placement::Append`] move allows.
    pub strip: Option<Entity>,
    pub display_bounds: IRect,
    pub left_behind: Option<Entity>,
    /// The moved window and the native tabs grouped with it.
    pub members: Vec<Entity>,
    /// What a maximized window that joined no strip returns to. The strip a
    /// native report later adds it to keeps it maximized.
    pub maximized: Option<Before>,
}

type MovableStrips<'w, 's> = Query<
    'w,
    's,
    (
        Entity,
        &'static mut LayoutStrip,
        &'static Position,
        &'static ChildOf,
        Has<SelectedVirtualMarker>,
    ),
>;

type DisplaysWithDocks<'w, 's> = Query<
    'w,
    's,
    (
        Entity,
        &'static Display,
        Option<&'static DockPosition>,
        Has<ActiveDisplayMarker>,
    ),
>;

/// The strip shown on display `id`: the selected strip of the Space macOS
/// shows there. `strips` gives each strip with its entity and whether it is
/// the selected strip of its Space.
pub(crate) fn shown_strip<'a>(
    window_manager: &WindowManager,
    id: CGDirectDisplayID,
    strips: impl IntoIterator<Item = (Entity, &'a LayoutStrip, bool)>,
) -> Option<Entity> {
    let space = window_manager.active_display_space(id).ok()?;
    strips
        .into_iter()
        .find(|(_, strip, selected)| *selected && strip.id() == space)
        .map(|(entity, _, _)| entity)
}

#[derive(SystemParam)]
pub struct DisplayMoves<'w, 's> {
    pub strips: MovableStrips<'w, 's>,
    pub displays: DisplaysWithDocks<'w, 's>,
    pub(crate) width_ratios: Query<'w, 's, &'static WidthRatio>,
    window_manager: Res<'w, WindowManager>,
    config: Res<'w, Config>,
}

impl DisplayMoves<'_, '_> {
    pub(crate) fn active_display(&self) -> Option<&Display> {
        self.displays
            .iter()
            .find_map(|(_, display, _, active)| active.then_some(display))
    }

    pub(crate) fn other_displays(&self) -> impl Iterator<Item = &Display> {
        self.displays
            .iter()
            .filter_map(|(_, display, _, active)| (!active).then_some(display))
    }

    /// The strip shown on display `id`: the selected strip of the space macOS
    /// shows there.
    pub(crate) fn shown_strip(&self, id: CGDirectDisplayID) -> Option<Entity> {
        shown_strip(
            &self.window_manager,
            id,
            self.strips
                .iter()
                .map(|(entity, strip, _, _, selected)| (entity, strip, selected)),
        )
    }

    fn full_screen(&self, strip: Entity) -> bool {
        self.strips
            .get(strip)
            .is_ok_and(|(_, strip, _, _, _)| strip.is_fullscreen())
    }

    /// Whether display `target`, which shows `strip`, shows a native
    /// full-screen Space. That of a floating window has no strip.
    fn shows_full_screen(&self, target: CGDirectDisplayID, strip: Option<Entity>) -> bool {
        strip.map_or_else(
            || self.window_manager.is_fullscreen_space(target),
            |strip| self.full_screen(strip),
        )
    }

    pub(crate) fn viewport(&self, display_entity: Entity) -> Option<IRect> {
        let (_, display, dock, _) = self.displays.get(display_entity).ok()?;
        Some(display.actual_display_bounds(dock, &self.config))
    }

    /// Moves `entity`, with the native tabs grouped with it, from its strip
    /// to the strip shown on display `target`, at `placement`.
    ///
    /// The window is sized for the destination: the width of the column it
    /// joins, or for a new column the width it had relative to its old
    /// display, at most the destination's width, and the height of the
    /// destination. `size` is its size now,
    /// and `frame_of` gives the frame of any window, for a column's width.
    /// The window it leaves behind refits its strip.
    ///
    /// Returns `None`, changing nothing, when `entity` is in no strip, there
    /// is no display `target`, the target strip is its own, `placement`
    /// names a column the target strip cannot fill, or a native full-screen
    /// Space is on either side. Such a Space holds only its own window.
    fn arrival_width_and_share(
        &self,
        entity: Entity,
        size: Size,
        source_display: Entity,
        (source_viewport, target_viewport): (IRect, IRect),
        column_share: Option<f64>,
    ) -> Option<(i32, Option<f64>)> {
        let source_display_bounds = self.displays.get(source_display).ok()?.1.bounds();
        let existing_share =
            column_share.or_else(|| self.width_ratios.get(entity).ok().map(|share| share.0));
        // A window macOS filled covers its display, but its share is still the one it had before.
        let filled = size.x >= source_display_bounds.width()
            && existing_share.is_none_or(|share| share < 1.0);
        let share = if filled { Some(1.0) } else { existing_share };
        let width = share.map_or_else(
            || new_column_width(size.x, source_viewport, target_viewport),
            |ratio| {
                round_px(ratio * f64::from(target_viewport.width()))
                    .clamp(1, target_viewport.width())
            },
        );
        Some((width, share))
    }

    fn joined_column_target(
        &self,
        strip: Option<Entity>,
        placement: Placement,
        frame_of: &impl Fn(Entity) -> Option<IRect>,
    ) -> Option<(Option<i32>, Option<f64>)> {
        match placement {
            Placement::Into(column, _) => {
                let target_strip = self.strips.get(strip?).ok()?.1;
                match target_strip.get(column).ok()? {
                    Column::Fullscreen(_) => None,
                    column => Some((
                        column.width(frame_of),
                        column
                            .top()
                            .and_then(|top| self.width_ratios.get(top).ok())
                            .map(|share| share.0),
                    )),
                }
            }
            Placement::Append | Placement::Column(_) => Some((None, None)),
        }
    }

    pub fn move_to_display(
        &mut self,
        entity: Entity,
        target: CGDirectDisplayID,
        placement: Placement,
        size: Size,
        frame_of: impl Fn(Entity) -> Option<IRect>,
        commands: &mut Commands,
    ) -> Option<DisplayMove> {
        let (source, source_display) = self
            .strips
            .iter()
            .find(|(_, strip, _, _, _)| strip.contains(entity))
            .map(|(strip_entity, _, _, child, _)| (strip_entity, child.parent()))?;
        let source_display_id = self.displays.get(source_display).ok()?.1.id();
        if self.shown_strip(source_display_id) != Some(source) {
            return None;
        }
        let (target_display_entity, display_bounds) = self
            .displays
            .iter()
            .find(|(_, display, _, _)| display.id() == target)
            .map(|(display_entity, display, _, _)| (display_entity, display.bounds()))?;
        let strip = self.shown_strip(target);
        if strip == Some(source)
            || self.full_screen(source)
            || self.shows_full_screen(target, strip)
        {
            return None;
        }
        let source_viewport = self.viewport(source_display)?;
        let target_viewport = self.viewport(target_display_entity)?;

        let (joined_width, joined_share) =
            self.joined_column_target(strip, placement, &frame_of)?;
        if strip.is_none() && placement != Placement::Append {
            return None;
        }
        let (fallback_width, share) = self.arrival_width_and_share(
            entity,
            size,
            source_display,
            (source_viewport, target_viewport),
            None,
        )?;
        let width = joined_width.unwrap_or(fallback_width);
        let propagated_share = joined_share.or(share);
        let (_, mut source_strip, _, _, _) = self.strips.get_mut(source).ok()?;
        let members = source_strip
            .tab_group(entity)
            .unwrap_or_else(|| vec![entity]);
        let left_behind = source_strip
            .left_neighbour(entity)
            .or_else(|| source_strip.right_neighbour(entity))
            .filter(|neighbour| !members.contains(neighbour));
        // A maximized window stays maximized in a column of its own. One
        // dropped into a column joins it as an ordinary window.
        let mut maximized = source_strip
            .maximized(entity)
            .filter(|_| !matches!(placement, Placement::Into(..)))
            .cloned();
        for member in &members {
            size_for_arrival(
                *member,
                Size::new(width, target_viewport.height()),
                commands,
            );
            if let Some(share) = propagated_share {
                commands.set_width_share(*member, share);
            }
            source_strip.remove(*member);
        }
        if let Some(neighbour) = left_behind {
            commands.refit_after_removal(neighbour);
        }

        if let Some((_, mut target_strip, _, _, _)) =
            strip.and_then(|strip| self.strips.get_mut(strip).ok())
        {
            match (placement, members.as_slice()) {
                (Placement::Append, [_]) => target_strip.append(entity),
                (Placement::Append, group) => target_strip.append_tab_group(group),
                (Placement::Column(index), group) => target_strip.insert_tab_group_at(index, group),
                (Placement::Into(column, slot), group) => {
                    if let Err(err) = target_strip.join_column(group, column, slot) {
                        warn!(
                            "join_column({column}, {slot}) failed after display move, appending instead: {err}"
                        );
                        target_strip.append_tab_group(group);
                    }
                }
            }
            if let Some(before) = maximized.take() {
                target_strip.adopt_maximized(entity, before);
            }
        }
        Some(DisplayMove {
            strip,
            display_bounds,
            left_behind,
            members,
            maximized,
        })
    }

    /// Moves the whole column holding `entity` from its strip to the strip
    /// shown on display `target`, as a new column at gap `index`, or after
    /// the last column for `None`. Every stack item moves in its order, with
    /// its native tabs, and a tabbed or maximized column stays so.
    ///
    /// The column keeps the width it had relative to its old display, at
    /// most the destination's width, as [`Self::move_to_display`] sizes a
    /// new column. A stack's windows split the destination height evenly, as
    /// after any change to a stack's membership. A stack taller than the
    /// destination's stack limit arrives whole, and the layout overlaps it
    /// as it does any stack that does not fit its column.
    ///
    /// A column of one window or native tab group moves as
    /// [`Self::move_to_display`] moves it, which also handles a display that
    /// shows no strip. A stack needs a strip to stay a stack.
    ///
    /// Returns `None`, changing nothing, when `entity` is in no strip, there
    /// is no display `target`, the target strip is its own, the column is
    /// a stack and the display shows no strip, or a native full-screen Space
    /// is on either side.
    pub(crate) fn move_column_to_display(
        &mut self,
        entity: Entity,
        target: CGDirectDisplayID,
        index: Option<usize>,
        size: Size,
        frame_of: impl Fn(Entity) -> Option<IRect>,
        commands: &mut Commands,
    ) -> Option<DisplayMove> {
        let (source, source_display, column_index, stacked) =
            self.strips
                .iter()
                .find_map(|(strip_entity, strip, _, child, _)| {
                    let column_index = strip.index_of(entity).ok()?;
                    let stacked = matches!(strip.get(column_index).ok()?, Column::Stack(_));
                    Some((strip_entity, child.parent(), column_index, stacked))
                })?;
        let source_display_id = self.displays.get(source_display).ok()?.1.id();
        if self.shown_strip(source_display_id) != Some(source) {
            return None;
        }
        let strip = self.shown_strip(target);
        if !stacked {
            let placement = match (strip, index) {
                (Some(_), Some(index)) => Placement::Column(index),
                _ => Placement::Append,
            };
            return self.move_to_display(entity, target, placement, size, frame_of, commands);
        }
        let strip = strip.filter(|strip| *strip != source && !self.full_screen(*strip))?;
        let (target_display_entity, display_bounds) = self
            .displays
            .iter()
            .find(|(_, display, _, _)| display.id() == target)
            .map(|(display_entity, display, _, _)| (display_entity, display.bounds()))?;
        let source_viewport = self.viewport(source_display)?;
        let target_viewport = self.viewport(target_display_entity)?;
        let column_share = self
            .strips
            .get(source)
            .ok()?
            .1
            .get(column_index)
            .ok()?
            .top()
            .and_then(|top| self.width_ratios.get(top).ok())
            .map(|share| share.0);
        let (width, share) = self.arrival_width_and_share(
            entity,
            size,
            source_display,
            (source_viewport, target_viewport),
            column_share,
        )?;

        let [
            (_, mut source_strip, _, _, _),
            (_, mut target_strip, _, _, _),
        ] = self.strips.get_many_mut([source, strip]).ok()?;
        let left_behind = source_strip
            .left_neighbour(entity)
            .or_else(|| source_strip.right_neighbour(entity));
        let column = source_strip.take_column(column_index)?;
        let members = column.windows();
        for member in &members {
            size_for_arrival(
                *member,
                Size::new(width, target_viewport.height()),
                commands,
            );
            if let Some(share) = share {
                commands.set_width_share(*member, share);
            }
        }
        if let Some(neighbour) = left_behind {
            commands.refit_after_removal(neighbour);
        }
        let index = index.unwrap_or(target_strip.len());
        target_strip.insert_column(index, column);
        Some(DisplayMove {
            strip: Some(strip),
            display_bounds,
            left_behind,
            members,
            maximized: None,
        })
    }
}

/// The width of a column that moves from `source` to `target`, both strip
/// viewports: the share `width` had of the old viewport, at most the new
/// viewport's width.
pub(crate) fn new_column_width(width: i32, source: IRect, target: IRect) -> i32 {
    if target.width() <= 0 {
        return width.max(1);
    }
    let ratio = (source.width() > 0).then(|| f64::from(width) / f64::from(source.width()));
    // A window wider than its old viewport, such as one macOS filled,
    // fills the new viewport instead of overflowing it.
    ratio
        .map_or(width, |ratio| round_px(ratio * f64::from(target.width())))
        .clamp(1, target.width())
}

/// Sizes `member`, which is moving to another display, for the layout there.
pub(crate) fn size_for_arrival(member: Entity, bounds: Size, commands: &mut Commands) {
    // The destination layout sizes the window from `Bounds`. A resize
    // animation toward the full height would outlive that layout: a
    // window joining a stack keeps only its share, and the stale
    // height would mislead every reader of the moving frame.
    if let Ok(mut entity_commands) = commands.get_entity(member) {
        entity_commands
            .try_remove::<crate::ecs::ResizeMarker>()
            .try_insert((
                crate::ecs::Bounds(bounds),
                crate::ecs::VerifyWindowSize::default(),
            ));
    }
    commands.set_oversized_width(member, false);
}

const ORPHANED_SPACES_TIMEOUT_SEC: u64 = 30;
const DISPLAY_SETTLE_DELAY: Duration = Duration::from_millis(350);
const DISPLAY_VERIFY_DELAY: Duration = Duration::from_secs(1);
/// Bounded backoff schedule for incomplete or empty display scans (~8s total)
/// to tolerate slow Thunderbolt/USB-C dock re-enumeration without polling forever.
const DISPLAY_RETRY_DELAYS: [Duration; 4] = [
    Duration::from_secs(1),
    Duration::from_secs(1),
    Duration::from_secs(2),
    Duration::from_secs(4),
];

/// Width shares awaiting an orphan's destination. Owned by the strip so its
/// existing 30-second timeout also bounds this snapshot's lifetime.
#[derive(Component)]
pub struct OrphanedWindowWidths(EntityHashMap<f64>);

/// The size `entity` is taking: the target of a resize still under way, else
/// its size now. A resize the engine queued is the width the window has for
/// every layout decision, even while the app has yet to apply it.
pub(crate) fn pending_size(world: &World, entity: Entity) -> Option<Size> {
    world
        .get::<ResizeMarker>(entity)
        .map(|resize| resize.0)
        .or_else(|| world.get::<Bounds>(entity).map(|bounds| bounds.0))
}

/// The strip viewport rectangle of `display_entity`.
fn viewport_rect(world: &World, display_entity: Entity) -> Option<IRect> {
    let display = world.get::<Display>(display_entity)?;
    Some(display.actual_display_bounds(
        world.get::<DockPosition>(display_entity),
        world.resource::<Config>(),
    ))
}

/// The size of the strip viewport of `display_entity`.
fn viewport_size(world: &World, display_entity: Entity) -> Option<Size> {
    Some(viewport_rect(world, display_entity)?.size())
}

/// Each tiled window's width share in `strip`. Full-screen and maximized
/// columns fill any display, so they have no share.
fn strip_width_ratios(world: &World, strip: &LayoutStrip) -> EntityHashMap<f64> {
    if strip.is_fullscreen() {
        return EntityHashMap::default();
    }
    strip
        .columns()
        .filter(|column| !matches!(column, Column::Fullscreen(_) | Column::Maximized(_)))
        .flat_map(Column::window_iter)
        .filter(|entity| world.get::<Unmanaged>(*entity).is_none())
        .filter_map(|entity| {
            world
                .get::<WidthRatio>(entity)
                .map(|share| (entity, share.0))
        })
        .collect()
}

/// Remembers the width shares the windows of `strip_entity` were given before
/// a reconcile pass changed their display. The next layout refresh gives them
/// those same shares of the viewport the strip then has.
pub(crate) fn remember_strip_widths(world: &mut World, strip_entity: Entity) {
    // SpaceDestroyed and DisplayRemoved can both orphan a strip in one frame.
    if world.get::<OrphanedWindowWidths>(strip_entity).is_some() {
        return;
    }
    let Some(strip) = world.get::<LayoutStrip>(strip_entity) else {
        return;
    };
    let ratios = strip_width_ratios(world, strip);
    if !ratios.is_empty() {
        world
            .entity_mut(strip_entity)
            .insert(OrphanedWindowWidths(ratios));
    }
}

/// Forgets the remembered width shares of `members`, which a placement just
/// sized for their display, so the next layout refresh keeps those sizes.
pub(crate) fn forget_orphaned_widths(world: &mut World, members: &[Entity]) {
    let mut emptied = Vec::new();
    for (strip, mut saved) in world
        .query::<(Entity, &mut OrphanedWindowWidths)>()
        .iter_mut(world)
    {
        if !members.iter().any(|member| saved.0.contains_key(member)) {
            continue;
        }
        saved.0.retain(|window, _| !members.contains(window));
        if saved.0.is_empty() {
            emptied.push(strip);
        }
    }
    for strip in emptied {
        world.entity_mut(strip).remove::<OrphanedWindowWidths>();
    }
}

/// The width shares of `windows`, which leave the strip `source` for the
/// display `target`: the shares the strip remembered when it lost its
/// display, else their shares of the display it is on, when that is another
/// display. A strip on `target` gives none, as its windows keep their width.
pub(crate) fn take_migrating_widths(
    world: &mut World,
    source: Entity,
    target: Entity,
    windows: &EntityHashSet,
) -> EntityHashMap<f64> {
    let saved = world.entity_mut(source).take::<OrphanedWindowWidths>();
    let was_orphan = saved.is_some();
    let mut ratios = saved.map_or_else(
        || {
            let Some(parent) = world.get::<ChildOf>(source).map(ChildOf::parent) else {
                return EntityHashMap::default();
            };
            if parent == target {
                return EntityHashMap::default();
            }
            world
                .get::<LayoutStrip>(source)
                .map_or_else(EntityHashMap::default, |strip| {
                    strip_width_ratios(world, strip)
                })
        },
        |saved| saved.0,
    );
    let moved = windows
        .iter()
        .filter_map(|entity| ratios.remove(entity).map(|ratio| (*entity, ratio)))
        .collect();
    if was_orphan && !ratios.is_empty() {
        world
            .entity_mut(source)
            .insert(OrphanedWindowWidths(ratios));
    }
    moved
}

/// Gives each window of `ratios` its share of the viewport of
/// `display_entity`, at most the whole viewport, while bringing single-row
/// heights to the display's viewport height and capping stacked row heights at
/// the viewport height so a display shrink does not queue a height taller than
/// the display in `ResizeMarker` (stacks are binpacked by layout once the
/// resize finishes).
pub(crate) fn apply_width_ratios(
    world: &mut World,
    display_entity: Entity,
    ratios: EntityHashMap<f64>,
) {
    let Some(viewport) = viewport_size(world, display_entity) else {
        return;
    };
    if viewport.x <= 0 {
        return;
    }
    let config = world.resource::<Config>().clone();
    let mut stacked = EntityHashSet::default();
    for strip in world.query::<&LayoutStrip>().iter(world) {
        for column in strip.columns() {
            if matches!(column, Column::Stack(items) if items.len() > 1) {
                for entity in column.window_iter() {
                    if !strip.is_full_height_stack(entity, &config) {
                        stacked.insert(entity);
                    }
                }
            }
        }
    }
    for (entity, ratio) in ratios {
        if world.get::<Unmanaged>(entity).is_some() {
            continue;
        }
        world.commands().set_oversized_width(entity, false);
        let Some(size) = pending_size(world, entity) else {
            continue;
        };
        let target_width = round_px(ratio * f64::from(viewport.x)).min(viewport.x);
        let target_height = if viewport.y > 0 {
            let min_h = world.get::<MinimumHeight>(entity).map_or(0, |min| min.0);
            let max_h = world.get::<MaximumHeight>(entity).map(|max| max.0);
            if stacked.contains(&entity) {
                size.y.min(viewport.y).max(min_h)
            } else {
                max_h
                    .map_or(viewport.y, |max| viewport.y.min(max))
                    .max(min_h)
            }
        } else {
            size.y
        };
        let has_resize = world.get::<ResizeMarker>(entity).is_some();
        if (target_width - size.x).abs() <= 1 && (!has_resize || target_height == size.y) {
            continue;
        }
        world
            .commands()
            .resize_entity(entity, Size::new(target_width, target_height));
    }
}

#[derive(Default, Resource)]
pub struct DisplayReconcileState {
    pending: Option<Timer>,
    retry_index: usize,
    verify_again: bool,
    /// The displays present when the latest burst began. macOS refiles a
    /// window between two of them only because the arrangement changed.
    kept: EntityHashSet,
}

impl DisplayReconcileState {
    #[must_use]
    pub fn is_settling(&self) -> bool {
        self.pending.is_some() && self.verify_again
    }

    /// Whether no display reconciliation timer is pending.
    #[must_use]
    pub fn is_idle(&self) -> bool {
        self.pending.is_none()
    }

    /// Whether a display change is still in progress: its burst began, and
    /// its last pass has not run yet.
    pub(crate) fn is_reconciling(&self) -> bool {
        self.pending.is_some()
    }

    /// Whether `a` and `b` are two displays that were present when the
    /// latest burst began.
    pub(crate) fn both_kept(&self, a: Entity, b: Entity) -> bool {
        a != b && self.kept.contains(&a) && self.kept.contains(&b)
    }

    /// Starts a burst, or restarts the settle delay of the one in progress.
    fn restart(&mut self, commands: &mut Commands) {
        // Every later event of the burst only restarts the timer, so the
        // homes are taken before macOS moves or destroys any Space.
        if self.pending.is_none() {
            commands.queue(DisplayHomes::freeze);
            commands.queue(|world: &mut World| {
                let kept = world
                    .query_filtered::<Entity, With<Display>>()
                    .iter(world)
                    .collect();
                world.resource_mut::<Self>().kept = kept;
            });
        }
        self.pending = Some(Timer::new(DISPLAY_SETTLE_DELAY, TimerMode::Once));
        self.retry_index = 0;
        self.verify_again = true;
    }

    /// Defers applying an empty or incomplete display scan. Returns `true` when
    /// the caller should skip this scan - either because another bounded retry
    /// was scheduled, or because the scan is still empty after retries and the
    /// current layout should be preserved until a display returns.
    fn defer_incomplete_scan(&mut self, empty: bool) -> bool {
        if let Some(&delay) = DISPLAY_RETRY_DELAYS.get(self.retry_index) {
            self.retry_index += 1;
            warn!("Display list is incomplete; retrying in {delay:?}");
            self.pending = Some(Timer::new(delay, TimerMode::Once));
            return true;
        }
        if empty {
            warn!(
                "Display list is still empty after retries; keeping current layout until a display returns"
            );
            self.verify_again = false;
            return true;
        }
        warn!("Display list is still incomplete after retries; applying the latest scan");
        false
    }

    /// The pass that applies now.
    fn pass(&self) -> Pass {
        if self.verify_again {
            Pass::First
        } else {
            Pass::Final
        }
    }
}

pub struct DisplayEventsPlugin;

impl Plugin for DisplayEventsPlugin {
    fn build(&self, app: &mut App) {
        app.init_resource::<DisplayReconcileState>()
            .init_resource::<DisplayHomes>()
            .init_resource::<super::shown_space::ShownSpaceCheck>()
            .init_resource::<DockRereads>()
            .add_systems(
                PreUpdate,
                (
                    display_change_handler,
                    reconcile_displays,
                    super::shown_space::check_shown_spaces.run_if(
                        |check: Res<super::shown_space::ShownSpaceCheck>| check.is_pending(),
                    ),
                )
                    .chain()
                    .in_set(super::PreUpdateSet::Dispatch),
            )
            .add_systems(
                PreUpdate,
                screen_parameters_handler.in_set(super::PreUpdateSet::Dispatch),
            )
            .add_observer(read_display_properties_trigger)
            .add_observer(set_dock)
            .add_observer(cleanup_active_display_marker);
    }
}

#[instrument(level = Level::DEBUG, skip_all, fields(entity = ?trigger.entity))]
fn cleanup_active_display_marker(
    trigger: On<Add<ActiveDisplayMarker>>,
    displays: Query<(Entity, Has<ActiveDisplayMarker>), With<Display>>,
    mut commands: Commands,
) {
    for (entity, active) in displays {
        if active
            && entity != trigger.entity
            && let Ok(mut cmd) = commands.get_entity(entity)
        {
            debug!("Display id {entity} lost active marker.");
            cmd.try_remove::<ActiveDisplayMarker>();
        }
    }
}

type ActiveStrip = (With<LayoutStrip>, With<ActiveWorkspaceMarker>);

/// Handles display change events.
///
/// macOS can make another display active for a moment while one goes to the
/// Space that the engine asked for. The engine stays on that display, unless
/// the user chooses a focus meanwhile. It also stays where the user is while the
/// overview is open.
#[instrument(level = Level::DEBUG, skip_all)]
fn display_change_handler(
    mut messages: MessageReader<Event>,
    (hold, switch): (Res<FocusHold>, Res<SpaceSwitch>),
    (overview, active_strip): (Option<ResMut<Overview>>, Query<&ChildOf, ActiveStrip>),
    displays: Query<(&Display, Entity, Has<ActiveDisplayMarker>)>,
    windows: Query<Entity, With<Window>>,
    window_manager: Res<WindowManager>,
    mut commands: Commands,
) {
    if !messages
        .read()
        .any(|event| matches!(event, Event::DisplayChanged))
        || (switch.is_pending() && hold.waits_for_space())
    {
        return;
    }

    for window in windows {
        if let Ok(mut cmd) = commands.get_entity(window) {
            cmd.try_insert(RefreshWindowSizeOnFocus);
        }
    }

    let Ok(active_id) = window_manager.active_display_id() else {
        error!("Unable to get active display id!");
        return;
    };

    // While the overview is open, the keyboard stays where the user is.
    let stays_on = overview
        .filter(|overview| overview.is_open())
        .and_then(|overview| Some((overview, active_strip.iter().next()?.parent())));
    if let Some((mut overview, here)) = stays_on
        && displays
            .iter()
            .any(|(display, entity, _)| display.id() == active_id && entity != here)
    {
        overview.missed_focus();
        return;
    }

    for (display, entity, focused) in displays {
        let display_id = display.id();
        if !focused
            && display_id == active_id
            && let Ok(mut cmd) = commands.get_entity(entity)
        {
            debug!("Display id {display_id} is active");
            cmd.try_insert(ActiveDisplayMarker);
        }
    }
    commands.trigger(SendMessageTrigger(Event::SpaceChanged));
}

#[derive(SystemParam)]
pub(crate) struct ReconcileDisplaysEnv<'w, 's> {
    docks: Query<'w, 's, &'static DockPosition>,
    config: Res<'w, Config>,
    window_manager: Res<'w, WindowManager>,
    time: Res<'w, Time>,
    state: ResMut<'w, DisplayReconcileState>,
}

/// Strips whose `Position` was reset directly to the new display's padded
/// viewport during display reconciliation, so `refresh_display_layout` does
/// not shift them a second time by the old display delta.
#[derive(Default, Resource)]
struct ResetStripOrigins(EntityHashSet);

/// Raw display bounds (for off-screen parking) paired with the padded,
/// dock-inset viewport (for visible and restorable strip origins).
fn display_bounds_and_viewport(world: &World, display_entity: Entity) -> Option<(IRect, IRect)> {
    let display = world.get::<Display>(display_entity)?;
    let raw = display.bounds();
    let viewport = world.get_resource::<Config>().map_or(raw, |config| {
        display.actual_display_bounds(world.get::<DockPosition>(display_entity), config)
    });
    Some((raw, viewport))
}

fn snapshot_previous_displays(
    workspaces: &Query<(&LayoutStrip, Entity, Option<&ChildOf>)>,
    displays: &Query<(&mut Display, Entity)>,
    docks: &Query<&DockPosition>,
    config: &Config,
) -> (ViewportWidths, HashMap<Entity, PreviousParent>) {
    let previous_bounds: HashMap<Entity, IRect> = displays
        .iter()
        .map(|(display, entity)| (entity, display.bounds()))
        .collect();
    // `move_display` changes each display at once, before the queued width
    // snapshots run, so they take the viewport widths from before the scan.
    let previous_viewports: HashMap<Entity, IRect> = displays
        .iter()
        .map(|(display, entity)| {
            let viewport = display.actual_display_bounds(docks.get(entity).ok(), config);
            (entity, viewport)
        })
        .collect();
    let previous_widths: ViewportWidths = previous_viewports
        .iter()
        .map(|(&entity, viewport)| (entity, viewport.width()))
        .collect();
    let previous_parents: HashMap<Entity, PreviousParent> = workspaces
        .iter()
        .filter_map(|(_, entity, child)| {
            let parent = child?.parent();
            let bounds = *previous_bounds.get(&parent)?;
            let viewport = *previous_viewports.get(&parent)?;
            Some((entity, PreviousParent { bounds, viewport }))
        })
        .collect();
    (previous_widths, previous_parents)
}

/// Full reconciliation of the ECS display set against the OS truth.
///
/// Runs after a brief quiet period following wake or a display notification.
/// macOS may report an empty or incomplete display list during reconfiguration;
/// applying that transient list would orphan every workspace. A successful
/// scan refreshes both display ownership and the positions of its strips.
pub(crate) fn reconcile_displays(
    mut messages: MessageReader<Event>,
    workspaces: Query<(&LayoutStrip, Entity, Option<&ChildOf>)>,
    mut displays: Query<(&mut Display, Entity)>,
    mut env: ReconcileDisplaysEnv,
    mut commands: Commands,
) {
    let needs_reconcile = messages.read().fold(false, |changed, event| {
        changed
            | matches!(
                event,
                Event::SystemWoke { .. }
                    | Event::ScreenUnlocked
                    | Event::DisplayAdded { .. }
                    | Event::DisplayRemoved { .. }
                    | Event::DisplayMoved { .. }
                    | Event::DisplayResized { .. }
                    | Event::DisplayConfigured { .. }
            )
    });
    if needs_reconcile {
        env.state.restart(&mut commands);
        return;
    }

    let Some(timer) = env.state.pending.as_mut() else {
        return;
    };
    timer.tick(env.time.delta());
    if !timer.is_finished() {
        return;
    }
    env.state.pending = None;

    debug!("Reconciling displays against OS after wake / resize / configure");

    let mut present_displays: HashMap<CGDirectDisplayID, _> = env
        .window_manager
        .0
        .present_displays()
        .into_iter()
        .map(|(display, workspaces)| (display.id(), (display, workspaces)))
        .collect();
    let incomplete = present_displays.is_empty()
        || present_displays
            .values()
            .any(|(_, spaces)| spaces.is_empty());
    if incomplete && env.state.defer_incomplete_scan(present_displays.is_empty()) {
        return;
    }

    let (previous_widths, previous_parents) =
        snapshot_previous_displays(&workspaces, &displays, &env.docks, &env.config);
    let existing_displays: HashMap<CGDirectDisplayID, _> = displays
        .iter()
        .map(|(display, workspaces)| (display.id(), (display, workspaces)))
        .collect();
    let present_ids = present_displays.keys().copied().collect::<HashSet<_>>();
    let existing_ids = existing_displays.keys().copied().collect::<HashSet<_>>();

    // Displays that vanished while we were away (e.g. unplugged during sleep).
    for display_id in existing_ids.difference(&present_ids) {
        let Some((display, _)) = existing_displays.get(display_id) else {
            error!("Unable to find removed display: {display_id}");
            continue;
        };
        remove_display(display, &workspaces, &displays, &mut commands);
    }

    // Displays that appeared while we were away.
    for display_id in present_ids.difference(&existing_ids) {
        let Some((display, workspace_ids)) = present_displays.remove(display_id) else {
            error!("Unable to find added display: {display_id}");
            continue;
        };
        add_display(
            display,
            &workspace_ids,
            &workspaces,
            &env.config,
            &mut commands,
        );
    }

    // Displays that are still present: refresh their bounds (resolution or
    // menubar may have changed) and re-home any workspaces that drifted.
    for display_id in present_ids.intersection(&existing_ids) {
        let Some((display, workspace_ids)) = present_displays.remove(display_id) else {
            continue;
        };
        move_display(
            display,
            &workspace_ids,
            &mut displays,
            &workspaces,
            DisplayContext {
                docks: &env.docks,
                config: &env.config,
                previous_widths: &previous_widths,
            },
            &mut commands,
        );
    }

    let pass = env.state.pass();
    let mut previous_parents = previous_parents;
    commands.queue(move |world: &mut World| {
        finish_display_reconcile(world, pass, &mut previous_parents);
    });
    commands.trigger(SendMessageTrigger(Event::DisplayChanged));
    if env.state.verify_again {
        // A begin-configuration callback can precede the final macOS space
        // assignment even after a quiet period. Verify once more without
        // requiring a second notification from Core Graphics, with a fresh
        // incomplete-scan retry budget so Pass::Final never applies an empty
        // scan immediately after Pass::First exhausted its retries.
        env.state.verify_again = false;
        env.state.retry_index = 0;
        env.state.pending = Some(Timer::new(DISPLAY_VERIFY_DELAY, TimerMode::Once));
    }
}

fn finish_display_reconcile(
    world: &mut World,
    pass: Pass,
    previous_parents: &mut HashMap<Entity, PreviousParent>,
) {
    world.init_resource::<ResetStripOrigins>();
    DisplayHomes::settle(world, pass);
    super::native_membership::NativeMembership::display_pass(world);
    if let Some(reset) = world.remove_resource::<ResetStripOrigins>() {
        for entity in reset.0 {
            previous_parents.remove(&entity);
        }
    }
    refresh_display_layout(world, previous_parents);
    if pass == Pass::Final
        && world.resource::<Config>().display_layout_policy()
            == crate::config::DisplayLayoutPolicy::Rules
    {
        super::display_rules::apply_after_display_change(world);
    }
}

/// Moves the `admitted` windows, which macOS reports in `space` on `display`,
/// out of their strips on other spaces. Each source strip's windows keep their
/// columns and join the end of the space's strip, so each native space keeps
/// one strip.
pub(crate) fn migrate_windows_to_space(
    world: &mut World,
    display: Entity,
    space: WorkspaceId,
    admitted: &EntityHashSet,
) {
    let Some((_, viewport)) = display_bounds_and_viewport(world, display) else {
        return;
    };
    let mut sources: Vec<_> = world
        .query::<(Entity, &LayoutStrip, Has<NativeFullscreenMarker>)>()
        .iter(world)
        .filter_map(|(entity, strip, fullscreen)| {
            if fullscreen || strip.id() == space {
                return None;
            }
            let members: EntityHashSet = strip
                .window_iter()
                .filter(|member| admitted.contains(member))
                .collect();
            (!members.is_empty()).then_some((entity, strip.id(), strip.virtual_index, members))
        })
        .collect();
    sources.sort_by_key(|(_, id, index, _)| (*id, *index));
    if !sources.is_empty() {
        compact_workspace_strips(world, space);
    }
    let mut affected = HashSet::new();
    for (source, source_space, _, members) in sources {
        let ratios = take_migrating_widths(world, source, display, &members);
        let mut extracted = LayoutStrip::new(space, 0);
        if let Some(mut strip) = world.get_mut::<LayoutStrip>(source) {
            strip.extract_windows_into(&members, &mut extracted);
        }
        if !extracted.is_empty() {
            place_extracted_strip(world, display, viewport, space, extracted);
            apply_width_ratios(world, display, ratios);
        }
        affected.insert(source_space);
    }
    for source in affected {
        compact_workspace_strips(world, source);
    }
}

fn place_extracted_strip(
    world: &mut World,
    display_entity: Entity,
    viewport: IRect,
    target_space_id: WorkspaceId,
    mut extracted: LayoutStrip,
) {
    let retains_focus = extracted
        .window_iter()
        .any(|entity| world.get::<FocusedMarker>(entity).is_some());
    let target = world
        .query::<(
            Entity,
            &LayoutStrip,
            Has<ActiveWorkspaceMarker>,
            Has<SelectedVirtualMarker>,
            Has<NativeFullscreenMarker>,
        )>()
        .iter(world)
        .filter(|(_, strip, _, _, fullscreen)| !fullscreen && strip.id() == target_space_id)
        .min_by_key(|(_, strip, active, selected, _)| (!active, !selected, strip.virtual_index))
        .map(|(entity, ..)| entity);

    let strip_entity = if let Some(dst_entity) = target {
        if let Some(mut dst_strip) = world.get_mut::<LayoutStrip>(dst_entity) {
            dst_strip.append_strip(&mut extracted);
        }
        let any_selected = world
            .query::<(&LayoutStrip, Has<SelectedVirtualMarker>)>()
            .iter(world)
            .any(|(strip, selected)| strip.id() == target_space_id && selected);
        if !any_selected {
            world
                .entity_mut(dst_entity)
                .remove::<PreviousStripPosition>()
                .insert((Position(viewport.min), SelectedVirtualMarker));
            if let Some(mut reset) = world.get_resource_mut::<ResetStripOrigins>() {
                reset.0.insert(dst_entity);
            }
        }
        dst_entity
    } else {
        world
            .spawn((
                Position(viewport.min),
                extracted,
                ChildOf(display_entity),
                SelectedVirtualMarker,
            ))
            .id()
    };
    if retains_focus {
        world.entity_mut(strip_entity).insert(ActiveWorkspaceMarker);
    }
}

/// Keeps the desktops of `workspace_id`, empty ones too, numbered from `0`
/// without a gap, and shows the first when the Space shows none. The desktops
/// of a Space that has no display and no windows go.
pub(crate) fn compact_workspace_strips(world: &mut World, workspace_id: WorkspaceId) {
    let mut rows = world
        .query::<(
            Entity,
            &LayoutStrip,
            Has<SelectedVirtualMarker>,
            Option<&ChildOf>,
            Has<NativeFullscreenMarker>,
        )>()
        .iter(world)
        .filter(|(_, strip, _, _, fullscreen)| !fullscreen && strip.id() == workspace_id)
        .map(|(entity, strip, selected, child, _)| {
            let parent = child.map(ChildOf::parent);
            (
                strip.virtual_index,
                entity,
                strip.is_empty(),
                selected,
                parent,
            )
        })
        .collect::<Vec<_>>();
    rows.sort_unstable();

    let empty = rows.iter().all(|(_, _, empty, _, _)| *empty);
    if empty && rows.iter().all(|(_, _, _, _, parent)| parent.is_none()) {
        for (_, entity, ..) in rows {
            world.despawn(entity);
        }
        return;
    }
    for (number, &(index, entity, ..)) in (0..).zip(&rows) {
        if index != number
            && let Some(mut strip) = world.get_mut::<LayoutStrip>(entity)
        {
            strip.virtual_index = number;
        }
    }
    if let Some(&(_, first, _, _, parent)) = rows.first()
        && !rows.iter().any(|(_, _, _, selected, _)| *selected)
    {
        show_first_strip(world, first, parent, !empty);
    }
}

/// Brings strip `strip_entity` out of the corner. `select` makes it the strip
/// that its Space shows.
fn show_first_strip(world: &mut World, strip_entity: Entity, parent: Option<Entity>, select: bool) {
    if let Some(prev) = world
        .entity_mut(strip_entity)
        .take::<PreviousStripPosition>()
    {
        if let Some(mut pos) = world.get_mut::<Position>(strip_entity) {
            pos.0 = prev.origin;
        }
    } else if world.get::<SelectedVirtualMarker>(strip_entity).is_none()
        && let Some(display_entity) = parent
        && let Some((_, viewport)) = display_bounds_and_viewport(world, display_entity)
        && let Some(mut pos) = world.get_mut::<Position>(strip_entity)
    {
        pos.0 = viewport.min;
        if let Some(mut reset) = world.get_resource_mut::<ResetStripOrigins>() {
            reset.0.insert(strip_entity);
        }
    }
    if select {
        world.entity_mut(strip_entity).insert(SelectedVirtualMarker);
    }
}

#[derive(Clone, Copy)]
struct PreviousParent {
    bounds: IRect,
    viewport: IRect,
}

/// Rebases a strip scroll `origin` from `previous` onto `(display_bounds, viewport)`.
/// When `rescaled` is true and the viewport width changed, scales the
/// horizontal scroll offset in lockstep with `apply_width_ratios` while
/// staying in the pre-Dock-shift coordinate frame so any pending
/// `ViewportMoved` from `SetDock` applies exactly once in `follow_viewport`.
fn rebase_strip_origin(
    origin: Origin,
    previous: Option<PreviousParent>,
    display_bounds: IRect,
    viewport: IRect,
    pending_viewport_move: IVec2,
    rescaled: bool,
) -> Origin {
    let Some(previous) = previous else {
        return viewport.min - pending_viewport_move;
    };
    let y = origin.y + display_bounds.min.y - previous.bounds.min.y;
    let prev_w = previous.viewport.width();
    let new_w = viewport.width();
    if !rescaled || prev_w <= 0 || new_w <= 0 || prev_w == new_w {
        return Origin::new(origin.x + display_bounds.min.x - previous.bounds.min.x, y);
    }
    let scale = f64::from(new_w) / f64::from(prev_w);
    let rel_x = f64::from(origin.x - previous.viewport.min.x);
    let base_x = previous.viewport.min.x + display_bounds.min.x - previous.bounds.min.x;
    Origin::new(base_x + round_px(rel_x * scale), y)
}

/// Rebases `Position`, `PreviousStripPosition`, and `RepositionMarker` on
/// `strip_entity` from `previous_parent` onto `(display_bounds, viewport)`.
fn rebase_strip_positions(
    world: &mut World,
    strip_entity: Entity,
    previous_parent: Option<PreviousParent>,
    display_bounds: IRect,
    viewport: IRect,
    pending_viewport_move: IVec2,
    rescaled: bool,
) {
    let hidden = world.get::<PreviousStripPosition>(strip_entity).is_some();
    let rebase = |origin: Origin| {
        rebase_strip_origin(
            origin,
            previous_parent,
            display_bounds,
            viewport,
            pending_viewport_move,
            rescaled,
        )
    };
    if let Some(mut position) = world.get_mut::<Position>(strip_entity) {
        let origin = if hidden {
            display_bounds.max - PARKED_STRIP_SLIVER
        } else {
            rebase(position.0)
        };
        if position.0 != origin {
            position.0 = origin;
        }
    }
    if let Some(mut previous) = world.get_mut::<PreviousStripPosition>(strip_entity) {
        previous.origin = rebase(previous.origin);
    }
    if let Some(mut target) = world.get_mut::<RepositionMarker>(strip_entity) {
        target.0 = if hidden {
            display_bounds.max - PARKED_STRIP_SLIVER
        } else {
            rebase(target.0)
        };
    }
}

/// Rebase each strip onto its current display and ask the layout and OS writers
/// to replay window frames. This also covers wakeups where macOS moved windows
/// without changing the reported display geometry.
fn refresh_display_layout(world: &mut World, previous_parents: &HashMap<Entity, PreviousParent>) {
    let strips = world
        .query_filtered::<Entity, With<LayoutStrip>>()
        .iter(world)
        .collect::<Vec<_>>();
    let focused = world
        .query_filtered::<Entity, With<FocusedMarker>>()
        .iter(world)
        .next();

    for strip_entity in strips {
        refresh_strip_layout(
            world,
            strip_entity,
            previous_parents.get(&strip_entity).copied(),
            focused,
        );
    }
}

/// Lays out a strip that has moved here from display `from`, or from none, as
/// when macOS names the display of a Space late. During a display pass,
/// [`refresh_display_layout`] does so for every strip at the end.
pub(crate) fn refresh_moved_strip(world: &mut World, strip_entity: Entity, from: Option<Entity>) {
    if world.contains_resource::<ResetStripOrigins>() {
        return;
    }
    let previous = from
        .and_then(|from| display_bounds_and_viewport(world, from))
        .map(|(bounds, viewport)| PreviousParent { bounds, viewport });
    let focused = world
        .query_filtered::<Entity, With<FocusedMarker>>()
        .iter(world)
        .next();
    refresh_strip_layout(world, strip_entity, previous, focused);
}

/// Drops stale native-resize and deferred frame-read state for windows on a
/// strip whose display bounds changed, skipping any window currently held by an
/// active pointer resize.
fn clear_stale_resize_and_frame_reads(world: &mut World, windows: &[Entity]) {
    let now = world.resource::<Time>().elapsed();
    let stale: Vec<Entity> = windows
        .iter()
        .copied()
        .filter(|&entity| {
            !world
                .get_resource::<crate::ecs::drag::PointerResize>()
                .is_some_and(|gesture| gesture.resizes(entity, now))
        })
        .collect();
    crate::ecs::drag::tiling::supersede_native_resize_in_world(world, &stale);
    for entity in stale {
        let unread = world
            .entity_mut(entity)
            .take::<crate::ecs::systems::DeferredFrameRead>();
        if unread.is_some() {
            crate::ecs::drag::tiling::write_size_again(world, entity);
        }
    }
}

fn refresh_strip_layout(
    world: &mut World,
    strip_entity: Entity,
    previous_parent: Option<PreviousParent>,
    focused: Option<Entity>,
) {
    // macOS owns native fullscreen window geometry; rebasing or marking these strips
    // changed fights the OS and causes frame jitter on display changes.
    if world.get::<NativeFullscreenMarker>(strip_entity).is_some()
        || world
            .get::<LayoutStrip>(strip_entity)
            .is_some_and(LayoutStrip::is_fullscreen)
    {
        return;
    }
    let Some(display_entity) = world.get::<ChildOf>(strip_entity).map(ChildOf::parent) else {
        return;
    };
    let Some(display_bounds) = world.get::<Display>(display_entity).map(Display::bounds) else {
        return;
    };
    let Some(viewport) = viewport_rect(world, display_entity) else {
        return;
    };
    let rescaled_widths = if let Some(saved) = world
        .entity_mut(strip_entity)
        .take::<OrphanedWindowWidths>()
    {
        let members: EntityHashSet = world
            .get::<LayoutStrip>(strip_entity)
            .map(|strip| strip.window_iter().collect())
            .unwrap_or_default();
        let remaining: EntityHashMap<f64> = saved
            .0
            .into_iter()
            .filter(|(entity, _)| members.contains(entity))
            .collect();
        let any = !remaining.is_empty();
        apply_width_ratios(world, display_entity, remaining);
        any
    } else {
        false
    };
    let previous_bounds = previous_parent.map(|prev| prev.bounds);
    let rescaled = previous_parent
        .is_some_and(|prev| rescaled_widths || prev.bounds.width() != display_bounds.width());
    if previous_bounds.is_none() || rescaled {
        // A rescued orphan or rescaled strip has no usable pre-change manual offset.
        world.entity_mut(strip_entity).remove::<ManualStripOffset>();
    }
    let pending_viewport_move = world
        .get::<ViewportMoved>(display_entity)
        .map_or(IVec2::ZERO, |moved| moved.0);
    let hidden = world.get::<PreviousStripPosition>(strip_entity).is_some();
    let scrolling = !hidden && world.get::<Scrolling>(strip_entity).is_some();
    rebase_strip_positions(
        world,
        strip_entity,
        previous_parent,
        display_bounds,
        viewport,
        pending_viewport_move,
        rescaled,
    );

    let Some(mut strip) = world.get_mut::<LayoutStrip>(strip_entity) else {
        return;
    };
    let windows = strip.all_windows();
    strip.set_changed();
    // Only strips whose display bounds changed (or that acquired a new display)
    // drop stale native-resize and deferred-read state; wake bursts and
    // untouched displays leave active edge-resizes, refusals, and deferred
    // frame reads intact.
    if previous_bounds != Some(display_bounds) {
        clear_stale_resize_and_frame_reads(world, &windows);
    }
    if !hidden
        && !scrolling
        && let Some(focused) = focused.filter(|focused| windows.contains(focused))
    {
        world
            .entity_mut(focused)
            .insert(EnsureVisibleMarker { snap: true });
    }
    for window in windows {
        if let Some(mut layout) = world.get_mut::<LayoutPosition>(window) {
            layout.set_changed();
        }
        if let Some(mut position) = world.get_mut::<Position>(window) {
            position.set_changed();
        }
        if !scrolling && world.get::<Unmanaged>(window).is_none() {
            world
                .entity_mut(window)
                .insert(VerifyWindowPosition::after_slide());
        }
    }
}

/// The strip viewport width each display had before a reconcile pass.
type ViewportWidths = HashMap<Entity, i32>;

/// What [`move_display`] reads about the displays beside the scan.
struct DisplayContext<'a, 'w, 's, 'd> {
    docks: &'a Query<'w, 's, &'d DockPosition>,
    config: &'a Config,
    previous_widths: &'a ViewportWidths,
}

#[instrument(level = Level::DEBUG, skip_all, fields(display_id = added_display.id()))]
fn add_display(
    added_display: Display,
    workspace_ids: &[WorkspaceId],
    existing_strips: &Query<(&LayoutStrip, Entity, Option<&ChildOf>)>,
    config: &Config,
    commands: &mut Commands,
) {
    let display_id = added_display.id();
    debug!("Display Added: {display_id}");

    // Dock/notch properties arrive via `ReadDisplayProperties` immediately
    // afterwards, and `refresh_display_layout` + `ViewportMoved` place newly
    // spawned strips onto the final viewport origin.
    let initial_viewport = added_display.actual_display_bounds(None, config);
    let display_entity = commands.spawn(added_display).id();
    commands.trigger(ReadDisplayProperties(display_entity, false));

    reparent_existing_workspaces(
        workspace_ids,
        display_entity,
        &initial_viewport,
        existing_strips,
        commands,
    );
}

/// After the orphan timeout, the windows of the strip float.
pub(crate) fn orphan_strip(
    strip: &LayoutStrip,
    entity: Entity,
    display_entity: Entity,
    commands: &mut Commands,
) {
    // Queue display-home and width snapshots before detaching ChildOf or
    // despawning the source Display.
    commands.queue(move |world: &mut World| {
        DisplayHomes::freeze_display(world, display_entity);
        remember_strip_widths(world, entity);
    });
    let timeout = Timeout::new(
        Duration::from_secs(ORPHANED_SPACES_TIMEOUT_SEC),
        Some(format!(
            "Orphaned strip {} ({strip}) could not be re-inserted after {ORPHANED_SPACES_TIMEOUT_SEC}s.",
            strip.id()
        )),
        commands,
    );
    if let Ok(mut commands) = commands.get_entity(entity) {
        commands.try_insert(timeout);
    }
    if let Ok(mut commands) = commands.get_entity(display_entity) {
        commands.detach_child(entity);
    }
}

#[instrument(level = Level::DEBUG, skip_all, fields(display_id = removed_display.id()))]
fn remove_display(
    removed_display: &Display,
    workspaces: &Query<(&LayoutStrip, Entity, Option<&ChildOf>)>,
    displays: &Query<(&mut Display, Entity)>,
    commands: &mut Commands,
) {
    let display_id = removed_display.id();
    debug!("Display Removed: {display_id:?}");
    let Some((display, display_entity)) = displays
        .into_iter()
        .find(|(display, _)| display.id() == display_id)
    else {
        error!("Unable to find removed display!");
        return;
    };

    for (strip, entity, _) in workspaces
        .into_iter()
        .filter(|(_, _, child)| child.is_some_and(|child| child.parent() == display_entity))
    {
        let display_id = display.id();
        debug!(
            "orphaning strip {} after removal of display {display_id}.",
            strip.id(),
        );
        orphan_strip(strip, entity, display_entity, commands);
    }

    if let Ok(mut commands) = commands.get_entity(display_entity) {
        commands.try_despawn();
    }
}

#[instrument(level = Level::DEBUG, skip_all, fields(display_id = moved_display.id()))]
fn move_display(
    moved_display: Display,
    workspace_ids: &[WorkspaceId],
    displays: &mut Query<(&mut Display, Entity)>,
    existing_strips: &Query<(&LayoutStrip, Entity, Option<&ChildOf>)>,
    context: DisplayContext,
    commands: &mut Commands,
) {
    let display_id = moved_display.id();
    debug!("Display Moved: {display_id:?}");
    let Some((mut display, display_entity)) = displays
        .iter_mut()
        .find(|(display, _)| display.id() == display_id)
    else {
        error!("Unable to find moved display!");
        return;
    };
    // A scan has no name, notch height, or configured menu bar override,
    // which only AppKit and Config populate in `ReadDisplayProperties`.
    let name = moved_display.name().or(display.name()).map(str::to_owned);
    let notch_height = display.notch_height();
    let menubar_height_override = display.menubar_height_override();
    *display = moved_display.with_name(name);
    display.set_notch_height(notch_height);
    display.set_menubar_height_override(menubar_height_override);
    commands.trigger(ReadDisplayProperties(display_entity, false));

    // A new resolution or scaling keeps the display, and its strips keep the
    // share of the viewport each window had, as on a display swap. Later
    // passes of the burst see the width already changed, so this scales once.
    let width = display
        .actual_display_bounds(context.docks.get(display_entity).ok(), context.config)
        .width();
    if let Some(&previous) = context.previous_widths.get(&display_entity)
        && previous != width
    {
        debug!("display {display_id} viewport width changed from {previous} to {width}");
        for (_, strip_entity, child) in existing_strips {
            if child.is_some_and(|child| child.parent() == display_entity) {
                commands.queue(move |world: &mut World| {
                    remember_strip_widths(world, strip_entity);
                });
            }
        }
    }

    let viewport =
        display.actual_display_bounds(context.docks.get(display_entity).ok(), context.config);
    reparent_existing_workspaces(
        workspace_ids,
        display_entity,
        &viewport,
        existing_strips,
        commands,
    );
}

fn reparent_existing_workspaces(
    workspace_ids: &[WorkspaceId],
    display_entity: Entity,
    viewport: &IRect,
    existing_strips: &Query<(&LayoutStrip, Entity, Option<&ChildOf>)>,
    commands: &mut Commands,
) {
    // Verifies that a moved display has all the workspaces which it owns.
    for &id in workspace_ids {
        let mut found = false;
        for (strip, entity, child) in existing_strips {
            if strip.id() == id {
                found = true;
                if child.is_none_or(|child| child.parent() != display_entity) {
                    if child.is_some() {
                        commands.queue(move |world: &mut World| {
                            remember_strip_widths(world, entity);
                        });
                    }
                    // Re-parent this workspace
                    if let Ok(mut cmd) = commands.get_entity(entity) {
                        debug!("reparenting workspace {id} to display {display_entity}");
                        cmd.try_remove::<Timeout>()
                            .try_remove::<ChildOf>()
                            .try_insert(ChildOf(display_entity));
                    }
                }
            }
        }

        if !found {
            // New workspace.
            let origin = viewport.min;
            debug!("new workspace {id} on display {display_entity}");
            commands.spawn_layout_strip(LayoutStrip::new(id, 0), origin, display_entity, false);
        }
    }
}

/// How long after the Dock reports a change the engine reads every display
/// again. The Dock settled within 0.8 s when measured, and macOS can
/// publish the matching work area later than that or never.
const DOCK_REREADS: [Duration; 2] = [Duration::from_millis(500), Duration::from_secs(2)];

/// The rereads of every display for a Dock change.
#[derive(Default, Resource)]
enum DockRereads {
    #[default]
    None,
    /// A Dock change arrived this frame. Its rereads count from the next
    /// frame's time, since the pump may have waited long after this frame's
    /// time was taken.
    Requested,
    /// The times still to come.
    Due(Vec<Duration>),
}

/// Reads every display's properties again when macOS reports that a
/// display's parameters changed, and after the Dock reports a change, so a
/// Dock that shows, hides, moves, or resizes while the engine runs updates
/// the usable area.
fn screen_parameters_handler(
    mut messages: MessageReader<Event>,
    mut rereads: ResMut<DockRereads>,
    time: Res<Time>,
    displays: Query<Entity, With<Display>>,
    mut commands: Commands,
) {
    let now = time.elapsed();
    if matches!(*rereads, DockRereads::Requested) {
        *rereads = DockRereads::Due(DOCK_REREADS.iter().map(|after| now + *after).collect());
    }
    let mut read = false;
    if let DockRereads::Due(times) = &mut *rereads {
        let pending = times.len();
        times.retain(|at| *at > now);
        read = times.len() < pending;
        if times.is_empty() {
            *rereads = DockRereads::None;
        }
    }
    for event in messages.read() {
        match event {
            Event::ScreenParametersChanged => read = true,
            Event::MenuBarHiddenChanged { .. } => {
                read = true;
                *rereads = DockRereads::Requested;
            }
            Event::DockDidChangePref { .. } | Event::DockDidRestart { .. } => {
                *rereads = DockRereads::Requested;
            }
            _ => {}
        }
    }
    if read {
        for entity in displays {
            commands.trigger(ReadDisplayProperties(entity, true));
        }
    }
}

/// Resizes every tiled window on `display_entity` to its `WidthRatio` share of
/// the display's current viewport.
fn resize_display_to_shares(world: &mut World, display_entity: Entity) {
    let strip_entities: Vec<Entity> = world
        .query_filtered::<(Entity, &ChildOf), (
            With<LayoutStrip>,
            bevy::ecs::query::Without<NativeFullscreenMarker>,
        )>()
        .iter(world)
        .filter_map(|(entity, child)| (child.parent() == display_entity).then_some(entity))
        .collect();
    let mut ratios = EntityHashMap::default();
    for strip_entity in strip_entities {
        if let Some(strip) = world.get::<LayoutStrip>(strip_entity) {
            ratios.extend(strip_width_ratios(world, strip));
        }
    }
    if !ratios.is_empty() {
        apply_width_ratios(world, display_entity, ratios);
    }
}

/// Stores a display's Dock position. When the display already has strips,
/// it is marked with how far its usable area's corner moved, so the layout
/// moves its strips for the new area, and a side Dock width change resizes
/// its tiled windows to keep their width shares.
fn set_dock(
    trigger: On<SetDock>,
    displays: Query<(&Display, Option<&DockPosition>, Option<&ViewportMoved>)>,
    strips: Query<&ChildOf, With<LayoutStrip>>,
    config: Res<Config>,
    mut commands: Commands,
) {
    let SetDock { display, dock } = *trigger.event();
    let Ok((found, current, moved)) = displays.get(display) else {
        return;
    };
    if current == Some(&dock) {
        return;
    }
    debug!("dock on display {}: {dock:?}", found.id());
    let Ok(mut entity_commands) = commands.get_entity(display) else {
        return;
    };
    entity_commands.try_insert(dock);
    let has_strips = strips.iter().any(|child_of| child_of.parent() == display);
    if has_strips {
        let shift = found.visible_bounds(Some(&dock)).min - found.visible_bounds(current).min;
        let earlier = moved.map_or(IVec2::ZERO, |moved| moved.0);
        entity_commands.try_insert(ViewportMoved(earlier + shift));
        if current.is_some()
            && found.actual_display_bounds(current, &config).width()
                != found.actual_display_bounds(Some(&dock), &config).width()
        {
            commands.queue(move |world: &mut World| {
                resize_display_to_shares(world, display);
            });
        }
    }
}

fn read_display_properties_trigger(
    trigger: On<ReadDisplayProperties>,
    mut displays: Query<(&mut Display, Entity, Option<&ViewportMoved>)>,
    strips: Query<&ChildOf, With<LayoutStrip>>,
    platform: Option<NonSend<Pin<Box<PlatformCallbacks>>>>,
    window_manager: Res<WindowManager>,
    config: Option<Res<Config>>,
    mut commands: Commands,
) {
    let Ok((mut display, entity, moved)) = displays.get_mut(trigger.event().0) else {
        return;
    };
    let display_id = display.id();
    let old_bounds = display.bounds();

    if let Some(menubar_height) = window_manager.display_menubar_height(display_id)
        && display.raw_menubar_height() != menubar_height
    {
        display.set_menubar_height(menubar_height);
    }

    // NSScreen::screens needs to run on the main thread, so we query it through the NonSend platform handle.
    let properties = platform
        .as_ref()
        .and_then(|platform| platform.read_screen_properties(display_id));

    if let Some(properties) = &properties {
        debug!(
            "notch on display {display_id}: {} px",
            properties.notch_height
        );
        if display.notch_height() != properties.notch_height {
            display.set_notch_height(properties.notch_height);
        }
        if display.name() != Some(properties.name.as_str()) {
            display.set_name(Some(properties.name.clone()));
        }
    }

    if platform.is_some()
        && let Some(config) = config
    {
        let height = config.menubar_height();
        if display.menubar_height_override() != height {
            display.set_menubar_height_override(height);
        }
    }

    let new_bounds = display.bounds();
    if trigger.event().1
        && new_bounds != old_bounds
        && strips.iter().any(|child_of| child_of.parent() == entity)
        && let Ok(mut entity_commands) = commands.get_entity(entity)
    {
        let shift = new_bounds.min - old_bounds.min;
        let earlier = moved.map_or(IVec2::ZERO, |moved| moved.0);
        entity_commands.try_insert(ViewportMoved(earlier + shift));
    }

    let reported = properties
        .as_ref()
        .map(|properties| display.locate_dock(&properties.visible_frame));
    // A full-screen Space hides the Dock without changing the desktop's work
    // area, so the Dock's frame says nothing about it there.
    let measured = (!window_manager.is_fullscreen_space(display_id))
        .then(|| window_manager.dock_frame())
        .flatten()
        .map(|frame| display.dock_from_frame(frame));
    if let Some(dock) = DockPosition::settle(reported, measured) {
        commands.trigger(SetDock {
            display: entity,
            dock,
        });
    }
}
