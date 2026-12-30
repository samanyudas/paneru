use std::cmp::Ordering;
use std::time::Duration;

use bevy::ecs::change_detection::{DetectChanges, Mut, Ref};
use bevy::ecs::entity::Entity;
use bevy::ecs::lifecycle::Remove;
use bevy::ecs::observer::On;
use bevy::ecs::query::{Has, With, Without};
use bevy::ecs::system::{Commands, Populated, Query, Res, SystemParam};
use bevy::math::IRect;
use bevy::time::Time;

use crate::config::Config;
use crate::ecs::layout::{Column, LayoutStrip, anchored_origin};
use crate::ecs::maximize::{EDGE_RELEASE, FloatingMaximized};
use crate::ecs::params::ActiveDisplay;
use crate::ecs::refusal::{MemberSizing, RefusalAccess, RefusalBatch, RefusalContext, fuzzy_equal};
use crate::ecs::{
    AwaitingHandle, Bounds, FocusedMarker, MinimumHeight, PendingWidthSettlement, Position,
    Release, RepositionMarker, ResizeMarker, SpawnCommandsExt, StepPartners, Unmanaged,
    VerifyWindowSize, WidthLimits, WidthRun, WidthSettlementPhase,
};
use crate::manager::{Size, Window, WindowManager};

pub(super) type SizeCheckReady = (
    Without<ResizeMarker>,
    Without<RepositionMarker>,
    Without<AwaitingHandle>,
    Without<FloatingMaximized>,
);

type NativeSizeWindows<'w, 's> = Query<
    'w,
    's,
    (
        &'static mut Window,
        Ref<'static, Position>,
        &'static mut Bounds,
    ),
    Without<FloatingMaximized>,
>;

#[derive(SystemParam)]
pub(in crate::ecs) struct SizeVerification<'w, 's> {
    windows: NativeSizeWindows<'w, 's>,
    layout_strips: Query<'w, 's, &'static LayoutStrip>,
    resizes: Query<'w, 's, &'static ResizeMarker>,
    width_limits: Query<'w, 's, &'static WidthLimits>,
    native_resizes: Query<'w, 's, &'static crate::ecs::drag::NativeResizeStart>,
    step_partners: Query<'w, 's, &'static StepPartners>,
    window_manager: Res<'w, WindowManager>,
    time: Res<'w, Time>,
}

pub(in crate::ecs) fn drop_step_partners_trigger(
    trigger: On<Remove<VerifyWindowSize>>,
    mut commands: Commands,
) {
    if let Ok(mut entity_commands) = commands.get_entity(trigger.entity) {
        entity_commands.try_remove::<StepPartners>();
    }
}

/// How long a window may stay taller than the engine asked for before its
/// height counts as the window's minimum. Chromium-based apps apply a size
/// after the write returns, and a busy app applies it later still, so a
/// readback right after the write can show the old height.
pub(super) const LATE_RESIZE_GRACE: Duration = Duration::from_millis(500);

