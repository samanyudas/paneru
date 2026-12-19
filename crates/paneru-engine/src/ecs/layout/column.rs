use bevy::ecs::entity::Entity;
use bevy::math::IRect;
use serde::{Deserialize, Serialize};

#[cfg(test)]
use super::ClosureWidthSource;
use super::{ColumnWidthSource, LayoutStrip, clamp_column_base_width, column_width};
use crate::ecs::WidthAnchor;
#[cfg(test)]
use crate::ecs::WidthLimits;
use crate::util::round_px;

/// Represents an item within a stack, which can either be a single window or a group of tabs.
#[derive(Clone, Debug, PartialEq)]
pub enum StackItem {
    /// A single window within the stack.
    Single(Entity),
    /// A group of tabs within the stack.
    Tabs(Vec<Entity>),
}

impl StackItem {
    /// Returns the top window entity in the item.
    pub fn top(&self) -> Option<Entity> {
        match self {
            StackItem::Single(id) => Some(*id),
            StackItem::Tabs(tabs) => tabs.first().copied(),
        }
    }

    /// Returns true if the item contains the specified entity.
    pub fn contains(&self, entity: Entity) -> bool {
        match self {
            StackItem::Single(id) => *id == entity,
            StackItem::Tabs(tabs) => tabs.contains(&entity),
        }
    }

    /// Returns an iterator over all window entities in this stack item.
    pub fn window_iter(&self) -> StackItemIter<'_> {
        match self {
            StackItem::Single(entity) => StackItemIter::Single(std::iter::once(*entity)),
            StackItem::Tabs(tabs) => StackItemIter::Tabs(tabs.iter().copied()),
        }
    }

    /// The column this item forms on its own.
    pub(super) fn into_column(self) -> Column {
        match self {
            StackItem::Single(id) => Column::Single(id),
            StackItem::Tabs(tabs) => Column::Tabs(tabs),
        }
    }
}

pub enum StackItemIter<'a> {
    Single(std::iter::Once<Entity>),
    Tabs(std::iter::Copied<std::slice::Iter<'a, Entity>>),
}

impl Iterator for StackItemIter<'_> {
    type Item = Entity;

    fn next(&mut self) -> Option<Self::Item> {
        match self {
            StackItemIter::Single(iter) => iter.next(),
            StackItemIter::Tabs(iter) => iter.next(),
        }
    }
}

impl DoubleEndedIterator for StackItemIter<'_> {
    fn next_back(&mut self) -> Option<Self::Item> {
        match self {
            StackItemIter::Single(iter) => iter.next_back(),
            StackItemIter::Tabs(iter) => iter.next_back(),
        }
    }
}

/// A length as a share of the same length of the strip viewport, so it
/// carries over to a viewport of another size.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct ViewportShare(pub(super) f64);

impl ViewportShare {
    #[must_use]
    pub fn of(length: i32, viewport: i32) -> Self {
        Self(f64::from(length) / f64::from(viewport.max(1)))
    }

    #[must_use]
    pub fn of_viewport(self, viewport: i32) -> i32 {
        round_px(self.0 * f64::from(viewport))
    }
}

/// Where a column stood in the viewport: flush against one of its edges, or
/// around a point.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub enum ViewportAnchor {
    Left,
    Right,
    /// The column's centre, as a share of the viewport width from its left.
    Center(ViewportShare),
}

impl ViewportAnchor {
    /// The anchor of a column at `frame` in `viewport`, with whether it is
    /// the strip's `first` and `last` column. The same rule a width change
    /// keeps a column by.
    pub(crate) fn of(
        frame: IRect,
        viewport: IRect,
        first: bool,
        last: bool,
        auto_center: bool,
    ) -> Self {
        if !auto_center && first && frame.min.x == viewport.min.x {
            Self::Left
        } else if !auto_center && last && frame.max.x == viewport.max.x {
            Self::Right
        } else {
            Self::Center(ViewportShare::of(
                frame.center().x - viewport.min.x,
                viewport.width(),
            ))
        }
    }

    pub(crate) fn in_viewport(self, viewport: IRect) -> WidthAnchor {
        match self {
            Self::Left => WidthAnchor::Left,
            Self::Right => WidthAnchor::Right,
            Self::Center(share) => {
                WidthAnchor::Center(viewport.min.x + share.of_viewport(viewport.width()))
            }
        }
    }
}

