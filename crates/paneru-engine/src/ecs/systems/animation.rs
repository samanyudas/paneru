use bevy::ecs::change_detection::{DetectChanges, Ref};
use bevy::ecs::entity::Entity;
use bevy::ecs::query::{Has, With, Without};
use bevy::ecs::resource::Resource;
use bevy::ecs::system::{Commands, Populated, Res, ResMut};
use bevy::time::Time;
use tracing::{Level, instrument, trace};

use super::LOOP_MAX_TIMEOUT_FRAME_ACTIVE_MS;
use crate::config::Config;
use crate::ecs::ease::{self, PositionEase, SizeEase};
use crate::ecs::params::FrameActivity;
use crate::ecs::{Bounds, Position, RepositionMarker, ResizeMarker, ResizeMotion};
use crate::manager::Origin;
use std::time::Duration;

const ANIMATE_SNAP_THRESHOLD: f32 = 5.0;

/// Minimum interval between consecutive animation steps in production (125 Hz,
/// matching 120 Hz `ProMotion` displays). Prevents sub-millisecond AX
/// `WindowMoved` echoes and IPC queries from driving `animate_entities` and
/// `commit_window_frame` into a 500-1,000 Hz feedback loop while keeping
/// newly-started motions at 0 ms latency.
pub const ACTIVE_ANIMATION_INTERVAL_MS: u32 = 8;

/// Upper bound on a pass's animation time while motion is already running:
/// a 30fps tick, matching the scroll integrator's `MAX_STEP_SECS`, so a
/// stalled pass steps on instead of jumping.
const MAX_ANIMATION_STEP_SECS: f64 = 1.0 / 30.0;

/// The animation time of this pass, in seconds, which every ease steps by.
///
/// With nothing in motion the pump sleeps up to 500ms (2s in low power mode)
/// until an event, such as a key press, wakes it. `Time` is sampled right after
/// `pump_events` in `First`, so that sleep shows up only in the waking pass's
/// `delta`, never in the pass that follows. Capping an idle-wakeup pass to one
/// active frame keeps a slide's first step from jumping.
#[derive(Clone, Copy, Debug, Resource)]
pub struct AnimationStep {
    secs: f64,
    min_interval_secs: f64,
    accumulated_secs: f64,
    ready: bool,
}

impl Default for AnimationStep {
    fn default() -> Self {
        Self {
            secs: 0.0,
            min_interval_secs: 0.0,
            accumulated_secs: 0.0,
            ready: true,
        }
    }
}

impl AnimationStep {
    /// Creates an animation clock that paces already-running motions to at
    /// most one step per `min_interval` while still letting newly-added
    /// motions step immediately on the waking pass.
    pub(crate) fn paced(min_interval: Duration) -> Self {
        Self {
            secs: 0.0,
            min_interval_secs: min_interval.as_secs_f64(),
            accumulated_secs: 0.0,
            ready: true,
        }
    }

    pub fn secs(self) -> f64 {
        self.secs
    }

    /// Whether already-running motions should advance on this pass.
    pub fn is_ready(self) -> bool {
        self.ready
    }

    /// Step duration for a newly-added motion on this pass: uses `self.secs`
    /// when a regular frame tick is ready, or one nominal frame slice when an
    /// input event starts a new motion between paced ticks.
    pub fn step_for_motion(self, newly_added: bool) -> Option<f64> {
        if self.ready {
            Some(self.secs)
        } else if newly_added {
            Some(f64::from(LOOP_MAX_TIMEOUT_FRAME_ACTIVE_MS) / 1000.0)
        } else {
            None
        }
    }