pub(in crate::ecs) fn window_resize_verifier(
    mut requested: Query<(Entity, &mut VerifyWindowSize), SizeCheckReady>,
    mut verification: SizeVerification,
    mut commands: Commands,
) {
    // No app answers a read while the screen is locked, so a check waits
    // instead of using up its attempts.
    if requested.is_empty() || verification.window_manager.screen_locked() {
        return;
    }
    let mut batch = RefusalBatch::default();
    for (entity, mut request) in &mut requested {
        let Ok((mut window, position, bounds)) = verification.windows.get_mut(entity) else {
            if let Ok(mut entity_commands) = commands.get_entity(entity) {
                entity_commands.try_remove::<VerifyWindowSize>();
            }
            continue;
        };
        // A maximized window takes the viewport whatever size it shows, and a
        // limit read while it fills the edge padding would be off by the gaps.
        if window.fill().is_some() {
            if let Ok(mut entity_commands) = commands.get_entity(entity) {
                entity_commands.try_remove::<VerifyWindowSize>();
            }
            continue;
        }
        // Checked once the engine's own write has landed, without spending
        // an attempt on the frame the window is leaving.
        if position.is_changed() || bounds.is_changed() || window.write_pending() {
            continue;
        }
        // A window being released moves on once it shows each step.
        let now = verification.time.elapsed();
        if step_release(&mut request, &mut window, bounds.0, now) {
            continue;
        }
        if !batch.has_queued_resize(entity)
            && retire_during_native_restore(
                entity,
                &mut window,
                verification.native_resizes.get(entity).ok(),
                now,
                &mut commands,
            )
        {
            continue;
        }
        if request
            .mismatched_since
            .is_some_and(|since| now < since + LATE_RESIZE_GRACE)
        {
            continue;
        }
        let frame = window.update_frame();
        if frame.is_err() {
            request.remaining = request.remaining.saturating_sub(1);
            if request.remaining > 0 {
                continue;
            }
        }
        // A tile restore that got the slot's place and width back but kept
        // the tile's taller height meets macOS's bottom-edge zone, not an
        // app applying the size late, so the release starts at once.
        let kept_tile_height = frame.as_ref().is_ok_and(|frame| {
            verification
                .native_resizes
                .get(entity)
                .is_ok_and(|start| start.restores_tile() && start.misses_only_height(*frame))
        });
        // A window still taller than asked for, or of another width, may not
        // have applied the size yet, so it is read again before the size
        // counts as a limit.
        if request.mismatched_since.is_none()
            && !kept_tile_height
            && frame.as_ref().is_ok_and(|frame| {
                fuzzy_equal(frame.height(), bounds.0.y) == Ordering::Less
                    || fuzzy_equal(frame.width(), bounds.0.x) != Ordering::Equal
            })
        {
            request.mismatched_since = Some(now);
            continue;
        }
        // A resizable window that kept a taller height is released once
        // before that height counts as its minimum. See [`Release`].
        if request.release == Release::Untried
            && window.is_resizable()
            && frame
                .as_ref()
                .is_ok_and(|frame| fuzzy_equal(frame.height(), bounds.0.y) == Ordering::Less)
        {
            let lift = EDGE_RELEASE.min(bounds.0.y / 2);
            window.resize(Size::new(bounds.0.x, bounds.0.y - lift));
            request.release = Release::Lowering(None);
            continue;
        }
        if let Ok(frame) = frame
            && verification.retry_width_at_accepted_height(
                entity,
                &mut request,
                frame.size(),
                &mut batch,
                &mut commands,
            )
        {
            continue;
        }
        if let Ok(mut entity_commands) = commands.get_entity(entity) {
            entity_commands.try_remove::<VerifyWindowSize>();
        }
        if let Ok(frame) = frame {
            batch.reconcile(
                &mut verification,
                RefusalContext::from_verifier(entity, frame.size()),
                &mut commands,
            );
        } else if let Some(queued) = batch.queued_resize(entity) {
            commands.resize_entity(entity, queued);
        }
    }
}

fn retire_during_native_restore(
    entity: Entity,
    window: &mut Window,
    start: Option<&crate::ecs::drag::NativeResizeStart>,
    now: Duration,
    commands: &mut Commands,
) -> bool {
    let Some(start) = start else {
        return false;
    };
    let frame = window.update_frame().ok();
    if frame.is_some_and(|frame| start.misses_only_height(frame)) {
        return false;
    }
    if start.held_size(now).is_some() {
        let seen = frame.and_then(|frame| start.seen(frame.size()));
        if let Ok(mut entity_commands) = commands.get_entity(entity) {
            entity_commands.try_remove::<VerifyWindowSize>();
            if let Some(seen) = seen {
                entity_commands.try_insert(seen);
            }
        }
        return true;
    }
    if start.reached() {
        if let Ok(mut entity_commands) = commands.get_entity(entity) {
            entity_commands.try_remove::<VerifyWindowSize>();
        }
        return true;
    }
    false
}

/// Takes the next step of a release once the window shows the last one, and
/// tells whether the check waits. See [`Release`].
fn step_release(
    request: &mut VerifyWindowSize,
    window: &mut Window,
    asked: Size,
    now: Duration,
) -> bool {
    let shorter = |window: &mut Window| {
        window
            .update_frame()
            .is_ok_and(|frame| fuzzy_equal(frame.height(), asked.y) == Ordering::Greater)
    };
    match request.release {
        Release::Lowering(None) => request.release = Release::Lowering(Some(now)),
        Release::Lowering(Some(since)) => {
            if shorter(window) {
                window.resize(asked);
                request.release = Release::Regrowing(None);
            } else if now >= since + LATE_RESIZE_GRACE {
                // It refused even a large shrink, so its height is a minimum.
                request.release = Release::Done;
                request.mismatched_since = Some(since);
                return false;
            }
        }
        Release::Regrowing(None) => request.release = Release::Regrowing(Some(now)),
        Release::Regrowing(Some(since)) => {
            if !shorter(window) || now >= since + LATE_RESIZE_GRACE {
                request.release = Release::Done;
                request.mismatched_since = Some(since);
                return false;
            }
        }
        Release::Untried | Release::Done => return false,
    }
    true
}

impl SizeVerification<'_, '_> {
    fn frame(&self, entity: Entity) -> Option<IRect> {
        self.windows
            .get(entity)
            .ok()
            .map(|(_, position, bounds)| IRect::from_corners(position.0, position.0 + bounds.0))
    }