/// A maximized window's size and place just before it was maximized.
#[derive(Clone, Debug, PartialEq)]
pub struct Before {
    pub(super) width: ViewportShare,
    pub(super) height: ViewportShare,
    pub(super) anchor: ViewportAnchor,
    pub(super) home: Option<StackHome>,
}

impl Before {
    pub(crate) fn new(width: ViewportShare, height: ViewportShare, anchor: ViewportAnchor) -> Self {
        Self {
            width,
            height,
            anchor,
            home: None,
        }
    }

    pub(crate) fn width(&self) -> ViewportShare {
        self.width
    }

    pub(crate) fn height(&self) -> ViewportShare {
        self.height
    }

    pub(crate) fn anchor(&self) -> ViewportAnchor {
        self.anchor
    }

    /// The windows that stayed in the stack the window left, top to bottom,
    /// and its place among them.
    pub(crate) fn stack_home(&self) -> Option<(&[Entity], usize)> {
        self.home
            .as_ref()
            .map(|home| (home.mates.as_slice(), home.slot))
    }

    /// The same, returning to its place `slot` among stack `mates`. Without
    /// a mate it returns to a column of its own.
    pub(crate) fn with_stack_home(mut self, mates: Vec<Entity>, slot: usize) -> Self {
        self.home = StackHome::new(mates, slot);
        self
    }
}

/// Where a window goes when it is restored.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RestoreTo {
    /// Back to its place in the stack it left, when one of the windows that
    /// stayed there is in a column with fewer than `limit` items. Otherwise
    /// where it stands.
    Home { limit: usize },
    /// Where it stands, a column of its own. An action that moves the window
    /// on, such as a stack command or a drop, decides where it goes from
    /// the layout the user sees.
    Here,
    /// Where it stands, as `Here`, but at its earlier height too: the window
    /// leaves the layout to float, so no column sets its height.
    Float,
}

/// The stack a maximized window left: the windows that stayed in it, top to
/// bottom, and the window's place among them.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct StackHome {
    pub(super) mates: Vec<Entity>,
    pub(super) slot: usize,
}

impl StackHome {
    /// `None` without a mate: a stack of one is not a stack to go back to.
    pub(super) fn new(mates: Vec<Entity>, slot: usize) -> Option<Self> {
        (!mates.is_empty()).then_some(Self { mates, slot })
    }
}

/// A maximized window, or native tab group. The layout gives it the whole
/// strip viewport, and nothing can join it. Only [`LayoutStrip`] builds one,
/// so it always has a [`Before`] to restore.
#[derive(Clone, Debug, PartialEq)]
pub struct MaximizedColumn {
    pub(super) item: StackItem,
    pub(super) before: Before,
}

impl MaximizedColumn {
    pub(crate) fn before(&self) -> &Before {
        &self.before
    }
}

/// The size a restored window takes, as shares of the strip viewport: its
/// earlier width, and its earlier height when it went back into its stack
/// or is to float. `anchor` is where its column stood before it was maximized.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Restored {
    pub width: ViewportShare,
    pub height: Option<ViewportShare>,
    pub anchor: ViewportAnchor,
}

/// Represents a single panel within a `LayoutStrip`, which can either hold a single window, a stack of items, or a group of tabs.
#[derive(Clone, Debug, PartialEq)]
pub enum Column {
    /// A panel containing a single window, identified by its `Entity`.
    Single(Entity),
    /// A panel containing a stack of items (windows or tabs), ordered from top to bottom.
    Stack(Vec<StackItem>),
    /// A panel containing a group of native tabs.
    Tabs(Vec<Entity>),
    Fullscreen(Entity),
    Maximized(MaximizedColumn),
}

impl Column {
    /// Returns the top window entity in the panel.
    /// For a `Single` panel, it's the contained window.
    /// For a `Stack` or `Tabs`, it's the first window in the vector.
    pub fn top(&self) -> Option<Entity> {
        match self {
            Column::Single(id) | Column::Fullscreen(id) => Some(*id),
            Column::Stack(stack) => stack.first().and_then(StackItem::top),
            Column::Tabs(tabs) => tabs.first().copied(),
            Column::Maximized(maximized) => maximized.item.top(),
        }
    }

