//! Each display has a home: the columns, stacks, and order its windows had
//! when the last display configuration burst began. macOS moves Spaces
//! between displays during a burst, and the engine's strips follow them, so
//! the homes are what puts each window back on the display it was on.
//!
//! A home enters at the start of a burst. It leaves at the final pass of a
//! burst on which its display is present, after the restore put its windows
//! back. A home whose display is absent at that final pass waits, untouched,
//! for its display.
//!
//! A display is the same display when it has the same UUID, so a reconnect
//! that changes its id still finds its home. With `portable_display_transfer`,
//! a waiting home goes to a display that arrived in its place instead, as
//! when one desk monitor is swapped for another. A display's own home always
//! wins over a transferred one.
//!
//! Only the `restore` display layout policy keeps homes. `keep` leaves
//! windows where macOS put them, and `rules` applies the `[windows]` rules.

mod rows;

use std::cmp::Reverse;
use std::collections::{HashMap, HashSet};

use bevy::ecs::entity::{Entity, EntityHashSet};
use bevy::ecs::hierarchy::ChildOf;
use bevy::ecs::query::{Has, With, Without};
use bevy::ecs::resource::Resource;
use bevy::ecs::world::World;
use bevy::math::IRect;
use objc2_core_graphics::CGDirectDisplayID;
use tracing::{debug, warn};

use self::rows::{HomeRow, seat_rows, stops_away};
pub(crate) use self::rows::{are_several, joined_row};
use super::display::{
    compact_workspace_strips, forget_orphaned_widths, pending_size, size_for_arrival,
};
use super::layout::{DetachedColumn, LayoutStrip, ViewportShare};
use super::native_membership::NativeMembership;
use super::shown_space::ShownSpaceCheck;
use super::state::{SavedDisplay, SavedStop, SessionStrips};
use super::{
    Bounds, DockPosition, FocusedMarker, Initializing, NativeFullscreenMarker, ResizeMarker,
    SelectedVirtualMarker, SpawnCommandsExt, Unmanaged,
};
use crate::config::{Config, DisplayLayoutPolicy};
use crate::manager::{Display, Size, Window, WindowManager};
use crate::platform::WorkspaceId;

/// How far a window's width may be from its remembered width before the
/// restore resizes it.
pub(crate) const WIDTH_TOLERANCE: i32 = 2;

/// Which pass of a display reconciliation burst just applied.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Pass {
    /// macOS can still move Spaces after this pass, so homes stay.
    First,
    /// The last pass of the burst. Homes of present displays are consumed.
    Final,
}

/// The layouts the engine owes each display.
///
/// A window is in at most one home. A home of an absent display is never
/// rewritten, so reordering done while its display is gone cannot reach it.
/// Each home names its display by identity, because `remove_display`
/// despawns the display entity and a reconnect can change its id.
#[derive(Default, Resource)]
pub(crate) struct DisplayHomes {
    homes: Vec<Home>,
    /// Displays that were already connected when the current burst began, even
    /// if they held no windows. Captured once at burst start and cleared on the
    /// final pass so a mid-burst orphaning freeze cannot mark a newly arrived
    /// replacement monitor as pre-existing.
    present_at_freeze: Option<Vec<DisplayIdentity>>,
    /// Each strip with the display it was on when the current burst began.
    strips_at_freeze: Vec<(Entity, DisplayIdentity)>,
    /// Native Spaces macOS destroyed while their strips may still be retained
    /// as orphans. Kept until no remembered home references them.
    destroyed_spaces: HashSet<WorkspaceId>,
    /// Counts final passes, so the home displaced most recently transfers
    /// first.
    burst_seq: u64,
}

/// Which physical display a home belongs to, as it was when the burst began.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct DisplayIdentity {
    id: CGDirectDisplayID,
    uuid: Option<String>,
    is_builtin: bool,
    /// Global bounds, which order displays from left to right.
    bounds: IRect,
}

impl DisplayIdentity {
    fn of(display: &Display) -> Self {
        Self {
            id: display.id(),
            uuid: display.uuid().map(str::to_owned),
            is_builtin: display.is_builtin(),
            bounds: display.physical_bounds(),
        }
    }

    /// Whether `other` is the same display: the same UUID, ignoring case,
    /// when both have one, and otherwise the same id.
    fn matches(&self, other: &Self) -> bool {
        match (&self.uuid, &other.uuid) {
            (Some(a), Some(b)) => a.eq_ignore_ascii_case(b),
            _ => self.id == other.id,
        }
    }

    /// Left to right, then top to bottom.
    fn order(&self) -> (i32, i32, CGDirectDisplayID) {
        (self.bounds.min.x, self.bounds.min.y, self.id)
    }
}

/// What one display held when the burst began.
pub(crate) struct Home {
    identity: DisplayIdentity,
    /// In the order their columns go back, when several land in one strip.
    strips: Vec<RememberedStrip>,
    row: HomeRow,
    /// A final pass found the display absent. A returning display gets its
    /// windows' widths back. A display that never left keeps the widths its
    /// windows have now.
    returning: bool,
    /// The final pass that first found the display absent.
    displaced_burst: Option<u64>,
}

impl Home {
    /// Whether any window the home holds is still managed.
    fn has_live_windows(&self, now: &Topology) -> bool {
        self.strips
            .iter()
            .flat_map(|strip| &strip.columns)
            .flat_map(|remembered| remembered.column.windows())
            .any(|window| now.windows.contains_key(&window))
    }
}

/// One strip, one virtual row of one Space, as it was.
pub(crate) struct RememberedStrip {
    strip: Entity,
    space: WorkspaceId,
    virtual_index: u32,
    /// Left to right.
    columns: Vec<RememberedColumn>,
}

pub(crate) struct RememberedColumn {
    column: DetachedColumn,
    /// The top window's width over the display's strip viewport.
    width: ViewportShare,
}

/// A display of a saved session, with what the strips of its row are now.
#[derive(Debug)]
pub(crate) struct SavedHome {
    identity: DisplayIdentity,
    was_away: bool,
    stops: Vec<Entity>,
    shown: Option<Entity>,
}

impl SavedHome {
    /// The homes of the `saved` displays. A display that was there had the
    /// desktops of one that was away in its row, too. Only that one keeps them.
    pub(crate) fn all(
        saved: &[SavedDisplay],
        strip: impl Fn(&SavedStop) -> Option<Entity>,
    ) -> Vec<Self> {
        let homes = saved.iter().map(|saved| Self::of(saved, &strip));
        let (away, mut homes) = homes.partition::<Vec<_>, _>(|home| home.was_away);
        let stops_away = away.iter().flat_map(|home| &home.stops);
        let stops_away = stops_away.copied().collect::<EntityHashSet>();
        for home in &mut homes {
            home.stops.retain(|stop| !stops_away.contains(stop));
            home.shown.take_if(|stop| stops_away.contains(stop));
        }
        homes.extend(away);
        homes
    }

