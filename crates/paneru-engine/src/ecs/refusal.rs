//! Shared refused-size reconciliation for both [`super::triggers::window_resize_verifier`]
//! and [`super::systems::window_frame_update`].
//!
//! When an app refuses a resize width or height, reconciliation must update
//! `Bounds`, record `WidthLimits` / `MinimumHeight` / `MaximumHeight`, keep
//! queued widening consistent within the same ECS pass (before deferred
//! `Commands` flush), widen column siblings, and compensate the strip position
//! for the resulting column-width delta.

use std::cmp::Ordering;

use bevy::ecs::entity::{Entity, EntityHashMap};
use bevy::ecs::hierarchy::ChildOf;
use bevy::ecs::query::{Has, With, Without};
use bevy::ecs::system::Commands;
use bevy::ecs::world::{EntityWorldMut, Mut, World};
use bevy::math::IRect;
use tracing::debug;

use crate::config::Config;
use crate::ecs::layout::{Column, ColumnWidthSource, LayoutStrip};
use crate::ecs::workspace::PreviousStripPosition;
use crate::ecs::{
    ActiveWorkspaceMarker, Bounds, DockPosition, EnsureVisibleMarker, FocusedMarker,
    ManualStripOffset, MaximumHeight, MinimumHeight, Position, RepositionMarker, ResizeMarker,
    Scrolling, SpawnCommandsExt, WidthLimits,
};
use crate::manager::{Display, Origin, Size, Window};

/// Read-only sizing fields for a column member during a refusal pass.
#[derive(Clone, Copy)]
pub(crate) struct MemberSizing {
    pub(crate) origin: Origin,
    pub(crate) bounds: Size,
    pub(crate) resize: Option<Size>,
    pub(crate) limits: Option<WidthLimits>,
}

/// Inputs for reconciling one refused window size inside a [`RefusalBatch`].
#[derive(Clone, Copy)]
pub(crate) struct RefusalContext {
    pub(crate) entity: Entity,
    pub(crate) actual_size: Size,
    /// `None` uses the window's current `Bounds` as the expected size
    /// (`window_resize_verifier`); `Some` uses the explicit refusal target
    /// (`NativeFrame::Refused`).
    pub(crate) expected_size: Option<Size>,
    /// Updates `Position` before adopting the refusal when `Some`.
    pub(crate) new_origin: Option<Origin>,
    /// True when the caller already removed `ResizeMarker`.
    pub(crate) marker_removed: bool,
}

impl RefusalContext {
    pub(crate) fn from_verifier(entity: Entity, actual_size: Size) -> Self {
        Self {
            entity,
            actual_size,
            expected_size: None,
            new_origin: None,
            marker_removed: false,
        }
    }

    pub(crate) fn from_native_frame(entity: Entity, expected_size: Size, new_frame: IRect) -> Self {
        Self {
            entity,
            actual_size: new_frame.size(),
            expected_size: Some(expected_size),
            new_origin: Some(new_frame.min),
            marker_removed: true,
        }
    }
}

/// Narrow ECS access adapter allowing both `SizeVerification` (`triggers.rs`)
/// and `window_frame_update` (`systems.rs`) to share [`RefusalBatch::reconcile`].
pub(crate) trait RefusalAccess {
    fn column_of(&self, entity: Entity) -> Option<Column>;

    fn member_sizing(&self, entity: Entity) -> Option<MemberSizing>;

    fn with_window_mut<R>(
        &mut self,
        entity: Entity,
        f: impl FnOnce(&Window, Option<&mut Mut<Position>>, &mut Mut<Bounds>, bool) -> R,
    ) -> Option<R>;

    fn on_height_refused(
        &mut self,
        _entity: Entity,
        _refused_height: i32,
        _batch: &mut RefusalBatch,
        _commands: &mut Commands,
    ) {
    }
}

/// Batch-local overlay caches for `WidthLimits` and `ResizeMarker` commands
/// queued during one refusal pass, before Bevy flushes deferred `Commands`.
#[derive(Default)]
pub(crate) struct RefusalBatch {
    updated_limits: EntityHashMap<WidthLimits>,
    updated_resizes: EntityHashMap<Option<Size>>,
}

