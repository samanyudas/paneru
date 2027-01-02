//! Which display has which desktops.
//!
//! When a display goes away, its desktops go to the end of the row of a display
//! that stays, the empty ones too. When it comes back, they go back with it. One
//! function does both, and a start after the displays changed uses it, too: it
//! puts each remembered row on its display, or on the one that stands in for it.
//!
//! macOS can keep the Space of a display that went away, or destroy it, or
//! destroy that of the display that stays. So a desktop whose Space is on
//! another display now, or gone, gets the Space that its display shows.
//!
//! All this is only for displays with several desktops. The windows of a single
//! one follow the columns that the home has.

use std::collections::{HashMap, HashSet};

use bevy::ecs::entity::{Entity, EntityHashMap, EntityHashSet};
use bevy::ecs::hierarchy::ChildOf;
use bevy::ecs::query::{With, Without};
use bevy::ecs::world::World;
use bevy::math::IVec2;
use objc2_core_graphics::CGDirectDisplayID;
use tracing::{debug, warn};

use super::{DisplayHomes, Home, Pass};
use crate::ecs::display::{compact_workspace_strips, refresh_moved_strip, remember_strip_widths};
use crate::ecs::layout::{Column, LayoutStrip};
use crate::ecs::native_membership::NativeMembership;
use crate::ecs::workspace::desktops::keep_keyboard_in_view;
use crate::ecs::workspace::full_screen::show;
use crate::ecs::workspace::row::{Row, keep_rows};
use crate::ecs::workspace::space_switch::{Goal, KeyboardGoal, SpaceSwitch};
use crate::ecs::workspace::{
    merge_strips_of_one_desktop, show_beside_the_keyboard, spawn_snap_strip_guard,
};
use crate::ecs::{
    ActiveWorkspaceMarker, NativeFullscreenMarker, PreviousManagedStrip, SelectedVirtualMarker,
    Timeout,
};
use crate::manager::{Display, Window, WindowManager};
use crate::platform::WorkspaceId;

/// The row that a display had when it went away, or when the burst began.
#[derive(Debug, Default)]
pub(crate) struct HomeRow {
    /// Its desktops and its full-screen windows, in order.
    pub(crate) stops: Vec<Entity>,
    /// The desktop that it showed, until it shows that again.
    pub(crate) shown: Option<Entity>,
    /// Another display has the row.
    pub(crate) folded: bool,
}

/// A display that is there, with the ordinary Spaces that it has. The one that
/// it shows comes first.
struct Live {
    entity: Entity,
    id: CGDirectDisplayID,
    spaces: Vec<WorkspaceId>,
    shown: Option<WorkspaceId>,
}

impl Live {
    fn all(world: &mut World) -> Vec<Self> {
        let entities = world
            .query::<(Entity, &Display)>()
            .iter(world)
            .map(|(entity, display)| (display.id(), entity))
            .collect::<HashMap<_, _>>();
        let window_manager = world.resource::<WindowManager>();
        let mut displays = window_manager
            .present_displays()
            .into_iter()
            .filter_map(|(display, mut spaces)| {
                let shown = window_manager.active_display_space(display.id()).ok();
                spaces.retain(|&space| !window_manager.space_is_fullscreen(space));
                spaces.sort_by_key(|&space| Some(space) != shown);
                let live = Self {
                    entity: *entities.get(&display.id())?,
                    id: display.id(),
                    spaces,
                    shown,
                };
                // The main display comes first. macOS gives it the windows of a
                // display that went away.
                let place = display.bounds().min;
                Some((place != IVec2::ZERO, place.to_array(), live))
            })
            .collect::<Vec<_>>();
        displays.sort_by_key(|&(other, place, _)| (other, place));
        displays.into_iter().map(|(.., live)| live).collect()
    }

    fn shows_full_screen(&self) -> bool {
        self.shown.is_none_or(|space| !self.spaces.contains(&space))
    }
}

/// Whether any Space has several desktops, or a display has the row of another.
pub(crate) fn are_several(world: &mut World) -> bool {
    let homes = world.resource::<DisplayHomes>();
    homes.homes.iter().any(|home| home.row.folded)
        || world
            .query_filtered::<&LayoutStrip, Without<NativeFullscreenMarker>>()
            .iter(world)
            .any(|strip| strip.virtual_index > 0)
}

/// The row of `display` while it stands in for one that is away. The desktops of
/// that one can be in another native Space, and the user goes through them all.
pub(crate) fn joined_row(world: &mut World, display: Entity) -> Option<Vec<Entity>> {
    let away = stops_away(world);
    let mut row = world.get::<Row>(display)?.strips().to_vec();
    if !row.iter().any(|stop| away.contains(stop)) {
        return None;
    }
    let id = world.get::<Display>(display)?.id();
    let own = HomeRow::of(world, display, id).stops;
    row.retain(|stop| away.contains(stop) || own.contains(stop));
    Some(row)
}

