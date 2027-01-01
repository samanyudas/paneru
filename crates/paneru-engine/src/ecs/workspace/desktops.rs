//! Several numbered desktops in one native Space: adding, showing, and closing
//! them, and sending a window to another one. Each desktop is a strip, numbered
//! from 0 by its `virtual_index`, and the Space shows the one that has
//! `SelectedVirtualMarker`.

use bevy::ecs::change_detection::{DetectChanges as _, DetectChangesMut as _, Ref};
use bevy::ecs::component::Component;
use bevy::ecs::entity::{Entity, EntityHashSet};
use bevy::ecs::hierarchy::ChildOf;
use bevy::ecs::message::MessageReader;
use bevy::ecs::query::{Has, With, Without};
use bevy::ecs::system::{Commands, Populated, Query, Res};
use bevy::ecs::world::World;
use std::cmp::Reverse;
use tracing::{debug, warn};

use super::focus_hold::{FocusHold, focus_nothing};
use super::parking::Parked;
use super::row::{Row, home_of, keep_rows};
use super::space_switch::SpaceSwitch;
use crate::commands::{Direction, MoveFocus, Operation, filter_window_operations};
use crate::config::Config;
use crate::ecs::focus::FocusHistory;
use crate::ecs::layout::{Column, LayoutStrip};
use crate::ecs::{
    ActiveWorkspaceMarker, DockPosition, FocusedMarker, NativeFullscreenMarker,
    PointerFollowsFocus, Position, PreviousManagedStrip, RefreshWindowSizeOnFocus,
    SelectedVirtualMarker, SpawnCommandsExt,
};
use crate::events::Event;
use crate::manager::{Display, Window, WindowManager};
use crate::platform::WorkspaceId;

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

    fn known(&self, strip: &LayoutStrip) -> Option<Entity> {
        let mut order = self.order.iter().copied();
        order.find(|&window| strip.contains(window))
    }

    /// The window of `strip` with the focus, if the user has seen it there.
    pub(super) fn seen(&self, strip: &LayoutStrip) -> Option<Entity> {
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
) {
    for (strip, mut focus) in &mut strips {
        let here = focused.iter().find(|(window, _)| strip.contains(*window));
        let gained = here.as_ref().is_some_and(|(_, marker)| marker.is_added());
        if !gained && !strip.is_changed() {
            continue;
        }
        let here = here.map(|(window, _)| window);
        let window = here.or_else(|| focus.known(&strip));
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
    )
}

/// Does each desktop command in the order the commands came.
pub(super) fn change_desktops(mut messages: MessageReader<Event>, mut commands: Commands) {
    for operation in filter_window_operations(&mut messages, |operation| {
        is_desktop_operation(operation) || matches!(operation, Operation::FocusOrVirtual(_))
    }) {
        let operation = operation.clone();
        commands.queue(move |world: &mut World| {
            let Some(desktops) = Desktops::in_view(world) else {
                debug!("{operation:?} does nothing: no desktop is in view");
                return;
            };
            match operation {
                Operation::VirtualAdd => desktops.add(world),
                Operation::VirtualClose => desktops.close(world),
                Operation::Virtual(direction) => {
                    desktops.show(world, desktops.towards(&desktops.stops, &direction));
                }
                Operation::VirtualNumber(number) => {
                    desktops.show(world, desktops.numbered(number));
                }
                Operation::VirtualMove(direction, focus) => {
                    let target = desktops.towards(&desktops.strips, &direction);
                    desktops.send(world, target, focus);
                }
                Operation::VirtualMoveNumber(number, focus) => {
                    desktops.send(world, desktops.numbered(number), focus);
                }
                _ => warn!("{operation:?} is not supported, so it does nothing"),
            }
        });
    }
}

