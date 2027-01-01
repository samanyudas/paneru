//! Where the cards of the window overview go, which card a step or a click
//! reaches, and how far each row is panned.
//!
//! Every frame here is in points from the top left corner of its display,
//! measured down. A strip card's frame does not include its row's pan.

use bevy::ecs::entity::Entity;
use bevy::math::{DVec2, IRect, IVec2};
use objc2_core_graphics::CGDirectDisplayID;

use crate::commands::{Direction, display_in_direction};
use crate::ecs::overview::CardHit;
use crate::ecs::overview::bar::{Bar, Picture};
use crate::platform::{Pid, WinID, WorkspaceId};

/// The strip is drawn at this share of its size.
pub const SCALE: f64 = 0.43;
/// The least space beside the shelf and the map.
pub(super) const MARGIN: f64 = 40.0;
/// How far a card's edges are inside its window's, so cards keep apart when
/// the windows have no gap.
const INSET: f64 = 4.0;
const SHELF_HEIGHT: f64 = 118.0;
/// The height that it keeps when the desktop bar leaves it little room.
const SHELF_MIN_HEIGHT: f64 = 44.0;
const SHELF_GAP: f64 = 12.0;
/// The space between the desktop bar and the shelf.
const SHELF_SPACE: f64 = 12.0;
/// The map's icons, the space between those of one column, between those of
/// two columns, and beside the first and last.
const MAP_ICON: f64 = 26.0;
const MAP_ITEM_GAP: f64 = 6.0;
const MAP_COLUMN_GAP: f64 = 16.0;
const MAP_PAD: f64 = 16.0;
const MAP_HEIGHT: f64 = 50.0;
/// The space below the map.
const MAP_SPACE: f64 = 44.0;

/// A rectangle from its top left corner to its bottom right one.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DRect {
    pub min: DVec2,
    pub max: DVec2,
}

impl DRect {
    pub fn new(min: DVec2, size: DVec2) -> Self {
        Self {
            min,
            max: min + size,
        }
    }

    pub fn size(&self) -> DVec2 {
        self.max - self.min
    }

    pub fn center(&self) -> DVec2 {
        self.min.midpoint(self.max)
    }

    pub fn contains(&self, point: DVec2) -> bool {
        point.cmpge(self.min).all() && point.cmplt(self.max).all()
    }

    fn inset(&self, by: f64) -> Self {
        let by = DVec2::splat(by).min(self.size() / 4.0);
        Self {
            min: self.min + by,
            max: self.max - by,
        }
    }
}

/// A window, its app, and its place in global points.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Placed {
    pub window: WinID,
    pub pid: Pid,
    pub place: IRect,
}

/// The windows a display shows, as the engine lays them out.
#[derive(Clone, Debug, PartialEq)]
pub struct Content {
    pub display: CGDirectDisplayID,
    /// The Space it shows.
    pub space: WorkspaceId,
    /// The stop it shows: a desktop, or a window in full screen.
    pub stop: Entity,
    /// Every stop of its row, in order.
    pub stops: Vec<Picture>,
    pub bounds: IRect,
    /// The part of `bounds` that windows tile in.
    pub area: IRect,
    /// The strip's columns in order, each with its windows from the top and
    /// their places in the strip in global points. A window off the display
    /// has its place there too, not the one macOS holds it at.
    pub columns: Vec<Vec<Placed>>,
    pub floating: Vec<Placed>,
}

impl Content {
    /// The display with the Space that it shows, and the stop.
    pub fn place(&self) -> ((CGDirectDisplayID, WorkspaceId), Entity) {
        ((self.display, self.space), self.stop)
    }

    fn placed(&self) -> impl Iterator<Item = &Placed> {
        self.columns.iter().flatten().chain(&self.floating)
    }

    pub fn windows(&self) -> impl Iterator<Item = WinID> {
        self.placed().map(|placed| placed.window)
    }

