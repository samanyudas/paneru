use std::collections::VecDeque;

use bevy::ecs::component::Component;
use bevy::ecs::entity::{Entity, EntityHashSet};
use bevy::ecs::query::With;
use bevy::ecs::system::{Query, SystemParam};
use bevy::math::IRect;
use stdext::function_name;
use tracing::{Level, instrument};

use crate::config::{Config, StackLimit};
use crate::ecs::params::Windows;
use crate::ecs::{OversizedWidth, WidthLimits};
use crate::errors::{Error, Result};
use crate::manager::Size;
use crate::platform::WorkspaceId;
use crate::types::commands::Side;

mod column;
mod placement;
#[cfg(test)]
mod tests;

pub(crate) use self::column::Restored;
use self::column::StackHome;
pub use self::column::{
    Before, Column, ColumnWindowIter, DetachedColumn, MaximizedColumn, RestoreTo, StackItem,
    StackItemIter, ViewportAnchor, ViewportShare,
};
pub use self::placement::{
    DisplayFootprint, LayoutEventsPlugin, PARKED_STRIP_SLIVER, lies_mostly_elsewhere,
};
pub(crate) use self::placement::{
    DisplayViewports, RemovableStrips, anchored_origin, clamp_origin_to_viewport,
    ensure_visible_in_strip, is_mostly_visible, origin_exposing, position_layout_strips,
    shift_origin_after_left_removal, strip_content_range, strip_signature,
};
pub(super) use self::placement::{
    ExposeFocusedSurvivorAfterRemoval, layout_strip_changed, reshuffle_layout_strip,
};

/// Read-only width-sizing inputs for measuring columns in a [`LayoutStrip`].
pub trait ColumnWidthSource {
    fn window_frame(&self, entity: Entity) -> Option<IRect>;

    fn width_limits(&self, _entity: Entity) -> WidthLimits {
        WidthLimits::default()
    }

    fn allow_oversized(&self, _entity: Entity) -> bool {
        false
    }
}

/// Read-only layout-sizing inputs for laying out all windows in a [`LayoutStrip`].
pub trait StripSizingSource: ColumnWidthSource {
    fn minimum_height(&self, _entity: Entity) -> Option<i32> {
        None
    }

    fn maximum_height(&self, _entity: Entity) -> Option<i32> {
        None
    }

    fn top_bar_height(&self, _entity: Entity) -> i32 {
        FALLBACK_TOP_BAR_HEIGHT
    }
}

/// Read-only window geometry and width-constraint queries for [`LayoutStrip`]
/// sizing calculations.
#[derive(SystemParam)]
pub struct ColumnSizing<'w, 's> {
    pub windows: Windows<'w, 's>,
    width_limits: Query<'w, 's, &'static WidthLimits>,
    oversized: Query<'w, 's, (), With<OversizedWidth>>,
}

impl ColumnSizing<'_, '_> {
    pub fn width_limits(&self, entity: Entity) -> WidthLimits {
        self.width_limits.get(entity).copied().unwrap_or_default()
    }

    pub fn allows_oversized(&self, entity: Entity) -> bool {
        self.oversized.contains(entity)
    }
}

impl ColumnWidthSource for ColumnSizing<'_, '_> {
    fn window_frame(&self, entity: Entity) -> Option<IRect> {
        self.windows.moving_frame(entity)
    }

    fn width_limits(&self, entity: Entity) -> WidthLimits {
        self.width_limits(entity)
    }

    fn allow_oversized(&self, entity: Entity) -> bool {
        self.allows_oversized(entity)
    }
}

#[cfg(test)]
struct ClosureWidthSource<'a, W, L, O> {
    frame: &'a W,
    limits: L,
    oversized: O,
}

#[cfg(test)]
impl<W, L, O> ColumnWidthSource for ClosureWidthSource<'_, W, L, O>
where
    W: Fn(Entity) -> Option<IRect>,
    L: Fn(Entity) -> WidthLimits,
    O: Fn(Entity) -> bool,
{
    fn window_frame(&self, entity: Entity) -> Option<IRect> {
        (self.frame)(entity)
    }

    fn width_limits(&self, entity: Entity) -> WidthLimits {
        (self.limits)(entity)
    }

    fn allow_oversized(&self, entity: Entity) -> bool {
        (self.oversized)(entity)
    }
}

#[cfg(any(test, feature = "test-support"))]
struct ClosureStripSizing<'a, W, M, X, T, L, O> {
    frame: &'a W,
    min_h: &'a M,
    max_h: &'a X,
    top_bar: &'a T,
    limits: &'a L,
    oversized: &'a O,
}

#[cfg(any(test, feature = "test-support"))]
impl<W, M, X, T, L, O> ColumnWidthSource for ClosureStripSizing<'_, W, M, X, T, L, O>
where
    W: Fn(Entity) -> Option<IRect>,
    L: Fn(Entity) -> WidthLimits,
    O: Fn(Entity) -> bool,
{
    fn window_frame(&self, entity: Entity) -> Option<IRect> {
        (self.frame)(entity)
    }

    fn width_limits(&self, entity: Entity) -> WidthLimits {
        (self.limits)(entity)
    }

    fn allow_oversized(&self, entity: Entity) -> bool {
        (self.oversized)(entity)
    }
}

#[cfg(any(test, feature = "test-support"))]
impl<W, M, X, T, L, O> StripSizingSource for ClosureStripSizing<'_, W, M, X, T, L, O>
where
    W: Fn(Entity) -> Option<IRect>,
    M: Fn(Entity) -> Option<i32>,
    X: Fn(Entity) -> Option<i32>,
    T: Fn(Entity) -> i32,
    L: Fn(Entity) -> WidthLimits,
    O: Fn(Entity) -> bool,
{
    fn minimum_height(&self, entity: Entity) -> Option<i32> {
        (self.min_h)(entity)
    }

    fn maximum_height(&self, entity: Entity) -> Option<i32> {
        (self.max_h)(entity)
    }

    fn top_bar_height(&self, entity: Entity) -> i32 {
        (self.top_bar)(entity)
    }
}

/// The floor every window in a column is packed against. Heights that would
/// starve a sibling below it make [`binpack_heights`] fall back to averaging.
pub(crate) const MIN_WINDOW_HEIGHT: i32 = 200;

/// The top bar kept visible for a window whose top bar Accessibility cannot
/// measure, in points.
pub const FALLBACK_TOP_BAR_HEIGHT: i32 = 52;

/// How many windows a stack may hold in a column `column_height` tall: the
/// configured limit, capped at how many fit at [`MIN_WINDOW_HEIGHT`], and
/// never below one.
#[must_use]
pub fn effective_stack_limit(config: &Config, column_height: i32) -> usize {
    let fit = usize::try_from(column_height / MIN_WINDOW_HEIGHT)
        .unwrap_or(0)
        .max(1);
    match config.stack_limit() {
        StackLimit::Count(count) => count.get().min(fit),
        StackLimit::Fit => fit,
    }
}

/// `LayoutStrip` manages a horizontal strip of `Panel`s, where each panel can contain a single window or a stack of windows.
/// It provides methods for manipulating the arrangement and access to windows within the pane.
#[derive(Clone, Component, Debug, Default)]
pub struct LayoutStrip {
    id: WorkspaceId,
    pub virtual_index: u32,
    pub(super) columns: VecDeque<Column>,
    /// Entities belonging to a `Column::Stack` currently displayed as tabs (one visible, sharing
    /// the full column rect) instead of split heights. Membership, not a `Column` variant — a Stack
    /// is "tabbed" iff any of its member entities is in this set; the invariant that either all or
    /// none of one Stack's members are present is maintained by `toggle_tabbed_display`, by
    /// `stack`, and by the cleanup in `detach_item`/`collapse_stack`. This is deliberately
    /// independent of `Column::Tabs`/`StackItem::Tabs` (native-OS-tab detection, see
    /// `tabbed`/`tab_group` below) and of `LayoutStrip::tabbed()`, which callers like
    /// `apply_window_positions`/`give_away_focus` already key off for that unrelated feature.
    tabbed_stacks: EntityHashSet,
    /// Windows whose column splits its height evenly at the next layout,
    /// because a stack item joined or left that column.
    even_splits: EntityHashSet,
}