/// The stops of the displays that are away.
pub(super) fn stops_away(world: &World) -> EntityHashSet {
    let homes = world.resource::<DisplayHomes>().homes.iter();
    let away = homes.filter(|home| home.row.folded);
    away.flat_map(|home| &home.row.stops).copied().collect()
}

impl HomeRow {
    /// The row of `display` now, without the desktops of a display that is away.
    /// Those have a home already.
    pub(super) fn of(world: &mut World, display: Entity, id: CGDirectDisplayID) -> Self {
        keep_rows(world);
        let in_view = world.resource::<WindowManager>().active_display_space(id);
        let in_view = in_view.ok();
        let leftovers = empty_spaces(world);
        let stops = world.get::<Row>(display).map(Row::strips);
        let mut stops = stops.unwrap_or_default().to_vec();
        let away = stops_away(world);
        stops.retain(|strip| !leftovers.contains(strip) && !away.contains(strip));
        let space = |strip: Entity| world.get::<LayoutStrip>(strip).map(LayoutStrip::id);
        let shown = stops
            .iter()
            .copied()
            .filter(|&strip| {
                world.get::<SelectedVirtualMarker>(strip).is_some()
                    && world.get::<NativeFullscreenMarker>(strip).is_none()
            })
            .min_by_key(|&strip| space(strip) != in_view);
        Self {
            stops,
            shown,
            folded: false,
        }
    }
}

/// The strips of the empty Spaces out of view. macOS leaves them behind, and they
/// are no desktops of the user. One that a window left for full screen is.
fn empty_spaces(world: &mut World) -> EntityHashSet {
    let window_manager = world.resource::<WindowManager>();
    let in_view = window_manager
        .present_displays()
        .into_iter()
        .filter_map(|(display, _)| window_manager.active_display_space(display.id()).ok())
        .collect::<HashSet<_>>();
    let origins = world
        .query::<&NativeFullscreenMarker>()
        .iter(world)
        .filter_map(|marker| Some(marker.origin.as_ref()?.layout_strip))
        .collect::<EntityHashSet>();
    let mut strips =
        world.query_filtered::<(Entity, &LayoutStrip), Without<NativeFullscreenMarker>>();
    let mut number_in = HashMap::<WorkspaceId, usize>::new();
    for (_, strip) in strips.iter(world) {
        *number_in.entry(strip.id()).or_default() += 1;
    }
    strips
        .iter(world)
        .filter(|(entity, strip)| {
            strip.is_empty()
                && number_in[&strip.id()] == 1
                && !in_view.contains(&strip.id())
                && !origins.contains(entity)
        })
        .map(|(strip, _)| strip)
        .collect()
}