    /// The place of `window`, in global points.
    pub fn place_of(&self, window: WinID) -> Option<IRect> {
        self.placed()
            .find_map(|placed| (placed.window == window).then_some(placed.place))
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Card {
    pub window: WinID,
    pub frame: DRect,
}

/// The whole strip as a line of app icons, below the cards. It shows where
/// the cards in view are in a strip that is wider than the display.
#[derive(Clone, Debug, PartialEq)]
pub struct Map {
    pub frame: DRect,
    /// One for each tiled window, in strip order.
    pub icons: Vec<Card>,
    /// Around the icons of the columns that the display shows now.
    pub here: Option<DRect>,
}

impl Map {
    /// The map of `columns` on a display of `size`. A strip of one window
    /// needs none.
    fn new(columns: &[Vec<Card>], screen: DRect, size: DVec2) -> Option<Self> {
        let windows = columns.iter().map(Vec::len).sum::<usize>();
        if windows < 2 {
            return None;
        }
        let width = 2.0 * MAP_PAD
            + count(windows) * MAP_ICON
            + count(windows - columns.len()) * MAP_ITEM_GAP
            + gaps(columns.len(), MAP_COLUMN_GAP);
        // They shrink together when they would not fit the display.
        let shrink = ((size.x - 2.0 * MARGIN) / width).min(1.0);
        let icon = MAP_ICON * shrink;
        let frame = DRect::new(
            DVec2::new(
                (size.x - width * shrink) / 2.0,
                size.y - MAP_SPACE - MAP_HEIGHT,
            ),
            DVec2::new(width * shrink, MAP_HEIGHT),
        );
        let top = frame.center().y - icon / 2.0;
        let mut x = frame.min.x + MAP_PAD * shrink;
        let mut icons = Vec::with_capacity(windows);
        let mut here: Option<DRect> = None;
        for cards in columns {
            let first = x;
            for card in cards {
                icons.push(Card {
                    window: card.window,
                    frame: DRect::new(DVec2::new(x, top), DVec2::splat(icon)),
                });
                x += icon + MAP_ITEM_GAP * shrink;
            }
            x -= MAP_ITEM_GAP * shrink;
            let middle = cards[0].frame.center().x;
            if (screen.min.x..screen.max.x).contains(&middle) {
                let beside = MAP_COLUMN_GAP * shrink / 2.0;
                let min = here.map_or(DVec2::new(first - beside, frame.min.y + 5.0), |here| {
                    here.min
                });
                let max = DVec2::new(x + beside, frame.max.y - 5.0);
                here = Some(DRect { min, max });
            }
            x += MAP_COLUMN_GAP * shrink;
        }
        Some(Self { frame, icons, here })
    }

    /// The window whose icon is nearest to `point`, if the map is there.
    fn hit(&self, point: DVec2) -> Option<WinID> {
        let away = |card: &Card| (card.frame.center().x - point.x).abs();
        self.icons
            .iter()
            .filter(|_| self.frame.contains(point))
            .min_by(|a, b| away(a).total_cmp(&away(b)))
            .map(|card| card.window)
    }
}

/// The cards of one display.
#[derive(Clone, Debug, PartialEq)]
pub struct Row {
    pub display: CGDirectDisplayID,
    /// The desktop its windows are on.
    pub space: WorkspaceId,
    pub stop: Entity,
    pub bounds: IRect,
    pub bar: Bar,
    pub columns: Vec<Vec<Card>>,
    /// The floating windows, on a shelf in the top right corner.
    pub shelf: Vec<Card>,
    /// The display itself at the strip's scale, around what it shows now.
    pub screen: DRect,
    pub map: Option<Map>,
    /// How far the columns and `screen` are moved left. `screen` is in the
    /// middle at 0.
    pub pan: f64,
}

/// A place a card can take in a row.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Slot {
    Strip { column: usize, item: usize },
    Shelf(usize),
}

impl Row {
    pub fn new(content: &Content) -> Self {
        let size = content.bounds.size().as_dvec2();
        let top = f64::from(content.area.min.y - content.bounds.min.y);
        let screen = DRect::new(size * (1.0 - SCALE) / 2.0, size * SCALE);
        let scaled = |place: IRect| {
            let min = (place.min - content.bounds.min).as_dvec2() * SCALE;
            DRect::new(screen.min + min, place.size().as_dvec2() * SCALE)
        };
        let columns = content.columns.iter().map(|windows| {
            let places = windows.iter().map(|placed| Card {
                window: placed.window,
                frame: scaled(placed.place),
            });
            column(places.collect())
        });
        let columns = columns.collect::<Vec<_>>();
        let bar = Bar::new(&content.stops, content.stop, size, (top, screen.min.y));
        let under_bar = bar.frame.max.y + SHELF_SPACE;
        let room = (screen.min.y - under_bar - 8.0).clamp(SHELF_MIN_HEIGHT, SHELF_HEIGHT);
        Self {
            display: content.display,
            space: content.space,
            stop: content.stop,
            bounds: content.bounds,
            bar,
            map: Map::new(&columns, screen, size),
            columns,
            shelf: shelf(&content.floating, size.x, (under_bar, room)),
            screen,
            pan: 0.0,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.columns.is_empty() && self.shelf.is_empty()
    }

    /// How far the row pans left and right: to where its first and its last
    /// column are in the middle.
    fn pan_ends(&self) -> (f64, f64) {
        let pan = |column: Option<&Vec<Card>>| column.map_or(0.0, |cards| self.centring(&cards[0]));
        (pan(self.columns.first()), pan(self.columns.last()))
    }

    /// The pan that puts `card` in the middle of the display.
    fn centring(&self, card: &Card) -> f64 {
        card.frame.center().x - self.screen.center().x
    }

    /// Pans the row by `delta` points, no farther than its ends.
    fn pan_by(&mut self, delta: f64) {
        let (first, last) = self.pan_ends();
        self.pan = (self.pan + delta).min(last).max(first);
    }

    /// The card nearest to the middle of the display. In a stack it is the
    /// one of `selected`, or else the top one.
    fn in_the_middle(&self, selected: Option<WinID>) -> Option<&Card> {
        let away = |cards: &[Card]| (self.centring(&cards[0]) - self.pan).abs();
        let cards = self
            .columns
            .iter()
            .min_by(|a, b| away(a).total_cmp(&away(b)))?;
        let chosen = cards.iter().find(|card| Some(card.window) == selected);
        chosen.or(cards.first())
    }

    /// Puts the card of `selected` in the middle, or the one that is nearest
    /// to it when that window is not in this strip.
    pub fn centre(&mut self, selected: WinID) {
        let mut cards = self.columns.iter().flatten();
        let card = cards.find(|card| card.window == selected);
        if let Some(card) = card.or_else(|| self.in_the_middle(None)) {
            self.pan = self.centring(card);
        }
    }

    /// Every card with the slot it is in: the strip's, then the shelf's.
    fn slots(&self) -> impl Iterator<Item = (Slot, &Card)> {
        let strip = self.columns.iter().enumerate().flat_map(|(column, cards)| {
            cards
                .iter()
                .enumerate()
                .map(move |(item, card)| (Slot::Strip { column, item }, card))
        });
        let floating = self.shelf.iter().enumerate();
        strip.chain(floating.map(|(index, card)| (Slot::Shelf(index), card)))
    }

    pub fn cards(&self) -> impl Iterator<Item = &Card> {
        self.slots().map(|(_, card)| card)
    }

    /// Where the display shows the card in `slot`, with the row's pan.
    fn shown(&self, slot: Slot, card: &Card) -> DRect {
        let pan = match slot {
            Slot::Strip { .. } => self.pan,
            Slot::Shelf(_) => 0.0,
        };
        DRect::new(card.frame.min - DVec2::new(pan, 0.0), card.frame.size())
    }

    /// The window whose card is at `point`, the shelf's cards before one of
    /// the strip below them.
    fn hit_card(&self, point: DVec2) -> Option<WinID> {
        self.slots()
            .filter(|(slot, card)| self.shown(*slot, card).contains(point))
            .last()
            .map(|(_, card)| card.window)
    }

    /// The window whose card or map icon is at `point`, using `hit_card` for
    /// presented card bounds when the screen provides them.
    fn hit_with(
        &self,
        point: DVec2,
        hit_card: impl FnOnce(CGDirectDisplayID, WorkspaceId, DVec2) -> Option<CardHit>,
    ) -> Option<WinID> {
        if let Some(window) = self.map.as_ref().and_then(|map| map.hit(point)) {
            return Some(window);
        }
        match hit_card(self.display, self.space, point) {
            Some(CardHit::Card(window)) => Some(window),
            Some(CardHit::Miss) => None,
            None => self.hit_card(point),
        }
    }

    /// The card of a group whose shown centre is nearest to `from` along
    /// the axis `along` picks.
    fn nearest(
        &self,
        from: f64,
        along: impl Fn(DVec2) -> f64,
        group: impl Fn(Slot) -> bool,
    ) -> Option<WinID> {
        self.slots()
            .filter(|(slot, _)| group(*slot))
            .map(|(slot, card)| {
                let away = (along(self.shown(slot, card).center()) - from).abs();
                (away, card.window)
            })
            .min_by(|(a, _), (b, _)| a.total_cmp(b))
            .map(|(_, window)| window)
    }

    /// The card one step in `direction` from the one in `slot`, within this
    /// row and its shelf.
    fn step(&self, slot: Slot, card: &Card, direction: &Direction) -> Option<WinID> {
        let from = self.shown(slot, card).center();
        let in_column = |wanted: usize| {
            self.nearest(
                from.y,
                |centre| centre.y,
                move |slot| matches!(slot, Slot::Strip { column, .. } if column == wanted),
            )
        };
        let on_shelf = |index: usize| self.shelf.get(index).map(|card| card.window);
        match (slot, direction) {
            (_, Direction::First) => in_column(0),
            (_, Direction::Last) => in_column(self.columns.len().checked_sub(1)?),
            (_, Direction::Nth(index)) => in_column(*index),
            (Slot::Strip { column, .. }, Direction::West) => in_column(column.checked_sub(1)?),
            (Slot::Strip { column, .. }, Direction::East) => in_column(column + 1),
            (Slot::Strip { column, item }, Direction::South) => {
                self.columns[column].get(item + 1).map(|card| card.window)
            }
            (Slot::Strip { column, item }, Direction::North) => match item.checked_sub(1) {
                Some(above) => Some(self.columns[column][above].window),
                None => self.nearest(
                    from.x,
                    |centre| centre.x,
                    |slot| matches!(slot, Slot::Shelf(_)),
                ),
            },
            (Slot::Shelf(index), Direction::West) => on_shelf(index.checked_sub(1)?),
            (Slot::Shelf(index), Direction::East) => on_shelf(index + 1),
            (Slot::Shelf(_), Direction::North) => None,
            (Slot::Shelf(_), Direction::South) => self.nearest(
                from.x,
                |centre| centre.x,
                |slot| matches!(slot, Slot::Strip { item: 0, .. }),
            ),
        }
    }

    /// The card a step toward `direction` lands on as it enters this row from
    /// a display beside it, where it left `from` in global points.
    fn enter(&self, direction: &Direction, from: DVec2) -> Option<WinID> {
        let from = from - self.bounds.min.as_dvec2();
        let on_shelf = |slot| matches!(slot, Slot::Shelf(_));
        let column = |wanted: Option<usize>| move |slot| matches!(slot, Slot::Strip { column, .. } if Some(column) == wanted);
        let last = self.columns.len().checked_sub(1);
        match direction {
            Direction::East => self
                .nearest(from.y, |centre| centre.y, column(Some(0)))
                .or_else(|| self.shelf.first().map(|card| card.window)),
            Direction::West => self
                .nearest(from.y, |centre| centre.y, column(last))
                .or_else(|| self.shelf.last().map(|card| card.window)),
            Direction::South if !self.shelf.is_empty() => {
                self.nearest(from.x, |centre| centre.x, on_shelf)
            }
            _ => self
                .nearest(from.x, |centre| centre.x, move |slot| !on_shelf(slot))
                .or_else(|| self.nearest(from.x, |centre| centre.x, on_shelf)),
        }
    }
}

/// The shelf's cards, right-aligned with their top at `top`, at most `height`
/// high. They shrink together when they would not fit the display's `width`.
fn shelf(windows: &[Placed], width: f64, (top, height): (f64, f64)) -> Vec<Card> {
    let widths = windows
        .iter()
        .map(|placed| {
            let size = placed.place.size().as_dvec2().max(DVec2::ONE);
            height * (size.x / size.y).clamp(0.6, 2.4)
        })
        .collect::<Vec<_>>();
    let gaps = gaps(windows.len(), SHELF_GAP);
    let shrink = ((width - 2.0 * MARGIN - gaps) / widths.iter().sum::<f64>()).clamp(0.1, 1.0);
    let mut x = width - MARGIN - gaps - widths.iter().sum::<f64>() * shrink;
    windows
        .iter()
        .zip(widths)
        .map(|(placed, width)| {
            let min = DVec2::new(x, top);
            let size = DVec2::new(width, height) * shrink;
            x += size.x + SHELF_GAP;
            Card {
                window: placed.window,
                frame: DRect::new(min, size),
            }
        })
        .collect()
}

/// The cards of one column, from its windows at their own places. Windows that
/// each take the column's whole height lie over each other, so their cards
/// share it evenly.
fn column(mut cards: Vec<Card>) -> Vec<Card> {
    let overlap = cards
        .windows(2)
        .any(|pair| pair[1].frame.min.y < pair[0].frame.center().y);
    if overlap {
        let top = cards.iter().map(|card| card.frame.min.y);
        let top = top.fold(f64::INFINITY, f64::min);
        let bottom = cards.iter().map(|card| card.frame.max.y);
        let bottom = bottom.fold(f64::NEG_INFINITY, f64::max);
        let height = (bottom - top) / count(cards.len());
        for (index, card) in cards.iter_mut().enumerate() {
            card.frame.min.y = top + height * count(index);
            card.frame.max.y = card.frame.min.y + height;
        }
    }
    for card in &mut cards {
        card.frame = card.frame.inset(INSET);
    }
    cards
}

/// `n` as a float. A display never has enough windows to lose any.
pub(super) fn count(n: usize) -> f64 {
    f64::from(u32::try_from(n).unwrap_or(u32::MAX))
}

pub(super) fn gaps(cards: usize, gap: f64) -> f64 {
    count(cards.saturating_sub(1)) * gap
}

/// The part of a window's picture its card shows, as shares of the picture:
/// as much as fills the card without stretching, from the top left corner.
pub fn crop(card: DVec2, window: IVec2) -> DRect {
    let window = window.as_dvec2().max(DVec2::ONE);
    let wider = (card.x / card.y) / (window.x / window.y);
    let shown = DVec2::new(wider.min(1.0), wider.recip().min(1.0));
    DRect::new(DVec2::ZERO, shown)
}

/// The rows of every display.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Rows(pub Vec<Row>);

impl Rows {
    pub fn new(contents: &[Content]) -> Self {
        Self(contents.iter().map(Row::new).collect())
    }

