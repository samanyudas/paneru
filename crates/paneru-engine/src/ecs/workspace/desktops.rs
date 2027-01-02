//! Several numbered desktops in one native Space: adding, showing, and closing
//! them, and sending a window to another one. Each desktop is a strip, numbered
//! from 0 by its `virtual_index`, and the Space shows the one that has
//! `SelectedVirtualMarker`.

use bevy::ecs::change_detection::{DetectChanges as _, DetectChangesMut as _, Ref};
use bevy::ecs::component::Component;
use bevy::ecs::entity::{Entity, EntityHashSet};
use bevy::ecs::hierarchy::ChildOf;
use bevy::ecs::lifecycle::Add;
use bevy::ecs::message::MessageReader;
use bevy::ecs::observer::On;
use bevy::ecs::query::{Has, With, Without};
use bevy::ecs::system::{Commands, Populated, Query, Res};
use bevy::ecs::world::World;
use objc2_core_graphics::CGDirectDisplayID;
use std::cmp::Reverse;
use tracing::{debug, warn};

use super::focus_hold::{FocusHold, focus_or_nothing};
use super::full_screen::{Visit, others_of};
use super::parking::Parked;
use super::row::{Row, home_of, keep_rows};
use super::space_switch::{Goal, KeyboardGoal, SpaceSwitch};
use super::{PreviousStripPosition, show_beside_the_keyboard};
use crate::commands::{Command, Direction, MoveFocus, Operation, filter_window_operations};
use crate::config::Config;
use crate::ecs::display_homes::joined_row;
use crate::ecs::focus::FocusHistory;
use crate::ecs::layout::{
    Column, ExposeFocusedSurvivorAfterRemoval, LayoutStrip, PARKED_STRIP_SLIVER,
};
use crate::ecs::overview::{Overview, Place};
use crate::ecs::{
    ActiveWorkspaceMarker, DockPosition, FocusedMarker, NativeFullscreenMarker, Position,
    PreviousManagedStrip, SelectedVirtualMarker, SendMessageTrigger, SpawnCommandsExt,
};
use crate::events::Event;
use crate::manager::{Display, Window, WindowManager};
use crate::platform::{WinID, WorkspaceId};

/// Which window has the focus of a desktop, and which ones have it next when
/// that one leaves: the rest of its column, then the columns on its left,
/// nearest first, then those on its right. A desktop keeps this while another
/// one has the keyboard. Empty until a window has had the focus.
#[derive(Component, Clone, Debug, Default)]
pub struct DesktopFocus {
    order: Vec<Entity>,
    /// The first window is there because others left, and has not had the
    /// keyboard since.
    inherited: bool,
}

impl DesktopFocus {
    pub(crate) fn on(window: Entity) -> Self {
        Self {
            order: vec![window],
            inherited: false,
        }
    }

    /// The focus is on `window`, and the user has not seen it there.
    pub(crate) fn unseen_on(window: Entity) -> Self {
        Self {
            inherited: true,
            ..Self::on(window)
        }
    }

    fn known(&self, strip: &LayoutStrip) -> Option<Entity> {
        let mut order = self.order.iter().copied();
        order.find(|&window| strip.contains(window))
    }

    /// The window of `strip` with the focus, if the user has seen it there.
    pub(crate) fn seen(&self, strip: &LayoutStrip) -> Option<Entity> {
        self.known(strip).filter(|_| !self.inherited)
    }

    /// The window of `strip`, the desktop that this is the focus of, that has
    /// the focus there.
    pub(crate) fn window(&self, strip: &LayoutStrip) -> Option<Entity> {
        self.known(strip).or_else(|| strip.first().ok()?.top())
    }
}

/// Follows the focus in each desktop, and the windows that leave it.
pub(super) fn keep_desktop_focus(
    focused: Query<(Entity, Ref<FocusedMarker>)>,
    mut strips: Query<(Ref<LayoutStrip>, &mut DesktopFocus)>,
    history: Res<FocusHistory>,
    overview: Option<Res<Overview>>,
) {
    let overview_open = overview.as_deref().is_some_and(Overview::is_open);
    for (strip, mut focus) in &mut strips {
        let here = (!overview_open)
            .then(|| focused.iter().find(|(window, _)| strip.contains(*window)))
            .flatten();
        let gained = here.as_ref().is_some_and(|(_, marker)| marker.is_added());
        if !gained && !strip.is_changed() {
            continue;
        }
        let here = here.map(|(window, _)| window);
        let window = here.or_else(|| focus.window(&strip));
        focus.inherited =
            here.is_none() && (focus.inherited || focus.order.first() != window.as_ref());
        focus.order = window.map_or_else(Vec::new, |window| focus_order(&strip, window, &history));
    }
}

