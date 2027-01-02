//! The desktop bar at the top of the overview: a small picture of every stop
//! in the row of the display, in order, and a `+` after them.
//!
//! The stops are those that the shortcuts go through, read from the row once a
//! frame. What the user points at names a stop, never its place in the bar:
//! the row can have changed since the bar was drawn.

use bevy::ecs::entity::{Entity, EntityHashMap};
use bevy::ecs::query::{Or, With};
use bevy::ecs::resource::Resource;
use bevy::ecs::world::World;
use bevy::math::{DVec2, IRect};

use super::Desk;
use super::layout::{DRect, MARGIN, Placed, count, gaps};
use crate::ecs::layout::LayoutStrip;
use crate::ecs::workspace::desktops::{Stop, stops_around};
use crate::ecs::{NativeFullscreenMarker, SelectedVirtualMarker};
use crate::manager::Display;
use crate::platform::{Pid, WinID, WorkspaceId};

/// The space above the bar.
const TOP: f64 = 12.0;
const MAX_HEIGHT: f64 = 84.0;
const MIN_HEIGHT: f64 = 48.0;
/// How wide a picture is when they all fit, and how narrow it gets at most.
const MAX_WIDTH: f64 = 152.0;
const MIN_WIDTH: f64 = 24.0;
const LABEL_GAP: f64 = 6.0;
const LABEL_HEIGHT: f64 = 18.0;
const TAB_GAP: f64 = 12.0;
const ADD_WIDTH: f64 = 48.0;
const CLOSE_SIZE: f64 = 18.0;
/// From the corner of the picture.
const CLOSE_INSET: f64 = 5.0;
/// The space below the bar that a picture leaves at least.
const BELOW: f64 = 16.0;

/// The stops around each desktop and each full-screen window that a display
/// can show, while the overview is open.
#[derive(Debug, Default, Resource)]
pub(super) struct Stops(EntityHashMap<Vec<Stop>>);

impl Stops {
    /// Those of the row that `strip` is in. None when it is no stop, as with
    /// two apps that share a full-screen Space.
    pub(super) fn around(&self, strip: Entity) -> Option<&[Stop]> {
        self.0.get(&strip).map(Vec::as_slice)
    }
}

/// Reads the rows for this frame.
pub(super) fn read_stops(world: &mut World) {
    let strips = world
        .query_filtered::<Entity, (
            With<LayoutStrip>,
            Or<(With<SelectedVirtualMarker>, With<NativeFullscreenMarker>)>,
        )>()
        .iter(world)
        .collect::<Vec<_>>();
    let mut stops = EntityHashMap::<Vec<Stop>>::default();
    for strip in strips {
        if stops.contains_key(&strip) {
            continue;
        }
        if let Some(row) = stops_around(world, strip) {
            for stop in &row {
                stops.insert(stop.strip, row.clone());
            }
        }
    }
    world.insert_resource(Stops(stops));
}

/// A desktop or a full-screen window, also once the bar has changed. A window
/// that left full screen means the desktop that it is on now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StopId {
    pub strip: Entity,
    pub full_screen: Option<WinID>,
}

/// What stands below the picture of a stop.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Name {
    /// The desktop with this number, counted from 1.
    Desktop(u32),
    /// The app of a full-screen window.
    FullScreen(String),
}

/// A window in the picture of a stop. Its place is in shares of the picture, and
/// what shows of it in shares of the window.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SmallWindow {
    pub window: WinID,
    pub pid: Pid,
    pub place: DRect,
    pub seen: DRect,
}

impl SmallWindow {
    /// `None` when `placed` is not on the display with `bounds`.
    fn new(placed: &Placed, bounds: IRect) -> Option<Self> {
        let seen = placed.place.intersect(bounds);
        let share_of = |whole: IRect| {
            let size = whole.size().as_dvec2().max(DVec2::ONE);
            let min = (seen.min - whole.min).as_dvec2() / size;
            DRect::new(min, seen.size().as_dvec2() / size)
        };
        (!seen.is_empty()).then(|| Self {
            window: placed.window,
            pid: placed.pid,
            place: share_of(bounds),
            seen: share_of(placed.place),
        })
    }

    /// How large the whole window is in a picture of `size`.
    fn whole(&self, size: DVec2) -> DVec2 {
        self.place.size() * size / self.seen.size()
    }
}