    pub fn contains(&self, window: WinID) -> bool {
        self.find(window).is_some()
    }

    fn find(&self, window: WinID) -> Option<(&Row, Slot, &Card)> {
        self.0.iter().find_map(|row| {
            row.slots()
                .find(|(_, card)| card.window == window)
                .map(|(slot, card)| (row, slot, card))
        })
    }

    /// The display that shows `window`.
    pub fn display_of(&self, window: WinID) -> Option<CGDirectDisplayID> {
        self.find(window).map(|(row, ..)| row.display)
    }

    /// The row of `display`.
    pub fn on(&self, display: CGDirectDisplayID) -> Option<&Row> {
        self.0.iter().find(|row| row.display == display)
    }

    /// Has every row show a card in the middle: `selected` in its own.
    pub fn centre(&mut self, selected: WinID) {
        for row in &mut self.0 {
            row.centre(selected);
        }
    }

    /// Starts every row where the row of the same stop is in `before`.
    pub fn keep_pans(&mut self, before: &Self) {
        for row in &mut self.0 {
            let same = |old: &&Row| (old.display, old.stop) == (row.display, row.stop);
            if let Some(old) = before.0.iter().find(same) {
                row.pan_by(old.pan);
            }
        }
    }

    fn at(&self, point: DVec2) -> Option<usize> {
        self.0.iter().position(|row| {
            let bounds = row.bounds;
            DRect::new(bounds.min.as_dvec2(), bounds.size().as_dvec2()).contains(point)
        })
    }