    fn of(saved: &SavedDisplay, strip: impl Fn(&SavedStop) -> Option<Entity>) -> Self {
        let bounds = &saved.bounds;
        Self {
            identity: DisplayIdentity {
                id: saved.display_id,
                uuid: saved.display_uuid.clone(),
                is_builtin: false,
                bounds: IRect::new(bounds.min_x, bounds.min_y, bounds.max_x, bounds.max_y),
            },
            was_away: saved.was_away(),
            stops: saved.row.iter().filter_map(&strip).collect(),
            shown: saved.row.iter().find(|stop| stop.shown).and_then(strip),
        }
    }
}

impl DisplayHomes {
    /// The displays that are away, for the saved session.
    pub(super) fn away(&self, strips: &SessionStrips) -> impl Iterator<Item = SavedDisplay> {
        let away = self.homes.iter().filter(|home| home.row.folded);
        away.map(|home| {
            let stops = home.row.stops.iter().filter_map(|&stop| {
                let saved = SavedStop::of(stop, strips)?;
                Some(SavedStop {
                    shown: home.row.shown == Some(stop),
                    ..saved
                })
            });
            SavedDisplay {
                display_id: home.identity.id,
                bounds: home.identity.bounds.into(),
                active: false,
                workspace_ids: Vec::new(),
                display_uuid: home.identity.uuid.clone(),
                row: stops.collect(),
            }
        })
    }

    /// Gives each display its desktops of the `saved` session, as after a display
    /// change: a display can have gone or come back while the engine was off.
    pub(crate) fn resume(world: &mut World, saved: Vec<SavedHome>) {
        let config = world.resource::<Config>();
        let transfers = config.portable_display_transfer();
        if config.display_layout_policy() != DisplayLayoutPolicy::Restore
            || !(are_several(world) || saved.iter().any(|home| home.was_away))
        {
            return;
        }
        let past = saved
            .iter()
            .filter(|home| !home.was_away)
            .map(|home| home.identity.clone())
            .collect::<Vec<_>>();
        world.resource_mut::<Self>().burst_seq += 1;
        let homes = saved.into_iter().filter(|home| !home.stops.is_empty());
        let homes = homes.map(|home| Home {
            identity: home.identity,
            strips: Vec::new(),
            row: HomeRow {
                stops: home.stops,
                shown: home.shown,
                folded: home.was_away,
            },
            returning: home.was_away,
            displaced_burst: None,
        });
        let homes = homes.collect();
        Self::settle_rows(world, Pass::Final, homes, transfers.then_some(&past));
    }

    /// Adds the strips of the `saved` session that came after [`Self::resume`] to
    /// the rows of the displays that are still away.
    pub(crate) fn complete(&mut self, saved: Vec<SavedHome>) {
        for home in self.homes.iter_mut().filter(|home| home.row.folded) {
            let mut saved = saved.iter();
            if let Some(saved) = saved.find(|saved| saved.identity.matches(&home.identity)) {
                home.row.stops.clone_from(&saved.stops);
                home.row.shown = home.row.shown.or(saved.shown);
            }
        }
    }

    /// Notes that macOS destroyed native `space`, if any remembered display
    /// home still references it, so restoration treats it as gone even while
    /// its orphan strip remains. Spaces outside any display home (such as
    /// exiting native fullscreen) are ignored so the set cannot grow unbounded.
    pub(crate) fn space_destroyed(&mut self, space: WorkspaceId) {
        if self
            .homes
            .iter()
            .any(|home| home.strips.iter().any(|strip| strip.space == space))
        {
            self.destroyed_spaces.insert(space);
        }
    }

    /// Clears a destroyed-space mark if macOS creates `space` again.
    pub(crate) fn space_created(&mut self, space: WorkspaceId) {
        self.destroyed_spaces.remove(&space);
    }

    /// Remembers every present display that has no home yet, minus the
    /// windows another home holds. Runs on the first display event of a
    /// burst, before macOS has moved or destroyed any Space.
    pub(crate) fn freeze(world: &mut World) {
        if !Self::can_freeze(world) {
            return;
        }
        let present = world
            .query::<(Entity, &Display)>()
            .iter(world)
            .map(|(entity, display)| (entity, DisplayIdentity::of(display)))
            .collect::<Vec<_>>();
        let strips = world
            .query_filtered::<(Entity, &ChildOf), With<LayoutStrip>>()
            .iter(world)
            .filter_map(|(strip, child)| {
                let (_, on) = present
                    .iter()
                    .find(|(entity, _)| *entity == child.parent())?;
                Some((strip, on.clone()))
            })
            .collect();
        {
            let mut resource = world.resource_mut::<Self>();
            if resource.present_at_freeze.is_none() {
                resource.strips_at_freeze = strips;
                resource.present_at_freeze = Some(
                    present
                        .iter()
                        .map(|(_, identity)| identity.clone())
                        .collect(),
                );
            }
        }
        Self::remember_displays(world, present);
    }

    /// Remembers only `target` when it is about to lose a strip during a
    /// burst, without altering the burst-start baseline or creating homes for
    /// newly arrived replacement displays.
    pub(crate) fn freeze_display(world: &mut World, target: Entity) {
        if !Self::can_freeze(world) {
            return;
        }
        let Some(identity) = world.get::<Display>(target).map(DisplayIdentity::of) else {
            return;
        };
        Self::remember_displays(world, vec![(target, identity)]);
    }

    fn can_freeze(world: &mut World) -> bool {
        if world.contains_resource::<Initializing>() {
            // Startup session restore still owns the strips.
            return false;
        }
        if world.resource::<Config>().display_layout_policy() != DisplayLayoutPolicy::Restore {
            world.resource_mut::<Self>().forget();
            return false;
        }
        true
    }

    fn remember_displays(world: &mut World, candidates: Vec<(Entity, DisplayIdentity)>) {
        let homes = &world.resource::<Self>().homes;
        let strips = homes.iter().flat_map(|home| &home.strips);
        let held = strips
            .clone()
            .flat_map(|strip| &strip.columns)
            .flat_map(|remembered| remembered.column.windows())
            .collect::<EntityHashSet>();
        let borrowed = strips.map(|strip| strip.space).collect::<HashSet<_>>();
        let identities = homes
            .iter()
            .map(|home| home.identity.clone())
            .collect::<Vec<_>>();
        let unremembered = candidates
            .into_iter()
            .filter(|(_, identity)| !identities.iter().any(|home| home.matches(identity)))
            .collect::<Vec<_>>();
        let several = are_several(world);
        let away = stops_away(world);
        for (entity, identity) in unremembered {
            let mut strips = remember(world, entity, identity.id, &held, &borrowed);
            strips.retain(|remembered| !away.contains(&remembered.strip));
            if !strips.is_empty() || several {
                debug!(display = identity.id, "Remembering the display's layout");
                let row = HomeRow::of(world, entity, identity.id);
                world.resource_mut::<Self>().homes.push(Home {
                    identity,
                    strips,
                    row,
                    returning: false,
                    displaced_burst: None,
                });
            }
        }
    }