/// Puts the row of each home on the display that `seats` gives it, or after the
/// row of another one when its display is away. Returns whether each home is on
/// its display now. A display in full screen takes no window, so its row waits.
pub(crate) fn seat_rows(
    world: &mut World,
    homes: &mut [Home],
    seats: &[Option<CGDirectDisplayID>],
    pass: Pass,
) -> Vec<bool> {
    let displays = Live::all(world);
    if displays.iter().all(|display| display.spaces.is_empty()) {
        return vec![false; homes.len()];
    }
    // Two strips with one number become one desktop, so no second one is counted.
    if let Err(err) = world.run_system_cached(merge_strips_of_one_desktop) {
        warn!("can not merge the strips of one desktop: {err}");
    }
    world.flush();
    drop_destroyed_spaces(world, homes, &displays);
    let mut strips = world
        .query_filtered::<(Entity, &LayoutStrip, Option<&ChildOf>), Without<NativeFullscreenMarker>>();
    let window_manager = world.resource::<WindowManager>();
    let strips = strips
        .iter(world)
        .filter(|(_, strip, _)| !window_manager.space_is_fullscreen(strip.id()))
        .map(|(entity, strip, display)| {
            let before = Before {
                space: strip.id(),
                number: strip.virtual_index,
                display: display.map(ChildOf::parent),
            };
            (entity, before)
        })
        .collect::<EntityHashMap<_>>();
    let seats = Seats::of(homes, seats, &displays, &strips);

    let mut moved = Vec::new();
    for (index, display) in displays.iter().enumerate() {
        moved.extend(seats.fill(world, display, index, homes, &strips));
    }
    follow_numbers(world, &strips);
    keep_rows(world);
    for space in displays.iter().flat_map(|display| &display.spaces) {
        compact_workspace_strips(world, *space);
    }
    place_out_of_view(world, &displays);
    for (&strip, before) in &strips {
        let display = world.get::<ChildOf>(strip).map(ChildOf::parent);
        if display.is_some() && display != before.display {
            refresh_moved_strip(world, strip, before.display);
        }
    }

    let mut asked = false;
    for (index, display) in displays.iter().enumerate() {
        let home = (0..homes.len()).find(|&home| seats.seated[home] && seats.home[home] == index);
        let own = |strip: &Entity| seats.owner.get(strip) == Some(&index);
        let row = world.get::<Row>(display.entity).map(Row::strips);
        let first = row.unwrap_or_default().iter().copied().find(&own);
        let shown = home.and_then(|home| homes[home].row.shown).filter(own);
        // The user can have gone to another desktop since the first pass. Two
        // Spaces that became one have a desktop in view each.
        let now = row
            .unwrap_or_default()
            .iter()
            .copied()
            .filter(|strip| {
                strips.contains_key(strip)
                    && own(strip)
                    && world.get::<SelectedVirtualMarker>(*strip).is_some()
                    && world.get::<LayoutStrip>(*strip).map(LayoutStrip::id) == display.shown
            })
            .min_by_key(|strip| world.get::<ActiveWorkspaceMarker>(*strip).is_none());
        let Some(target) = shown.or(now).or(first) else {
            continue;
        };
        if display.shows_full_screen() {
            continue;
        }
        if world.get::<LayoutStrip>(target).map(LayoutStrip::id) == display.shown {
            select(world, target);
            if let Some(home) = home {
                homes[home].row.shown = None;
            }
        } else if home.is_some() && pass == Pass::Final && !std::mem::replace(&mut asked, true) {
            debug!("asking for the Space of the desktop");
            SpaceSwitch::begin(world, display.entity, target);
            KeyboardGoal::give(world, Goal::new(display.entity, target, None));
        }
    }
    if !asked {
        keep_keyboard_in_view(world);
    }
    debug!(?moved, "the desktops are on their displays");
    for (home, seated) in homes.iter_mut().zip(&seats.seated) {
        home.row.folded = !seated;
    }
    seats.seated
}

/// Removes the empty Spaces that macOS destroyed along with a display, or else
/// they would become desktops.
fn drop_destroyed_spaces(world: &mut World, homes: &[Home], displays: &[Live]) {
    for strip in empty_spaces(world) {
        let space = world.get::<LayoutStrip>(strip).map(LayoutStrip::id);
        let mut spaces = displays.iter().flat_map(|display| &display.spaces);
        let is_there = spaces.any(|other| Some(*other) == space);
        if !is_there && !homes.iter().any(|home| home.row.stops.contains(&strip)) {
            world.despawn(strip);
        }
    }
}

/// Lets the windows in a Space out of view jump to their places. On a slide from
/// the other display, macOS would put them in the Spaces in view.
fn place_out_of_view(world: &mut World, displays: &[Live]) {
    let out_of_view = world
        .query_filtered::<(Entity, &LayoutStrip), Without<NativeFullscreenMarker>>()
        .iter(world)
        .filter(|(_, strip)| {
            !strip.is_empty()
                && !displays
                    .iter()
                    .any(|display| display.shown == Some(strip.id()))
        })
        .map(|(strip, _)| strip)
        .collect::<Vec<_>>();
    for strip in out_of_view {
        spawn_snap_strip_guard(strip, &mut world.commands());
    }
    world.flush();
}

/// Shows desktop `target`, which is in the Space in view.
fn select(world: &mut World, target: Entity) {
    let space = world.get::<LayoutStrip>(target).map(LayoutStrip::id);
    let display = world.get::<ChildOf>(target).map(ChildOf::parent);
    let others = world
        .query_filtered::<(Entity, &LayoutStrip), With<SelectedVirtualMarker>>()
        .iter(world)
        .filter(|(other, strip)| *other != target && Some(strip.id()) == space)
        .map(|(other, _)| other)
        .collect::<Vec<_>>();
    // Another Space on the same display (such as a folded one) can still hold
    // `ActiveWorkspaceMarker` after a start while `target` is already selected
    // in its own Space.
    let stale_active = world
        .query_filtered::<(Entity, &ChildOf), (With<LayoutStrip>, With<ActiveWorkspaceMarker>)>()
        .iter(world)
        .any(|(active, parent)| active != target && Some(parent.parent()) == display);
    if others.is_empty() && !stale_active && world.get::<SelectedVirtualMarker>(target).is_some() {
        return;
    }
    if world.get::<ActiveWorkspaceMarker>(target).is_none() {
        show(world, target);
    } else if let Err(err) = world.run_system_cached_with(show_beside_the_keyboard, target) {
        warn!("can not show a desktop: {err}");
    }
    for other in others {
        world
            .entity_mut(other)
            .remove::<(SelectedVirtualMarker, ActiveWorkspaceMarker)>();
    }
    world.flush();
}