impl LayoutStrip {
    pub fn new(id: WorkspaceId, virtual_index: u32) -> Self {
        Self {
            id,
            virtual_index,
            columns: VecDeque::new(),
            tabbed_stacks: EntityHashSet::default(),
            even_splits: EntityHashSet::default(),
        }
    }

    pub fn fullscreen(id: WorkspaceId, entity: Entity) -> Self {
        let mut columns = VecDeque::new();
        columns.push_back(Column::Fullscreen(entity));
        Self {
            id,
            virtual_index: 0,
            columns,
            tabbed_stacks: EntityHashSet::default(),
            even_splits: EntityHashSet::default(),
        }
    }

    /// Finds the index of a window within the pane.
    /// If the window is part of a stack, it returns the index of the panel containing the stack.
    ///
    /// # Arguments
    ///
    /// * `entity` - Entity of the window to find.
    ///
    /// # Returns
    ///
    /// `Ok(usize)` with the index if found, otherwise `Err(Error)`.
    pub fn index_of(&self, entity: Entity) -> Result<usize> {
        self.columns
            .iter()
            .position(|column| column.position_of(entity).is_some())
            .ok_or(Error::NotFound(format!(
                "{}: can not find window {entity} in the current pane.",
                function_name!()
            )))
    }

    /// Returns `true` if the strip contains the given entity.
    pub fn contains(&self, entity: Entity) -> bool {
        self.columns
            .iter()
            .any(|column| column.position_of(entity).is_some())
    }

    /// Returns whether `self` and `other` have the exact same column arrangement
    /// and tabbed-stack membership (ignoring transient `even_splits` flags).
    pub(crate) fn same_arrangement(&self, other: &Self) -> bool {
        self.columns == other.columns && self.tabbed_stacks == other.tabbed_stacks
    }

    /// Inserts a window ID into the pane at a specified position.
    /// The new window will be placed as a `Single` panel.
    ///
    /// # Arguments
    ///
    /// * `after` - The index at which to insert the window. If `after` is greater than or equal to the entity length,
    ///   the window is appended to the end.
    /// * `entity` - Entity of the window to insert.
    pub fn insert_at(&mut self, index: usize, entity: Entity) {
        if index >= self.len() {
            self.columns.push_back(Column::Single(entity));
        } else {
            self.columns.insert(index, Column::Single(entity));
        }
    }

    /// Appends a window ID as a `Single` panel to the end of the pane.
    ///
    /// # Arguments
    ///
    /// * `entity` - Entity of the window to append.
    pub fn append(&mut self, entity: Entity) {
        if self.contains(entity) {
            return;
        }
        self.columns.push_back(Column::Single(entity));
    }

    pub(crate) fn append_strip(&mut self, other: &mut Self) {
        self.columns.append(&mut other.columns);
        self.tabbed_stacks.extend(other.tabbed_stacks.drain());
    }

    /// Extracts all windows in `moved` from `self` and appends them to `target`,
    /// preserving column, stack, and tab structure for any column whose members
    /// all move together.
    pub(crate) fn extract_windows_into(&mut self, moved: &EntityHashSet, target: &mut Self) {
        let mut index = 0;
        while index < self.columns.len() {
            let all_moving = self.columns[index]
                .window_iter()
                .all(|entity| moved.contains(&entity));
            if all_moving {
                if let Some(column) = self.columns.remove(index) {
                    for entity in column.window_iter() {
                        if self.tabbed_stacks.remove(&entity) {
                            target.tabbed_stacks.insert(entity);
                        }
                    }
                    target.columns.push_back(column);
                }
                continue;
            }

            let moving_in_col = self.columns[index]
                .window_iter()
                .filter(|entity| moved.contains(entity))
                .collect::<Vec<_>>();
            if moving_in_col.is_empty() {
                index += 1;
                continue;
            }

            for entity in moving_in_col {
                if !self.contains(entity) {
                    continue;
                }
                let group = self
                    .tab_group(entity)
                    .unwrap_or_else(|| vec![entity])
                    .into_iter()
                    .filter(|member| moved.contains(member))
                    .collect::<Vec<_>>();
                for member in &group {
                    self.remove(*member);
                }
                target.append_tab_group(&group);
            }
            index += 1;
        }
    }

    pub fn append_tab_group(&mut self, entities: &[Entity]) {
        let group = dedup_entities(entities);
        if group.is_empty() {
            return;
        }

        // Re-grouping existing members keeps them at their lowest current index;
        // a foreign group lands at the end.
        let index = group
            .iter()
            .filter_map(|entity| self.index_of(*entity).ok())
            .min()
            .unwrap_or(self.len());

        self.insert_tab_group_at(index, &group);
    }

    /// Inserts `entities` as a single column at `index` (clamped to the column
    /// count), after removing any existing occurrences. A one-element group
    /// becomes a `Single` column, more than one a `Tabs` column.
    pub fn insert_tab_group_at(&mut self, index: usize, entities: &[Entity]) {
        let group = dedup_entities(entities);
        if group.is_empty() {
            return;
        }

        for entity in &group {
            self.remove(*entity);
        }

        let index = index.min(self.len());
        if group.len() == 1 {
            self.insert_at(index, group[0]);
        } else if index >= self.len() {
            self.columns.push_back(Column::Tabs(group));
        } else {
            self.columns.insert(index, Column::Tabs(group));
        }
    }

    /// Converts a column containing `leader` to a `Tabs` column and adds `follower`.
    pub fn convert_to_tabs(&mut self, leader: Entity, follower: Entity) -> Result<()> {
        self.remove(follower);
        let index = self.index_of(leader)?;
        let Some(column) = self.columns.remove(index) else {
            return Err(Error::NotFound(format!(
                "{}: column at index {index} missing.",
                function_name!()
            )));
        };
        match column {
            Column::Single(id) | Column::Fullscreen(id) => {
                self.columns.insert(index, Column::Tabs(vec![follower, id]));
            }
            Column::Stack(mut items) => {
                if let Some(pos) = items.iter().position(|item| item.contains(leader)) {
                    match &mut items[pos] {
                        StackItem::Single(id) => {
                            let id = *id;
                            items[pos] = StackItem::Tabs(vec![follower, id]);
                        }
                        StackItem::Tabs(tabs) => {
                            if !tabs.contains(&follower) {
                                tabs.insert(0, follower);
                            }
                        }
                    }
                }
                self.columns.insert(index, Column::Stack(items));
            }
            Column::Tabs(mut tabs) => {
                if !tabs.contains(&follower) {
                    tabs.insert(0, follower);
                }
                self.columns.insert(index, Column::Tabs(tabs));
            }
            Column::Maximized(MaximizedColumn { item, before }) => {
                let item = match item {
                    StackItem::Single(id) => StackItem::Tabs(vec![follower, id]),
                    StackItem::Tabs(mut tabs) => {
                        if !tabs.contains(&follower) {
                            tabs.insert(0, follower);
                        }
                        StackItem::Tabs(tabs)
                    }
                };
                self.columns
                    .insert(index, Column::Maximized(MaximizedColumn { item, before }));
            }
        }
        Ok(())
    }

    /// Removes a window ID from the pane.
    /// If the window is part of a stack or tabs, it is removed from the vector.
    /// If the collection becomes empty or contains only one window, the panel type adjusts accordingly.
    ///
    /// # Arguments
    ///
    /// * `entity` - Entity of the window to remove.
    pub fn remove(&mut self, entity: Entity) {
        let removed = self
            .index_of(entity)
            .ok()
            .and_then(|index| self.columns.remove(index).zip(Some(index)));

        if let Some((column, index)) = removed {
            match column {
                Column::Single(_) | Column::Fullscreen(_) => {
                    // Already removed from self.columns.
                }
                Column::Stack(mut stack) => {
                    self.tabbed_stacks.remove(&entity);
                    let items_before = stack.len();
                    for item in &mut stack {
                        match item {
                            StackItem::Single(_) => {}
                            StackItem::Tabs(tabs) => {
                                tabs.retain(|id| *id != entity);
                            }
                        }
                    }
                    stack.retain(|item| match item {
                        StackItem::Single(id) => *id != entity,
                        StackItem::Tabs(tabs) => !tabs.is_empty(),
                    });
                    // Only a whole item leaving changes the split: a closed
                    // native tab leaves its item, and the heights, in place.
                    if stack.len() < items_before {
                        self.even_splits
                            .extend(stack.first().and_then(StackItem::top));
                    }
                    if let Some(rest) = self.collapse_stack(stack) {
                        self.columns.insert(index, rest);
                    }
                }
                Column::Tabs(mut tabs) => {
                    tabs.retain(|id| *id != entity);
                    if tabs.len() > 1 {
                        self.columns.insert(index, Column::Tabs(tabs));
                    } else if let Some(remaining_id) = tabs.first() {
                        self.columns.insert(index, Column::Single(*remaining_id));
                    }
                }
                Column::Maximized(MaximizedColumn { item, before }) => {
                    let item = match item {
                        StackItem::Single(_) => None,
                        StackItem::Tabs(mut tabs) => {
                            tabs.retain(|id| *id != entity);
                            match tabs.as_slice() {
                                [] => None,
                                [remaining] => Some(StackItem::Single(*remaining)),
                                _ => Some(StackItem::Tabs(tabs)),
                            }
                        }
                    };
                    if let Some(item) = item {
                        self.columns
                            .insert(index, Column::Maximized(MaximizedColumn { item, before }));
                    }
                }
            }
        }
    }