    /// Drops every home, for a policy that keeps none.
    fn forget(&mut self) {
        self.homes.clear();
        self.present_at_freeze = None;
        self.strips_at_freeze.clear();
        self.destroyed_spaces.clear();
    }

    /// Puts windows back on their displays after a reconcile pass applied.
    /// Running it again changes nothing the first run did not, because the
    /// plan reads where windows are now and leaves columns in place alone.
    ///
    /// Each home goes to its own display first, on every pass. A home whose
    /// display is present but holds no live window anymore is dropped, so it
    /// does not keep a newly arrived display from a transfer. At the final
    /// pass only, with `portable_display_transfer`, homes still waiting go to
    /// present displays no home claimed: first to a display of the same kind,
    /// built-in or external, then to any. Waiting for the final pass keeps a
    /// display that enumerates late in a burst from losing its own home.
    pub(crate) fn settle(world: &mut World, pass: Pass) {
        let config = world.resource::<Config>();
        let policy = config.display_layout_policy();
        let transfers = pass == Pass::Final && config.portable_display_transfer();
        let several = are_several(world);
        if policy != DisplayLayoutPolicy::Restore {
            world.resource_mut::<Self>().forget();
            if several {
                seat_rows(world, &mut [], &[], pass);
            }
            return;
        }
        let mut resource = world.resource_mut::<Self>();
        if pass == Pass::Final {
            resource.burst_seq += 1;
        }
        let burst = resource.burst_seq;
        let present_at_freeze = if pass == Pass::Final {
            resource.present_at_freeze.take().unwrap_or_default()
        } else {
            resource.present_at_freeze.clone().unwrap_or_default()
        };
        let homes = std::mem::take(&mut resource.homes);
        if several {
            Self::settle_rows(world, pass, homes, transfers.then_some(&present_at_freeze));
            return;
        }
        if homes.is_empty() {
            return;
        }
        let now = Topology::read(world);
        let mut kept = Vec::new();
        let mut waiting = Vec::new();
        let mut claimed = HashSet::new();
        let mut emptied = HashSet::new();
        let mut check = match pass {
            Pass::First => Vec::new(),
            Pass::Final => Self::took_a_space(world, &now),
        };
        for mut home in homes {
            let Some(id) = now.present(&home.identity) else {
                if pass == Pass::Final {
                    home.returning = true;
                    home.displaced_burst.get_or_insert(burst);
                }
                waiting.push(home);
                continue;
            };
            if !home.has_live_windows(&now) {
                debug!(display = id, "The display's home holds no live window");
                continue;
            }
            claimed.insert(id);
            if pass == Pass::Final && reshuffled(id, &home, &now) {
                check.push(id);
            }
            match plan(id, &home, &now) {
                Plan::Away => kept.push(home),
                Plan::Wait if pass == Pass::First => kept.push(home),
                Plan::Wait if now.showing_fullscreen(id) => {
                    debug!(
                        display = id,
                        "The display shows a native fullscreen Space, so its home waits"
                    );
                    kept.push(home);
                }
                Plan::Wait => {
                    warn!(
                        display = id,
                        "The display shows no strip, so its windows stay where macOS put them"
                    );
                }
                Plan::Apply(arrivals) => {
                    emptied.extend(apply(world, arrivals));
                    if pass == Pass::First {
                        kept.push(home);
                    }
                }
            }
        }
        if transfers {
            let stay = transfer(
                world,
                &now,
                waiting,
                &claimed,
                &present_at_freeze,
                &mut emptied,
                &mut check,
            );
            kept.extend(stay);
        } else {
            kept.extend(waiting);
        }
        Self::finish_settle(world, kept, emptied);
        let focused = world
            .query_filtered::<Entity, With<FocusedMarker>>()
            .iter(world)
            .next();
        world.resource_mut::<ShownSpaceCheck>().arm(check, focused);
        world.flush();
    }

    /// The displays that have a strip now of a display that went away in the burst
    /// that ends. They can show its Space without any window.
    fn took_a_space(world: &mut World, now: &Topology) -> Vec<CGDirectDisplayID> {
        std::mem::take(&mut world.resource_mut::<Self>().strips_at_freeze)
            .into_iter()
            .filter(|(_, was_on)| now.present(was_on).is_none())
            .filter_map(|(strip, _)| now.strips.get(&strip)?.display)
            .collect()
    }

    /// Puts each row of desktops on its display, or after the row of another one
    /// while that is away. The windows of a desktop that is gone follow their
    /// columns. With `transfer_past`, the displays from before the burst, a row
    /// without its display goes to a new one.
    fn settle_rows(
        world: &mut World,
        pass: Pass,
        homes: Vec<Home>,
        transfer_past: Option<&Vec<DisplayIdentity>>,
    ) {
        let now = Topology::read(world);
        let (present, waiting) = homes
            .into_iter()
            .map(|home| (now.present(&home.identity), home))
            .partition::<Vec<_>, _>(|(id, _)| id.is_some());
        let claimed = present.iter().filter_map(|(id, _)| *id).collect();
        let free = transfer_past.map_or_else(Vec::new, |past| now.free(&claimed, past));
        let (pairs, waiting) = pair(free, waiting.into_iter().map(|(_, home)| home).collect());
        let pairs = pairs.into_iter().map(|(id, home)| (Some(id), home));
        let waiting = waiting.into_iter().map(|home| (None, home));
        let (seats, mut homes): (Vec<_>, Vec<_>) =
            present.into_iter().chain(pairs).chain(waiting).unzip();

        let seated = seat_rows(world, &mut homes, &seats, pass);

        let now = Topology::read(world);
        let burst = world.resource::<Self>().burst_seq;
        let mut kept = Vec::new();
        let mut emptied = HashSet::new();
        for ((mut home, seat), seated) in homes.into_iter().zip(seats).zip(seated) {
            let Home { strips, row, .. } = &mut home;
            strips.retain(|remembered| {
                !(row.stops.contains(&remembered.strip)
                    && now.strips.contains_key(&remembered.strip))
            });
            let Some(id) = seat.filter(|_| seated) else {
                if pass == Pass::Final {
                    home.returning = true;
                    home.displaced_burst.get_or_insert(burst);
                }
                kept.push(home);
                continue;
            };
            if let Plan::Apply(arrivals) = plan(id, &home, &now) {
                emptied.extend(apply(world, arrivals));
            }
            if pass == Pass::First {
                kept.push(home);
            }
        }
        Self::finish_settle(world, kept, emptied);
        world.flush();
    }