impl RefusalBatch {
    pub(crate) fn queued_resize(&self, entity: Entity) -> Option<Size> {
        self.updated_resizes.get(&entity).copied().flatten()
    }

    pub(crate) fn has_queued_resize(&self, entity: Entity) -> bool {
        self.queued_resize(entity).is_some()
    }

    pub(crate) fn pending_resize(&self, entity: Entity, fallback: Option<Size>) -> Option<Size> {
        match self.updated_resizes.get(&entity).copied() {
            Some(target) => target,
            None => fallback,
        }
    }

    pub(crate) fn set_resize(&mut self, entity: Entity, target: Option<Size>) {
        self.updated_resizes.insert(entity, target);
    }

    fn effective_limits_opt(
        &self,
        entity: Entity,
        access: &impl RefusalAccess,
    ) -> Option<WidthLimits> {
        self.updated_limits
            .get(&entity)
            .copied()
            .or_else(|| access.member_sizing(entity).and_then(|info| info.limits))
    }

    fn member_limits(&self, member: Entity, access: &impl RefusalAccess) -> WidthLimits {
        self.effective_limits_opt(member, access)
            .unwrap_or_default()
    }

    fn layout_frame(&self, member: Entity, access: &impl RefusalAccess) -> Option<IRect> {
        let info = access.member_sizing(member)?;
        let width = self
            .pending_resize(member, info.resize)
            .map_or(info.bounds.x, |target| target.x);
        Some(IRect::from_corners(
            info.origin,
            info.origin + info.bounds.with_x(width),
        ))
    }

    fn pending_resize_height(&self, member: Entity, access: &impl RefusalAccess) -> Option<i32> {
        let fallback = access.member_sizing(member).and_then(|info| info.resize);
        self.pending_resize(member, fallback).map(|target| target.y)
    }

    fn column_effective_width(
        &self,
        column: Option<&Column>,
        access: &impl RefusalAccess,
    ) -> Option<i32> {
        struct BatchWidthView<'a, A> {
            batch: &'a RefusalBatch,
            access: &'a A,
        }

        impl<A: RefusalAccess> ColumnWidthSource for BatchWidthView<'_, A> {
            fn window_frame(&self, entity: Entity) -> Option<IRect> {
                self.batch.layout_frame(entity, self.access)
            }