    /// Retrieves the `Panel` at a specified index in the pane.
    ///
    /// # Arguments
    ///
    /// * `at` - The index from which to retrieve the panel.
    ///
    /// # Returns
    ///
    /// `Ok(Panel)` with the panel if the index is valid, otherwise `Err(Error)`.
    pub fn get(&self, at: usize) -> Result<Column> {
        self.columns
            .get(at)
            .cloned()
            .ok_or(Error::InvalidInput(format!(
                "{}: {at} out of bounds",
                function_name!()
            )))
    }

    /// Swaps the positions of two panels within the pane.
    ///
    /// # Arguments
    ///
    /// * `left` - The index of the first panel.
    /// * `right` - The index of the second panel.
    pub fn swap(&mut self, left: usize, right: usize) {
        self.columns.swap(left, right);
    }

    /// Returns the number of panels in the pane.
    ///
    /// # Returns
    ///
    /// The number of panels as `usize`.
    pub fn len(&self) -> usize {
        self.columns.len()
    }

    pub fn is_empty(&self) -> bool {
        self.columns.is_empty()
    }

    /// Returns the first `Panel` in the pane.
    ///
    /// # Returns
    ///
    /// `Ok(Panel)` with the first panel, otherwise `Err(Error)` if the pane is empty.
    pub fn first(&self) -> Result<Column> {
        self.columns.front().cloned().ok_or(Error::NotFound(format!(
            "{}: can not find first element.",
            function_name!()
        )))
    }

    /// Returns the last `Panel` in the pane.
    ///
    /// # Returns
    ///
    /// `Ok(Panel)` with the last panel, otherwise `Err(Error)` if the pane is empty.
    pub fn last(&self) -> Result<Column> {
        self.columns.back().cloned().ok_or(Error::NotFound(format!(
            "{}: can not find last element.",
            function_name!()
        )))
    }

    pub fn right_neighbour(&self, entity: Entity) -> Option<Entity> {
        let index = self.index_of(entity).ok()?;
        let stack_pos = self.columns.get(index)?.position_of(entity)?;
        (index < self.columns.len())
            .then_some(index + 1)
            .and_then(|i| self.columns.get(i))
            .and_then(|col| col.at_or_last(stack_pos))
    }

    pub fn left_neighbour(&self, entity: Entity) -> Option<Entity> {
        let index = self.index_of(entity).ok()?;
        let stack_pos = self.columns.get(index)?.position_of(entity)?;
        (index > 0)
            .then(|| index - 1)
            .and_then(|i| self.columns.get(i))
            .and_then(|col| col.at_or_last(stack_pos))
    }

    /// The index of the column next to `index` on `side`, if there is one.
    fn neighbour_index(&self, index: usize, side: Side) -> Option<usize> {
        match side {
            Side::West => index.checked_sub(1),
            Side::East => Some(index + 1).filter(|next| *next < self.len()),
        }
    }

    /// Moves the stack item holding `entity` (the window, or the native tab
    /// group it belongs to) to the bottom of the neighbouring column on
    /// `side`. The rest of its old column stays in place. A no-op when there
    /// is no neighbour on that side or either column is fullscreen.
    ///
    /// # Errors
    ///
    /// Returns `Err(Error)` if the window is not in the strip.
    pub fn stack(&mut self, entity: Entity, side: Side) -> Result<()> {
        let source = self.index_of(entity)?;
        let Some(target) = self.neighbour_index(source, side) else {
            return Ok(());
        };
        let Some(mut joined) = self.columns.get(target).and_then(Column::stack_items) else {
            return Ok(());
        };
        let mate = self.column_mate(entity);
        let Some((item, source_kept)) = self.detach_item(source, entity) else {
            return Ok(());
        };
        // The column the item joined, and the one it left, split evenly.
        self.even_splits.insert(entity);
        if source_kept {
            self.even_splits.extend(mate);
        }
        let target = if source_kept || target < source {
            target
        } else {
            target - 1
        };

        // Joining a tabbed stack makes the newcomer tabbed too, so the stack
        // never mixes tabbed and split members (see `tabbed_stacks`).
        if joined
            .iter()
            .flat_map(StackItem::window_iter)
            .any(|e| self.tabbed_stacks.contains(&e))
        {
            self.tabbed_stacks.extend(item.window_iter());
        }
        joined.push(item);
        if let Some(column) = self.columns.get_mut(target) {
            *column = Column::Stack(joined);
        }
        Ok(())
    }

    /// [`Self::stack`], unless the neighbouring column on `side` already
    /// holds `limit` stack items. Then the item leaves its own stack for a
    /// new column between the two instead, and a window that is already its
    /// own column stays put.
    ///
    /// # Errors
    ///
    /// Returns `Err(Error)` if the window is not in the strip.
    pub fn stack_within_limit(&mut self, entity: Entity, side: Side, limit: usize) -> Result<()> {
        let source = self.index_of(entity)?;
        let target_len = self
            .neighbour_index(source, side)
            .and_then(|target| self.columns.get(target))
            .and_then(Column::stack_items)
            .map(|items| items.len());
        if target_len.is_some_and(|len| len >= limit) {
            self.unstack(entity, side)
        } else {
            self.stack(entity, side)
        }
    }

    /// Consumes the column to the right of `entity`'s column into it. The
    /// column survives at its own position; its own item(s) stay on top and
    /// the consumed column's item(s) join the bottom. A no-op if there is no
    /// column to the right, or if either column cannot be stacked (such as
    /// `Column::Fullscreen` or `Column::Maximized`), checked before removing
    /// anything from `self.columns`.
    ///
    /// # Errors
    ///
    /// Returns `Err(Error)` if the window is not in the strip.
    pub fn consume(&mut self, entity: Entity) -> Result<()> {
        let index = self.index_of(entity)?;
        let Some(own_items) = self.columns.get(index).and_then(Column::stack_items) else {
            return Ok(());
        };
        let Some(neighbor_items) = self.columns.get(index + 1).and_then(Column::stack_items) else {
            return Ok(());
        };

        self.columns.remove(index);
        self.columns.remove(index);
        self.even_splits.insert(entity);

        if own_items
            .iter()
            .flat_map(StackItem::window_iter)
            .any(|e| self.tabbed_stacks.contains(&e))
        {
            self.tabbed_stacks
                .extend(neighbor_items.iter().flat_map(StackItem::window_iter));
        } else {
            for member in neighbor_items.iter().flat_map(StackItem::window_iter) {
                self.tabbed_stacks.remove(&member);
            }
        }

        self.columns
            .insert(index, Column::Stack([own_items, neighbor_items].concat()));
        Ok(())
    }

    /// Moves the stack item holding `entity` out of its stack into a new
    /// column on `side` of the stack. A no-op if the window is not stacked.
    ///
    /// # Errors
    ///
    /// Returns `Err(Error)` if the window is not in the strip.
    pub fn unstack(&mut self, entity: Entity, side: Side) -> Result<()> {
        let index = self.index_of(entity)?;
        if !matches!(self.columns.get(index), Some(Column::Stack(_))) {
            return Ok(());
        }
        let mate = self.column_mate(entity);
        let Some((item, source_kept)) = self.detach_item(index, entity) else {
            return Ok(());
        };
        if source_kept {
            self.even_splits.extend(mate);
        }
        let at = match side {
            Side::West => index,
            Side::East => index + usize::from(source_kept),
        };
        self.columns.insert(at, item.into_column());
        Ok(())
    }