    /// Settles any home that waited because its display was showing a native
    /// fullscreen Space, once that display shows a regular desktop strip.
    /// Leaves away displays and displays still in fullscreen untouched.
    /// That display need not have the keyboard.
    pub(crate) fn settle_deferred(world: &mut World) {
        if world
            .get_resource::<super::display::DisplayReconcileState>()
            .is_some_and(super::display::DisplayReconcileState::is_reconciling)
        {
            return;
        }
        if world.resource::<Config>().display_layout_policy() != DisplayLayoutPolicy::Restore {
            world.resource_mut::<Self>().forget();
            return;
        }
        let homes = std::mem::take(&mut world.resource_mut::<Self>().homes);
        if homes.is_empty() {
            return;
        }
        let now = Topology::read(world);
        if homes.iter().any(|home| home.row.folded) {
            if homes
                .iter()
                .any(|home| now.present(&home.identity).is_some())
            {
                Self::settle_rows(world, Pass::Final, homes, None);
            } else {
                world.resource_mut::<Self>().homes = homes;
            }
            return;
        }
        let mut kept = Vec::new();
        let mut emptied = HashSet::new();
        for home in homes {
            let Some(id) = now.present(&home.identity) else {
                kept.push(home);
                continue;
            };
            if !home.has_live_windows(&now) {
                debug!(display = id, "The display's home holds no live window");
                continue;
            }
            if now.showing_fullscreen(id) {
                kept.push(home);
                continue;
            }
            match plan(id, &home, &now) {
                Plan::Away => kept.push(home),
                Plan::Wait => {
                    warn!(
                        display = id,
                        "The display shows no strip, so its windows stay where macOS put them"
                    );
                }
                Plan::Apply(arrivals) => {
                    emptied.extend(apply(world, arrivals));
                }
            }
        }
        Self::finish_settle(world, kept, emptied);
        world.flush();
    }

    fn finish_settle(world: &mut World, kept: Vec<Home>, emptied: HashSet<WorkspaceId>) {
        for space in emptied {
            compact_workspace_strips(world, space);
        }
        let retained_spaces = kept
            .iter()
            .flat_map(|home| &home.strips)
            .map(|strip| strip.space)
            .collect::<HashSet<_>>();
        let mut resource = world.resource_mut::<Self>();
        resource.homes = kept;
        resource
            .destroyed_spaces
            .retain(|space| retained_spaces.contains(space));
    }
}

/// Gives the `waiting` homes that still hold a live window to newly arrived
/// present displays that no home `claimed` and that were not already present
/// when the burst began, as [`pair`] pairs them. Each target display gets the
/// widths the home's columns had as shares of its own display. Records the
/// Spaces that lost a window in `emptied` and the target displays in `check`.
/// Returns the homes that keep waiting.
fn transfer(
    world: &mut World,
    now: &Topology,
    waiting: Vec<Home>,
    claimed: &HashSet<CGDirectDisplayID>,
    present_at_freeze: &[DisplayIdentity],
    emptied: &mut HashSet<WorkspaceId>,
    check: &mut Vec<CGDirectDisplayID>,
) -> Vec<Home> {
    let (candidates, mut stay) = waiting
        .into_iter()
        .partition::<Vec<_>, _>(|home| home.has_live_windows(now));
    let (pairs, unpaired) = pair(now.free(claimed, present_at_freeze), candidates);
    stay.extend(unpaired);
    for (id, mut home) in pairs {
        debug!(
            from = home.identity.id,
            to = id,
            "Transferring the layout to a display that took its place"
        );
        home.returning = true;
        match plan(id, &home, now) {
            Plan::Apply(arrivals) => {
                emptied.extend(apply(world, arrivals));
                check.push(id);
            }
            Plan::Away | Plan::Wait => stay.push(home),
        }
    }
    stay
}

/// Pairs waiting `homes` with `free` displays: the home displaced most
/// recently first, then left to right, each to the leftmost free display of
/// its kind, built-in or external. Homes left over then take any free
/// display. Returns the pairs and the homes that found no display.
fn pair(
    mut free: Vec<(CGDirectDisplayID, &DisplayIdentity)>,
    mut homes: Vec<Home>,
) -> (Vec<(CGDirectDisplayID, Home)>, Vec<Home>) {
    free.sort_by_key(|(_, identity)| identity.order());
    homes.sort_by_key(|home| {
        (
            Reverse(home.displaced_burst.unwrap_or(0)),
            home.identity.order(),
        )
    });
    let mut homes = homes.into_iter().map(Some).collect::<Vec<_>>();
    let mut pairs = Vec::new();
    for same_kind in [true, false] {
        for slot in &mut homes {
            let Some(home) = slot.as_ref() else {
                continue;
            };
            let builtin = home.identity.is_builtin;
            if let Some(index) = free
                .iter()
                .position(|(_, display)| !same_kind || display.is_builtin == builtin)
                && let Some(home) = slot.take()
            {
                pairs.push((free.remove(index).0, home));
            }
        }
    }
    (pairs, homes.into_iter().flatten().collect())
}

/// Whether macOS moved Spaces of display `id` during the burst: the display
/// left and came back, or a Space it had is no longer on it. Only then can it
/// end up showing a Space that holds none of its windows.
fn reshuffled(id: CGDirectDisplayID, home: &Home, now: &Topology) -> bool {
    home.returning
        || home.strips.iter().any(|remembered| {
            !now.strips
                .values()
                .any(|strip| strip.display == Some(id) && strip.space == remembered.space)
        })
}

/// What `display`'s strips hold now, minus `held` windows, unmanaged windows,
/// and native fullscreen strips. Strips of a `borrowed` Space, one that
/// another display's home holds, go after the display's own strips.
fn remember(
    world: &mut World,
    display: Entity,
    id: CGDirectDisplayID,
    held: &EntityHashSet,
    borrowed: &HashSet<WorkspaceId>,
) -> Vec<RememberedStrip> {
    let Some(viewport) = viewport(world, display) else {
        return Vec::new();
    };
    let shown_space = world
        .resource::<WindowManager>()
        .active_display_space(id)
        .ok();
    let managed = |world: &World, window: Entity| {
        !held.contains(&window)
            && world.get::<Window>(window).is_some()
            && world.get::<Unmanaged>(window).is_none()
    };
    let mut strips = world
        .query::<(
            Entity,
            &LayoutStrip,
            &ChildOf,
            Has<SelectedVirtualMarker>,
            Has<NativeFullscreenMarker>,
        )>()
        .iter(world)
        .filter(|(_, _, child, _, fullscreen)| !fullscreen && child.parent() == display)
        .map(|(entity, strip, _, selected, _)| {
            let columns = (0..strip.len())
                .filter_map(|index| strip.copy_column(index))
                .filter_map(|column| column.retain(|window| managed(world, window)))
                .filter_map(|column| {
                    let width = pending_size(world, column.top()?)?.x;
                    Some(RememberedColumn {
                        column,
                        width: ViewportShare::of(width, viewport.width()),
                    })
                })
                .collect::<Vec<_>>();
            let shown = selected && Some(strip.id()) == shown_space;
            let order = (
                borrowed.contains(&strip.id()),
                !shown,
                strip.virtual_index,
                strip.id(),
            );
            (
                order,
                RememberedStrip {
                    strip: entity,
                    space: strip.id(),
                    virtual_index: strip.virtual_index,
                    columns,
                },
            )
        })
        .filter(|(_, strip)| !strip.columns.is_empty())
        .collect::<Vec<_>>();
    strips.sort_by_key(|(order, _)| *order);
    strips.into_iter().map(|(_, strip)| strip).collect()
}