            fn width_limits(&self, entity: Entity) -> WidthLimits {
                self.batch.member_limits(entity, self.access)
            }
        }

        column
            .filter(|col| !matches!(col, Column::Maximized(_) | Column::Fullscreen(_)))
            .and_then(|col| {
                col.effective_width_with(
                    0,
                    &BatchWidthView {
                        batch: self,
                        access,
                    },
                )
            })
    }

    /// Reconciles one refused window size, widening column siblings and
    /// queuing strip width-delta compensation using this batch's overlays.
    pub(crate) fn reconcile(
        &mut self,
        access: &mut impl RefusalAccess,
        ctx: RefusalContext,
        commands: &mut Commands,
    ) {
        let column = access.column_of(ctx.entity);
        let old_col_width = self.column_effective_width(column.as_ref(), access);
        let old_limits = self.effective_limits_opt(ctx.entity, access);
        let resize_cleared = matches!(self.updated_resizes.get(&ctx.entity), Some(None));

        let adopted = access.with_window_mut(ctx.entity, |window, position, bounds, has_resize| {
            if let (Some(new_origin), Some(position)) = (ctx.new_origin, position)
                && position.0 != new_origin
            {
                position.0 = new_origin;
            }
            let asked = bounds.0.y;
            let expected_size = ctx.expected_size.unwrap_or(bounds.0);
            let refused = adopt_refused_size(
                ctx.entity,
                window,
                bounds,
                expected_size,
                ctx.actual_size,
                old_limits,
                commands,
            );
            // When `NativeFrame::Refused` arrived while an animated `ResizeMarker`
            // was still active and matched `expected_size` within fuzzy tolerance,
            // `adopt_refused_size` returned early; still snap `Bounds` to the
            // refused native size so layout doesn't stay at the pre-resize frame.
            if ctx.expected_size.is_some()
                && has_resize
                && !resize_cleared
                && bounds.0 != ctx.actual_size
            {
                bounds.0 = ctx.actual_size;
            }
            let refused_height = bounds.0.y - asked;
            (refused, asked, refused_height, bounds.0)
        });
        let Some((refused, asked, refused_height, adopted_bounds)) = adopted else {
            if ctx.marker_removed {
                self.updated_resizes.insert(ctx.entity, None);
            }
            return;
        };

        access.on_height_refused(ctx.entity, refused_height, self, commands);

        if let Some(new_limits) = refused.new_limits {
            self.updated_limits.insert(ctx.entity, new_limits);
        }
        let effective_limits = refused
            .new_limits
            .unwrap_or_else(|| old_limits.unwrap_or_default());
        let asked_height =
            (ctx.expected_size.is_none() && !refused.height_refused).then_some(asked);
        self.reconcile_queued_widening(
            ctx.entity,
            adopted_bounds,
            effective_limits,
            asked_height,
            ctx.marker_removed,
            commands,
        );

        if refused.wider
            && let Some(column) = &column
        {
            let widened = widen_column_siblings(
                ctx.entity,
                column,
                |sibling| self.layout_frame(sibling, access),
                |sibling| self.pending_resize_height(sibling, access),
                commands,
            );
            for (sibling, target) in widened {
                self.updated_resizes.insert(sibling, Some(target));
            }
        }

        if let Some(old_col_width) = old_col_width
            && let Some(new_col_width) = self.column_effective_width(column.as_ref(), access)
        {
            queue_column_width_delta(ctx.entity, old_col_width, new_col_width, commands);
        }
    }

    fn reconcile_queued_widening(
        &mut self,
        entity: Entity,
        adopted_bounds: Size,
        effective_limits: WidthLimits,
        asked_height: Option<i32>,
        marker_removed: bool,
        commands: &mut Commands,
    ) {
        let Some(queued) = self.queued_resize(entity) else {
            if marker_removed {
                self.updated_resizes.insert(entity, None);
            }
            return;
        };
        let target_x = effective_limits
            .max
            .map_or(queued.x, |max| max.min(queued.x))
            .max(adopted_bounds.x);
        let target_y = if asked_height.is_some_and(|asked| queued.y != asked) {
            queued.y
        } else {
            adopted_bounds.y
        };
        let target = Size::new(target_x, target_y);
        if (target.x > adopted_bounds.x || target.y != adopted_bounds.y)
            && target.x > 0
            && target.y > 0
        {
            commands.resize_entity(entity, target);
            if marker_removed && let Ok(mut entity_commands) = commands.get_entity(entity) {
                entity_commands.try_remove::<crate::ecs::drag::NativeResizeStart>();
            }
            self.updated_resizes.insert(entity, Some(target));
        } else {
            self.updated_resizes.insert(entity, None);
            if !marker_removed && let Ok(mut entity_commands) = commands.get_entity(entity) {
                entity_commands.try_remove::<ResizeMarker>();
            }
        }
    }
}

struct RefusedSize {
    wider: bool,
    height_refused: bool,
    new_limits: Option<WidthLimits>,
}

fn adopt_refused_size(
    entity: Entity,
    window: &Window,
    bounds: &mut Mut<Bounds>,
    expected_size: Size,
    actual_size: Size,
    window_limits: Option<WidthLimits>,
    commands: &mut Commands,
) -> RefusedSize {
    let width_ord = fuzzy_equal(actual_size.x, expected_size.x);
    let height_ord = fuzzy_equal(actual_size.y, expected_size.y);
    if width_ord == Ordering::Equal && height_ord == Ordering::Equal {
        return RefusedSize {
            wider: false,
            height_refused: false,
            new_limits: None,
        };
    }
    debug!(
        "window '{}'({}) did not fully resize to {}, was {} instead",
        window.title().unwrap_or_default(),
        window.id(),
        expected_size,
        actual_size
    );
    bounds.0 = actual_size;
    // macOS keeps the size of a full-screen window, whatever its app allows.
    if window.is_full_screen() {
        return RefusedSize {
            wider: false,
            height_refused: false,
            new_limits: None,
        };
    }
    let mut new_limits = None;
    if let Ok(mut entity_commands) = commands.get_entity(entity) {
        // A non-resizable window has one height, whichever way it refused; a
        // resizable one can come back shorter transiently at the bottom edge.
        if height_ord != Ordering::Equal && !window.is_resizable() {
            entity_commands
                .try_insert((MinimumHeight(actual_size.y), MaximumHeight(actual_size.y)));
        } else if height_ord == Ordering::Less {
            entity_commands.try_insert(MinimumHeight(actual_size.y));
        }
        if width_ord != Ordering::Equal {
            let mut limits = window_limits.unwrap_or_default();
            if width_ord == Ordering::Less {
                limits.min = Some(actual_size.x);
                // Only the focused window pulls the viewport along when a
                // refusal widens it, so background refusals leave the view alone.
                entity_commands.queue(|mut entity: EntityWorldMut| {
                    if entity.contains::<FocusedMarker>() {
                        entity.insert(EnsureVisibleMarker { snap: false });
                    }
                });
            } else {
                limits.max = Some(actual_size.x);
            }
            entity_commands.try_insert(limits);
            new_limits = Some(limits);
        }
    }
    RefusedSize {
        wider: width_ord == Ordering::Less,
        height_refused: height_ord != Ordering::Equal,
        new_limits,
    }
}