    /// Moves the stack item holding `entity` into the column at `column`, so
    /// it sits `slot` items from the top among that column's other items.
    /// `column` counts the columns as they are before the move. A drop into
    /// the item's own stack reorders it. A no-op for a fullscreen column on
    /// either end, or a `column` past the end.
    ///
    /// # Errors
    ///
    /// Returns `Err(Error)` if the window is not in the strip.
    pub fn insert_into_column(&mut self, entity: Entity, column: usize, slot: usize) -> Result<()> {
        let source = self.index_of(entity)?;
        if self
            .columns
            .get(column)
            .and_then(Column::stack_items)
            .is_none()
        {
            return Ok(());
        }
        let mate = self.column_mate(entity);
        // A reorder keeps a tabbed stack tabbed, even one of two windows,
        // whose lone survivor loses the membership while the item is out.
        let tabbed_reorder = column == source && self.is_tabbed_display(entity);
        let Some((item, source_kept)) = self.detach_item(source, entity) else {
            return Ok(());
        };
        // The column the item joined, and the one it left, split evenly.
        self.even_splits.insert(entity);
        if source_kept {
            self.even_splits.extend(mate);
        }
        if !source_kept && column == source {
            // Its own lone column: nothing else to join, so it goes back.
            self.columns.insert(source, item.into_column());
            return Ok(());
        }
        let target = if source_kept || column < source {
            column
        } else {
            column - 1
        };
        let Some(joined) = self.columns.get(target).and_then(Column::stack_items) else {
            return Ok(());
        };
        self.join_items(target, joined, item, slot, tabbed_reorder);
        Ok(())
    }

    /// Puts `windows`, which come from another strip, into column `column`
    /// as one stack item, `slot` items from the top. `windows` is one window,
    /// or the native tab group it belongs to. The column splits its height
    /// evenly.
    ///
    /// # Errors
    ///
    /// Returns `Err(Error)` if `windows` is empty, or if there is no column
    /// `column` or it is fullscreen. The strip is then unchanged.
    pub fn join_column(&mut self, windows: &[Entity], column: usize, slot: usize) -> Result<()> {
        let item = match windows {
            [] => {
                return Err(Error::InvalidInput(format!(
                    "{}: no window to join column {column}",
                    function_name!()
                )));
            }
            [window] => StackItem::Single(*window),
            tabs => StackItem::Tabs(tabs.to_vec()),
        };
        let Some(joined) = self.columns.get(column).and_then(Column::stack_items) else {
            return Err(Error::InvalidInput(format!(
                "{}: column {column} can not take another window",
                function_name!()
            )));
        };
        self.even_splits.extend(item.top());
        self.join_items(column, joined, item, slot, false);
        Ok(())
    }

    fn join_items(
        &mut self,
        target: usize,
        mut joined: Vec<StackItem>,
        item: StackItem,
        slot: usize,
        tabbed_reorder: bool,
    ) {
        // Joining a tabbed stack makes the newcomer tabbed too, so the stack
        // never mixes tabbed and split members (see `tabbed_stacks`).
        if tabbed_reorder
            || joined
                .iter()
                .flat_map(StackItem::window_iter)
                .any(|e| self.tabbed_stacks.contains(&e))
        {
            self.tabbed_stacks.extend(item.window_iter());
            self.tabbed_stacks
                .extend(joined.iter().flat_map(StackItem::window_iter));
        }
        joined.insert(slot.min(joined.len()), item);
        if let Some(column) = self.columns.get_mut(target) {
            *column = Column::Stack(joined);
        }
    }

    /// Moves the stack item holding `entity` into a new column of its own at
    /// gap `index`, where gap 0 is before the first column. `index` counts
    /// the columns as they are before the move. A no-op for a fullscreen
    /// source column.
    ///
    /// # Errors
    ///
    /// Returns `Err(Error)` if the window is not in the strip.
    pub fn insert_as_column(&mut self, entity: Entity, index: usize) -> Result<()> {
        let source = self.index_of(entity)?;
        if matches!(self.columns.get(source), Some(Column::Maximized(_))) {
            // The whole column moves, so the window stays maximized.
            let at = if index <= source { index } else { index - 1 };
            if let Some(column) = self.columns.remove(source) {
                self.columns.insert(at.min(self.len()), column);
            }
            return Ok(());
        }
        let mate = self.column_mate(entity);
        let Some((item, source_kept)) = self.detach_item(source, entity) else {
            return Ok(());
        };
        if source_kept {
            self.even_splits.extend(mate);
        }
        let at = if source_kept || index <= source {
            index
        } else {
            index - 1
        };
        self.columns.insert(at.min(self.len()), item.into_column());
        Ok(())
    }

    /// Takes column `index` out of the strip whole. `None` when there is no
    /// column `index`.
    pub fn take_column(&mut self, index: usize) -> Option<DetachedColumn> {
        let column = self.columns.remove(index)?;
        let mut tabbed = false;
        for entity in column.window_iter() {
            tabbed |= self.tabbed_stacks.remove(&entity);
            self.even_splits.remove(&entity);
        }
        Some(DetachedColumn { column, tabbed })
    }

    /// A copy of column `index`, as [`Self::take_column`] would detach it,
    /// leaving the strip unchanged. `None` when there is no column `index`,
    /// and for a native fullscreen column, which macOS owns.
    pub(crate) fn copy_column(&self, index: usize) -> Option<DetachedColumn> {
        let column = self
            .columns
            .get(index)
            .filter(|column| !matches!(column, Column::Fullscreen(_)))?
            .clone();
        let tabbed = column
            .window_iter()
            .any(|entity| self.tabbed_stacks.contains(&entity));
        Some(DetachedColumn { column, tabbed })
    }

    /// Whether column `index` is exactly `column`: the same windows in the
    /// same order, with the same tabs, maximized state, and tabbed display.
    pub(crate) fn column_is(&self, index: usize, column: &DetachedColumn) -> bool {
        self.copy_column(index).as_ref() == Some(column)
    }

    /// Puts `detached` into the strip as a new column at gap `index`, where
    /// gap 0 is before the first column, clamped to the column count. A
    /// stack splits its new height evenly, as after any change to its
    /// membership.
    pub fn insert_column(&mut self, index: usize, detached: DetachedColumn) {
        let DetachedColumn { column, tabbed } = detached;
        if tabbed {
            self.tabbed_stacks.extend(column.window_iter());
        }
        self.even_splits.extend(column.top());
        let index = index.min(self.len());
        self.columns.insert(index, column);
    }

    /// Takes the stack item holding `entity` out of column `index`, and
    /// returns it with whether any of the column remains. Leaves the strip
    /// untouched and returns `None` for a fullscreen column. An item taken
    /// from a maximized column is no longer maximized.
    fn detach_item(&mut self, index: usize, entity: Entity) -> Option<(StackItem, bool)> {
        let position = match self.columns.get(index)? {
            Column::Fullscreen(_) => return None,
            column => column.position_of(entity)?,
        };
        let item = match self.columns.remove(index)? {
            Column::Single(id) | Column::Fullscreen(id) => StackItem::Single(id),
            Column::Tabs(tabs) => StackItem::Tabs(tabs),
            Column::Maximized(MaximizedColumn { item, .. }) => item,
            Column::Stack(mut items) => {
                let item = items.remove(position);
                // The item no longer shares a column with its former
                // stack-mates, so it can't remain part of a tabbed display.
                for e in item.window_iter() {
                    self.tabbed_stacks.remove(&e);
                }
                if let Some(rest) = self.collapse_stack(items) {
                    self.columns.insert(index, rest);
                    return Some((item, true));
                }
                item
            }
        };
        Some((item, false))
    }

    /// The column a stack's remaining `items` form: none when empty, the
    /// lone item as its own column, otherwise a stack. A lone item has
    /// nothing to switch between, so it also loses tabbed membership.
    fn collapse_stack(&mut self, mut items: Vec<StackItem>) -> Option<Column> {
        match items.len() {
            0 => None,
            1 => {
                let item = items.remove(0);
                for e in item.window_iter() {
                    self.tabbed_stacks.remove(&e);
                }
                Some(item.into_column())
            }
            _ => Some(Column::Stack(items)),
        }
    }

