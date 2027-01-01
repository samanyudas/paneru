//! The saved rows of the displays. Each desktop and each full-screen window goes
//! to its saved place. A full-screen window that had none goes right of the
//! desktop that it was on.

use bevy::ecs::entity::{Entity, EntityHashSet};
use bevy::ecs::hierarchy::ChildOf;
use bevy::ecs::query::{With, Without};
use bevy::ecs::world::{Mut, World};

use super::SessionRestore;
use super::desktops::is_same;
use crate::ecs::display_homes::{DisplayHomes, SavedHome};
use crate::ecs::layout::LayoutStrip;
use crate::ecs::state::{
    PaneruState, SavedColumn, SavedDisplay, SavedPlace, SavedStripKey, SavedWindow,
};
use crate::ecs::workspace::row::{Row, keep_rows};
use crate::ecs::{FullscreenOrigin, NativeFullscreenMarker};
use crate::manager::{Application, Display, Window};

/// The rows of a saved session, and what has been put in them.
#[derive(Debug, Default)]
pub(super) struct SavedRows {
    displays: Vec<SavedDisplay>,
    /// The full-screen windows whose place was looked up.
    known: EntityHashSet,
    /// The displays have their rows.
    resumed: bool,
    /// Strips have come that the rows do not have yet.
    pub(super) incomplete: bool,
}

impl SavedRows {
    pub(super) fn of(state: &PaneruState) -> Self {
        Self {
            displays: state.displays.clone(),
            ..Self::default()
        }
    }

    fn came_from(&self, strip: SavedStripKey) -> Option<SavedPlace> {
        let mut stops = self.displays.iter().flat_map(|display| &display.row);
        stops.find(|stop| stop.strip == strip)?.came_from
    }

    /// The desktop that the window of the saved full-screen `strip` came from.
    pub(super) fn desktop_of(&self, strip: SavedStripKey) -> Option<SavedStripKey> {
        self.came_from(strip).map(|place| place.desktop)
    }
}

/// Puts the strips that an earlier pass restored, and the windows that are in
/// full screen now, in their saved places.
pub(crate) fn load_rows(world: &mut World) {
    world.resource_scope(|world, mut session: Mut<SessionRestore>| {
        let SessionRestore {
            state,
            desktops,
            rows,
            ..
        } = &mut *session;
        let found = world
            .query::<(Entity, &LayoutStrip, &NativeFullscreenMarker)>()
            .iter(world)
            .filter(|(strip, _, marker)| marker.origin.is_none() && !rows.known.contains(strip))
            .filter_map(|(entity, strip, _)| Some((entity, strip.first().ok()?.top()?)))
            .collect::<Vec<_>>();
        for (entity, window) in found {
            rows.known.insert(entity);
            let Some((saved, column)) = find_saved(world, window, state) else {
                continue;
            };
            let came_from = match column {
                None => rows.came_from(saved),
                Some(column) => Some(SavedPlace {
                    desktop: saved,
                    column,
                }),
            };
            let origin = came_from.and_then(|place| {
                let layout_strip = desktops.strip(place.desktop)?;
                Some(FullscreenOrigin {
                    layout_strip,
                    workspace_id: world.get::<LayoutStrip>(layout_strip)?.id(),
                    index: place.column,
                })
            });
            if let Some(mut marker) = world.get_mut::<NativeFullscreenMarker>(entity) {
                marker.origin = origin;
            }
            if column.is_none() {
                desktops.strips.insert(saved, entity);
            }
            rows.incomplete = true;
        }
        if !std::mem::take(&mut rows.incomplete) {
            return;
        }

        // A lone desktop without windows is not restored. It is the one that
        // its display has now.
        let others = world
            .query_filtered::<(Entity, &ChildOf), (With<LayoutStrip>, Without<NativeFullscreenMarker>)>()
            .iter(world)
            .filter(|(strip, _)| !desktops.strips.values().any(|known| known == strip))
            .map(|(strip, display)| (strip, display.parent()))
            .collect::<Vec<_>>();
        let displays = world
            .query::<(Entity, &Display)>()
            .iter(world)
            .map(|(entity, display)| {
                let here = others.iter().filter(|(_, display)| *display == entity);
                let mut lone = here.map(|(strip, _)| *strip);
                let mut saved = rows.displays.iter().collect::<Vec<_>>();
                saved.sort_by_key(|saved| !is_same(saved, display));
                let stops = saved.into_iter().flat_map(|saved| &saved.row);
                let strips = stops.filter_map(|stop| {
                    let is_lone = desktops.is_lone(stop.strip);
                    let restored = desktops.strip(stop.strip);
                    restored.or_else(|| is_lone.then(|| lone.next()).flatten())
                });
                (entity, strips.collect::<Vec<_>>())
            })
            .collect::<Vec<_>>();
        for (display, mut strips) in displays {
            // Two saved desktops can have become one.
            let mut seen = EntityHashSet::default();
            strips.retain(|&strip| {
                let parent = world.get::<ChildOf>(strip).map(ChildOf::parent);
                parent == Some(display) && seen.insert(strip)
            });
            world.entity_mut(display).insert(Row::of(strips));
        }
        keep_rows(world);

        let homes = rows
            .displays
            .iter()
            .map(|saved| SavedHome::of(saved, |stop| desktops.strip(stop.strip)))
            .collect();
        if std::mem::replace(&mut rows.resumed, true) {
            world.resource_mut::<DisplayHomes>().complete(homes);
        } else {
            DisplayHomes::resume(world, homes);
        }
    });
}

/// The saved strip of `window`, and its column there unless it was in full
/// screen: of its ID, or else of its title, if only one saved window has that.
fn find_saved(
    world: &World,
    window: Entity,
    state: &PaneruState,
) -> Option<(SavedStripKey, Option<usize>)> {
    let app = world.get::<ChildOf>(window)?.parent();
    let bundle_id = world
        .get::<Application>(app)?
        .bundle_id()
        .unwrap_or_default();
    let window = world.get::<Window>(window)?;
    let (id, pid) = (window.id(), window.pid().ok()?);
    let saved = || {
        state.workspaces.iter().flat_map(|space| {
            space.strips.iter().flat_map(|strip| {
                let key = SavedStripKey {
                    workspace_id: space.workspace_id,
                    virtual_index: strip.virtual_index,
                };
                let columns = strip.columns.iter().enumerate();
                columns.flat_map(move |(index, column)| {
                    let index = (!matches!(column, SavedColumn::Fullscreen(_))).then_some(index);
                    column.windows().map(move |window| (key, index, window))
                })
            })
        })
    };
    let only = |is_it: &dyn Fn(&SavedWindow) -> bool| {
        let mut found = saved().filter(|(.., window)| is_it(window));
        let (key, index, _) = found.next()?;
        found.next().is_none().then_some((key, index))
    };
    only(&|saved| saved.hard_match(id, pid, &bundle_id)).or_else(|| {
        let title = window.title().ok().filter(|title| !title.is_empty())?;
        only(&|saved| saved.bundle_id == bundle_id && saved.title == title)
    })
}