    /// A resizable window that refused a shorter height can also answer wider
    /// than asked (e.g. Helium adding 19 pt when clamped to its minimum
    /// height). Adopt the accepted height, keep the asked width, and ask once
    /// more before treating the width as refused.
    fn retry_width_at_accepted_height(
        &mut self,
        entity: Entity,
        request: &mut VerifyWindowSize,
        actual_size: Size,
        batch: &mut RefusalBatch,
        commands: &mut Commands,
    ) -> bool {
        if request.retried_width {
            return false;
        }
        let Ok((window, _, mut bounds)) = self.windows.get_mut(entity) else {
            return false;
        };
        if !window.is_resizable()
            || fuzzy_equal(actual_size.y, bounds.0.y) != Ordering::Less
            || fuzzy_equal(actual_size.x, bounds.0.x) != Ordering::Less
        {
            return false;
        }
        let asked_height = bounds.0.y;
        bounds.0.y = actual_size.y;
        if let Some(queued) = batch.queued_resize(entity)
            && queued.y != actual_size.y
        {
            let next = queued.with_y(actual_size.y);
            commands.resize_entity(entity, next);
            batch.set_resize(entity, Some(next));
        }
        if let Ok(mut entity_commands) = commands.get_entity(entity) {
            entity_commands.try_insert(MinimumHeight(actual_size.y));
        }
        request.retried_width = true;
        request.mismatched_since = None;
        request.release = Release::Done;
        self.return_refused_step(entity, actual_size.y - asked_height, batch, commands);
        true
    }

    /// Gives the `refused` part of a height step on `entity` back to the
    /// windows the step moved height to or from, up to what each moved.
    fn return_refused_step(
        &mut self,
        entity: Entity,
        mut refused: i32,
        batch: &mut RefusalBatch,
        commands: &mut Commands,
    ) {
        let Ok(partners) = self.step_partners.get(entity) else {
            return;
        };
        for &(partner, moved) in &partners.0 {
            let back = if refused > 0 {
                refused.min(moved).max(0)
            } else {
                refused.max(moved).min(0)
            };
            if back == 0 {
                continue;
            }
            refused -= back;
            let pending =
                batch.pending_resize(partner, self.resizes.get(partner).ok().map(|r| r.0));
            if let Some(target) = pending {
                let next = target.with_y(target.y - back);
                commands.resize_entity(partner, next);
                batch.set_resize(partner, Some(next));
            } else if let Ok((_, _, mut bounds)) = self.windows.get_mut(partner) {
                bounds.0.y -= back;
                if back > 0
                    && let Ok(mut entity_commands) = commands.get_entity(partner)
                {
                    entity_commands.try_insert(VerifyWindowSize::default());
                }
            }
        }
    }

    fn read_column(&mut self, members: &[Entity], commands: &mut Commands) -> bool {
        let mut frames = Vec::with_capacity(members.len());
        for member in members {
            if let Ok((mut window, _, _)) = self.windows.get_mut(*member)
                && let Ok(frame) = window.update_frame()
            {
                frames.push((*member, frame));
            }
        }
        if frames.len() != members.len() {
            return false;
        }
        let mut batch = RefusalBatch::default();
        for (member, frame) in frames {
            batch.reconcile(
                self,
                RefusalContext::from_verifier(member, frame.size()),
                commands,
            );
        }
        true
    }
}

impl RefusalAccess for SizeVerification<'_, '_> {
    fn column_of(&self, entity: Entity) -> Option<Column> {
        self.layout_strips.iter().find_map(|strip| {
            strip
                .index_of(entity)
                .ok()
                .and_then(|idx| strip.get(idx).ok().cloned())
        })
    }

    fn member_sizing(&self, entity: Entity) -> Option<MemberSizing> {
        self.windows
            .get(entity)
            .ok()
            .map(|(_, position, bounds)| MemberSizing {
                origin: position.0,
                bounds: bounds.0,
                resize: self.resizes.get(entity).ok().map(|resize| resize.0),
                limits: self.width_limits.get(entity).ok().copied(),
            })
    }

    fn with_window_mut<R>(
        &mut self,
        entity: Entity,
        f: impl FnOnce(&Window, Option<&mut Mut<Position>>, &mut Mut<Bounds>, bool) -> R,
    ) -> Option<R> {
        let has_resize = self.resizes.contains(entity);
        let (window, _, mut bounds) = self.windows.get_mut(entity).ok()?;
        Some(f(&window, None, &mut bounds, has_resize))
    }

    fn on_height_refused(
        &mut self,
        entity: Entity,
        refused_height: i32,
        batch: &mut RefusalBatch,
        commands: &mut Commands,
    ) {
        self.return_refused_step(entity, refused_height, batch, commands);
    }
}

type WidthSettlementRequests<'w, 's> = Populated<
    'w,
    's,
    (
        Entity,
        &'static mut PendingWidthSettlement,
        Option<&'static WidthRun>,
        Has<FocusedMarker>,
        Has<Unmanaged>,
    ),