fn focus_order(strip: &LayoutStrip, focused: Entity, history: &FocusHistory) -> Vec<Entity> {
    let Ok(index) = strip.index_of(focused) else {
        return Vec::new();
    };
    let by_recency = |column: &Column| {
        let mut windows = column.window_iter().collect::<Vec<_>>();
        windows.sort_by_key(|&window| (window != focused, Reverse(history.recency(window))));
        windows
    };
    let (left, right): (Vec<_>, Vec<_>) = strip
        .columns()
        .enumerate()
        .partition(|(column, _)| *column <= index);
    left.into_iter()
        .rev()
        .chain(right)
        .flat_map(|(_, column)| by_recency(column))
        .collect()
}

/// Sets `strip`'s desktop focus to `window`, preserving the full fallback order.
pub(crate) fn set_desktop_focus(world: &mut World, strip: Entity, window: Entity, unseen: bool) {
    let Some(order) = world
        .get::<LayoutStrip>(strip)
        .map(|strip| focus_order(strip, window, world.resource::<FocusHistory>()))
        .filter(|order| !order.is_empty())
    else {
        return;
    };
    world.entity_mut(strip).insert(DesktopFocus {
        order,
        inherited: unseen,
    });
}

/// Whether `operation` adds, shows, or closes a desktop, or sends a window to
/// one.
pub(crate) fn is_desktop_operation(operation: &Operation) -> bool {
    matches!(
        operation,
        Operation::Virtual(_)
            | Operation::VirtualNumber(_)
            | Operation::VirtualAdd
            | Operation::VirtualClose
            | Operation::VirtualMove(..)
            | Operation::VirtualMoveNumber(..)
            | Operation::VirtualSendId(..)
    )
}

/// Does each desktop command in the order the commands came.
pub(super) fn change_desktops(mut messages: MessageReader<Event>, mut commands: Commands) {
    for operation in filter_window_operations(&mut messages, |operation| {
        is_desktop_operation(operation) || matches!(operation, Operation::FocusOrVirtual(_))
    }) {
        let operation = operation.clone();
        commands.queue(move |world: &mut World| {
            if let Operation::VirtualSendId(id, number) = operation {
                send_by_id(world, id, number);
                return;
            }
            let Some(desktops) = Desktops::in_view(world) else {
                debug!("{operation:?} does nothing: no desktop is in view");
                return;
            };
            desktops.change(world, operation, true);
        });
    }
}

/// Does `operation` on `display`'s row while the overview is open, returning
/// the display and stop the user moved to.
pub(crate) fn change_in_overview(
    world: &mut World,
    display: CGDirectDisplayID,
    operation: Operation,
) -> Option<(CGDirectDisplayID, Entity)> {
    let desktops = row_of(world, display)?;
    let target = desktops.change(world, operation, false)?;
    Some((display, target))
}

/// Adds a desktop at the end of the row of `display`. The user stays where they
/// are.
pub(crate) fn add_desktop_to(world: &mut World, display: CGDirectDisplayID) {
    if let Some(desktops) = row_of(world, display) {
        desktops.add(world);
    }
}

/// Closes `desktop` while the overview is open, returning `(display, gone, kept)`.
pub(crate) fn close_desktop_in_overview(
    world: &mut World,
    desktop: Entity,
) -> Option<(CGDirectDisplayID, Entity, Entity)> {
    let around = Desktops::with_shown(world, desktop)?;
    let display_id = world.get::<Display>(around.display)?.id();
    let shown = Desktops::on(world, around.display).map(|row| row.shown);
    let desktops = Desktops {
        shown: shown.unwrap_or(Entity::PLACEHOLDER),
        ..around
    };
    let (gone, kept) = desktops.close(world, desktop, true)?;
    Some((display_id, gone, kept))
}

fn display_entity(world: &mut World, id: CGDirectDisplayID) -> Option<Entity> {
    world
        .query::<(Entity, &Display)>()
        .iter(world)
        .find(|(_, other)| other.id() == id)
        .map(|(entity, _)| entity)
}

fn row_of(world: &mut World, display: CGDirectDisplayID) -> Option<Desktops> {
    let display = display_entity(world, display)?;
    Desktops::on(world, display)
}

/// Shows `strip` (a desktop or full-screen window) on its display while the
/// overview is open, without giving any window the keyboard. Returns the
/// resolved `(display_id, target)` so the overview sets `Place` directly.
pub(crate) fn go_to_in_overview(
    world: &mut World,
    strip: Entity,
    full_screen: Option<WinID>,
) -> Option<(CGDirectDisplayID, Entity)> {
    let target = stop_of(world, strip, full_screen)?;
    let display = world.get::<ChildOf>(target)?.parent();
    let display_id = world.get::<Display>(display)?.id();
    let desktops = Desktops::on(world, display)?;
    if !desktops.stops.contains(&target) {
        return None;
    }
    desktops.show(world, Some(target), false);
    Some((display_id, target))
}