type HiddenDesktops<'w, 's> = Populated<
    'w,
    's,
    (Entity, &'static LayoutStrip),
    (
        Without<SelectedVirtualMarker>,
        Without<NativeFullscreenMarker>,
    ),
>;

/// Shows the desktop of a window that leaves full screen while the user looks at
/// it, when that desktop is hidden. The window is back there at once, so that it
/// keeps the focus. Until macOS says that the full-screen Space is gone, its
/// strip stays, without a window.
pub(super) fn return_from_fullscreen(
    mut messages: MessageReader<Event>,
    left: Query<(Entity, &NativeFullscreenMarker, &ChildOf), With<ActiveWorkspaceMarker>>,
    mut strips: Query<(&mut LayoutStrip, Has<SelectedVirtualMarker>)>,
    windows: Query<&Window>,
    displays: Query<&Display>,
    window_manager: Res<WindowManager>,
    mut commands: Commands,
) {
    let changes = messages.read().filter(|event| {
        matches!(
            event,
            Event::SpaceChanged | Event::SpaceCurrentChanged { .. }
        )
    });
    if changes.count() > 0
        && let Some((fullscreen, marker, display)) = left.iter().next()
        && let Some(origin) = &marker.origin
        && let Ok((strip, _)) = strips.get(fullscreen)
        && let Some(window) = strip.first().ok().and_then(Column::top)
        && let Ok((mut desktop, false)) = strips.get_mut(origin.layout_strip)
        && let Ok(display) = displays.get(display.parent())
        && window_manager
            .active_display_space(display.id())
            .is_ok_and(|space| space == desktop.id())
        && let Ok(id) = windows.get(window).map(|window| window.id())
        && window_manager
            .windows_in_workspace(desktop.id())
            .is_ok_and(|listed| listed.contains(&id))
    {
        debug!("window {id} leaves full screen for a hidden desktop");
        desktop.insert_at(origin.index, window);
        if let Ok((mut strip, _)) = strips.get_mut(fullscreen) {
            strip.remove(window);
        }
        if let Ok(mut entity_commands) = commands.get_entity(window) {
            entity_commands.try_insert(RefreshWindowSizeOnFocus);
        }
        if let Ok(mut entity_commands) = commands.get_entity(origin.layout_strip) {
            entity_commands.try_insert(ActiveWorkspaceMarker);
        }
        commands.reshuffle_around(window);
    }
}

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

/// The stops in the row of the focused display: the desktops of one Space, and
/// the full-screen windows that came from them.
pub(super) struct Desktops {
    space: WorkspaceId,
    display: Entity,
    /// The desktops in order, so each has its own number as its index.
    strips: Vec<Entity>,
    /// The desktops and the full-screen windows in order.
    stops: Vec<Entity>,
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

    /// The stops around `shown`.
    fn with_shown(world: &mut World, shown: Entity) -> Option<Self> {
        let display = world.get::<ChildOf>(shown)?.parent();
        keep_rows(world);
        let row = world.get::<Row>(display)?.strips().to_vec();
        let space = space_of_desktop(world, &row, shown)?;
        let is_desktop = |&strip: &Entity| world.get::<NativeFullscreenMarker>(strip).is_none();
        let stops = row
            .iter()
            .copied()
            .filter(|&strip| space_of_desktop(world, &row, strip) == Some(space))
            .collect::<Vec<_>>();
        stops.contains(&shown).then(|| Self {
            space,
            display,
            strips: stops.iter().copied().filter(is_desktop).collect(),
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
            Direction::Nth(index) => return self.strips.get(*index).copied(),
        };
        stops.get(index).copied()
    }

    /// The desktop with this number. A full-screen window has none.
    fn numbered(&self, number: u32) -> Option<Entity> {
        self.strips.get(usize::try_from(number).ok()?).copied()
    }

    /// The desktop `target`, unless there is none or it is the shown one.
    fn other(&self, target: Option<Entity>) -> Option<Entity> {
        target.filter(|&target| target != self.shown)
    }

    /// Shows `target`. `show_active_workspace` parks the desktop it replaces and
    /// gives the focus to the window that had it on `target`. In another native
    /// Space, all that waits until macOS shows it.
    fn show(&self, world: &mut World, target: Option<Entity>) {
        let Some(target) = self.other(target) else {
            return;
        };
        if SpaceSwitch::is_needed(world, self.display, target) {
            SpaceSwitch::begin(world, self.display, target);
            return;
        }
        FocusHold::begin(world, focus_of(world, target));
        world
            .entity_mut(target)
            .insert((ActiveWorkspaceMarker, PointerFollowsFocus));
    }

    /// Adds an empty desktop after the last one and shows it.
    fn add(&self, world: &mut World) {
        let Ok(number) = u32::try_from(self.strips.len()) else {
            return;
        };
        let dock = world.get::<DockPosition>(self.display);
        let Some(origin) = world.get::<Display>(self.display).map(|display| {
            display
                .actual_display_bounds(dock, world.resource::<Config>())
                .min
        }) else {
            return;
        };
        let strip = LayoutStrip::new(self.space, number);
        let added = world
            .commands()
            .spawn_parked_strip(strip, origin, self.display)
            .id();
        world.flush();
        self.show(world, Some(added));
    }

    /// Closes the shown desktop. Its windows go to the right end of the one on
    /// its left, or on its right when it is the first, and that one shows as the
    /// user left it. The only desktop stays.
    fn close(&self, world: &mut World) {
        let shown = self.shown;
        let Some(index) = self.strips.iter().position(|&strip| strip == shown) else {
            return;
        };
        let heir = if index == 0 { 1 } else { index - 1 };
        let Some(&heir_strip) = self.strips.get(heir) else {
            debug!("the only desktop of Space {} stays", self.space);
            return;
        };
        // The two become one. Without a window on the heir, that is the one in
        // view, so nothing moves. Nothing tells the two apart yet. Once
        // desktops have names, the heir's name has to stay.
        let keeps_view = world
            .get::<LayoutStrip>(heir_strip)
            .is_none_or(LayoutStrip::is_empty);
        let (kept, gone) = if keeps_view {
            (shown, heir_strip)
        } else {
            (heir_strip, shown)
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
        if keeps_view && let Some(mut row) = world.get_mut::<Row>(self.display) {
            row.swap(kept, gone);
        }
        if !keeps_view {
            // The heir has a window of its own to focus.
            let focused = world
                .query_filtered::<Entity, With<FocusedMarker>>()
                .iter(world)
                .collect::<Vec<_>>();
            for window in focused {
                world.entity_mut(window).remove::<FocusedMarker>();
            }
            self.show(world, Some(kept));
        }
        world.despawn(gone);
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
        for mut marker in world.query::<&mut NativeFullscreenMarker>().iter_mut(world) {
            if let Some(origin) = marker.origin.as_mut()
                && origin.layout_strip == gone
            {
                origin.layout_strip = kept;
                origin.index += moved_by;
            }
        }
    }

    /// Sends the focused window, with the native tabs grouped with it, to the
    /// right end of `target`. The user goes along, or stays with the window next
    /// to it.
    fn send(&self, world: &mut World, target: Option<Entity>, focus: MoveFocus) {
        let Some(target) = self.other(target) else {
            return;
        };
        if !self.strips.contains(&self.shown) {
            debug!("a full-screen window goes to no other desktop");
            return;
        }
        let shown = self.shown;
        let Some(window) = world
            .query_filtered::<Entity, With<FocusedMarker>>()
            .iter(world)
            .next()
        else {
            return;
        };
        let Some(strip) = world
            .get::<LayoutStrip>(shown)
            .filter(|strip| strip.contains(window))
        else {
            debug!("the focused window is on no desktop, so it stays");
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
        join(world, sent, target);
        match (focus, focus_of(world, shown)) {
            (MoveFocus::Follow, _) => {
                self.show(world, Some(target));
                FocusHold::begin(world, Some(window));
                world.commands().ensure_visible_snap(window, true);
            }
            (MoveFocus::Stay, Some(next)) => {
                FocusHold::begin(world, Some(next));
                world.commands().focus_entity_for_command(next, true);
            }
            (MoveFocus::Stay, None) => {
                FocusHold::begin(world, None);
                focus_nothing(world);
            }
        }
        world.flush();
    }
}

/// Puts `columns` at the right end of strip `to`, and returns how many columns
/// it had. An app that misses the move gets it later.
fn join(world: &mut World, mut columns: LayoutStrip, to: Entity) -> usize {
    for window in columns.all_windows() {
        world.entity_mut(window).insert(Parked);
    }
    let Some(mut strip) = world.get_mut::<LayoutStrip>(to) else {
        return 0;
    };
    let before = strip.len();
    strip.append_strip(&mut columns);
    // A column can have the same place in its new strip as in its old one, so
    // ask for a new layout of the whole strip.
    if let Some(mut position) = world.get_mut::<Position>(to) {
        position.set_changed();
    }
    before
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