fn queue_column_width_delta(
    entity: Entity,
    old_col_width: i32,
    new_col_width: i32,
    commands: &mut Commands,
) {
    let delta = new_col_width - old_col_width;
    if delta == 0 {
        return;
    }
    commands.queue(move |world: &mut World| {
        compensate_refused_column_width(world, entity, delta);
    });
}

/// Shifts an active strip (or retargets a swipe settle) when a column left of
/// the focused window or swipe destination adopts a refused width so the
/// focused column stays anchored in its viewport slot.
fn compensate_refused_column_width(world: &mut World, entity: Entity, delta: i32) {
    if delta == 0 {
        return;
    }
    let focused = world
        .query_filtered::<Entity, With<FocusedMarker>>()
        .iter(world)
        .next();
    let Some((strip_entity, col_idx, parent_display)) = world
        .query_filtered::<(Entity, &LayoutStrip, &ChildOf), (
            With<ActiveWorkspaceMarker>,
            Without<PreviousStripPosition>,
        )>()
        .iter(world)
        .find_map(|(strip_entity, strip, child_of)| {
            let col_idx = strip.index_of(entity).ok()?;
            let column = strip.get(col_idx).ok()?;
            if matches!(column, Column::Maximized(_) | Column::Fullscreen(_)) {
                return None;
            }
            Some((strip_entity, col_idx, child_of.parent()))
        })
    else {
        return;
    };
    let Some((display_bounds, viewport_min_x)) =
        world.get::<Display>(parent_display).map(|display| {
            (
                display.bounds(),
                display
                    .actual_display_bounds(
                        world.get::<DockPosition>(parent_display),
                        world.resource::<Config>(),
                    )
                    .min
                    .x,
            )
        })
    else {
        return;
    };

    world.resource_scope::<Config, _>(|world, config| {
        if let Ok((strip, mut position, reposition, scrolling, has_manual_offset)) = world
            .query::<(
                &LayoutStrip,
                &mut Position,
                Option<&mut RepositionMarker>,
                Option<&mut Scrolling>,
                Has<ManualStripOffset>,
            )>()
            .get_mut(world, strip_entity)
        {
            let shift_current = focused
                .and_then(|focused| strip.index_of(focused).ok())
                .is_some_and(|focused_idx| col_idx < focused_idx);
            let clamp_rightward = (!config.auto_center_for(display_bounds) && !has_manual_offset)
                .then_some(viewport_min_x);
            crate::ecs::scroll::absorb_column_delta(
                strip,
                crate::ecs::scroll::ColumnDelta {
                    column_index: col_idx,
                    delta_width: delta,
                    shift_current,
                    clamp_rightward,
                },
                &mut position,
                reposition.map(Mut::into_inner),
                scrolling.map(Mut::into_inner),
                &config,
            );
        }
    });
}