>;

type SettledSize = (
    Without<ResizeMarker>,
    Without<RepositionMarker>,
    Without<AwaitingHandle>,
    Without<VerifyWindowSize>,
);

#[derive(SystemParam)]
pub(in crate::ecs) struct WidthSettlementEnv<'w, 's> {
    ready: Query<'w, 's, (), SettledSize>,
    strip_positions: Query<'w, 's, &'static Position, (With<LayoutStrip>, Without<Window>)>,
    active_display: ActiveDisplay<'w, 's>,
    config: Res<'w, Config>,
    time: Res<'w, Time>,
}

fn advance_width_settlement(
    entity: Entity,
    request: &mut PendingWidthSettlement,
    run: Option<&WidthRun>,
    (focused, width, current_strip_x, now): (bool, i32, Option<i32>, Duration),
    members: &[Entity],
    verification: &mut SizeVerification,
    commands: &mut Commands,
) {
    match &mut request.phase {
        WidthSettlementPhase::InitialReadback => {
            if fuzzy_equal(width, request.requested_width) == Ordering::Equal {
                commands
                    .entity(entity)
                    .try_remove::<PendingWidthSettlement>();
            } else {
                request.phase = WidthSettlementPhase::Grace {
                    deadline: now + Duration::from_secs(1),
                    reads_remaining: 3,
                };
            }
        }
        WidthSettlementPhase::Grace {
            deadline,
            reads_remaining,
        } => {
            if now < *deadline {
                return;
            }
            if !verification.read_column(members, commands) {
                *reads_remaining -= 1;
                if *reads_remaining == 0 {
                    commands
                        .entity(entity)
                        .try_remove::<PendingWidthSettlement>();
                }
                return;
            }
            request.phase = WidthSettlementPhase::Reconciled;
        }
        WidthSettlementPhase::Reconciled => {
            let stayed_in_place =
                request.expected_strip_x.is_some() && current_strip_x == request.expected_strip_x;
            commands
                .entity(entity)
                .try_remove::<PendingWidthSettlement>();
            if fuzzy_equal(width, request.requested_width) == Ordering::Equal {
                return;
            }
            let Some(run) = run.filter(|_| focused && stayed_in_place) else {
                return;
            };
            let Some(frame) = verification.frame(entity) else {
                return;
            };
            let origin = anchored_origin(
                run.anchor,
                frame,
                frame.size().with_x(width),
                request.viewport,
            );
            commands.reposition_entity(entity, origin);
            commands.reshuffle_around(entity);
        }
    }
}

pub(in crate::ecs) fn settle_width_requests(
    mut requests: WidthSettlementRequests,
    mut verification: SizeVerification,
    env: WidthSettlementEnv,
    mut commands: Commands,
) {
    for (entity, mut request, run, focused, unmanaged) in &mut requests {
        let strip = env.active_display.active_strip();
        let column = strip
            .index_of(entity)
            .ok()
            .and_then(|idx| strip.get(idx).ok());
        let Some(column) = column else {
            commands
                .entity(entity)
                .try_remove::<PendingWidthSettlement>();
            continue;
        };
        let members: Vec<_> = column.window_iter().collect();
        if env.time.elapsed() >= request.expires
            || unmanaged
            || request.strip != env.active_display.active_strip_entity()
            || request.viewport != env.active_display.actual_bounds(&env.config)
            || members
                .iter()
                .any(|member| !verification.windows.contains(*member))
        {
            commands
                .entity(entity)
                .try_remove::<PendingWidthSettlement>();
            continue;
        }
        // Wait for the strip's own resize reposition before recording its
        // settled x, so any later strip shift during `VerifyWindowSize` or
        // `Grace` suppresses re-anchoring while still reconciling bounds.
        if !env.ready.contains(request.strip) {
            continue;
        }
        let current_strip_x = env
            .strip_positions
            .get(request.strip)
            .map(|pos| pos.0.x)
            .ok();
        if request.expected_strip_x.is_none() {
            request.expected_strip_x = current_strip_x;
        }
        // A member whose write is still on its way has not settled either:
        // reading it would wait on its app.
        if members.iter().any(|member| {
            !env.ready.contains(*member)
                || verification
                    .windows
                    .get_mut(*member)
                    .is_ok_and(|(window, position, bounds)| {
                        position.is_changed() || bounds.is_changed() || window.write_pending()
                    })
        }) {
            continue;
        }
        let Some(width) = column.width(&|member| verification.frame(member)) else {
            commands
                .entity(entity)
                .try_remove::<PendingWidthSettlement>();
            continue;
        };
        advance_width_settlement(
            entity,
            &mut request,
            run,
            (focused, width, current_strip_x, env.time.elapsed()),
            &members,
            &mut verification,
            &mut commands,
        );
    }
}