fn stop_of(world: &mut World, strip: Entity, full_screen: Option<WinID>) -> Option<Entity> {
    let Some(id) = full_screen else {
        return world.get::<LayoutStrip>(strip).map(|_| strip);
    };
    let (window, _) = world
        .query::<(Entity, &Window)>()
        .iter(world)
        .find(|(_, window)| window.id() == id)?;
    world
        .query::<(Entity, &LayoutStrip)>()
        .iter(world)
        .find(|(_, strip)| strip.contains(window))
        .map(|(strip, _)| strip)
}

/// An empty desktop that a `[windows]` rule needed, so that the one it names has
/// its number. It stays until the user visits it, also for users who do not keep
/// empty desktops.
#[derive(Component)]
pub(super) struct AddedForRule;

/// Once the user visits a rule-added desktop, it behaves like any other desktop
/// and can be reaped when left empty.
pub(super) fn clear_added_for_rule(
    shown: On<Add<SelectedVirtualMarker>>,
    added: Query<(), With<AddedForRule>>,
    mut commands: Commands,
) {
    if added.contains(shown.entity)
        && let Ok(mut entity) = commands.get_entity(shown.entity)
    {
        entity.try_remove::<AddedForRule>();
    }
}

/// The desktop `number`, counted from 0, in the row of the desktop `around`. Adds
/// empty ones until there are enough. `None` when it is in another native Space.
pub(crate) fn desktop_at(world: &mut World, around: Entity, number: u32) -> Option<Entity> {
    let mut row = Desktops::with_shown(world, around)?;
    while row.numbered(number).is_none() {
        let count = row.numbered.len();
        let added = row.add(world)?;
        world.entity_mut(added).insert(AddedForRule);
        row = Desktops::with_shown(world, around)?;
        if row.numbered.len() <= count {
            return None;
        }
    }
    let target = row.numbered(number)?;
    row.strips.contains(&target).then_some(target)
}

/// Sends `window` of `desktop` to the right end of `target`, another desktop of
/// that Space. The user stays. When `expose_source` is true, exposes a
/// surviving column if removing `window` left `desktop` blank.
pub(crate) fn send_from(
    world: &mut World,
    desktop: Entity,
    window: Entity,
    target: Entity,
    expose_source: bool,
) {
    if let Some(desktops) = Desktops::with_shown(world, desktop) {
        desktops.send_window(world, window, target, MoveFocus::Stay, expose_source);
    }
}

/// Hides `windows`, which have just moved from `desktop` to `target`, a hidden one
/// of another display. The user stays.
pub(crate) fn arrive_out_of_view(
    world: &mut World,
    desktop: Entity,
    windows: &[Entity],
    target: Entity,
) {
    park(world, windows, target);
    if has_keyboard(world, windows) {
        focus_what_is_left(world, desktop);
    }
}

type HiddenDesktops<'w, 's> = Populated<
    'w,
    's,
    (Entity, &'static LayoutStrip),
    (
        Without<SelectedVirtualMarker>,
        Without<NativeFullscreenMarker>,
        Without<AddedForRule>,
    ),
>;

/// Removes the empty desktops that are out of view, for users who chose that.
pub(super) fn reap_empty_desktops(
    hidden: HiddenDesktops,
    shown: Query<(Entity, &LayoutStrip), With<SelectedVirtualMarker>>,
    mut commands: Commands,
) {
    for (empty, strip) in hidden.iter().filter(|(_, strip)| strip.is_empty()) {
        let Some((shown, _)) = shown.iter().find(|(_, other)| other.id() == strip.id()) else {
            continue;
        };
        commands.queue(move |world: &mut World| {
            if let Some(desktops) = Desktops::with_shown(world, shown) {
                debug!("removing an empty desktop of Space {}", desktops.space);
                desktops.reap(world, empty);
            }
        });
    }
}

/// One stop of a row: a desktop, or a window in full screen.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Stop {
    pub(crate) strip: Entity,
    /// The number of the desktop, counted from 0. A full-screen window has none.
    pub(crate) number: Option<u32>,
}

/// The stops of the row that `strip` is in, in order. `None` when it is none.
pub(crate) fn stops_around(world: &mut World, strip: Entity) -> Option<Vec<Stop>> {
    let desktops = Desktops::with_shown(world, strip)?;
    let number = |strip| {
        (0..)
            .zip(&desktops.numbered)
            .find(|(_, other)| **other == strip)
    };
    let stops = desktops.stops.iter().map(|&strip| Stop {
        strip,
        number: number(strip).map(|(number, _)| number),
    });
    Some(stops.collect())
}