fn viewport(world: &World, display: Entity) -> Option<IRect> {
    let dock = world.get::<DockPosition>(display);
    let config = world.resource::<Config>();
    Some(
        world
            .get::<Display>(display)?
            .actual_display_bounds(dock, config),
    )
}

/// Where things are now, read once per pass.
#[derive(Default)]
pub(crate) struct Topology {
    displays: HashMap<CGDirectDisplayID, DisplayNow>,
    /// Strips other than native fullscreen ones.
    strips: HashMap<Entity, StripNow>,
    /// Managed windows outside native fullscreen strips. A window missing
    /// here closed or left the tiling layout, and the restore forgets it.
    windows: HashMap<Entity, WindowNow>,
    /// Native Spaces macOS destroyed even if an orphan strip still holds their ID.
    destroyed_spaces: HashSet<WorkspaceId>,
}

struct DisplayNow {
    identity: DisplayIdentity,
    viewport: IRect,
    /// The selected strip of the Space the display shows. A frame write
    /// moves a window into this Space and no other Space of the display.
    shown: Option<Entity>,
    /// True when the display currently shows a native fullscreen Space, so
    /// desktop windows cannot be moved back until the display shows a desktop.
    showing_fullscreen: bool,
}

struct StripNow {
    /// `None` for an orphan strip.
    display: Option<CGDirectDisplayID>,
    space: WorkspaceId,
    virtual_index: u32,
}

struct WindowNow {
    /// `None` for a window whose Space macOS destroyed, before a native
    /// read placed it.
    strip: Option<Entity>,
    /// The width the window is taking: the target of a resize still under
    /// way, else its width now. A resize the restore leaves alone runs on.
    width: i32,
}

impl Topology {
    fn read(world: &mut World) -> Self {
        let identities = world
            .query::<(Entity, &Display)>()
            .iter(world)
            .map(|(entity, display)| (entity, DisplayIdentity::of(display)))
            .collect::<HashMap<_, _>>();
        let display_ids = identities
            .iter()
            .map(|(entity, identity)| (*entity, identity.id))
            .collect::<HashMap<_, _>>();
        let mut strips = HashMap::new();
        let mut strip_of = HashMap::new();
        let mut fullscreen = EntityHashSet::default();
        let mut fullscreen_spaces = HashSet::new();
        let mut selected = Vec::new();
        for (entity, strip, child, is_selected, is_fullscreen) in world
            .query::<(
                Entity,
                &LayoutStrip,
                Option<&ChildOf>,
                Has<SelectedVirtualMarker>,
                Has<NativeFullscreenMarker>,
            )>()
            .iter(world)
        {
            if is_fullscreen {
                fullscreen.extend(strip.all_windows());
                if let Some(display) =
                    child.and_then(|child| display_ids.get(&child.parent()).copied())
                {
                    fullscreen_spaces.insert((display, strip.id()));
                }
                continue;
            }
            let display = child.and_then(|child| display_ids.get(&child.parent()).copied());
            strip_of.extend(
                strip
                    .all_windows()
                    .into_iter()
                    .map(|window| (window, entity)),
            );
            if is_selected {
                selected.push((entity, display, strip.id()));
            }
            strips.insert(
                entity,
                StripNow {
                    display,
                    space: strip.id(),
                    virtual_index: strip.virtual_index,
                },
            );
        }
        let displays = display_ids
            .iter()
            .filter_map(|(&entity, &id)| {
                let viewport = viewport(world, entity)?;
                let wm = world.resource::<WindowManager>();
                let space = wm.active_display_space(id).ok();
                let showing_fullscreen = wm.is_fullscreen_space(id)
                    || space.is_some_and(|space_id| fullscreen_spaces.contains(&(id, space_id)));
                let shown = selected
                    .iter()
                    .find(|(_, display, strip_space)| {
                        *display == Some(id) && Some(*strip_space) == space
                    })
                    .map(|(strip, _, _)| *strip);
                let identity = identities[&entity].clone();
                Some((
                    id,
                    DisplayNow {
                        identity,
                        viewport,
                        shown,
                        showing_fullscreen,
                    },
                ))
            })
            .collect();
        let windows = world
            .query_filtered::<(Entity, &Bounds, Option<&ResizeMarker>), (With<Window>, Without<Unmanaged>)>()
            .iter(world)
            .filter(|(window, _, _)| !fullscreen.contains(window))
            .map(|(window, bounds, resize)| {
                let now = WindowNow {
                    strip: strip_of.get(&window).copied(),
                    width: resize.map_or(bounds.0, |resize| resize.0).x,
                };
                (window, now)
            })
            .collect();
        let destroyed_spaces = world.resource::<DisplayHomes>().destroyed_spaces.clone();
        Self {
            displays,
            strips,
            windows,
            destroyed_spaces,
        }
    }

    /// The present display that is the display of `identity`.
    fn present(&self, identity: &DisplayIdentity) -> Option<CGDirectDisplayID> {
        self.displays
            .iter()
            .find(|(_, display)| display.identity.matches(identity))
            .map(|(id, _)| *id)
    }

    /// The displays that no home `claimed` and that are none of `past`.
    fn free(
        &self,
        claimed: &HashSet<CGDirectDisplayID>,
        past: &[DisplayIdentity],
    ) -> Vec<(CGDirectDisplayID, &DisplayIdentity)> {
        self.displays
            .iter()
            .filter(|(id, display)| {
                !claimed.contains(*id) && !past.iter().any(|past| past.matches(&display.identity))
            })
            .map(|(id, display)| (*id, &display.identity))
            .collect()
    }

    fn showing_fullscreen(&self, id: CGDirectDisplayID) -> bool {
        self.displays
            .get(&id)
            .is_some_and(|display| display.showing_fullscreen)
    }

    /// Whether `window` is still managed, and in `space`, in no strip, or
    /// anywhere once macOS destroyed `space` and moved its windows elsewhere.
    fn still_in(&self, window: Entity, space: WorkspaceId) -> bool {
        let destroyed = self.destroyed_spaces.contains(&space)
            || !self.strips.values().any(|strip| strip.space == space);
        self.windows
            .get(&window)
            .is_some_and(|now| match now.strip {
                None => true,
                Some(strip) => {
                    destroyed
                        || self
                            .strips
                            .get(&strip)
                            .is_some_and(|strip| strip.space == space)
                }
            })
    }

    fn display_of(&self, window: Entity) -> Option<CGDirectDisplayID> {
        self.strips.get(&self.windows.get(&window)?.strip?)?.display
    }

    fn row(
        &self,
        display: CGDirectDisplayID,
        space: WorkspaceId,
        virtual_index: u32,
    ) -> Option<Entity> {
        self.strips
            .iter()
            .find(|(_, strip)| {
                strip.display == Some(display)
                    && strip.space == space
                    && strip.virtual_index == virtual_index
            })
            .map(|(entity, _)| *entity)
    }
}

#[derive(Debug, PartialEq)]
pub(crate) enum Plan {
    /// The display is absent. The home waits.
    Away,
    /// A column must cross to the display, but it shows no strip yet.
    Wait,
    /// Columns to put in place, in this order.
    Apply(Vec<Arrival>),
}

