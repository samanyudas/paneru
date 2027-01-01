//! The map below the cards: the whole strip as a line of app icons, grouped as
//! Miri's dock does. Each column has one slot. Windows of one app in a stack are
//! a small fan of its icon, and those of several apps lie over each other.

use bevy::math::DVec2;

use super::layout::{Card, DRect, MARGIN, Placed, count, gaps};
use crate::platform::{Pid, WinID};

const ICON: f64 = 26.0;
/// The space around the icons of a slot, between two slots, and beside the
/// first and last.
const PAD: f64 = 5.0;
const SLOT_GAP: f64 = 10.0;
const SIDE: f64 = 14.0;
const HEIGHT: f64 = 50.0;
/// The space below the map.
const SPACE: f64 = 44.0;
/// How many icons a fan has at most.
const FAN: usize = 3;

/// How the icons of a slot lie.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    OneWindow,
    /// The last one is in front.
    OneApp,
    /// The one of the selected window is in front, or else the first.
    SeveralApps,
}

/// An app icon. Each one of a fan stands for all its windows.
#[derive(Clone, Debug, PartialEq)]
pub struct Tile {
    pub pid: Pid,
    /// The windows of the app in this column, from the top.
    pub windows: Vec<WinID>,
    pub frame: DRect,
}

/// The icons of one column.
#[derive(Clone, Debug, PartialEq)]
pub struct Slot {
    pub kind: Kind,
    pub frame: DRect,
    pub tiles: Vec<Tile>,
}

impl Slot {
    /// The place of the tile for `window`, counted from 0.
    pub fn tile_of(&self, window: WinID) -> Option<usize> {
        let mut tiles = self.tiles.iter();
        tiles.position(|tile| tile.windows.contains(&window))
    }
}

/// It shows where the cards in view are in a strip that is wider than the
/// display.
#[derive(Clone, Debug, PartialEq)]
pub struct Map {
    pub frame: DRect,
    /// At most 1. They shrink together when they would not fit the display.
    pub shrink: f64,
    /// One for each column, in strip order.
    pub slots: Vec<Slot>,
    /// Around the slots of the columns that the display shows now.
    pub here: Option<DRect>,
}

/// The apps of a column with their windows, in the order from the top.
/// Windows of apps that the engine does not know have pid 0, and stay apart.
fn apps(column: &[Placed]) -> Vec<(Pid, Vec<WinID>)> {
    let mut apps = Vec::<(Pid, Vec<WinID>)>::new();
    for placed in column {
        match apps
            .iter_mut()
            .find(|(pid, _)| *pid == placed.pid && *pid != 0)
        {
            Some((_, windows)) => windows.push(placed.window),
            None => apps.push((placed.pid, vec![placed.window])),
        }
    }
    apps
}

/// How the icons of `apps` lie, how many there are, and how far apart they
/// start, in icons. The shares are those of the dock.
fn arrangement(apps: &[(Pid, Vec<WinID>)]) -> (Kind, usize, f64) {
    let windows = apps.iter().map(|(_, windows)| windows.len()).sum::<usize>();
    match apps.len() {
        1 if windows > 1 => (Kind::OneApp, windows.min(FAN), 0.5),
        0 | 1 => (Kind::OneWindow, 1, 1.0),
        several => {
            let covered = match several {
                2 | 3 => 10.0,
                4 | 5 => 14.0,
                _ => 18.0,
            };
            (Kind::SeveralApps, several, 1.0 - covered / 28.0)
        }
    }
}

impl Map {
    /// The map of `columns` on a display of `size`. `cards` are the cards of
    /// each, and those on `screen` are in view. A strip of one window needs no
    /// map.
    pub(super) fn new(
        columns: &[Vec<Placed>],
        cards: &[Vec<Card>],
        screen: DRect,
        size: DVec2,
    ) -> Option<Self> {
        if columns.iter().map(Vec::len).sum::<usize>() < 2 {
            return None;
        }
        let columns = columns.iter().map(|column| {
            let apps = apps(column);
            let (kind, tiles, step) = arrangement(&apps);
            let width = ICON * (1.0 + count(tiles - 1) * step) + 2.0 * PAD;
            (apps, kind, tiles, step, width)
        });
        let columns = columns.collect::<Vec<_>>();
        let width = 2.0 * SIDE
            + columns.iter().map(|(.., width)| width).sum::<f64>()
            + gaps(columns.len(), SLOT_GAP);
        let shrink = ((size.x - 2.0 * MARGIN) / width).min(1.0);
        let corner = DVec2::new((size.x - width * shrink) / 2.0, size.y - SPACE - HEIGHT);
        let frame = DRect::new(corner, DVec2::new(width * shrink, HEIGHT));
        let icon = ICON * shrink;
        let slot_height = icon + 2.0 * PAD * shrink;
        let mut min = DVec2::new(
            frame.min.x + SIDE * shrink,
            frame.center().y - slot_height / 2.0,
        );
        let mut here = None::<DRect>;
        let mut slots = Vec::with_capacity(columns.len());
        for ((apps, kind, tiles, step, width), cards) in columns.into_iter().zip(cards) {
            let slot = DRect::new(min, DVec2::new(width * shrink, slot_height));
            let tiles = (0..tiles).map(|index| {
                let left = DVec2::new(count(index) * step * icon, 0.0);
                let (pid, windows) = apps.get(index).or(apps.first()).cloned()?;
                let frame = DRect::new(min + PAD * shrink + left, DVec2::splat(icon));
                Some(Tile {
                    pid,
                    windows,
                    frame,
                })
            });
            let tiles = tiles.flatten().collect();
            let middle = cards.first().map(|card| card.frame.center().x);
            if middle.is_some_and(|middle| (screen.min.x..screen.max.x).contains(&middle)) {
                let beside = DVec2::new(SLOT_GAP * shrink / 2.0, 0.0);
                let (top, bottom) = (frame.min.y + 4.0, frame.max.y - 4.0);
                let first = DVec2::new(slot.min.x, top) - beside;
                here = Some(DRect {
                    min: here.map_or(first, |here| here.min),
                    max: DVec2::new(slot.max.x, bottom) + beside,
                });
            }
            slots.push(Slot {
                kind,
                frame: slot,
                tiles,
            });
            min.x = slot.max.x + SLOT_GAP * shrink;
        }
        Some(Self {
            frame,
            shrink,
            slots,
            here,
        })
    }

    /// The window of the icon nearest to `point`, if the map is there: the top
    /// one of its app in that column.
    pub(super) fn hit(&self, point: DVec2) -> Option<WinID> {
        let away = |frame: &DRect| (frame.center().x - point.x).abs();
        self.slots
            .iter()
            .flat_map(|slot| &slot.tiles)
            .filter(|_| self.frame.contains(point))
            .min_by(|a, b| away(&a.frame).total_cmp(&away(&b.frame)))
            .and_then(|tile| tile.windows.first().copied())
    }
}