fn widen_column_siblings(
    entity: Entity,
    column: &Column,
    frame: impl Fn(Entity) -> Option<IRect>,
    resizing_height: impl Fn(Entity) -> Option<i32>,
    commands: &mut Commands,
) -> Vec<(Entity, Size)> {
    let Some(column_width) = column.width(&frame) else {
        return Vec::new();
    };
    let mut widened = Vec::new();
    for sibling in column.window_iter().filter(|sibling| *sibling != entity) {
        if let Some(frame) = frame(sibling)
            && frame.width() < column_width
        {
            let height = resizing_height(sibling).unwrap_or(frame.height());
            if column_width > 0 && height > 0 {
                let target = Size::new(column_width, height);
                commands.resize_entity(sibling, target);
                widened.push((sibling, target));
            }
        }
    }
    if !widened.is_empty() {
        let members: Vec<Entity> = widened.iter().map(|(sibling, _)| *sibling).collect();
        crate::ecs::drag::tiling::supersede_native_resize(&members, commands);
    }
    widened
}

pub(crate) fn fuzzy_equal<N>(actual_size: N, expected_size: N) -> Ordering
where
    N: std::ops::Sub<Output = N> + Ord + From<i8>,
{
    let diff = expected_size - actual_size;

    if diff < N::from(-1) {
        Ordering::Less
    } else if diff > N::from(1) {
        Ordering::Greater
    } else {
        Ordering::Equal
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ecs::layout::StackItem;
    use crate::manager::Window;
    use crate::platform::WinID;
    use crate::test_support::MockState;
    use bevy::ecs::change_detection::DetectChanges;
    use bevy::ecs::system::{Query, RunSystemOnce};

    type TestWindows<'w, 's> =
        Query<'w, 's, (&'static Window, &'static mut Position, &'static mut Bounds)>;
    type TestResizes<'w, 's> = Query<'w, 's, &'static ResizeMarker>;
    type TestLimits<'w, 's> = Query<'w, 's, &'static WidthLimits>;

    fn test_window(id: WinID) -> Window {
        let state = MockState::new();
        let window = state.spawn_window(1, 0, id, IRect::default());
        state.update_window(id, |w| w.title.clear());
        window
    }

    struct SingleColumnAccess<'a, 'w1, 's1, 'w2, 's2, 'w3, 's3> {
        column: Column,
        windows: &'a mut TestWindows<'w1, 's1>,
        resizes: &'a TestResizes<'w2, 's2>,
        limits: &'a TestLimits<'w3, 's3>,
        height_refusals: Vec<(Entity, i32)>,
    }

    impl RefusalAccess for SingleColumnAccess<'_, '_, '_, '_, '_, '_, '_> {
        fn column_of(&self, _entity: Entity) -> Option<Column> {
            Some(self.column.clone())
        }

        fn member_sizing(&self, entity: Entity) -> Option<MemberSizing> {
            self.windows
                .get(entity)
                .ok()
                .map(|(_, position, bounds)| MemberSizing {
                    origin: position.0,
                    bounds: bounds.0,
                    resize: self.resizes.get(entity).ok().map(|r| r.0),
                    limits: self.limits.get(entity).ok().copied(),
                })
        }

        fn with_window_mut<R>(
            &mut self,
            entity: Entity,
            f: impl FnOnce(&Window, Option<&mut Mut<Position>>, &mut Mut<Bounds>, bool) -> R,
        ) -> Option<R> {
            let has_resize = self.resizes.contains(entity);
            let (window, mut position, mut bounds) = self.windows.get_mut(entity).ok()?;
            Some(f(window, Some(&mut position), &mut bounds, has_resize))
        }

        fn on_height_refused(
            &mut self,
            entity: Entity,
            refused_height: i32,
            _batch: &mut RefusalBatch,
            _commands: &mut Commands,
        ) {
            self.height_refusals.push((entity, refused_height));
        }
    }

    #[test]
    fn batch_reconciles_queued_sibling_widening_against_same_pass_max_width_cap() {
        let mut world = World::new();
        let top = world
            .spawn((
                test_window(1),
                Position(Origin::new(0, 0)),
                Bounds(Size::new(500, 350)),
            ))
            .id();
        let bottom = world
            .spawn((
                test_window(2),
                Position(Origin::new(0, 350)),
                Bounds(Size::new(500, 350)),
            ))
            .id();
        let column = Column::Stack(vec![StackItem::Single(top), StackItem::Single(bottom)]);

        world
            .run_system_once(
                move |mut windows: TestWindows,
                      resizes: TestResizes,
                      limits: TestLimits,
                      mut commands: Commands| {
                    let mut access = SingleColumnAccess {
                        column: column.clone(),
                        windows: &mut windows,
                        resizes: &resizes,
                        limits: &limits,
                        height_refusals: Vec::new(),
                    };
                    let mut batch = RefusalBatch::default();

                    // Top refuses narrowing and stays 700 pt wide, queuing a 700 pt
                    // widening resize on `bottom` in the batch overlay.
                    batch.reconcile(
                        &mut access,
                        RefusalContext::from_verifier(top, Size::new(700, 350)),
                        &mut commands,
                    );
                    assert_eq!(batch.queued_resize(bottom), Some(Size::new(700, 350)));

                    // In the same pass (before commands flush), bottom refuses at
                    // max width 450 pt; queued widening must clamp to 450 and drop
                    // the excess ResizeMarker instead of asking for 700 again.
                    batch.reconcile(
                        &mut access,
                        RefusalContext::from_verifier(bottom, Size::new(450, 350)),
                        &mut commands,
                    );
                    assert_eq!(batch.queued_resize(bottom), None);
                },
            )
            .unwrap();

        assert_eq!(
            world.get::<WidthLimits>(top).copied().map(|l| l.min),
            Some(Some(700))
        );
        assert_eq!(
            world.get::<WidthLimits>(bottom).copied().map(|l| l.max),
            Some(Some(450))
        );
        assert!(
            world.get::<ResizeMarker>(bottom).is_none(),
            "capped sibling must not retain an oversized ResizeMarker past its max width"
        );
    }

    #[test]
    fn verifier_matching_size_does_not_mark_bounds_changed_while_native_frame_snaps_active_resize()
    {
        let mut world = World::new();
        let verifier_win = world
            .spawn((
                test_window(10),
                Position(Origin::new(0, 0)),
                Bounds(Size::new(500, 400)),
            ))
            .id();
        let native_win = world
            .spawn((
                test_window(11),
                Position(Origin::new(0, 0)),
                Bounds(Size::new(500, 400)),
                ResizeMarker(Size::new(600, 400)),
            ))
            .id();
        world.clear_trackers();

        let col_a = Column::Single(verifier_win);
        let col_b = Column::Single(native_win);

        world
            .run_system_once(
                move |mut windows: TestWindows,
                      resizes: TestResizes,
                      limits: TestLimits,
                      mut commands: Commands| {
                    let mut batch = RefusalBatch::default();

                    let mut access_a = SingleColumnAccess {
                        column: col_a.clone(),
                        windows: &mut windows,
                        resizes: &resizes,
                        limits: &limits,
                        height_refusals: Vec::new(),
                    };
                    // Within 1pt fuzzy tolerance: must not mutate Bounds or trigger change detection.
                    batch.reconcile(
                        &mut access_a,
                        RefusalContext::from_verifier(verifier_win, Size::new(501, 400)),
                        &mut commands,
                    );
                    assert_eq!(access_a.height_refusals, vec![(verifier_win, 0)]);

                    let mut access_b = SingleColumnAccess {
                        column: col_b.clone(),
                        windows: &mut windows,
                        resizes: &resizes,
                        limits: &limits,
                        height_refusals: Vec::new(),
                    };
                    // NativeFrame::Refused with active ResizeMarker whose expected size
                    // matches actual_size within tolerance must still snap Bounds and Position.
                    batch.reconcile(
                        &mut access_b,
                        RefusalContext::from_native_frame(
                            native_win,
                            Size::new(580, 400),
                            IRect::new(20, 10, 600, 410),
                        ),
                        &mut commands,
                    );
                },
            )
            .unwrap();

        let verifier_ref = world.entity(verifier_win).get_ref::<Bounds>().unwrap();
        assert!(
            !verifier_ref.is_changed(),
            "matching verifier readback must not mark Bounds changed"
        );
        assert_eq!(verifier_ref.0, Size::new(500, 400));

        assert_eq!(
            world.get::<Position>(native_win).unwrap().0,
            Origin::new(20, 10)
        );
        assert_eq!(
            world.get::<Bounds>(native_win).unwrap().0,
            Size::new(580, 400)
        );
    }
}