/// The stops in the row of the focused display: the desktops of one Space, and
/// the full-screen windows that came from them. While the display stands in for
/// one that is away, the desktops of that one are stops, too, and they can be in
/// another Space.
pub(super) struct Desktops {
    space: WorkspaceId,
    display: Entity,
    /// The desktops of the Space in order, so each has its own number as its
    /// index. Only these can take a window from each other.
    strips: Vec<Entity>,
    /// The desktops and the full-screen windows in order.
    stops: Vec<Entity>,
    /// The desktops among them.
    numbered: Vec<Entity>,
    /// The one that the display shows, or that it is on its way to.
    shown: Entity,
}

impl Desktops {
    /// `None` when that display shows something that is no stop.
    pub(super) fn in_view(world: &mut World) -> Option<Self> {
        let (active, display) = world
            .query_filtered::<(Entity, &ChildOf), (With<LayoutStrip>, With<ActiveWorkspaceMarker>)>(
            )
            .iter(world)
            .next()
            .map(|(active, display)| (active, display.parent()))?;
        if let Some(target) = world.resource::<SpaceSwitch>().target_on(display) {
            return Self::with_shown(world, target);
        }
        let space = world.get::<LayoutStrip>(active)?.id();
        let id = world.get::<Display>(display)?.id();
        let manager = world.resource::<WindowManager>();
        (manager.active_display_space(id).ok()? == space)
            .then(|| Self::with_shown(world, active))
            .flatten()
    }

    /// The strip that `display` currently shows (ignoring any pending `SpaceSwitch`).
    pub(super) fn shown_strip(world: &mut World, display: Entity) -> Option<Entity> {
        let id = world.get::<Display>(display)?.id();
        let space = world
            .resource::<WindowManager>()
            .active_display_space(id)
            .ok()?;
        let mut strips = world.query::<(
            Entity,
            &LayoutStrip,
            &ChildOf,
            Has<SelectedVirtualMarker>,
            Has<NativeFullscreenMarker>,
        )>();
        strips
            .iter(world)
            .find(|(_, strip, parent, selected, full_screen)| {
                parent.parent() == display && strip.id() == space && (*selected || *full_screen)
            })
            .map(|(strip, ..)| strip)
    }

    /// The stops of `display`, whether or not it has the keyboard.
    fn on(world: &mut World, display: Entity) -> Option<Self> {
        let shown = world
            .resource::<SpaceSwitch>()
            .target_on(display)
            .or_else(|| Self::shown_strip(world, display))?;
        Self::with_shown(world, shown)
    }

    fn change(
        &self,
        world: &mut World,
        operation: Operation,
        take_keyboard: bool,
    ) -> Option<Entity> {
        match operation {
            Operation::VirtualAdd => {
                let added = self.add(world);
                self.show(world, added, take_keyboard)
            }
            Operation::VirtualClose => self
                .close(world, self.shown, !take_keyboard)
                .map(|(_, kept)| kept),
            Operation::Virtual(direction) => {
                self.show(world, self.towards(&self.stops, &direction), take_keyboard)
            }
            Operation::VirtualNumber(number) => {
                self.show(world, self.numbered(number), take_keyboard)
            }
            Operation::VirtualMove(direction, focus) if take_keyboard => {
                self.send(world, self.towards(&self.strips, &direction), focus);
                None
            }
            Operation::VirtualMoveNumber(number, focus) if take_keyboard => {
                self.send(world, self.numbered(number), focus);
                None
            }
            _ => {
                warn!("{operation:?} is not supported, so it does nothing");
                None
            }
        }
    }

    /// The stops around `shown`.
    fn with_shown(world: &mut World, shown: Entity) -> Option<Self> {
        let display = world.get::<ChildOf>(shown)?.parent();
        keep_rows(world);
        let joined = joined_row(world, display);
        let row = world.get::<Row>(display)?.strips().to_vec();
        let space = space_of_desktop(world, &row, shown)?;
        let is_desktop = |&strip: &Entity| world.get::<NativeFullscreenMarker>(strip).is_none();
        let here = row
            .iter()
            .copied()
            .filter(|&strip| space_of_desktop(world, &row, strip) == Some(space))
            .collect::<Vec<_>>();
        let strips = here.iter().copied().filter(is_desktop).collect();
        let stops = joined.unwrap_or(here);
        stops.contains(&shown).then(|| Self {
            space,
            display,
            strips,
            numbered: stops.iter().copied().filter(is_desktop).collect(),
            stops,
            shown,
        })
    }

    /// The shown desktop, when the Space has more than one.
    pub(super) fn shown_of_several(&self) -> Option<Entity> {
        (self.strips.len() > 1 && self.strips.contains(&self.shown)).then_some(self.shown)
    }

    /// The one of `stops` in `direction` from the shown one, if there is one.
    fn towards(&self, stops: &[Entity], direction: &Direction) -> Option<Entity> {
        let shown = stops.iter().position(|&stop| stop == self.shown)?;
        let index = match direction {
            Direction::East | Direction::South => shown + 1,
            Direction::West | Direction::North => shown.checked_sub(1)?,
            Direction::First => 0,
            Direction::Last => stops.len() - 1,
            Direction::Nth(index) => return self.numbered.get(*index).copied(),
        };
        stops.get(index).copied()
    }