    /// Returns a vector of all window IDs present in all panels within the pane, maintaining their order.
    /// For stacked panels, all windows in the stack are included.
    ///
    /// # Returns
    ///
    /// A `Vec<Entity>` containing all window IDs.
    pub fn all_windows(&self) -> Vec<Entity> {
        self.columns.iter().flat_map(Column::window_iter).collect()
    }

    pub fn get_column_mut(&mut self, index: usize) -> Option<&mut Column> {
        self.columns.get_mut(index)
    }

    pub fn all_columns(&self) -> Vec<Entity> {
        self.columns.iter().filter_map(Column::top).collect()
    }

    pub fn id(&self) -> WorkspaceId {
        self.id
    }

    pub fn columns(&self) -> impl DoubleEndedIterator<Item = &Column> {
        self.columns.iter()
    }

    /// Resolves a value for `column` by preferring its `top()` entity and
    /// falling back to the first member in `column` for which `resolve`
    /// returns `Some`.
    pub fn resolve_column<T>(
        column: &Column,
        mut resolve: impl FnMut(Entity) -> Option<T>,
    ) -> Option<T> {
        column
            .top()
            .and_then(&mut resolve)
            .or_else(|| column.window_iter().find_map(resolve))
    }

    #[cfg(test)]
    pub fn relative_positions<W>(
        &self,
        viewport: Size,
        get_window_frame: &W,
    ) -> impl Iterator<Item = (Entity, IRect)>
    where
        W: Fn(Entity) -> Option<IRect>,
    {
        self.relative_positions_with_minimums(
            viewport,
            get_window_frame,
            &|_| None,
            &|_| None,
            &|_| FALLBACK_TOP_BAR_HEIGHT,
            &|_| WidthLimits::default(),
            &|_| false,
        )
        .into_iter()
    }

    fn layout_single_column_fast(
        column: &Column,
        entity: Entity,
        position: i32,
        viewport: Size,
        sizing: &impl StripSizingSource,
    ) -> FastSingleColumn {
        let max_h = sizing.maximum_height(entity).filter(|&max| max > 0);
        let raw_min_h = sizing.minimum_height(entity).unwrap_or(0);
        let min_h = max_h.map_or(raw_min_h, |max| raw_min_h.min(max));
        let floor = min_h.max(MIN_WINDOW_HEIGHT);
        let effective_floor = max_h.map_or(floor, |max| floor.min(max));
        if effective_floor > viewport.y {
            return FastSingleColumn::Fallback;
        }
        let Some(mut frame) = sizing.window_frame(entity) else {
            return FastSingleColumn::Skipped;
        };
        let limits = sizing.width_limits(entity);
        let cap = if matches!(column, Column::Fullscreen(_)) {
            0
        } else {
            viewport.x
        };
        let base = clamp_column_base_width(frame.width(), cap, sizing.allow_oversized(entity));
        // Apply minimum first (matching `column_width`), then maximum cap.
        let col_w = base.max(limits.min.unwrap_or(0));
        let width = limits.max.map_or(col_w, |max| max.min(col_w));
        let height = max_h
            .map_or(viewport.y, |max| viewport.y.min(max))
            .max(min_h);
        frame.min.x = position;
        frame.max.x = position + width;
        frame.min.y = 0;
        frame.max.y = height;
        FastSingleColumn::Placed(entity, frame, width)
    }

    fn solve_column_rows(
        items: &[StackItem],
        layout_strip_height: i32,
        is_tabbed_column: bool,
        splits_evenly: bool,
        sizing: &impl StripSizingSource,
    ) -> Vec<Row> {
        if is_tabbed_column {
            return vec![
                Row {
                    y: 0,
                    height: layout_strip_height,
                };
                items.len()
            ];
        }
        let minimums = items
            .iter()
            .map(|item| {
                item.top()
                    .and_then(|entity| sizing.minimum_height(entity))
                    .unwrap_or(0)
            })
            .collect::<Vec<_>>();
        let maximums = items
            .iter()
            .map(|item| {
                item.top()
                    .and_then(|entity| sizing.maximum_height(entity))
                    .filter(|&maximum| maximum > 0)
            })
            .collect::<Vec<_>>();
        // Cap each minimum at its window's maximum so contradictory
        // constraints never push a capped window past its maximum.
        let minimums = minimums
            .into_iter()
            .zip(&maximums)
            .map(|(minimum, maximum)| maximum.map_or(minimum, |maximum| minimum.min(maximum)))
            .collect::<Vec<_>>();
        // A window that cannot be resized needs only its own height,
        // even below the minimum window height.
        let floors = minimums
            .iter()
            .zip(&maximums)
            .map(|(minimum, maximum)| {
                let floor = (*minimum).max(MIN_WINDOW_HEIGHT);
                maximum.map_or(floor, |maximum| floor.min(maximum))
            })
            .collect::<Vec<_>>();

        if floors.iter().sum::<i32>() > layout_strip_height {
            let top_bars = items
                .iter()
                .map(|item| {
                    item.top().map_or(FALLBACK_TOP_BAR_HEIGHT, |entity| {
                        sizing.top_bar_height(entity)
                    })
                })
                .collect::<Vec<_>>();
            // A window with no known minimum may shrink below the
            // minimum window height to its top bar. One that refuses
            // records its minimum, and the next layout decides again.
            let real_floors = minimums
                .iter()
                .zip(&maximums)
                .zip(&top_bars)
                .map(|((minimum, maximum), top_bar)| {
                    let floor = (*minimum).max(*top_bar);
                    maximum.map_or(floor, |maximum| floor.min(maximum))
                })
                .collect::<Vec<_>>();
            if real_floors.iter().sum::<i32>() > layout_strip_height {
                overlapping_rows(layout_strip_height, &floors, &top_bars)
            } else {
                let mut heights = even_heights(items.len(), layout_strip_height);
                hold_maximum_heights(&mut heights, &maximums);
                hold_minimum_heights(&mut heights, &real_floors, 0, layout_strip_height);
                stacked_rows(&heights)
            }
        } else {
            let mut current_heights = items
                .iter()
                .filter_map(|item| item.top().and_then(|entity| sizing.window_frame(entity)))
                .map(|frame| {
                    if splits_evenly {
                        layout_strip_height
                    } else {
                        frame.height()
                    }
                })
                .collect::<Vec<_>>();
            // A refused height arrives as a current height above its
            // share. Taking the extra evenly from the others first
            // keeps binpack from taking it all from the last window.
            if !splits_evenly && minimums.iter().any(|minimum| *minimum > 0) {
                hold_minimum_heights(
                    &mut current_heights,
                    &minimums,
                    MIN_WINDOW_HEIGHT,
                    layout_strip_height,
                );
            }
            // Binpack gives up when the heights it keeps leave too
            // little for the rest, though every floor fits an even split.
            let mut heights =
                binpack_heights(&current_heights, MIN_WINDOW_HEIGHT, layout_strip_height)
                    .unwrap_or_else(|| even_heights(current_heights.len(), layout_strip_height));
            // Capped first, so the spare height reaches the windows
            // that can use it before any minimum takes its share.
            hold_maximum_heights(&mut heights, &maximums);
            hold_minimum_heights(
                &mut heights,
                &minimums,
                MIN_WINDOW_HEIGHT,
                layout_strip_height,
            );
            stacked_rows(&heights)
        }
    }