    /// The window whose card or map icon is at `point`, in global points,
    /// using `hit_card` for presented card bounds when the screen provides them.
    pub fn hit_with(
        &self,
        point: DVec2,
        hit_card: impl FnOnce(CGDirectDisplayID, WorkspaceId, DVec2) -> Option<CardHit>,
    ) -> Option<WinID> {
        let row = &self.0[self.at(point)?];
        row.hit_with(point - row.bounds.min.as_dvec2(), hit_card)
    }

    /// The window whose card or map icon is at `point`, in global points.
    #[cfg(test)]
    pub fn hit(&self, point: DVec2) -> Option<WinID> {
        self.hit_with(point, |_, _, _| None)
    }

    /// Pans the row on the display at `point` by `delta`, and returns the
    /// window whose card that brings nearest to the middle.
    pub fn pan(&mut self, point: DVec2, delta: f64, selected: Option<WinID>) -> Option<WinID> {
        let row = self.at(point)?;
        let row = &mut self.0[row];
        row.pan_by(delta);
        row.in_the_middle(selected).map(|card| card.window)
    }

    /// The card one step in `direction` from the card of `window`: in its own
    /// row, or past the row's end on the nearest display that way.
    pub fn step(&self, window: WinID, direction: &Direction) -> Option<WinID> {
        let (row, slot, card) = self.find(window)?;
        row.step(slot, card, direction).or_else(|| {
            let others = self
                .0
                .iter()
                .filter(|other| other.display != row.display && !other.is_empty())
                .map(|other| (other, other.bounds));
            let from = row.shown(slot, card).center() + row.bounds.min.as_dvec2();
            display_in_direction(direction, row.bounds, others)?.enter(direction, from)
        })
    }