#[derive(Debug, PartialEq)]
pub(crate) struct Arrival {
    target: Entity,
    /// The column's gap in `target`. Remembered columns lead the strip, and
    /// columns the home does not hold follow in their own order.
    gap: usize,
    column: DetachedColumn,
    /// The size each window takes, when the restore resizes the column.
    size: Option<Size>,
    /// A window is on another display or in no strip, so only a frame write
    /// can carry it home.
    crosses: bool,
    /// The home gives the column its width, even one the column already
    /// has, so no share from another display may rescale it.
    owns_width: bool,
}

/// Where the remembered columns of `home` go now.
///
/// The restore undoes what macOS does to Spaces in a burst: it moves them to
/// another display, or destroys them. A window that moved into another Space
/// while its own Space still exists was moved on purpose, by macOS or the
/// user, and stays there.
///
/// A frame write moves a window only into the Space its display shows. So a
/// column still on its display stays in its Space, and a column whose Space
/// moved away, or that is in no strip, crosses into the strip the display
/// shows.
pub(crate) fn plan(home: CGDirectDisplayID, remembered: &Home, now: &Topology) -> Plan {
    let Some(display) = now.displays.get(&home) else {
        return Plan::Away;
    };
    let mut arrivals: Vec<Arrival> = Vec::new();
    for strip in &remembered.strips {
        for RememberedColumn { column, width } in &strip.columns {
            let Some(column) = column
                .clone()
                .retain(|window| now.still_in(window, strip.space))
            else {
                continue;
            };
            let windows = column.windows();
            let crosses = windows
                .iter()
                .any(|window| now.display_of(*window) != Some(home));
            let target = if crosses {
                display.shown
            } else {
                now.row(home, strip.space, strip.virtual_index)
                    .or_else(|| now.windows.get(&column.top()?)?.strip)
            };
            let Some(target) = target else {
                return Plan::Wait;
            };
            let width = width
                .of_viewport(display.viewport.width())
                .min(display.viewport.width());
            let owns_width = crosses || remembered.returning;
            let resize = owns_width
                && windows
                    .iter()
                    .any(|window| (now.windows[window].width - width).abs() > WIDTH_TOLERANCE);
            arrivals.push(Arrival {
                target,
                gap: arrivals
                    .iter()
                    .filter(|arrival| arrival.target == target)
                    .count(),
                column,
                size: resize.then(|| Size::new(width, display.viewport.height())),
                crosses,
                owns_width,
            });
        }
    }
    Plan::Apply(arrivals)
}

impl Arrival {
    /// `column` crossing from another display into `target` at gap `gap`,
    /// each window sized to `size`.
    pub(crate) fn crossing(target: Entity, gap: usize, column: DetachedColumn, size: Size) -> Self {
        Self {
            target,
            gap,
            column,
            size: Some(size),
            crosses: true,
            owns_width: true,
        }
    }
}