    /// Lays out every window in `self` relative to the strip origin using
    /// `sizing`. A maximized column takes the whole `viewport`, whatever its
    /// window's frame. Non-fullscreen columns that have not opted into an
    /// oversized width are capped at `viewport.x` before per-window minimum
    /// widths apply.
    #[instrument(level = Level::TRACE, skip_all, fields(viewport))]
    pub fn relative_positions_with(
        &self,
        viewport: Size,
        sizing: &impl StripSizingSource,
    ) -> Vec<(Entity, IRect)> {
        let mut output = Vec::with_capacity(self.columns.len());
        let mut position = 0;
        for column in self.columns() {
            // Zero-allocation fast path for single-window columns when the height floor fits
            // the viewport (falls back to the general row solver for extreme short viewports
            // without eagerly reading the window's top bar).
            if let Column::Single(entity) | Column::Fullscreen(entity) = column {
                match Self::layout_single_column_fast(column, *entity, position, viewport, sizing) {
                    FastSingleColumn::Placed(entity, frame, width) => {
                        output.push((entity, frame));
                        position += width;
                        continue;
                    }
                    FastSingleColumn::Skipped => continue,
                    FastSingleColumn::Fallback => {}
                }
            }
            let items: Vec<StackItem> = match column {
                Column::Single(entity) | Column::Fullscreen(entity) => {
                    vec![StackItem::Single(*entity)]
                }
                Column::Stack(stack) => stack.clone(),
                Column::Tabs(tabs) => vec![StackItem::Tabs(tabs.clone())],
                Column::Maximized(maximized) => {
                    let frame = IRect::new(position, 0, position + viewport.x, viewport.y);
                    output.extend(maximized.item.window_iter().map(|e| (e, frame)));
                    position += viewport.x;
                    continue;
                }
            };

            // A tabbed display shares one frame across every member, sidestepping
            // `binpack_heights`'s `MIN_WINDOW_HEIGHT` capacity limit.
            let is_tabbed_column = matches!(column, Column::Stack(_))
                && items
                    .iter()
                    .flat_map(StackItem::window_iter)
                    .any(|e| self.tabbed_stacks.contains(&e));
            let splits_evenly = items
                .iter()
                .flat_map(StackItem::window_iter)
                .any(|entity| self.even_splits.contains(&entity));
            let items: Vec<StackItem> = items
                .into_iter()
                .filter(|item| {
                    item.top()
                        .and_then(|entity| sizing.window_frame(entity))
                        .is_some()
                })
                .collect();
            if items.is_empty() {
                continue;
            }

            let rows = Self::solve_column_rows(
                &items,
                viewport.y,
                is_tabbed_column,
                splits_evenly,
                sizing,
            );
            let cap = if matches!(column, Column::Fullscreen(_)) {
                0
            } else {
                viewport.x
            };
            let Some(column_width) = column_width(&items, cap, sizing) else {
                continue;
            };

            let mut rendered_width: Option<i32> = None;
            for (item, row) in items.into_iter().zip(rows) {
                let Some(entity) = item.top() else {
                    continue;
                };
                let Some(mut frame) = sizing.window_frame(entity) else {
                    continue;
                };
                let width = sizing
                    .width_limits(entity)
                    .max
                    .map_or(column_width, |max| max.min(column_width));
                frame.min.x = position;
                frame.max.x = frame.min.x + width;
                rendered_width = Some(rendered_width.map_or(width, |w| w.max(width)));

                frame.min.y = row.y;
                frame.max.y = row.y + row.height;

                output.extend(item.window_iter().map(|e| (e, frame)));
            }
            if let Some(width) = rendered_width {
                position += width;
            }
        }
        output
    }