    /// The desktop with this number. A full-screen window has none.
    fn numbered(&self, number: u32) -> Option<Entity> {
        self.numbered.get(usize::try_from(number).ok()?).copied()
    }

    /// The desktop `target`, unless there is none or it is the shown one.
    fn other(&self, target: Option<Entity>) -> Option<Entity> {
        target.filter(|&target| target != self.shown)
    }

    /// Shows `target` on `self.display`. When `take_keyboard` is true, gives it
    /// the keyboard via [`KeyboardGoal`]; otherwise only updates the screen.
    fn show(
        &self,
        world: &mut World,
        target: Option<Entity>,
        take_keyboard: bool,
    ) -> Option<Entity> {
        let target = self.other(target)?;
        world.entity_mut(self.display).remove::<Visit>();
        if SpaceSwitch::is_needed(world, self.display, target) {
            SpaceSwitch::begin(world, self.display, target);
        } else if !take_keyboard
            && let Err(err) = world.run_system_cached_with(show_beside_the_keyboard, target)
        {
            warn!("can not show a desktop: {err}");
        }
        if take_keyboard {
            KeyboardGoal::give(world, Goal::new(self.display, target, None));
        }
        Some(target)
    }

    /// Adds an empty desktop after the last one, out of view.
    fn add(&self, world: &mut World) -> Option<Entity> {
        let number = u32::try_from(self.strips.len()).ok()?;
        let dock = world.get::<DockPosition>(self.display);
        let display = world.get::<Display>(self.display)?;
        let viewport = display.actual_display_bounds(dock, world.resource::<Config>());
        let parked = display.bounds().max - PARKED_STRIP_SLIVER;
        let strip = LayoutStrip::new(self.space, number);
        let added = world
            .commands()
            .spawn_parked_strip(strip, parked, self.display)
            .insert(PreviousStripPosition {
                origin: viewport.min,
                focus: None,
            })
            .id();
        world.flush();
        Some(added)
    }

    /// Closes `desktop`. Outside the overview it follows the user to the heir;
    /// inside the overview it updates only the screen and returns `(gone, kept)`.
    fn close(
        &self,
        world: &mut World,
        desktop: Entity,
        overview: bool,
    ) -> Option<(Entity, Entity)> {
        let index = self.strips.iter().position(|&strip| strip == desktop)?;
        let heir = if index == 0 { 1 } else { index - 1 };
        let Some(&heir_strip) = self.strips.get(heir) else {
            debug!("the only desktop of Space {} stays", self.space);
            return None;
        };
        let is_selected = world.get::<SelectedVirtualMarker>(desktop).is_some();
        let heir_is_empty = world
            .get::<LayoutStrip>(heir_strip)
            .is_none_or(LayoutStrip::is_empty);
        let keeps_view = heir_is_empty && (is_selected || desktop == self.shown);
        let (kept, gone) = if keeps_view {
            (desktop, heir_strip)
        } else {
            (heir_strip, desktop)
        };
        let columns = world
            .get_mut::<LayoutStrip>(gone)
            .map(|mut strip| std::mem::replace(&mut *strip, LayoutStrip::new(self.space, 0)));
        let moved_by = columns.map_or(0, |columns| join(world, columns, kept));
        let (gone_index, kept_index) = if keeps_view {
            (heir, index)
        } else {
            (index, heir)
        };
        self.forget(world, gone_index, kept_index, moved_by);
        if keeps_view {
            if let Some(mut row) = world.get_mut::<Row>(self.display) {
                row.swap(kept, gone);
            }
        } else {
            let was_active = overview && world.get::<ActiveWorkspaceMarker>(gone).is_some();
            if heir_is_empty && let Some(focus) = world.get::<DesktopFocus>(gone).cloned() {
                world.entity_mut(kept).insert(focus);
            }
            self.show_heir(world, desktop, kept, heir_is_empty, overview);
            if was_active
                && let Some(active) = Self::shown_strip(world, self.display)
                    .filter(|&strip| strip != gone)
                    .or_else(|| world.get::<SelectedVirtualMarker>(kept).map(|_| kept))
            {
                world.entity_mut(active).insert(ActiveWorkspaceMarker);
                world.flush();
            }
        }
        world.despawn(gone);
        Some((gone, kept))
    }