/// Splices `arrivals` into their strips, in order. Returns the Spaces that
/// lost a window.
pub(crate) fn apply(world: &mut World, arrivals: Vec<Arrival>) -> HashSet<WorkspaceId> {
    let mut emptied = HashSet::new();
    for Arrival {
        target,
        gap,
        column,
        size,
        crosses,
        owns_width,
    } in arrivals
    {
        let members = column.windows();
        // A resized column arrives anew, so a stack splits the new height
        // evenly instead of keeping heights from another display.
        let in_place = size.is_none()
            && world
                .get::<LayoutStrip>(target)
                .is_some_and(|strip| strip.column_is(gap, &column));
        if !in_place {
            let mut left_behind = Vec::new();
            for mut strip in world.query::<&mut LayoutStrip>().iter_mut(world) {
                if !members.iter().any(|member| strip.contains(*member)) {
                    continue;
                }
                emptied.insert(strip.id());
                left_behind.extend(members.iter().find_map(|member| {
                    strip
                        .left_neighbour(*member)
                        .or_else(|| strip.right_neighbour(*member))
                        .filter(|neighbour| !members.contains(neighbour))
                }));
                for member in &members {
                    strip.remove(*member);
                }
            }
            if let Some(mut strip) = world.get_mut::<LayoutStrip>(target) {
                strip.insert_column(gap, column);
            }
            for neighbour in left_behind {
                world.commands().refit_after_removal(neighbour);
            }
        }
        if let Some(size) = size {
            for member in &members {
                size_for_arrival(*member, size, &mut world.commands());
            }
        }
        if owns_width {
            // The layout refresh after this pass would otherwise give the
            // windows the shares of the display they left.
            forget_orphaned_widths(world, &members);
        }
        if crosses || size.is_some() {
            // Holds the windows against the topology read this pass queues,
            // which still lists them in the Space they are leaving.
            world
                .resource_mut::<NativeMembership>()
                .placed(members, None, false);
        }
    }
    emptied
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::Side;

    const HOME: CGDirectDisplayID = 1;
    const OTHER: CGDirectDisplayID = 3;
    const SPACE: WorkspaceId = 10;
    const OTHER_SPACE: WorkspaceId = 20;
    const NEW_SPACE: WorkspaceId = 30;
    const HALF: i32 = 500;

    fn viewport() -> IRect {
        IRect::new(0, 0, 1000, 800)
    }

    fn entities(count: usize) -> Vec<Entity> {
        World::new()
            .spawn_batch(std::iter::repeat_n((), count))
            .collect()
    }

    /// `windows` as one column, stacked top to bottom when there are more.
    fn column(windows: &[Entity]) -> DetachedColumn {
        let mut strip = LayoutStrip::default();
        for (index, window) in windows.iter().enumerate() {
            strip.append(*window);
            if index > 0 {
                strip.stack(*window, Side::West).unwrap();
            }
        }
        strip.copy_column(0).unwrap()
    }

    fn identity(id: CGDirectDisplayID) -> DisplayIdentity {
        DisplayIdentity {
            id,
            uuid: None,
            is_builtin: false,
            bounds: viewport(),
        }
    }

    /// A home of `strips` for display `HOME`.
    fn home_of(strips: Vec<RememberedStrip>) -> Home {
        Home {
            identity: identity(HOME),
            strips,
            row: HomeRow::default(),
            returning: false,
            displaced_burst: None,
        }
    }

    /// A home of `columns` in `SPACE`, each half the viewport wide.
    fn home(columns: &[&[Entity]]) -> Home {
        home_of(vec![remembered(SPACE, columns)])
    }

    fn remembered(space: WorkspaceId, columns: &[&[Entity]]) -> RememberedStrip {
        RememberedStrip {
            strip: Entity::PLACEHOLDER,
            space,
            virtual_index: 0,
            columns: columns
                .iter()
                .map(|windows| RememberedColumn {
                    column: column(windows),
                    width: ViewportShare::of(HALF, viewport().width()),
                })
                .collect(),
        }
    }

    impl Topology {
        fn display(self, id: CGDirectDisplayID, shown: Option<Entity>) -> Self {
            self.identified(identity(id), shown)
        }

        fn identified(mut self, identity: DisplayIdentity, shown: Option<Entity>) -> Self {
            let viewport = viewport();
            let id = identity.id;
            self.displays.insert(
                id,
                DisplayNow {
                    identity,
                    viewport,
                    shown,
                    showing_fullscreen: false,
                },
            );
            self
        }

        fn strip(mut self, strip: Entity, display: CGDirectDisplayID, space: WorkspaceId) -> Self {
            let display = Some(display);
            let virtual_index = 0;
            self.strips.insert(
                strip,
                StripNow {
                    display,
                    space,
                    virtual_index,
                },
            );
            self
        }

        fn windows(mut self, strip: Option<Entity>, windows: &[Entity], width: i32) -> Self {
            for window in windows {
                self.windows.insert(*window, WindowNow { strip, width });
            }
            self
        }
    }

    fn arrival(target: Entity, gap: usize, windows: &[Entity], crosses: bool) -> Arrival {
        Arrival {
            target,
            gap,
            column: column(windows),
            size: None,
            crosses,
            owns_width: crosses,
        }
    }

    fn resized(arrival: Arrival, width: i32) -> Arrival {
        Arrival {
            size: Some(Size::new(width, viewport().height())),
            ..arrival
        }
    }

    #[test]
    fn the_home_of_an_absent_display_waits() {
        let [a, strip] = entities(2)[..] else {
            panic!()
        };
        let now = Topology::default()
            .display(OTHER, Some(strip))
            .strip(strip, OTHER, SPACE)
            .windows(Some(strip), &[a], HALF);
        assert_eq!(plan(HOME, &home(&[&[a]]), &now), Plan::Away);
    }

    #[test]
    fn columns_still_in_their_space_go_back_in_their_order() {
        let [a, b, c, strip] = entities(4)[..] else {
            panic!()
        };
        let now = Topology::default()
            .display(HOME, Some(strip))
            .strip(strip, HOME, SPACE)
            .windows(Some(strip), &[a, b, c], HALF);
        assert_eq!(
            plan(HOME, &home(&[&[a], &[b, c]]), &now),
            Plan::Apply(vec![
                arrival(strip, 0, &[a], false),
                arrival(strip, 1, &[b, c], false),
            ])
        );
    }

    #[test]
    fn columns_whose_space_moved_away_cross_into_the_shown_strip() {
        let [a, b, c, d, moved, borrowed, shown] = entities(7)[..] else {
            panic!()
        };
        let remembered = home_of(vec![
            remembered(SPACE, &[&[a], &[b, c]]),
            remembered(OTHER_SPACE, &[&[d]]),
        ]);
        let now = Topology::default()
            .display(HOME, Some(shown))
            .display(OTHER, Some(moved))
            .strip(moved, OTHER, SPACE)
            .strip(borrowed, OTHER, OTHER_SPACE)
            .strip(shown, HOME, NEW_SPACE)
            .windows(Some(moved), &[a, b, c], HALF)
            .windows(Some(borrowed), &[d], HALF);
        assert_eq!(
            plan(HOME, &remembered, &now),
            Plan::Apply(vec![
                arrival(shown, 0, &[a], true),
                arrival(shown, 1, &[b, c], true),
                arrival(shown, 2, &[d], true),
            ])
        );
    }

    #[test]
    fn windows_of_a_destroyed_space_cross_with_their_stack() {
        let [a, b, shown] = entities(3)[..] else {
            panic!()
        };
        let now = Topology::default()
            .display(HOME, Some(shown))
            .strip(shown, HOME, NEW_SPACE)
            .windows(None, &[a, b], HALF);
        assert_eq!(
            plan(HOME, &home(&[&[a, b]]), &now),
            Plan::Apply(vec![arrival(shown, 0, &[a, b], true)])
        );
    }

    #[test]
    fn crossing_waits_for_the_display_to_show_a_strip() {
        let [a, b, moved, kept] = entities(4)[..] else {
            panic!()
        };
        let now = Topology::default()
            .display(HOME, None)
            .display(OTHER, Some(moved))
            .strip(kept, HOME, OTHER_SPACE)
            .strip(moved, OTHER, SPACE)
            .windows(Some(moved), &[a, b], HALF);
        assert_eq!(plan(HOME, &home(&[&[a], &[b]]), &now), Plan::Wait);
    }

    #[test]
    fn a_window_moved_into_another_space_stays_there() {
        let [a, b, c, strip, elsewhere] = entities(5)[..] else {
            panic!()
        };
        let now = Topology::default()
            .display(HOME, Some(strip))
            .strip(strip, HOME, SPACE)
            .strip(elsewhere, HOME, OTHER_SPACE)
            .windows(Some(strip), &[b], HALF)
            .windows(Some(elsewhere), &[a, c], HALF);
        assert_eq!(
            plan(HOME, &home(&[&[a], &[b, c]]), &now),
            Plan::Apply(vec![arrival(strip, 0, &[b], false)])
        );
    }

    #[test]
    fn a_closed_window_is_forgotten() {
        let [a, b, c, strip] = entities(4)[..] else {
            panic!()
        };
        let now = Topology::default()
            .display(HOME, Some(strip))
            .strip(strip, HOME, SPACE)
            .windows(Some(strip), &[b], HALF);
        assert_eq!(
            plan(HOME, &home(&[&[a], &[b, c]]), &now),
            Plan::Apply(vec![arrival(strip, 0, &[b], false)])
        );
    }

    #[test]
    fn a_crossing_column_takes_its_remembered_width() {
        let [a, b, moved, shown] = entities(4)[..] else {
            panic!()
        };
        let now = Topology::default()
            .display(HOME, Some(shown))
            .strip(moved, OTHER, SPACE)
            .strip(shown, HOME, NEW_SPACE)
            .windows(Some(moved), &[a], 300)
            .windows(Some(moved), &[b], HALF + 2);
        assert_eq!(
            plan(HOME, &home(&[&[a], &[b]]), &now),
            Plan::Apply(vec![
                resized(arrival(shown, 0, &[a], true), HALF),
                arrival(shown, 1, &[b], true),
            ])
        );
    }

    #[test]
    fn only_a_returning_display_gets_its_widths_back() {
        let [a, strip] = entities(2)[..] else {
            panic!()
        };
        let now = Topology::default()
            .display(HOME, Some(strip))
            .strip(strip, HOME, SPACE)
            .windows(Some(strip), &[a], 300);
        let mut remembered = home(&[&[a]]);
        assert_eq!(
            plan(HOME, &remembered, &now),
            Plan::Apply(vec![arrival(strip, 0, &[a], false)]),
            "a display that never left keeps the widths its windows have"
        );

        remembered.returning = true;
        assert_eq!(
            plan(HOME, &remembered, &now),
            Plan::Apply(vec![resized(
                Arrival {
                    owns_width: true,
                    ..arrival(strip, 0, &[a], false)
                },
                HALF
            )])
        );
    }

    #[test]
    fn destroyed_space_with_retained_orphan_strip_restores_migrated_windows() {
        let [a, b, orphan, surviving, shown] = entities(5)[..] else {
            panic!()
        };
        let mut now = Topology::default()
            .display(HOME, Some(shown))
            .display(OTHER, Some(surviving))
            .strip(shown, HOME, NEW_SPACE)
            .strip(surviving, OTHER, OTHER_SPACE)
            .windows(Some(surviving), &[a], HALF)
            .windows(Some(orphan), &[b], HALF);
        now.strips.insert(
            orphan,
            StripNow {
                display: None,
                space: SPACE,
                virtual_index: 0,
            },
        );
        now.destroyed_spaces.insert(SPACE);
        assert_eq!(
            plan(HOME, &home(&[&[a], &[b]]), &now),
            Plan::Apply(vec![
                arrival(shown, 0, &[a], true),
                arrival(shown, 1, &[b], true),
            ])
        );
    }

    #[test]
    fn space_destroyed_only_records_spaces_referenced_by_a_home() {
        let [a] = entities(1)[..] else { panic!() };
        let mut homes = DisplayHomes::default();
        homes.space_destroyed(OTHER_SPACE);
        assert!(
            homes.destroyed_spaces.is_empty(),
            "unrelated destroyed spaces (e.g. native fullscreen exit) must not accumulate"
        );
        homes.homes.push(home(&[&[a]]));
        homes.space_destroyed(OTHER_SPACE);
        assert!(homes.destroyed_spaces.is_empty());
        homes.space_destroyed(SPACE);
        assert!(homes.destroyed_spaces.contains(&SPACE));
    }

    fn identity_of(
        id: CGDirectDisplayID,
        uuid: Option<&str>,
        is_builtin: bool,
        x: i32,
    ) -> DisplayIdentity {
        DisplayIdentity {
            id,
            uuid: uuid.map(str::to_owned),
            is_builtin,
            bounds: IRect::new(x, 0, x + 1000, 800),
        }
    }

    fn waiting(identity: DisplayIdentity, displaced_burst: u64) -> Home {
        Home {
            identity,
            strips: Vec::new(),
            returning: true,
            displaced_burst: Some(displaced_burst),
            row: HomeRow::default(),
        }
    }

    /// Which displays `pair` gives the homes, by the homes' display ids.
    fn paired(
        free: &[DisplayIdentity],
        homes: Vec<Home>,
    ) -> (
        Vec<(CGDirectDisplayID, CGDirectDisplayID)>,
        Vec<CGDirectDisplayID>,
    ) {
        let free = free
            .iter()
            .map(|identity| (identity.id, identity))
            .collect();
        let (pairs, unpaired) = pair(free, homes);
        (
            pairs
                .into_iter()
                .map(|(id, home)| (home.identity.id, id))
                .collect(),
            unpaired.into_iter().map(|home| home.identity.id).collect(),
        )
    }

    #[test]
    fn a_display_whose_id_changed_is_found_by_its_uuid() {
        let now = Topology::default()
            .identified(identity_of(7, Some("monitor-a"), false, 0), None)
            .identified(identity_of(HOME, Some("MONITOR-B"), false, 1000), None);
        assert_eq!(
            now.present(&identity_of(HOME, Some("MONITOR-A"), false, 0)),
            Some(7),
            "the same UUID, ignoring case, is the same display"
        );
        assert_eq!(
            now.present(&identity_of(9, Some("MONITOR-C"), false, 0)),
            None
        );
        assert_eq!(
            now.present(&identity_of(HOME, None, false, 0)),
            Some(HOME),
            "without a UUID, the id decides"
        );
    }

    #[test]
    fn a_waiting_home_goes_to_a_display_of_its_kind_first() {
        let laptop = identity_of(1, Some("L"), true, 0);
        let monitor = identity_of(2, Some("B"), false, 1000);
        let (pairs, unpaired) = paired(
            &[laptop, monitor],
            vec![
                waiting(identity_of(5, Some("A"), false, 0), 1),
                waiting(identity_of(6, Some("OLD-L"), true, 0), 1),
            ],
        );
        assert_eq!(pairs, vec![(5, 2), (6, 1)]);
        assert_eq!(unpaired, Vec::<CGDirectDisplayID>::new());
    }

    #[test]
    fn a_home_takes_a_display_of_another_kind_when_none_of_its_kind_is_free() {
        let laptop = identity_of(1, Some("L"), true, 0);
        let (pairs, unpaired) = paired(
            &[laptop],
            vec![
                waiting(identity_of(5, Some("A"), false, 0), 1),
                waiting(identity_of(6, Some("C"), false, 1000), 1),
            ],
        );
        assert_eq!(pairs, vec![(5, 1)], "the leftmost home goes first");
        assert_eq!(unpaired, vec![6], "a home with no display left waits");
    }

    #[test]
    fn the_home_displaced_most_recently_goes_first() {
        let monitor = identity_of(2, Some("B"), false, 0);
        let (pairs, unpaired) = paired(
            &[monitor],
            vec![
                waiting(identity_of(5, Some("A"), false, 0), 1),
                waiting(identity_of(6, Some("C"), false, 1000), 3),
            ],
        );
        assert_eq!(pairs, vec![(6, 2)]);
        assert_eq!(unpaired, vec![5]);
    }

    #[test]
    fn displays_take_homes_left_to_right() {
        let left = identity_of(3, Some("B"), false, 0);
        let right = identity_of(2, Some("C"), false, 2000);
        let (pairs, _) = paired(
            &[right, left],
            vec![
                waiting(identity_of(6, Some("Y"), false, 1000), 1),
                waiting(identity_of(5, Some("X"), false, 0), 1),
            ],
        );
        assert_eq!(pairs, vec![(5, 3), (6, 2)]);
    }

    #[test]
    fn a_home_without_live_windows_is_empty() {
        let [a, b, strip] = entities(3)[..] else {
            panic!()
        };
        let now = Topology::default()
            .display(HOME, Some(strip))
            .strip(strip, HOME, SPACE)
            .windows(Some(strip), &[b], HALF);
        assert!(!home(&[&[a]]).has_live_windows(&now));
        assert!(home(&[&[a], &[b]]).has_live_windows(&now));
    }

    #[test]
    fn plan_clamps_an_oversized_remembered_width_to_the_target_viewport() {
        let [a, strip, other_strip] = entities(3)[..] else {
            panic!()
        };
        let mut remembered = home(&[&[a]]);
        remembered.strips[0].columns[0].width = ViewportShare::of(2042, 1914);
        let now = Topology::default()
            .display(HOME, Some(strip))
            .display(OTHER, Some(other_strip))
            .strip(strip, HOME, OTHER_SPACE)
            .strip(other_strip, OTHER, SPACE)
            .windows(Some(other_strip), &[a], HALF);

        let Plan::Apply(arrivals) = plan(HOME, &remembered, &now) else {
            panic!("expected Plan::Apply");
        };
        assert_eq!(arrivals.len(), 1);
        assert_eq!(
            arrivals[0].size,
            Some(Size::new(viewport().width(), viewport().height()))
        );
    }
}