/// The display of each desktop, by its index among those that are there.
struct Seats {
    owner: EntityHashMap<usize>,
    /// The desktops that a home has.
    claimed: EntityHashSet,
    /// The display that each home's row is on.
    home: Vec<usize>,
    /// Whether that is its own display.
    seated: Vec<bool>,
}

/// A desktop as it was before the rows moved.
struct Before {
    space: WorkspaceId,
    number: u32,
    display: Option<Entity>,
}

type StripsNow = EntityHashMap<Before>;

impl Seats {
    fn of(
        homes: &[Home],
        seats: &[Option<CGDirectDisplayID>],
        displays: &[Live],
        strips: &StripsNow,
    ) -> Self {
        let by_space = |strip: &Entity| {
            let space = strips.get(strip)?.space;
            let mut displays = displays.iter();
            displays.position(|display| display.spaces.contains(&space))
        };
        let mut owner = EntityHashMap::default();
        let mut home_of = vec![0; homes.len()];
        let mut seated = vec![false; homes.len()];
        // A row that another display has is not that one's.
        let mut order = (0..homes.len()).collect::<Vec<_>>();
        order.sort_by_key(|&index| !homes[index].returning);
        for index in order {
            let row = &homes[index].row.stops;
            let seat = seats[index]
                .and_then(|id| displays.iter().position(|display| display.id == id))
                .filter(|&seat| {
                    !displays[seat].shows_full_screen()
                        || row.iter().all(|strip| {
                            !strips.contains_key(strip) || by_space(strip) == Some(seat)
                        })
                });
            let host = seat.or_else(|| row.iter().find_map(by_space)).unwrap_or(0);
            seated[index] = seat.is_some();
            home_of[index] = host;
            for &strip in row.iter().filter(|strip| strips.contains_key(*strip)) {
                owner.entry(strip).or_insert(host);
            }
        }
        let claimed = owner.keys().copied().collect();
        for (&strip, before) in strips {
            let is_parent = |display: &Live| Some(display.entity) == before.display;
            let parent = || displays.iter().position(is_parent);
            owner
                .entry(strip)
                .or_insert_with(|| by_space(&strip).or_else(parent).unwrap_or(0));
        }
        Self {
            owner,
            claimed,
            home: home_of,
            seated,
        }
    }

    /// The row of display `index`: its own, then those that it stands in for. A
    /// full-screen window or a desktop that no home has stays right of the same
    /// one, or first. One that is new here comes last.
    fn order(&self, world: &World, display: &Live, index: usize, homes: &[Home]) -> Vec<Entity> {
        let is_here = |strip: &Entity| match self.owner.get(strip) {
            Some(owner) => *owner == index,
            // macOS has put each full-screen window on a display.
            None => world.get::<ChildOf>(*strip).map(ChildOf::parent) == Some(display.entity),
        };
        let mut rows = (0..homes.len()).collect::<Vec<_>>();
        rows.sort_by_key(|&home| !(self.seated[home] && self.home[home] == index));
        let now = world.get::<Row>(display.entity).map(Row::strips);
        let now = now.unwrap_or_default();
        let mut others = self.owner.keys().copied().collect::<Vec<_>>();
        others.sort_by_key(|strip| {
            let strip = world.get::<LayoutStrip>(*strip);
            strip.map(|strip| (strip.id(), strip.virtual_index))
        });
        let mut order = Vec::new();
        for &strip in rows.iter().flat_map(|&home| &homes[home].row.stops) {
            if is_here(&strip) && !order.contains(&strip) {
                order.push(strip);
            }
        }
        for (index, strip) in now.iter().enumerate() {
            if is_here(strip) && !order.contains(strip) {
                let mut left = now[..index].iter().rev();
                let left = left.find_map(|left| order.iter().position(|strip| strip == left));
                order.insert(left.map_or(0, |left| left + 1), *strip);
            }
        }
        others.retain(|strip| is_here(strip) && !order.contains(strip));
        order.extend(others);
        order
    }