    fn show_heir(
        &self,
        world: &mut World,
        closed: Entity,
        heir: Entity,
        was_empty: bool,
        overview: bool,
    ) {
        let is_target = world.resource::<SpaceSwitch>().target_on(self.display) == Some(closed);
        if !overview
            && closed == self.shown
            && (world.get::<ActiveWorkspaceMarker>(closed).is_some() || is_target)
        {
            for window in world
                .query_filtered::<Entity, With<FocusedMarker>>()
                .iter(world)
                .collect::<Vec<_>>()
            {
                world.entity_mut(window).remove::<FocusedMarker>();
            }
            self.show(world, Some(heir), true);
        } else if overview && is_target {
            SpaceSwitch::begin(world, self.display, heir);
        } else if was_empty
            && world.get::<SelectedVirtualMarker>(heir).is_some()
            && let Some(focus) = focus_of(world, heir)
        {
            world.commands().ensure_visible_snap(focus, true);
            if !overview && heir == self.shown && world.get::<ActiveWorkspaceMarker>(heir).is_some()
            {
                FocusHold::begin(world, Some(focus));
                focus_or_nothing(world, Some(focus));
            }
        } else if world.get::<SelectedVirtualMarker>(closed).is_some()
            && let Err(err) = world.run_system_cached_with(show_beside_the_keyboard, heir)
        {
            warn!("can not show the desktop beside the closed one: {err}");
        }
    }

    /// Removes the hidden desktop `empty`. Its neighbour on the left, or else on
    /// the right, takes over what still comes back to it.
    fn reap(&self, world: &mut World, empty: Entity) {
        let Some(index) = self.strips.iter().position(|&strip| strip == empty) else {
            return;
        };
        self.forget(world, index, if index == 0 { 1 } else { index - 1 }, 0);
        world.despawn(empty);
    }

    /// Numbers the desktops as they are without the one at `gone_index`, which
    /// the one beside it at `kept_index` takes over, with its columns `moved_by`
    /// further right. A window that is minimized or in full screen comes back
    /// there, too.
    fn forget(&self, world: &mut World, gone_index: usize, kept_index: usize, moved_by: usize) {
        let (gone, kept) = (self.strips[gone_index], self.strips[kept_index]);
        let rest = self.strips.iter().filter(|&&strip| strip != gone);
        for (number, &strip) in (0..).zip(rest) {
            if let Some(mut strip) = world.get_mut::<LayoutStrip>(strip)
                && strip.virtual_index != number
            {
                strip.virtual_index = number;
            }
        }
        let merged = u32::try_from(kept_index.min(gone_index)).unwrap_or(0);
        for mut previous in world.query::<&mut PreviousManagedStrip>().iter_mut(world) {
            if previous.workspace_id != self.space {
                continue;
            }
            if usize::try_from(previous.virtual_index).ok() == Some(gone_index) {
                previous.index += moved_by;
            }
            if previous.virtual_index > merged {
                previous.virtual_index -= 1;
            }
        }
        let mut strips = world.query::<(Entity, &NativeFullscreenMarker)>();
        let moved_by = moved_by + others_of(strips.iter(world), kept, kept).len();
        for mut marker in world.query::<&mut NativeFullscreenMarker>().iter_mut(world) {
            if let Some(origin) = marker.origin.as_mut()
                && origin.layout_strip == gone
            {
                origin.layout_strip = kept;
                origin.index += moved_by;
            }
        }
    }

    /// Sends the focused window to `target`. The user goes along, or stays with
    /// the window next to it.
    fn send(&self, world: &mut World, target: Option<Entity>, focus: MoveFocus) {
        let Some(target) = self.other(target) else {
            return;
        };
        let focused = world
            .query_filtered::<Entity, With<FocusedMarker>>()
            .iter(world)
            .next();
        if let Some(window) = focused {
            self.send_window(world, window, target, focus, true);
        }
    }

    /// Sends `window` of the shown desktop, with the native tabs grouped with it,
    /// to the right end of `target`. Without the keyboard on it, only it moves.
    fn send_window(
        &self,
        world: &mut World,
        window: Entity,
        target: Entity,
        focus: MoveFocus,
        expose_source: bool,
    ) {
        if !self.strips.contains(&self.shown) {
            debug!("a full-screen window goes to no other desktop");
            return;
        }
        if !self.strips.contains(&target) {
            debug!("no window goes to a desktop in another native Space");
            return;
        }
        let shown = self.shown;
        let Some(strip) = world
            .get::<LayoutStrip>(shown)
            .filter(|strip| strip.contains(window))
        else {
            debug!("the window is on no desktop, so it stays");
            return;
        };
        let members = strip
            .tab_group(window)
            .unwrap_or_else(|| vec![window])
            .into_iter()
            .collect::<EntityHashSet>();

        let mut sent = LayoutStrip::new(self.space, 0);
        if let Some(mut strip) = world.get_mut::<LayoutStrip>(shown) {
            strip.extract_windows_into(&members, &mut sent);
        }
        if expose_source {
            world
                .entity_mut(shown)
                .insert(ExposeFocusedSurvivorAfterRemoval);
        }
        let before = join(world, sent, target);
        let members = members.into_iter().collect::<Vec<_>>();
        if has_keyboard(world, &members) {
            match focus {
                MoveFocus::Follow => {
                    self.show(world, Some(target), true);
                    FocusHold::begin(world, Some(window));
                    world.commands().ensure_visible_snap(window, true);
                }
                MoveFocus::Stay => focus_what_is_left(world, shown),
            }
        } else if before == 0 {
            focus_if_empty_active(world, self.display, target, window);
        }
        world.flush();
    }
}