    /// The card that a step in `direction` reaches from `display`, which has no
    /// card itself: on the nearest display that way.
    pub fn step_off(&self, display: CGDirectDisplayID, direction: &Direction) -> Option<WinID> {
        let row = self.on(display)?;
        let others = self.0.iter().filter(|other| !other.is_empty());
        let others = others.map(|other| (other, other.bounds));
        let from = row.bounds.center().as_dvec2();
        display_in_direction(direction, row.bounds, others)?.enter(direction, from)
    }

    /// Every window, the most useful to show first: `selected`, then the rest
    /// of its row by how close they are to it, then the other displays'.
    pub fn by_interest(&self, selected: Option<WinID>) -> Vec<WinID> {
        let mut ranked = Vec::new();
        for row in &self.0 {
            let windows = row.cards().map(|card| card.window).collect::<Vec<_>>();
            let at = windows.iter().position(|id| Some(*id) == selected);
            ranked.extend(windows.into_iter().enumerate().map(|(index, window)| {
                let away = at.map_or(usize::MAX, |at| at.abs_diff(index));
                (away, window)
            }));
        }
        ranked.sort_by_key(|(away, _)| *away);
        ranked.into_iter().map(|(_, window)| window).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const DISPLAY: IRect = IRect {
        min: IVec2::ZERO,
        max: IVec2::new(1440, 900),
    };

    fn content(columns: Vec<Vec<(WinID, IRect)>>, floating: Vec<(WinID, IRect)>) -> Content {
        let placed = |(window, place)| Placed {
            window,
            pid: 1,
            place,
        };
        let columns = columns
            .into_iter()
            .map(|windows| windows.into_iter().map(placed).collect())
            .collect();
        let floating = floating.into_iter().map(placed).collect();
        Content {
            display: 1,
            space: 1,
            stop: Entity::PLACEHOLDER,
            stops: Vec::new(),
            bounds: DISPLAY,
            area: IRect::new(0, 30, 1440, 830),
            columns,
            floating,
        }
    }

    /// Columns of one window each, side by side from the left edge of the
    /// display.
    fn singles(ids: std::ops::Range<WinID>, width: i32) -> Vec<Vec<(WinID, IRect)>> {
        ids.zip((0..).step_by(usize::try_from(width).unwrap()))
            .map(|(id, x)| vec![(id, IRect::new(x, 30, x + width, 830))])
            .collect()
    }

    fn floats(ids: std::ops::Range<WinID>) -> Vec<(WinID, IRect)> {
        ids.map(|id| (id, IRect::new(100, 100, 500, 400))).collect()
    }

    /// The same on a display to the right of the first.
    fn on_the_right(mut content: Content) -> Content {
        let by = IVec2::new(1440, 0);
        let moved = |rect: IRect| IRect::from_corners(rect.min + by, rect.max + by);
        content.display = 2;
        content.bounds = moved(content.bounds);
        content.area = moved(content.area);
        for placed in content.columns.iter_mut().flatten() {
            placed.place = moved(placed.place);
        }
        content
    }

    fn cards(row: &Row) -> Vec<Card> {
        row.cards().copied().collect()
    }

    fn near(a: f64, b: f64) -> bool {
        (a - b).abs() < 0.001
    }

    #[test]
    fn cards_sit_in_the_screen_as_the_windows_sit_on_the_display() {
        let row = Row::new(&content(singles(1..5, 720), vec![]));
        let screen = row.screen;
        assert!(near(screen.center().x, 720.0) && near(screen.center().y, 450.0));
        assert!(near(screen.size().x, 1440.0 * SCALE));
        let all = cards(&row);
        assert!(near(all[0].frame.min.x, screen.min.x + INSET));
        assert!(near(all[1].frame.max.x, screen.max.x - INSET));
        assert!(near(
            all[0].frame.min.y,
            screen.min.y + 30.0 * SCALE + INSET
        ));
        assert!(
            near(all[2].frame.min.x, screen.max.x + INSET),
            "off the display"
        );
        assert!(row.pan.abs() < f64::EPSILON);
    }

    #[test]
    fn a_row_pans_until_its_first_or_last_card_is_in_the_middle() {
        let mut windows = singles(1..21, 720);
        for (_, place) in windows.iter_mut().flatten() {
            place.min.x -= 3600;
            place.max.x -= 3600;
        }
        let mut row = Row::new(&content(windows, vec![]));
        let all = cards(&row);
        row.pan_by(1e9);
        assert!(near(all[19].frame.center().x - row.pan, 720.0));
        row.pan_by(-1e9);
        assert!(near(all[0].frame.center().x - row.pan, 720.0));
    }

    /// Also in a strip that fits the display, so the card that a swipe down
    /// picks is always at the same place.
    #[test]
    fn the_selected_card_is_in_the_middle() {
        let mut rows = Rows::new(&[content(singles(1..4, 480), floats(50..51))]);
        for (column, window) in (1..4).enumerate() {
            rows.centre(window);
            let row = &rows.0[0];
            let card = row.columns[column][0].frame;
            assert!(near(card.center().x - row.pan, 720.0));
        }
        // One on the shelf leaves the row where it is.
        let before = rows.0[0].pan;
        rows.centre(50);
        assert!(near(rows.0[0].pan, before));
    }

    #[test]
    fn a_pan_names_the_card_it_brings_to_the_middle() {
        let mut columns = singles(1..4, 480);
        columns[1] = vec![
            (2, IRect::new(480, 30, 960, 430)),
            (20, IRect::new(480, 430, 960, 830)),
        ];
        let mut rows = Rows::new(&[content(columns, vec![])]);
        let (point, step) = (DVec2::new(10.0, 10.0), 480.0 * SCALE);
        rows.centre(1);
        assert_eq!(rows.pan(point, 0.4 * step, Some(1)), Some(1));
        assert_eq!(rows.pan(point, 0.2 * step, Some(1)), Some(2));
        assert_eq!(rows.pan(point, 0.1 * step, Some(20)), Some(20));
        assert_eq!(rows.pan(point, 1e9, Some(20)), Some(3));
        assert_eq!(rows.pan(DVec2::new(-9.0, 0.0), 1.0, Some(3)), None);
    }

    #[test]
    fn a_stack_shares_its_height_as_the_windows_do() {
        let split = vec![
            (1, IRect::new(0, 30, 720, 630)),
            (2, IRect::new(0, 630, 720, 830)),
        ];
        let all = cards(&Row::new(&content(vec![split], vec![])));
        assert!(near(all[0].frame.size().y, 600.0 * SCALE - 2.0 * INSET));
        assert!(near(all[1].frame.size().y, 200.0 * SCALE - 2.0 * INSET));

        let whole = IRect::new(0, 30, 720, 830);
        let all = cards(&Row::new(&content(
            vec![vec![(1, whole), (2, whole)]],
            vec![],
        )));
        assert!(near(all[0].frame.size().y, all[1].frame.size().y));
        assert!(near(all[1].frame.min.y - all[0].frame.max.y, 2.0 * INSET));
        assert!(near(
            all[1].frame.max.y - all[0].frame.min.y,
            800.0 * SCALE - 2.0 * INSET
        ));
    }

    #[test]
    fn the_shelf_stays_clear_of_the_row() {
        let row = Row::new(&content(singles(1..3, 720), floats(50..70)));
        let lowest = row.shelf.iter().map(|card| card.frame.max.y);
        assert!(lowest.fold(0.0, f64::max) <= row.columns[0][0].frame.min.y);
        assert!(row.shelf[0].frame.min.x >= MARGIN - 0.001);
        assert!(row.shelf[19].frame.max.x <= 1440.0 - MARGIN + 0.001);
    }

    #[test]
    fn the_map_shows_the_whole_strip_and_marks_what_is_on_the_display() {
        let mut columns = singles(1..12, 720);
        columns[1].push((20, IRect::new(720, 430, 1440, 830)));
        columns[1][0].1.max.y = 430;
        let mut rows = Rows::new(&[content(columns, floats(90..91))]);
        let map = rows.0[0].map.clone().unwrap();
        let ids = map.icons.iter().map(|icon| icon.window).collect::<Vec<_>>();
        assert_eq!(ids, vec![1, 2, 20, 3, 4, 5, 6, 7, 8, 9, 10, 11]);
        let here = map.here.unwrap();
        let inside = |icon: &&Card| here.contains(icon.frame.center());
        assert_eq!(map.icons.iter().filter(inside).count(), 3);
        assert!(near(map.frame.center().x, 720.0));
        assert!(map.frame.min.y > rows.0[0].screen.max.y);

        _ = rows.pan(DVec2::new(10.0, 10.0), 900.0, None);
        for icon in &map.icons {
            assert_eq!(rows.hit(icon.frame.center()), Some(icon.window));
        }
    }

    #[test]
    fn a_long_map_shrinks_to_the_display_and_one_window_has_none() {
        let map = Row::new(&content(singles(1..81, 720), vec![])).map.unwrap();
        assert!(near(map.frame.min.x, MARGIN));
        assert!(map.icons[79].frame.max.x < map.frame.max.x);
        let mut pairs = map.icons.windows(2);
        assert!(pairs.all(|pair| pair[0].frame.max.x < pair[1].frame.min.x));
        assert_eq!(Row::new(&content(singles(1..2, 720), vec![])).map, None);
    }

    #[test]
    fn steps_walk_the_strip_the_stack_and_the_shelf() {
        let mut columns = singles(1..4, 480);
        columns[1] = vec![
            (2, IRect::new(480, 30, 960, 430)),
            (20, IRect::new(480, 430, 960, 830)),
        ];
        let rows = Rows::new(&[content(columns, floats(90..92))]);
        let step = |from, direction| rows.step(from, &direction);
        assert_eq!(step(1, Direction::West), None);
        assert_eq!(step(1, Direction::East), Some(2));
        assert_eq!(step(2, Direction::South), Some(20));
        assert_eq!(step(20, Direction::South), None);
        assert_eq!(step(20, Direction::North), Some(2));
        assert_eq!(step(20, Direction::East), Some(3));
        assert_eq!(step(3, Direction::North), Some(90));
        assert_eq!(step(90, Direction::East), Some(91));
        assert_eq!(step(91, Direction::East), None);
        assert_eq!(step(91, Direction::South), Some(3));
        assert_eq!(step(91, Direction::First), Some(1));
        assert_eq!(step(1, Direction::Last), Some(3));
        assert_eq!(step(1, Direction::Nth(9)), None);
    }

    #[test]
    fn steps_cross_to_the_display_on_that_side() {
        let right = on_the_right(content(singles(11..14, 480), vec![]));
        let rows = Rows::new(&[content(singles(1..4, 480), vec![]), right]);
        assert_eq!(rows.step(3, &Direction::East), Some(11));
        assert_eq!(rows.step(11, &Direction::West), Some(3));
        assert_eq!(rows.step(1, &Direction::West), None);
        assert_eq!(rows.step(1, &Direction::South), None);
    }

    #[test]
    fn a_click_finds_the_card_where_the_pan_shows_it() {
        let mut rows = Rows::new(&[on_the_right(content(singles(1..21, 720), vec![]))]);
        let point = DVec2::new(1440.0 + 720.0, 450.0);
        rows.centre(1);
        assert_eq!(rows.hit(point), Some(1));
        _ = rows.pan(DVec2::new(2000.0, 450.0), 720.0 * SCALE, None);
        assert_eq!(rows.hit(point), Some(2));
        assert_eq!(rows.hit(DVec2::new(2000.0, 5.0)), None);
        assert_eq!(rows.hit(DVec2::new(100.0, 450.0)), None);
    }

    #[test]
    fn the_selected_window_and_its_neighbours_come_first() {
        let mut other = content(singles(30..32, 480), vec![]);
        other.display = 2;
        let rows = Rows::new(&[other, content(singles(1..8, 480), vec![])]);
        let first = rows.by_interest(Some(4));
        assert_eq!(first[0], 4);
        let mut near = first[1..3].to_vec();
        near.sort_unstable();
        assert_eq!(near, vec![3, 5]);
        assert_eq!(first.len(), 9);
        assert!(first[7..].iter().all(|id| *id >= 30));
    }

    #[test]
    fn a_picture_is_cropped_to_fill_its_card_from_the_top_left() {
        let whole = crop(DVec2::new(300.0, 200.0), IVec2::new(600, 400));
        assert!((whole.max - DVec2::ONE).length() < 0.001);
        let short = crop(DVec2::new(300.0, 100.0), IVec2::new(600, 400));
        assert!((short.max - DVec2::new(1.0, 0.5)).length() < 0.001);
        let narrow = crop(DVec2::new(150.0, 200.0), IVec2::new(600, 400));
        assert!((narrow.max - DVec2::new(0.5, 1.0)).length() < 0.001);
    }
}