    #[cfg(any(test, feature = "test-support"))]
    #[expect(
        clippy::too_many_arguments,
        reason = "Bevy ECS system or helper passes explicit queries and resources"
    )]
    pub fn relative_positions_with_minimums<W, M, X, T, L, O>(
        &self,
        viewport: Size,
        get_window_frame: &W,
        get_minimum_height: &M,
        get_maximum_height: &X,
        get_top_bar_height: &T,
        get_width_limits: &L,
        allow_oversized: &O,
    ) -> Vec<(Entity, IRect)>
    where
        W: Fn(Entity) -> Option<IRect>,
        M: Fn(Entity) -> Option<i32>,
        X: Fn(Entity) -> Option<i32>,
        T: Fn(Entity) -> i32,
        L: Fn(Entity) -> WidthLimits,
        O: Fn(Entity) -> bool,
    {
        self.relative_positions_with(
            viewport,
            &ClosureStripSizing {
                frame: get_window_frame,
                min_h: get_minimum_height,
                max_h: get_maximum_height,
                top_bar: get_top_bar_height,
                limits: get_width_limits,
                oversized: allow_oversized,
            },
        )
    }

    /// Each column with its left edge, laid edge to edge with `sizing` so
    /// every column's slot width matches [`Self::relative_positions_with`].
    /// A maximized column is `viewport_width` wide.
    #[instrument(level = Level::TRACE, skip_all)]
    pub fn column_positions<'a, S: ColumnWidthSource>(
        &'a self,
        viewport_width: i32,
        sizing: &'a S,
    ) -> impl Iterator<Item = (&'a Column, i32)> + 'a {
        let mut left_edge = 0;

        self.columns().filter_map(move |column| {
            let width = column.effective_width_with(viewport_width, sizing)?;
            let position = left_edge;
            left_edge += width;
            Some((column, position))
        })
    }

    #[cfg(test)]
    pub fn column_positions_with_limits<'a, W, L, O>(
        &'a self,
        get_window_frame: &'a W,
        viewport_width: i32,
        get_width_limits: L,
        allow_oversized: O,
    ) -> impl Iterator<Item = (&'a Column, i32)> + 'a
    where
        W: Fn(Entity) -> Option<IRect>,
        L: Fn(Entity) -> WidthLimits + 'a,
        O: Fn(Entity) -> bool + 'a,
    {
        let sizing = ClosureWidthSource {
            frame: get_window_frame,
            limits: get_width_limits,
            oversized: allow_oversized,
        };
        let mut left_edge = 0;

        self.columns().filter_map(move |column| {
            let width = column.effective_width_with(viewport_width, &sizing)?;
            let position = left_edge;
            left_edge += width;
            Some((column, position))
        })
    }

    pub fn above(&self, entity: Entity) -> Option<Entity> {
        let index = self.index_of(entity).ok()?;
        let column = self.get(index).ok()?;
        match column {
            Column::Single(_) | Column::Tabs(_) | Column::Fullscreen(_) | Column::Maximized(_) => {
                None
            }
            Column::Stack(items) => {
                let pos = items.iter().position(|item| item.contains(entity))?;
                (pos > 0).then(|| items[pos - 1].top()).flatten()
            }
        }
    }

    pub fn tabbed(&self, entity: Entity) -> bool {
        self.index_of(entity)
            .and_then(|idx| self.get(idx))
            .map(|col| match col {
                Column::Tabs(tabs)
                | Column::Maximized(MaximizedColumn {
                    item: StackItem::Tabs(tabs),
                    ..
                }) => tabs.contains(&entity),
                Column::Stack(items) => items.iter().any(|item| {
                    if let StackItem::Tabs(tabs) = item {
                        tabs.contains(&entity)
                    } else {
                        false
                    }
                }),
                Column::Single(_) | Column::Fullscreen(_) | Column::Maximized(_) => false,
            })
            .is_ok_and(|t| t)
    }

    pub fn tab_group(&self, entity: Entity) -> Option<Vec<Entity>> {
        self.columns.iter().find_map(|column| match column {
            Column::Tabs(tabs)
            | Column::Maximized(MaximizedColumn {
                item: StackItem::Tabs(tabs),
                ..
            }) if tabs.contains(&entity) && tabs.len() > 1 => Some(tabs.clone()),
            Column::Stack(items) => items.iter().find_map(|item| match item {
                StackItem::Tabs(tabs) if tabs.contains(&entity) && tabs.len() > 1 => {
                    Some(tabs.clone())
                }
                StackItem::Single(_) | StackItem::Tabs(_) => None,
            }),
            Column::Single(_) | Column::Fullscreen(_) | Column::Tabs(_) | Column::Maximized(_) => {
                None
            }
        })
    }

    pub fn is_fullscreen(&self) -> bool {
        self.columns
            .front()
            .is_some_and(|column| matches!(column, Column::Fullscreen(_)))
    }

    /// Toggles tabbed display (one window visible at a time, sharing the
    /// full column rect) for the `Column::Stack` containing `entity`.
    /// Returns `None` — not applicable, nothing changed — unless `entity` is
    /// in a `Stack` with more than one item; matches niri, where the toggle
    /// is only meaningful on a column that actually holds multiple windows.
    /// `None` is distinct from `Some(false)` (successfully toggled *off*) so
    /// callers can tell "did nothing" from "turned tabs off" instead of
    /// reporting both the same way.
    ///
    /// Returns `Some(is_tabbed)` — whether the column is tabbed after the
    /// call — when the toggle actually applied.
    pub fn toggle_tabbed_display(&mut self, entity: Entity) -> Option<bool> {
        let index = self.index_of(entity).ok()?;
        let Column::Stack(items) = self.get(index).ok()? else {
            return None;
        };
        if items.len() < 2 {
            return None;
        }
        let members: Vec<Entity> = items.iter().flat_map(StackItem::window_iter).collect();
        let now_tabbed = !members.iter().any(|e| self.tabbed_stacks.contains(e));
        if now_tabbed {
            self.tabbed_stacks.extend(members);
        } else {
            for member in members {
                self.tabbed_stacks.remove(&member);
            }
        }
        Some(now_tabbed)
    }

    /// Clears the record of columns waiting for an even split, once the
    /// layout has applied it.
    pub fn take_even_splits(&mut self) {
        self.even_splits.clear();
    }

    /// What maximized window `entity` returns to, or `None` when it is not
    /// maximized.
    pub fn maximized(&self, entity: Entity) -> Option<&Before> {
        self.columns.iter().find_map(|column| match column {
            Column::Maximized(maximized) if maximized.item.contains(entity) => {
                Some(&maximized.before)
            }
            _ => None,
        })
    }

    /// Maximizes the column holding `entity`. A window or native tab group
    /// in a stack first leaves it for a column of its own on `side` of the
    /// stack, and remembers its place there. Returns `Ok(false)` when it is
    /// already maximized.
    ///
    /// # Errors
    ///
    /// Returns `Err(Error)` if the window is not in the strip, or is in a
    /// fullscreen column.
    pub fn maximize(&mut self, entity: Entity, side: Side, mut before: Before) -> Result<bool> {
        let index = self.index_of(entity)?;
        let item = match self.columns.get(index) {
            Some(Column::Maximized(_)) => return Ok(false),
            Some(Column::Stack(items)) => {
                let slot = items
                    .iter()
                    .position(|item| item.contains(entity))
                    .unwrap_or_default();
                let mates = items
                    .iter()
                    .filter(|item| !item.contains(entity))
                    .flat_map(StackItem::window_iter)
                    .collect();
                before.home = StackHome::new(mates, slot);
                let mate = self.column_mate(entity);
                let Some((item, kept)) = self.detach_item(index, entity) else {
                    return Ok(false);
                };
                if kept {
                    self.even_splits.extend(mate);
                }
                let at = match side {
                    Side::West => index,
                    Side::East => index + usize::from(kept),
                };
                self.columns
                    .insert(at, Column::Maximized(MaximizedColumn { item, before }));
                return Ok(true);
            }
            Some(Column::Single(id)) => StackItem::Single(*id),
            Some(Column::Tabs(tabs)) => StackItem::Tabs(tabs.clone()),
            Some(Column::Fullscreen(_)) | None => {
                return Err(Error::InvalidInput(format!(
                    "{}: window {entity} can not be maximized",
                    function_name!()
                )));
            }
        };
        self.columns[index] = Column::Maximized(MaximizedColumn { item, before });
        Ok(true)
    }

    /// Makes the column of `entity`, a window or native tab group that is
    /// its own column, maximized with `before` to restore. Returns whether
    /// it did.
    pub fn adopt_maximized(&mut self, entity: Entity, before: Before) -> bool {
        let Ok(index) = self.index_of(entity) else {
            return false;
        };
        let item = match &self.columns[index] {
            Column::Single(id) => StackItem::Single(*id),
            Column::Tabs(tabs) => StackItem::Tabs(tabs.clone()),
            Column::Stack(_) | Column::Fullscreen(_) | Column::Maximized(_) => return false,
        };
        self.columns[index] = Column::Maximized(MaximizedColumn { item, before });
        true
    }

    /// Ends maximize for the column holding `entity`, which goes where `to`
    /// says. Returns `None` when it is not maximized.
    pub(crate) fn unmaximize(&mut self, entity: Entity, to: RestoreTo) -> Option<Restored> {
        let index = self.index_of(entity).ok()?;
        let Column::Maximized(maximized) = self.columns.get(index)? else {
            return None;
        };
        let MaximizedColumn { item, before } = maximized.clone();
        self.columns.remove(index);
        let home = match (to, before.home.as_ref()) {
            (RestoreTo::Home { limit }, Some(home)) => home.mates.iter().find_map(|mate| {
                let column = self.index_of(*mate).ok()?;
                let items = self.columns.get(column)?.stack_items()?;
                (items.len() < limit).then_some((column, items, home.slot))
            }),
            _ => None,
        };
        let height = if let Some((column, items, slot)) = home {
            self.join_items(column, items, item, slot, false);
            Some(before.height)
        } else {
            self.columns
                .insert(index.min(self.len()), item.into_column());
            (to == RestoreTo::Float).then_some(before.height)
        };
        Some(Restored {
            width: before.width,
            height,
            anchor: before.anchor,
        })
    }

    /// A window in the same column as `entity` that is not in `entity`'s own
    /// stack item, so it stays behind when that item moves to another column.
    fn column_mate(&self, entity: Entity) -> Option<Entity> {
        let column = self
            .index_of(entity)
            .and_then(|index| self.get(index))
            .ok()?;
        let Column::Stack(items) = column else {
            return None;
        };
        items
            .iter()
            .find(|item| !item.contains(entity))
            .and_then(StackItem::top)
    }

    /// Whether `entity` belongs to a `Column::Stack` currently displayed as
    /// tabs. Independent of `tabbed()` (native-OS-tab detection).
    pub fn is_tabbed_display(&self, entity: Entity) -> bool {
        self.tabbed_stacks.contains(&entity)
    }

    /// Given `entity` in a tabbed `Column::Stack`, returns the next tab,
    /// falling back to the previous one when `entity` is last. Used only by
    /// the close-active-tab focus fallback — normal cycling reuses
    /// `Operation::Focus` North/South directly.
    pub fn tab_display_sibling(&self, entity: Entity) -> Option<Entity> {
        let index = self.index_of(entity).ok()?;
        let Column::Stack(items) = self.get(index).ok()? else {
            return None;
        };
        let pos = items.iter().position(|item| item.contains(entity))?;
        items
            .get(pos + 1)
            .or_else(|| pos.checked_sub(1).and_then(|p| items.get(p)))
            .and_then(StackItem::top)
    }
}

enum FastSingleColumn {
    Placed(Entity, IRect, i32),
    Skipped,
    Fallback,
}

impl std::fmt::Display for LayoutStrip {
    /// Formats the `LayoutStrip` for display, showing the arrangement of its panels.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let out = self
            .columns
            .iter()
            .map(|column| format!("{column:?}"))
            .collect::<Vec<_>>();
        write!(f, "[{}]", out.join(", "))
    }
}

/// Caps `width` at `viewport_width` when `viewport_width > 0` and the column
/// has not opted into an oversized width.
pub(super) fn clamp_column_base_width(
    width: i32,
    viewport_width: i32,
    allow_oversized: bool,
) -> i32 {
    if viewport_width > 0 && !allow_oversized {
        width.min(viewport_width)
    } else {
        width
    }
}

/// The width every window in a column shares: the master's (top item's), so a
/// window stacked onto a master of a different width resizes to match it
/// instead of keeping its own width. [`Column::effective_width_with`] and
/// [`LayoutStrip::relative_positions_with`] advance the strip by the widest
/// rendered member after applying this width and per-member maximum caps. A
/// member at the widest width it accepts does not set the column width, and
/// keeps its own width at the left edge, leaving the rest of the column empty.
/// Non-oversized columns are capped at `viewport_width` (when positive) before
/// folding member minimums, so a member that refused anything narrower widens
/// the column to its minimum.
pub(super) fn column_width(
    items: &[StackItem],
    viewport_width: i32,
    sizing: &impl ColumnWidthSource,
) -> Option<i32> {
    let widths = items
        .iter()
        .filter_map(StackItem::top)
        .filter_map(|entity| {
            let width = sizing.window_frame(entity)?.width();
            let at_widest = sizing
                .width_limits(entity)
                .max
                .is_some_and(|max| width >= max);
            Some((entity, width, at_widest))
        })
        .collect::<Vec<_>>();
    let (width_owner, width) = widths
        .iter()
        .find(|(_, _, at_widest)| !at_widest)
        .or_else(|| widths.first())
        .map(|(entity, width, _)| (*entity, *width))?;
    let oversized = items
        .iter()
        .find(|item| item.top() == Some(width_owner))
        .is_some_and(|item| item.window_iter().any(|e| sizing.allow_oversized(e)));
    let base = clamp_column_base_width(width, viewport_width, oversized);
    Some(
        items
            .iter()
            .filter(|item| {
                item.top()
                    .and_then(|entity| sizing.window_frame(entity))
                    .is_some()
            })
            .flat_map(StackItem::window_iter)
            .filter_map(|entity| sizing.width_limits(entity).min)
            .fold(base, i32::max),
    )
}