/// Gives the keyboard to `window` when it is the first window to arrive on an
/// empty active desktop while the overview is closed and no goal is pending.
pub(crate) fn focus_if_empty_active(
    world: &mut World,
    display: Entity,
    target: Entity,
    window: Entity,
) {
    if world.get::<ActiveWorkspaceMarker>(target).is_none()
        || world
            .get_resource::<Overview>()
            .is_some_and(Overview::is_open)
        || world.resource::<KeyboardGoal>().is_pending()
        || world
            .query_filtered::<Entity, With<FocusedMarker>>()
            .iter(world)
            .next()
            .is_some()
    {
        return;
    }
    KeyboardGoal::give(world, Goal::new(display, target, Some(window)));
}

fn has_keyboard(world: &mut World, windows: &[Entity]) -> bool {
    let mut focused = world.query_filtered::<Entity, With<FocusedMarker>>();
    focused.iter(world).any(|window| windows.contains(&window))
}

/// Gives the keyboard to the window beside the one that left `desktop`, or to none.
fn focus_what_is_left(world: &mut World, desktop: Entity) {
    if world
        .get_resource::<Overview>()
        .is_some_and(Overview::is_open)
        || world.resource::<KeyboardGoal>().is_pending()
        || world.get::<SelectedVirtualMarker>(desktop).is_none()
    {
        return;
    }
    let next = focus_of(world, desktop);
    if let Some(display) = world.get::<ChildOf>(desktop).map(ChildOf::parent) {
        KeyboardGoal::give(world, Goal::new(display, desktop, next));
    } else {
        FocusHold::begin(world, next);
        focus_or_nothing(world, next);
    }
}

/// Sends the window with this ID to a desktop of its own display. What the
/// display shows stays, and so does the focus unless the window had it.
fn send_by_id(world: &mut World, id: WinID, number: u32) {
    let window = world
        .query::<(Entity, &Window)>()
        .iter(world)
        .find(|(_, window)| window.id() == id)
        .map(|(entity, _)| entity);
    let strip = window.and_then(|window| {
        world
            .query_filtered::<(Entity, &LayoutStrip), Without<NativeFullscreenMarker>>()
            .iter(world)
            .find(|(_, strip)| strip.contains(window))
            .map(|(strip, _)| (window, strip))
    });
    let Some((window, strip)) = strip else {
        debug!("window {id} is on no desktop, so it stays");
        return;
    };
    let Some(desktops) = Desktops::with_shown(world, strip) else {
        return;
    };
    if let Some(target) = desktops.other(desktops.numbered(number)) {
        desktops.send_window(world, window, target, MoveFocus::Stay, true);
    }
}

/// Puts `columns` at the right end of strip `to`, and returns how many columns
/// it had.
fn join(world: &mut World, mut columns: LayoutStrip, to: Entity) -> usize {
    let windows = columns.all_windows();
    let Some(mut strip) = world.get_mut::<LayoutStrip>(to) else {
        return 0;
    };
    let before = strip.len();
    strip.append_strip(&mut columns);
    park(world, &windows, to);
    before
}

/// Lets `windows`, new on the strip `to`, go to their places there. An app that
/// misses the move gets it later.
fn park(world: &mut World, windows: &[Entity], to: Entity) {
    for &window in windows {
        world.entity_mut(window).insert(Parked);
    }
    // A column can have the same place in its new strip as in its old one, so
    // ask for a new layout of the whole strip.
    if let Some(mut position) = world.get_mut::<Position>(to) {
        position.set_changed();
    }
}

/// The Space of desktop `strip`, or of the desktop that full-screen window
/// `strip` came from. `row` is the row that it is in.
fn space_of_desktop(world: &World, row: &[Entity], strip: Entity) -> Option<WorkspaceId> {
    let desktop = match world.get::<NativeFullscreenMarker>(strip) {
        None => strip,
        Some(marker) => home_of(world, row, marker)?,
    };
    world.get::<LayoutStrip>(desktop).map(LayoutStrip::id)
}

/// The window that has the focus of the desktop `strip`, if it has windows. A
/// full-screen window is the only one of its own.
pub(super) fn focus_of(world: &World, strip: Entity) -> Option<Entity> {
    let focus = world.get::<DesktopFocus>(strip)?;
    focus.window(world.get::<LayoutStrip>(strip)?)
}