    /// Gives `display` its row. Returns the desktops that came from elsewhere.
    fn fill(
        &self,
        world: &mut World,
        display: &Live,
        index: usize,
        homes: &[Home],
        strips: &StripsNow,
    ) -> Vec<Entity> {
        let mut order = self.order(world, display, index, homes);
        let Some(&goal) = display.spaces.first() else {
            return Vec::new();
        };
        let changes_space = |strip: &Entity| {
            let before = strips.get(strip);
            before.is_some_and(|before| !display.spaces.contains(&before.space))
        };
        // macOS made a new Space for the display, which has an empty desktop. The
        // display has its own ones back, so that one goes.
        if order
            .iter()
            .any(|strip| self.claimed.contains(strip) && changes_space(strip))
        {
            order.retain(|strip| {
                let stays = self.claimed.contains(strip)
                    || strips.get(strip).is_none_or(|before| before.space != goal)
                    || world
                        .get::<LayoutStrip>(*strip)
                        .is_none_or(|strip| !strip.is_empty());
                if !stays {
                    world.despawn(*strip);
                }
                stays
            });
        }
        let moved = order
            .iter()
            .copied()
            .filter(changes_space)
            .collect::<Vec<_>>();
        let listed = display
            .spaces
            .iter()
            .filter_map(|&space| {
                let window_manager = world.resource::<WindowManager>();
                window_manager.windows_in_workspace(space).ok()
            })
            .flatten()
            .collect::<HashSet<_>>();
        for &strip in order.iter().filter(|strip| strips.contains_key(*strip)) {
            if world.get::<ChildOf>(strip).map(ChildOf::parent) != Some(display.entity) {
                remember_strip_widths(world, strip);
                world
                    .entity_mut(strip)
                    .remove::<Timeout>()
                    .insert(ChildOf(display.entity));
            }
            if !moved.contains(&strip) {
                continue;
            }
            let columns = world.get_mut::<LayoutStrip>(strip).map(|mut strip| {
                strip.move_to_space(goal);
                let columns = strip.columns().map(Column::window_iter);
                columns.map(Iterator::collect).collect::<Vec<Vec<_>>>()
            });
            // Only a write of their frame takes these windows to the display.
            // Until then, macOS lists them in the Space that they leave.
            for column in columns.unwrap_or_default() {
                let crosses = column.iter().any(|window| {
                    let window = world.get::<Window>(*window);
                    window.is_some_and(|window| !listed.contains(&window.id()))
                });
                if crosses {
                    let mut native = world.resource_mut::<NativeMembership>();
                    native.placed(column, None, false);
                }
            }
        }
        number(world, &order);
        if world.get::<Row>(display.entity).map(Row::strips) != Some(&order) {
            world.entity_mut(display.entity).insert(Row::of(order));
        }
        moved
    }
}

/// Numbers the desktops of each Space in the order of `row`.
fn number(world: &mut World, row: &[Entity]) {
    let mut next = HashMap::<WorkspaceId, u32>::new();
    for &strip in row {
        if world.get::<NativeFullscreenMarker>(strip).is_some() {
            continue;
        }
        let Some(mut strip) = world.get_mut::<LayoutStrip>(strip) else {
            continue;
        };
        let number = next.entry(strip.id()).or_default();
        if strip.virtual_index != *number {
            strip.virtual_index = *number;
        }
        *number += 1;
    }
}

/// Lets the windows that come back to a desktop later find it: those in the Dock,
/// and those in full screen. `strips` are the desktops from before.
fn follow_numbers(world: &mut World, strips: &StripsNow) {
    let now = |world: &World, strip| {
        let strip = world.get::<LayoutStrip>(strip)?;
        Some((strip.id(), strip.virtual_index))
    };
    let moved = strips
        .iter()
        .filter_map(|(&strip, before)| {
            let before = (before.space, before.number);
            now(world, strip)
                .filter(|now| *now != before)
                .map(|now| (before, now))
        })
        .collect::<HashMap<_, _>>();
    for mut previous in world.query::<&mut PreviousManagedStrip>().iter_mut(world) {
        if let Some(&(space, number)) = moved.get(&(previous.workspace_id, previous.virtual_index))
        {
            previous.workspace_id = space;
            previous.virtual_index = number;
        }
    }
    let origins = world
        .query::<(Entity, &NativeFullscreenMarker)>()
        .iter(world)
        .filter_map(|(window, marker)| Some((window, marker.origin.as_ref()?.layout_strip)))
        .filter_map(|(window, strip)| Some((window, now(world, strip)?.0)))
        .collect::<Vec<_>>();
    for (window, space) in origins {
        if let Some(mut marker) = world.get_mut::<NativeFullscreenMarker>(window)
            && let Some(origin) = marker.origin.as_mut()
        {
            origin.workspace_id = space;
        }
    }
}