/// One stop as the bar shows it.
#[derive(Clone, Debug, PartialEq)]
pub struct Picture {
    pub stop: StopId,
    pub name: Name,
    pub windows: Vec<SmallWindow>,
    /// The user can close it: a desktop that is not the only one of its Space.
    pub closes: bool,
}

impl Desk<'_, '_> {
    /// The stops around `strip`, which is in `space`. `floating` are the
    /// floating windows there, which every desktop of it shows.
    pub(super) fn pictures(
        &self,
        strip: Entity,
        space: WorkspaceId,
        display: &Display,
        floating: &[Placed],
    ) -> Vec<Picture> {
        let bounds = display.physical_bounds();
        let stops = self.stops.around(strip).unwrap_or_default();
        let space_of = |stop: &Stop| Some(self.strips.get(stop.strip).ok()?.1.id());
        let pictures = stops.iter().filter_map(|stop| {
            let (_, layout, _) = self.strips.get(stop.strip).ok()?;
            let Some(number) = stop.number else {
                let placed = self.in_full_screen(layout, display)?;
                let app = self.app_of(layout.first().ok()?.top()?);
                return Some(Picture {
                    stop: StopId {
                        strip: stop.strip,
                        full_screen: Some(placed.window),
                    },
                    name: Name::FullScreen(app.map_or_else(String::new, |app| app.name().into())),
                    windows: SmallWindow::new(&placed, bounds).into_iter().collect(),
                    closes: false,
                });
            };
            let others = if layout.id() == space { floating } else { &[] };
            let tiled = self.columns(stop.strip);
            let windows = tiled.iter().flatten().chain(others);
            let mut others = stops.iter().filter(|other| *other != stop);
            Some(Picture {
                stop: StopId {
                    strip: stop.strip,
                    full_screen: None,
                },
                name: Name::Desktop(number + 1),
                windows: windows
                    .filter_map(|placed| SmallWindow::new(placed, bounds))
                    .collect(),
                closes: others
                    .any(|other| other.number.is_some() && space_of(other) == space_of(stop)),
            })
        });
        pictures.collect()
    }
}

/// The place of one stop in the bar.
#[derive(Clone, Debug, PartialEq)]
pub struct Tab {
    pub picture: Picture,
    /// The display shows it, or is on its way there.
    pub in_view: bool,
    /// Around the picture and the name.
    pub frame: DRect,
    pub thumb: DRect,
    pub label: DRect,
    pub close: Option<DRect>,
}

/// What the user points at in the bar.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BarHit {
    Stop(StopId),
    /// The `x` of this desktop.
    Close(Entity),
    /// The `+`.
    Add,
    /// The space between two stops.
    Nothing,
}

/// The bar of one display, in points from its top left corner.
#[derive(Clone, Debug, PartialEq)]
pub struct Bar {
    pub frame: DRect,
    pub tabs: Vec<Tab>,
    pub add: DRect,
}

impl Bar {
    /// The bar for `pictures` on a display of `size`, between `top`, the end of
    /// the menu bar, and `bottom`, where the cards start.
    pub(super) fn new(
        pictures: &[Picture],
        in_view: Entity,
        size: DVec2,
        (top, bottom): (f64, f64),
    ) -> Self {
        let aspect = (size.x / size.y.max(1.0)).clamp(1.2, 2.4);
        let room = bottom - top - TOP - LABEL_GAP - LABEL_HEIGHT - BELOW;
        let highest = room.clamp(MIN_HEIGHT, MAX_HEIGHT);
        let stops = count(pictures.len());
        let between = gaps(pictures.len() + 1, TAB_GAP) + ADD_WIDTH;
        let fits = (size.x - 2.0 * MARGIN - between) / stops.max(1.0);
        let width = (highest * aspect)
            .round()
            .clamp(112.0, MAX_WIDTH)
            .min(fits.floor())
            .max(MIN_WIDTH);
        let height = (width / aspect).round().clamp(MIN_HEIGHT, highest);
        let whole = DVec2::new(stops * width + between, height + LABEL_GAP + LABEL_HEIGHT);
        let corner = DVec2::new(((size.x - whole.x) / 2.0).round(), top + TOP);
        let at = |index| corner + DVec2::new(count(index) * (width + TAB_GAP), 0.0);
        let tabs = pictures.iter().enumerate().map(|(index, picture)| {
            let min = at(index);
            let close = DRect::new(min + CLOSE_INSET, DVec2::splat(CLOSE_SIZE));
            // On a narrow one, no click would go to the desktop.
            let has_room = width >= 2.0 * (CLOSE_INSET + CLOSE_SIZE);
            Tab {
                close: (picture.closes && has_room).then_some(close),
                in_view: picture.stop.strip == in_view,
                picture: picture.clone(),
                frame: DRect::new(min, DVec2::new(width, whole.y)),
                thumb: DRect::new(min, DVec2::new(width, height)),
                label: DRect::new(
                    min + DVec2::new(0.0, height + LABEL_GAP),
                    DVec2::new(width, LABEL_HEIGHT),
                ),
            }
        });
        Self {
            frame: DRect::new(corner, whole),
            tabs: tabs.collect(),
            add: DRect::new(at(pictures.len()), DVec2::new(ADD_WIDTH, height)),
        }
    }

