//! The row of a display: its desktops and its full-screen windows, in the one
//! order in which the user goes through them. A full-screen window opens
//! directly right of the desktop that it came from. After that, its place is its
//! own, whatever becomes of that desktop.

use bevy::ecs::component::Component;
use bevy::ecs::entity::Entity;
use bevy::ecs::hierarchy::ChildOf;
use bevy::ecs::lifecycle::RemovedComponents;
use bevy::ecs::query::{Added, Changed, Or, With};
use bevy::ecs::system::Query;
use bevy::ecs::world::World;

use crate::ecs::NativeFullscreenMarker;
use crate::ecs::layout::LayoutStrip;
use crate::manager::WindowManager;

/// The strips of a display in the order of its row.
#[derive(Component, Clone, Debug, Default)]
pub struct Row(Vec<Entity>);

impl Row {
    pub fn of(strips: Vec<Entity>) -> Self {
        Self(strips)
    }

    pub fn strips(&self) -> &[Entity] {
        &self.0
    }

    /// Puts each of the two in the place of the other.
    pub fn swap(&mut self, one: Entity, other: Entity) {
        for strip in &mut self.0 {
            if *strip == one {
                *strip = other;
            } else if *strip == other {
                *strip = one;
            }
        }
    }
}

type NewStrips<'w, 's> = Query<
    'w,
    's,
    (),
    (
        With<LayoutStrip>,
        Or<(
            Added<LayoutStrip>,
            Added<NativeFullscreenMarker>,
            Changed<ChildOf>,
        )>,
    ),
>;

/// Whether a strip has come or gone, or is on another display.
pub(super) fn has_changed(new: NewStrips, mut gone: RemovedComponents<LayoutStrip>) -> bool {
    gone.read().count() > 0 || !new.is_empty()
}

/// Gives each strip that has no place in the row of its display one, and takes
/// out those that are gone. The others stay where they are. Desktops of the same
/// native Space are in the order of their numbers.
///
/// Two apps that share a full-screen Space are on an ordinary strip, which has
/// no place. Nor has a full-screen window that the engine does not know yet.
pub(crate) fn keep_rows(world: &mut World) {
    let mut strips = world.query::<(
        Entity,
        &LayoutStrip,
        &ChildOf,
        Option<&NativeFullscreenMarker>,
    )>();
    let window_manager = world.resource::<WindowManager>();
    let (mut desktops, mut full_screen) = (Vec::new(), Vec::new());
    for (entity, strip, display, marker) in strips.iter(world) {
        let display = display.parent();
        if let Some(marker) = marker {
            let home = marker.origin.as_ref().map(|origin| origin.layout_strip);
            full_screen.push((entity, display, home));
        } else if !window_manager.space_is_fullscreen(strip.id()) {
            desktops.push((strip.id(), strip.virtual_index, entity, display));
        }
    }
    desktops.sort_unstable();

    for (display, mut row) in world.query::<(Entity, &mut Row)>().iter_mut(world) {
        let mut order = row.0.clone();
        let here = desktops.iter().filter(|(.., parent)| *parent == display);
        order.retain(|&strip| {
            here.clone().any(|&(_, _, desktop, _)| desktop == strip)
                || full_screen
                    .iter()
                    .any(|&(window, parent, _)| window == strip && parent == display)
        });
        for &(space, number, desktop, _) in here.clone() {
            if order.contains(&desktop) {
                continue;
            }
            let next = order.iter().position(|&strip| {
                here.clone()
                    .any(|&(of, higher, other, _)| other == strip && of == space && higher > number)
            });
            order.insert(next.unwrap_or(order.len()), desktop);
        }
        for &(window, parent, home) in &full_screen {
            if parent != display || order.contains(&window) {
                continue;
            }
            let is_desktop = |strip| here.clone().any(|&(_, _, desktop, _)| desktop == strip);
            if let Some(home) = home_in(&order, home, is_desktop)
                && let Some(place) = order.iter().position(|&strip| strip == home)
            {
                order.insert(place + 1, window);
            }
        }
        // Another order is a change to save.
        if row.0 != order {
            row.0 = order;
        }
    }
}

/// The desktop in the row `strips` that a full-screen window belongs to: the one
/// it came from, or the first when the engine never saw it on a desktop.
pub(super) fn home_of(
    world: &World,
    strips: &[Entity],
    marker: &NativeFullscreenMarker,
) -> Option<Entity> {
    let origin = marker.origin.as_ref().map(|origin| origin.layout_strip);
    home_in(strips, origin, |strip| {
        world.get::<NativeFullscreenMarker>(strip).is_none()
    })
}

fn home_in(
    strips: &[Entity],
    origin: Option<Entity>,
    is_desktop: impl Fn(Entity) -> bool,
) -> Option<Entity> {
    origin
        .filter(|origin| strips.contains(origin))
        .or_else(|| strips.iter().copied().find(|&strip| is_desktop(strip)))
}