    /// Returns an iterator over all window entities in this column
    pub fn window_iter(&self) -> ColumnWindowIter<'_> {
        match self {
            Column::Single(entity) | Column::Fullscreen(entity) => {
                ColumnWindowIter::Single(std::iter::once(*entity))
            }
            Column::Tabs(tabs) => ColumnWindowIter::Tabs(tabs.iter().copied()),
            Column::Stack(items) => {
                ColumnWindowIter::Stack(items.iter().flat_map(StackItem::window_iter))
            }
            Column::Maximized(maximized) => {
                ColumnWindowIter::Maximized(maximized.item.window_iter())
            }
        }
    }

    /// The widest current member frame width across this column's windows
    /// (used when reading settled columns, widening siblings, and checking
    /// width settlement).
    pub fn width<W>(&self, get_window_frame: &W) -> Option<i32>
    where
        W: Fn(Entity) -> Option<IRect>,
    {
        self.window_iter()
            .filter_map(get_window_frame)
            .map(|frame| frame.width())
            .max()
    }

    /// The horizontal width `self` occupies when laid out with `sizing`:
    /// `viewport_width` for a maximized column, otherwise the widest rendered
    /// member after clamping non-oversized, non-fullscreen columns to
    /// `viewport_width` (when `viewport_width > 0`), applying [`column_width`],
    /// and per-member maximum width caps. Returns `None` when no top member
    /// has a frame.
    pub(crate) fn effective_width_with(
        &self,
        viewport_width: i32,
        sizing: &impl ColumnWidthSource,
    ) -> Option<i32> {
        match self {
            Column::Maximized(_) => Some(viewport_width),
            Column::Single(entity) | Column::Fullscreen(entity) => {
                let width = sizing.window_frame(*entity)?.width();
                let limits = sizing.width_limits(*entity);
                let cap = if matches!(self, Column::Fullscreen(_)) {
                    0
                } else {
                    viewport_width
                };
                let base = clamp_column_base_width(width, cap, sizing.allow_oversized(*entity));
                let col_w = base.max(limits.min.unwrap_or(0));
                Some(limits.max.map_or(col_w, |max| max.min(col_w)))
            }
            Column::Tabs(tabs) => {
                let top = *tabs.first()?;
                let width = sizing.window_frame(top)?.width();
                let oversized = tabs.iter().any(|entity| sizing.allow_oversized(*entity));
                let base = clamp_column_base_width(width, viewport_width, oversized);
                let col_w = tabs
                    .iter()
                    .filter_map(|entity| sizing.width_limits(*entity).min)
                    .fold(base, i32::max);
                Some(
                    sizing
                        .width_limits(top)
                        .max
                        .map_or(col_w, |max| max.min(col_w)),
                )
            }
            Column::Stack(items) => {
                let col_w = column_width(items, viewport_width, sizing)?;
                items
                    .iter()
                    .filter_map(StackItem::top)
                    .filter(|entity| sizing.window_frame(*entity).is_some())
                    .map(|entity| {
                        sizing
                            .width_limits(entity)
                            .max
                            .map_or(col_w, |max| max.min(col_w))
                    })
                    .max()
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn effective_width<W, L, O>(
        &self,
        viewport_width: i32,
        get_window_frame: &W,
        get_width_limits: &L,
        allow_oversized: &O,
    ) -> Option<i32>
    where
        W: Fn(Entity) -> Option<IRect>,
        L: Fn(Entity) -> WidthLimits,
        O: Fn(Entity) -> bool,
    {
        self.effective_width_with(
            viewport_width,
            &ClosureWidthSource {
                frame: get_window_frame,
                limits: get_width_limits,
                oversized: allow_oversized,
            },
        )
    }

    /// Returns the entity at the given index, or the last entity if the index exceeds the size.
    pub fn at_or_last(&self, index: usize) -> Option<Entity> {
        match self {
            Column::Single(id) | Column::Fullscreen(id) => Some(*id),
            Column::Stack(stack) => stack
                .get(index)
                .or_else(|| stack.last())
                .and_then(StackItem::top),
            Column::Tabs(tabs) => tabs.first().copied(),
            Column::Maximized(maximized) => maximized.item.top(),
        }
    }

    /// Returns the position of an entity within this column (0 for Single/Tabs, index for Stack).
    pub fn position_of(&self, entity: Entity) -> Option<usize> {
        match self {
            Column::Single(id) | Column::Fullscreen(id) => (*id == entity).then_some(0),
            Column::Stack(stack) => stack.iter().position(|item| item.contains(entity)),
            Column::Tabs(tabs) => tabs.contains(&entity).then_some(0),
            Column::Maximized(maximized) => maximized.item.contains(entity).then_some(0),
        }
    }

    /// The stack items this column holds, or `None` for a fullscreen or
    /// maximized column, which nothing can join.
    pub(super) fn stack_items(&self) -> Option<Vec<StackItem>> {
        match self {
            Column::Single(id) => Some(vec![StackItem::Single(*id)]),
            Column::Tabs(tabs) => Some(vec![StackItem::Tabs(tabs.clone())]),
            Column::Stack(items) => Some(items.clone()),
            Column::Fullscreen(_) | Column::Maximized(_) => None,
        }
    }

    /// Moves the specified entity to the front of stack-local ordering.
    /// Native tab ordering is stable; the focused tab is tracked by `FocusedMarker`.
    /// Returns whether the column changed, so a caller can leave change
    /// detection alone when `entity` was already in front.
    pub fn move_to_front(&mut self, entity: Entity) -> bool {
        let tabs = match self {
            Column::Stack(stack) => match stack.iter_mut().find(|item| item.contains(entity)) {
                Some(StackItem::Tabs(tabs)) => tabs,
                _ => return false,
            },
            Column::Tabs(tabs)
            | Column::Maximized(MaximizedColumn {
                item: StackItem::Tabs(tabs),
                ..
            }) => tabs,
            Column::Single(_) | Column::Fullscreen(_) | Column::Maximized(_) => return false,
        };
        match tabs.iter().position(|&e| e == entity) {
            Some(pos) if pos > 0 => {
                tabs.swap(0, pos);
                true
            }
            _ => false,
        }
    }
}

pub enum ColumnWindowIter<'a> {
    Single(std::iter::Once<Entity>),
    Tabs(std::iter::Copied<std::slice::Iter<'a, Entity>>),
    Stack(
        std::iter::FlatMap<
            std::slice::Iter<'a, StackItem>,
            StackItemIter<'a>,
            fn(&'a StackItem) -> StackItemIter<'a>,
        >,
    ),
    Maximized(StackItemIter<'a>),
}

impl Iterator for ColumnWindowIter<'_> {
    type Item = Entity;

    fn next(&mut self) -> Option<Self::Item> {
        match self {
            Self::Single(iter) => iter.next(),
            Self::Tabs(iter) => iter.next(),
            Self::Stack(iter) => iter.next(),
            Self::Maximized(iter) => iter.next(),
        }
    }
}

/// A column taken whole out of one strip by [`LayoutStrip::take_column`], or
/// copied by [`LayoutStrip::copy_column`], to go into another with
/// [`LayoutStrip::insert_column`]. It keeps its stack order, native tabs,
/// maximized state, and tabbed display.
#[derive(Clone, Debug, PartialEq)]
pub struct DetachedColumn {
    pub(super) column: Column,
    pub(super) tabbed: bool,
}

impl DetachedColumn {
    /// Every window of the column, top to bottom.
    pub(crate) fn windows(&self) -> Vec<Entity> {
        self.column.window_iter().collect()
    }

    /// The top window, whose frame stands for the column's width.
    pub(crate) fn top(&self) -> Option<Entity> {
        self.column.top()
    }

    /// The column with only the windows `keep` accepts, collapsed as
    /// [`LayoutStrip::remove`] collapses a column that loses those windows.
    /// `None` when no window is kept.
    pub(crate) fn retain(self, keep: impl Fn(Entity) -> bool) -> Option<Self> {
        let dropped = self
            .column
            .window_iter()
            .filter(|window| !keep(*window))
            .collect::<Vec<_>>();
        let mut strip = LayoutStrip::default();
        strip.insert_column(0, self);
        for window in dropped {
            strip.remove(window);
        }
        strip.take_column(0)
    }
}