/// The window ID that has the focus of `strip`, if it has windows.
pub(crate) fn focus_id_of(world: &World, strip: Entity) -> Option<WinID> {
    let window = focus_of(world, strip)?;
    world.get::<Window>(window).map(|window| window.id())
}

/// Hands the keyboard over once when the overview closes at `at`: to
/// `at.window` when `picked`, or else to `opened` / the floating focus /
/// `at.stop`'s remembered focus.
pub(crate) fn hand_over(
    world: &mut World,
    at: Place,
    picked: bool,
    opened: Option<Entity>,
    moved: bool,
    missed_focus: bool,
) {
    let display = display_entity(world, at.display);
    if picked && let Some(id) = at.window {
        let entity = world
            .query::<(Entity, &Window)>()
            .iter(world)
            .find_map(|(entity, win)| (win.id() == id).then_some(entity));
        if let (Some(display), Some(_)) = (display, world.get::<LayoutStrip>(at.stop)) {
            KeyboardGoal::give(world, Goal::new(display, at.stop, entity));
        } else {
            world.resource_mut::<KeyboardGoal>().clear();
            world.resource_mut::<FocusHold>().release();
            world.trigger(SendMessageTrigger(Event::Command {
                command: Command::Window(Operation::FocusId(id)),
            }));
        }
        return;
    }
    let Some(display) = display else { return };
    let Some(desktops) = Desktops::with_shown(world, at.stop)
        .filter(|desktops| desktops.display == display)
        .or_else(|| Desktops::on(world, display))
    else {
        return;
    };
    let stop = desktops.shown;
    let opened = opened.filter(|&w| world.get::<Window>(w).is_some());
    if !moved
        && !missed_focus
        && !world.resource::<SpaceSwitch>().is_pending()
        && opened.is_none()
        && desktops.stops.len() <= 1
    {
        return;
    }
    let window = opened.or_else(|| {
        (!moved)
            .then(|| keep_floating_focus_in_stop(world, stop))
            .flatten()
    });
    KeyboardGoal::give(world, Goal::new(display, stop, window));
}

/// The focused window when it is floating in `stop`'s non-fullscreen Space.
fn keep_floating_focus_in_stop(world: &mut World, stop: Entity) -> Option<Entity> {
    let space = world
        .get::<LayoutStrip>(stop)
        .filter(|strip| !strip.is_fullscreen())?
        .id();
    let (focused, window_id) = world
        .query_filtered::<(Entity, &Window), With<FocusedMarker>>()
        .iter(world)
        .map(|(entity, window)| (entity, window.id()))
        .next()?;
    let tiled = world
        .query::<&LayoutStrip>()
        .iter(world)
        .any(|strip| strip.contains(focused));
    (!tiled
        && world
            .resource::<WindowManager>()
            .windows_in_workspace(space)
            .is_ok_and(|windows| windows.contains(&window_id)))
    .then_some(focused)
}

/// Gives the keyboard to the desktop in view when a window of a hidden one has
/// it, or none has, as the user did not choose that. macOS can have moved it
/// meanwhile, so this asks for it also when it is there.
pub(crate) fn keep_keyboard_in_view(world: &mut World) {
    let focused = world
        .query_filtered::<Entity, With<FocusedMarker>>()
        .iter(world)
        .next();
    let mut desktops = world.query_filtered::<
        (&LayoutStrip, &ChildOf, Has<SelectedVirtualMarker>),
        Without<NativeFullscreenMarker>,
    >();
    let is_in_view = match focused {
        None => false,
        Some(focused) => {
            let mut desktops = desktops.iter(world);
            let Some((strip, parent, selected)) =
                desktops.find(|(strip, ..)| strip.contains(focused))
            else {
                // The user has a floating or a full-screen window in front.
                return;
            };
            let space = strip.id();
            let display = parent.parent();
            selected
                && world.get::<Display>(display).and_then(|display| {
                    world
                        .resource::<WindowManager>()
                        .active_display_space(display.id())
                        .ok()
                }) == Some(space)
        }
    };
    let Some(active) = world
        .query_filtered::<Entity, (With<LayoutStrip>, With<ActiveWorkspaceMarker>)>()
        .iter(world)
        .next()
        .filter(|_| {
            world
                .query_filtered::<Has<SelectedVirtualMarker>, (With<LayoutStrip>, Without<NativeFullscreenMarker>)>()
                .iter(world)
                .any(|selected| !selected)
        })
    else {
        return;
    };
    let next = focused
        .filter(|_| is_in_view)
        .or_else(|| focus_of(world, active));
    if let Some(focused) = focused.filter(|_| !is_in_view) {
        world.entity_mut(focused).remove::<FocusedMarker>();
    }
    FocusHold::begin(world, next);
    focus_or_nothing(world, next);
}