/// Deduplicates `entities`, preserving first-seen order.
pub(super) fn dedup_entities(entities: &[Entity]) -> Vec<Entity> {
    let mut seen = EntityHashSet::default();
    entities
        .iter()
        .copied()
        .filter(|entity| seen.insert(*entity))
        .collect()
}

fn binpack_heights(heights: &[i32], min_height: i32, total_height: i32) -> Option<Vec<i32>> {
    if heights.is_empty() {
        return Some(vec![]);
    }
    if total_height <= 0 || min_height <= 0 || heights.iter().any(|&h| h <= 0) {
        return None;
    }
    let mut count = heights.len();
    let mut output = vec![];

    loop {
        let mut idx = 0;

        let mut remaining = total_height;
        while idx < count {
            let remaining_windows = heights.len() - idx;

            if heights[idx] < remaining {
                if idx + 1 == count {
                    output.push(remaining);
                } else {
                    output.push(heights[idx]);
                }
                remaining -= heights[idx];
            } else if remaining >= min_height * i32::try_from(remaining_windows).ok()? {
                output.push(remaining);
                remaining = 0;
            } else {
                break;
            }
            idx += 1;
        }

        if idx == count {
            break;
        }
        count -= 1;
        output.clear();
    }

    let remaining = i32::try_from(heights.len() - count).ok()?;
    if remaining > 0 {
        if count == 0 {
            return None;
        }
        count -= 1;
        output.truncate(count);
        let sum = output.iter().sum::<i32>();
        let slots = remaining + 1;
        let leftover = total_height - sum;
        // Distribute remainder pixels (+1 px to the first `rem` slots) so
        // equalized slots fill `total_height` exactly without overshooting.
        let avg_height = leftover / slots;
        if avg_height < min_height {
            return None;
        }
        let mut rem = leftover % slots;

        while count < heights.len() {
            let extra = i32::from(rem > 0);
            rem -= extra;
            output.push(avg_height + extra);
            count += 1;
        }
    }

    Some(output)
}

/// Where one window of a column sits: its distance from the column's top and
/// its height.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Row {
    pub y: i32,
    pub height: i32,
}

/// Rows for windows that fit, each starting where the one above ends.
pub(super) fn stacked_rows(heights: &[i32]) -> Vec<Row> {
    let mut y = 0;
    heights
        .iter()
        .map(|height| {
            let row = Row { y, height: *height };
            y += height;
            row
        })
        .collect()
}

/// `total` split into `count` heights, the last taking the rounding.
pub(super) fn even_heights(count: usize, total: i32) -> Vec<i32> {
    let Some(rest) = count.checked_sub(1) else {
        return vec![];
    };
    let share = total / i32::try_from(count).unwrap_or(i32::MAX);
    let mut heights = vec![share; rest];
    heights.push(total - share * i32::try_from(rest).unwrap_or(0));
    heights
}

/// Rows for a stack whose `floors` (each window's minimum height, at least
/// `MIN_WINDOW_HEIGHT`) exceed `column_height`.
///
/// Each lower window overlaps the window above it, but only below that
/// window's top bar, given by `top_bars`. The last window ends at the column
/// bottom, and the space it leaves above is shared evenly between the upper
/// windows' visible strips. A window starts no lower than lets it fit above the
/// column bottom at its floor. A window extends past the bottom only when the
/// top bars above it and its own floor exceed the column.
///
/// Every window reaches down to the column bottom, so the focused window,
/// raised in front of the stack, shows as much of itself as the column holds.
/// The rows do not depend on focus: focus changes only the window order.
pub(crate) fn overlapping_rows(column_height: i32, floors: &[i32], top_bars: &[i32]) -> Vec<Row> {
    let Some(last) = floors.len().checked_sub(1) else {
        return vec![];
    };
    let upper_bars = top_bars[..last].iter().sum::<i32>();
    let leftover = (column_height - floors[last] - upper_bars).max(0);
    let upper_count = i32::try_from(last).unwrap_or(i32::MAX).max(1);
    let (share, remainder) = (leftover / upper_count, leftover % upper_count);
    let mut latest = floors
        .iter()
        .map(|floor| column_height - floor)
        .collect::<Vec<_>>();
    for index in (0..last).rev() {
        latest[index] = latest[index].min(latest[index + 1] - top_bars[index]);
    }

    let mut rows = Vec::with_capacity(floors.len());
    // Where the even share would put the next window, and where the top bar of
    // the window above lets it start at the earliest.
    let (mut target, mut earliest) = (0, 0);
    for (index, floor) in floors.iter().enumerate() {
        let y = earliest.max(target.min(latest[index]));
        rows.push(Row {
            y,
            height: (*floor).max(column_height - y),
        });
        let extra = share + i32::from(i32::try_from(index).unwrap_or(i32::MAX) < remainder);
        target += top_bars[index] + extra;
        earliest = y + top_bars[index];
    }
    rows
}

/// Raises every stacked height below its window's minimum to that minimum,
/// and takes the extra from the tallest of the other windows first, none going
/// below its own minimum or `floor`. Windows that give end up level, so a
/// window with a smaller minimum keeps an even share. Minimums that cannot all
/// fit are left for [`overlapping_rows`], which the layout uses instead.
pub(crate) fn hold_minimum_heights(heights: &mut [i32], minimums: &[i32], floor: i32, total: i32) {
    for (height, minimum) in heights.iter_mut().zip(minimums) {
        *height = (*height).max(*minimum);
    }
    let floor = |index: usize| minimums[index].max(floor);
    let mut excess = heights.iter().sum::<i32>() - total;
    // Water-fill from the tallest windows down in O(k^2) steps (bit-identical to subtracting
    // 1 px at a time from the tallest eligible window, tie-breaking by lowest index).
    while excess > 0 {
        let mut max_h = i32::MIN;
        let mut second_h = i32::MIN;
        let mut count_max = 0_i32;
        let mut min_slack_at_max = i32::MAX;
        for (index, &h) in heights.iter().enumerate() {
            let f = floor(index);
            if h <= f {
                continue;
            }
            if h > max_h {
                second_h = max_h;
                max_h = h;
                count_max = 1;
                min_slack_at_max = h - f;
            } else if h == max_h {
                count_max += 1;
                min_slack_at_max = min_slack_at_max.min(h - f);
            } else if h > second_h {
                second_h = h;
            }
        }
        if count_max == 0 {
            return;
        }
        let step_cap = if second_h == i32::MIN {
            min_slack_at_max
        } else {
            min_slack_at_max.min(max_h - second_h)
        };
        let full_layers = (excess / count_max).min(step_cap);
        if full_layers > 0 {
            for (index, h) in heights.iter_mut().enumerate() {
                if *h == max_h && *h > floor(index) {
                    *h -= full_layers;
                }
            }
            excess -= full_layers * count_max;
        } else {
            // Remaining excess < count_max: subtract 1 from the first `excess` tallest windows.
            for (index, h) in heights.iter_mut().enumerate() {
                if excess == 0 {
                    break;
                }
                if *h == max_h && *h > floor(index) {
                    *h -= 1;
                    excess -= 1;
                }
            }
        }
    }
}

/// Caps each height at its window's maximum and gives the spare height evenly
/// to the windows without one, the last taking the rounding. With no such
/// window, the spare height stays empty below the last window.
pub(super) fn hold_maximum_heights(heights: &mut [i32], maximums: &[Option<i32>]) {
    let mut spare = 0;
    for (height, maximum) in heights.iter_mut().zip(maximums) {
        if let Some(maximum) = maximum
            && *height > *maximum
        {
            spare += *height - maximum;
            *height = *maximum;
        }
    }
    let takers = (0..heights.len())
        .filter(|index| maximums[*index].is_none())
        .collect::<Vec<_>>();
    if spare == 0 || takers.is_empty() {
        return;
    }
    for (index, share) in takers.iter().zip(even_heights(takers.len(), spare)) {
        heights[*index] += share;
    }
}