    /// Remaining milliseconds until the next paced animation frame is due,
    /// or `None` when unpaced (unit tests).
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "bounded non-negative millisecond interval clamped to LOOP_MAX_TIMEOUT_FRAME_ACTIVE_MS"
    )]
    pub(super) fn remaining_until_next_ms(self) -> Option<u32> {
        if self.min_interval_secs <= 0.0 {
            return None;
        }
        let remaining_ms =
            ((self.min_interval_secs - self.accumulated_secs).max(0.0) * 1000.0).ceil() as u32;
        Some(remaining_ms.clamp(1, LOOP_MAX_TIMEOUT_FRAME_ACTIVE_MS))
    }

    /// Advances the pacer by `delta` seconds.
    pub(super) fn advance(&mut self, delta: f64, moving: bool) {
        if !moving {
            self.accumulated_secs = 0.0;
            self.secs = animation_step(delta, false);
            self.ready = true;
            return;
        }
        if self.min_interval_secs <= 0.0 {
            self.accumulated_secs = 0.0;
            self.secs = animation_step(delta, true);
            self.ready = true;
            return;
        }
        self.accumulated_secs += delta.max(0.0);
        if self.accumulated_secs >= self.min_interval_secs {
            self.secs = animation_step(self.accumulated_secs, true);
            self.accumulated_secs = 0.0;
            self.ready = true;
        } else {
            self.secs = 0.0;
            self.ready = false;
        }
    }
}

/// How much of a pass's `delta` an ease steps by. A pass that starts with
/// nothing in motion counts at most one active frame, so a slide's first
/// step is one frame's share. Once motion runs, a pass counts its whole
/// elapsed time up to a 30fps tick, so the slide keeps its pace.
pub(super) fn animation_step(delta: f64, moving: bool) -> f64 {
    if moving {
        delta.clamp(0.0, MAX_ANIMATION_STEP_SECS)
    } else {
        delta.min(f64::from(LOOP_MAX_TIMEOUT_FRAME_ACTIVE_MS) / 1000.0)
    }
}

/// Sets [`AnimationStep`] after `Time` samples the pump interval, while
/// [`FrameActivity`] still describes how the previous pass ended.
pub fn step_animation_clock(
    activity: FrameActivity,
    time: Res<Time>,
    mut step: ResMut<AnimationStep>,
) {
    step.advance(time.delta_secs_f64(), activity.mid_frame());
}

/// One step of an ease from `current` toward `target` by the fraction `t`
/// of what is left: where it lands, and whether that is `target`. Snaps
/// once within a few points of the target, so the move ends promptly.
pub fn ease_step(current: Origin, target: Origin, t: f32) -> (Origin, bool) {
    let lerped = current.as_vec2().lerp(target.as_vec2(), t);
    if (target.as_vec2() - lerped).length() <= ANIMATE_SNAP_THRESHOLD {
        (target, true)
    } else {
        (lerped.round().as_ivec2(), false)
    }
}

/// The curve and duration of a motion: a resize's short ease-out, or the
/// spring.
fn motion_curve(resizing: bool, config: &Config) -> (ease::Curve, f64) {
    if resizing {
        (ease::Curve::EaseOut, ease::resize_duration(config))
    } else {
        (ease::Curve::Spring, ease::duration(config))
    }
}

/// Each moving entity, its ease, and whether a resize moves it.
type Moves = (
    &'static mut Position,
    Entity,
    Ref<'static, RepositionMarker>,
    &'static mut PositionEase,
    Has<ResizeMotion>,
);

/// Each resizing entity, its ease, and whether a resize moves it.
type Resizes = (
    &'static mut Bounds,
    Entity,
    Ref<'static, ResizeMarker>,
    &'static mut SizeEase,
    Has<ResizeMotion>,
);

/// An entity whose resize motion has no move or resize left.
type ResizeMotionsDone = (
    With<ResizeMotion>,
    Without<RepositionMarker>,
    Without<ResizeMarker>,
);