    /// The windows in the pictures, and how large each is there.
    pub(super) fn windows(&self) -> impl Iterator<Item = (WinID, DVec2)> {
        self.tabs.iter().flat_map(|tab| {
            let size = tab.thumb.size();
            let windows = tab.picture.windows.iter();
            windows.map(move |window| (window.window, window.whole(size)))
        })
    }

    /// Whether the display shows a desktop, and no window in full screen.
    pub(super) fn is_on_a_desktop(&self) -> bool {
        let mut tabs = self.tabs.iter();
        tabs.any(|tab| tab.in_view && tab.picture.stop.full_screen.is_none())
    }

    /// What is at `point`. None when that is outside of the bar.
    pub(super) fn hit(&self, point: DVec2) -> Option<BarHit> {
        if self.add.contains(point) {
            return Some(BarHit::Add);
        }
        let Some(tab) = self.tabs.iter().find(|tab| tab.frame.contains(point)) else {
            return self.frame.contains(point).then_some(BarHit::Nothing);
        };
        let stop = tab.picture.stop;
        let closes = tab.close.is_some_and(|close| close.contains(point));
        Some(if closes {
            BarHit::Close(stop.strip)
        } else {
            BarHit::Stop(stop)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bar(stops: u32, size: DVec2) -> Bar {
        let strip = |index| Entity::from_raw_u32(index).expect("an entity");
        let pictures = (1..=stops).map(|number| Picture {
            stop: StopId {
                strip: strip(number),
                full_screen: None,
            },
            name: Name::Desktop(number),
            windows: Vec::new(),
            closes: stops > 1,
        });
        let between = (30.0, size.y * 0.285);
        Bar::new(&pictures.collect::<Vec<_>>(), strip(1), size, between)
    }

    /// Also with more stops than anyone has, the `+` stays on the display.
    #[test]
    fn the_bar_is_in_the_middle_and_fits_the_display() {
        for size in [DVec2::new(1440.0, 900.0), DVec2::new(1024.0, 768.0)] {
            for stops in [1, 3, 9, 20] {
                let bar = bar(stops, size);
                let (left, right) = (bar.frame.min.x, size.x - bar.frame.max.x);
                assert!((left - right).abs() <= 1.0, "{stops} stops on {size}");
                assert!(left >= MARGIN - 1.0, "{stops} stops on {size}");
                assert!((bar.add.max.x - bar.frame.max.x).abs() < 0.001);
                let all = bar.tabs.iter().map(|tab| tab.frame).chain([bar.add]);
                let all = all.collect::<Vec<_>>();
                assert!(all.windows(2).all(|two| two[0].max.x < two[1].min.x));
                assert!(bar.frame.max.y < size.y * 0.285, "above the cards");
            }
        }
    }

    #[test]
    fn a_window_is_in_the_picture_where_it_is_on_the_display() {
        let bounds = IRect::new(1000, 0, 2000, 500);
        let small = |place| {
            let (window, pid) = (1, 2);
            let small = SmallWindow::new(&Placed { window, pid, place }, bounds);
            small.map(|small| (small.place, small.seen))
        };
        let all = DRect::new(DVec2::ZERO, DVec2::ONE);
        assert_eq!(small(bounds), Some((all, all)));
        // The left half of this one is on the display.
        let half = small(IRect::new(1500, 0, 2500, 250)).expect("partly on it");
        let size = DVec2::splat(0.5);
        assert_eq!(half.0, DRect::new(DVec2::new(0.5, 0.0), size));
        assert_eq!(half.1, DRect::new(DVec2::ZERO, DVec2::new(0.5, 1.0)));
        assert_eq!(small(IRect::new(0, 0, 1000, 500)), None);
    }
}