/// This is a Bevy system that runs on `Update`. It moves windows to their
/// target positions, as indicated by the `RepositionMarker` component, along
/// the curve in [`ease`](crate::ecs::ease), which `animation_speed` in the
/// `Config` makes shorter or longer. Each new target, or a marker set afresh,
/// starts a motion that carries on the speed the window had, so a window that
/// chases a target that moves keeps up with it. The window's
/// [`PositionEase`] stays once the move ends, so a move that follows at once
/// carries its speed on.
///
/// [`finish_repositions`] ends the move once the window is at its target.
#[instrument(level = Level::TRACE, skip_all)]
pub(in crate::ecs) fn animate_entities(
    animate: Populated<Moves>,
    step: Res<AnimationStep>,
    time: Res<Time>,
    config: Res<Config>,
) {
    let now = time.elapsed_secs_f64();
    for (mut position, entity, marker, mut ease, resizing) in animate {
        let Some(step_secs) = step.step_for_motion(marker.is_added()) else {
            ease.0.hold();
            continue;
        };
        let (curve, duration) = motion_curve(resizing, &config);
        let RepositionMarker(origin) = *marker;
        let t = ease.0.step_on(
            curve,
            position.0,
            origin,
            marker.is_added(),
            (now, step_secs),
            duration,
        );
        let (new_pos, _) = ease_step(position.0, origin, t);
        trace!(
            "entity {entity} source {} dest {origin} t {t:.3} moving to {new_pos}",
            position.0,
        );
        position.0 = new_pos;
    }
}

/// Removes the `RepositionMarker` of each entity at its target. Runs after
/// pacing, which can hold a window short of the target its ease snapped to.
pub(in crate::ecs) fn finish_repositions(
    moves: Populated<(Entity, &Position, &RepositionMarker)>,
    mut commands: Commands,
) {
    for (entity, position, RepositionMarker(target)) in &moves {
        if position.0 == *target
            && let Ok(mut entity_commands) = commands.get_entity(entity)
        {
            entity_commands.try_remove::<RepositionMarker>();
        }
    }
}

/// Animates window resizing.
/// This is a Bevy system that runs on `Update`. It resizes windows to their
/// target dimensions, as indicated by the `ResizeMarker` component, along the
/// same curve and at the same pace as [`animate_entities`], so a window that
/// moves and resizes at once keeps both in step.
/// [`finish_resizes`] ends the resize once the window has its target size.
#[instrument(level = Level::TRACE, skip_all)]
pub(in crate::ecs) fn animate_resize_entities(
    animate: Populated<Resizes>,
    step: Res<AnimationStep>,
    time: Res<Time>,
    config: Res<Config>,
) {
    let now = time.elapsed_secs_f64();
    for (mut bounds, entity, marker, mut ease, resizing) in animate {
        let Some(step_secs) = step.step_for_motion(marker.is_added()) else {
            ease.0.hold();
            continue;
        };
        let (curve, duration) = motion_curve(resizing, &config);
        let ResizeMarker(size) = *marker;
        let t = ease.0.step_on(
            curve,
            bounds.0,
            size,
            marker.is_added(),
            (now, step_secs),
            duration,
        );
        let (new_size, _) = ease_step(bounds.0, size, t);
        trace!(
            "entity {entity} source {} dest {size} t {t:.3} resizing to {new_size}",
            bounds.0,
        );
        bounds.0 = new_size;
    }
}

/// Removes the `ResizeMarker` of each entity at its target size. Runs after
/// pacing, which can hold a window wider than the size its ease snapped to.
pub(in crate::ecs) fn finish_resizes(
    resizes: Populated<(Entity, &Bounds, &ResizeMarker)>,
    mut commands: Commands,
) {
    for (entity, bounds, ResizeMarker(target)) in &resizes {
        if bounds.0 == *target
            && let Ok(mut entity_commands) = commands.get_entity(entity)
        {
            entity_commands.try_remove::<ResizeMarker>();
        }
    }
}

/// Ends the [`ResizeMotion`] of each entity with no move or resize left.
pub(in crate::ecs) fn finish_resize_motions(
    done: Populated<Entity, ResizeMotionsDone>,
    mut commands: Commands,
) {
    for entity in &done {
        if let Ok(mut entity_commands) = commands.get_entity(entity) {
            entity_commands.try_remove::<ResizeMotion>();
        }
    }
}
