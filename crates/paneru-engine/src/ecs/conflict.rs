use std::time::Duration;

use bevy::app::AppExit;
use bevy::ecs::entity::{Entity, EntityHashMap};
use bevy::ecs::message::{MessageReader, MessageWriter};
use bevy::ecs::resource::Resource;
use bevy::ecs::system::{Res, ResMut};
use bevy::math::IRect;
use bevy::time::Time;
use tracing::warn;

use crate::events::Event;
use crate::manager::WINDOW_CONFLICT_EXIT_CODE;
use crate::platform::WinID;

/// Rolling window over which write reversals accumulate toward a circuit break.
/// Wide enough to span a `TILE_RESTORE_HOLD` (1 s) round-trip during move+resize fights.
pub const CONFLICT_WINDOW: Duration = Duration::from_secs(4);

/// Grace period after display reconfiguration, Space changes, or system wake,
/// when macOS legitimately relocates windows across displays.
pub const TRANSITION_GRACE: Duration = Duration::from_secs(2);

/// Minimum origin displacement (points) that counts as an external move off
/// the engine's written slot. Ignores sub-pixel rounding and minor jitter.
pub const POS_CONFLICT_MIN_PX: i32 = 24;

/// Minimum size displacement (points) that counts as a resize fight when the
/// window also moved a little.
/// Chosen above typical terminal character-cell rounding.
pub const SIZE_CONFLICT_MIN_PX: i32 = 48;

/// Origin tolerance below which a mismatch is treated as size-only clamping
/// (for example a window clamping to its minimum width or character grid).
const SIZE_ONLY_ORIGIN_TOLERANCE_PX: i32 = 8;

/// Multi-window tug-of-war: two distinct windows each reversed at least twice
/// within [`CONFLICT_WINDOW`]. Requiring repeated reversals per window prevents
/// a one-shot startup or session-restore echo across several windows from
/// false-tripping.
pub const MULTI_WINDOW_MIN_WINDOWS: usize = 2;
pub const MULTI_WINDOW_REVERSALS_EACH: usize = 2;

/// Single-window tug-of-war: consecutive back-and-forth reversals on one window
/// arriving within [`SINGLE_WINDOW_STREAK_GAP`] of each other. Set above the
/// `#489` per-window yield cap (`FOREIGN_MOVE_ANSWERS` = 3 answers, up to 4
/// move-only reversals) so same-display move-only bursts yield that window
/// without stopping the engine, while unbounded single-window fights (such as
/// repeated move+resize or off-display stranding) still trip exit `78`.
pub const SINGLE_WINDOW_REVERSALS: usize = 6;

/// Maximum gap between consecutive single-window reversals before the streak
/// resets. Matches `FOREIGN_MOVE_FIGHT` (1 s) so independent manual snapping
/// shortcuts spaced over a second apart never trip the guard.
pub const SINGLE_WINDOW_STREAK_GAP: Duration = Duration::from_secs(1);

#[derive(Clone, Copy, Debug)]
struct RecentWrite {
    target: IRect,
    observed_mismatch: bool,
}

#[derive(Clone, Copy, Debug)]
struct ConflictSample {
    entity: Entity,
    window_id: WinID,
    at: Duration,
    macos_tile_hold: bool,
}

/// Circuit breaker that detects another process repeatedly overriding Miri's
/// tiled window writes and yields cleanly instead of locking the desktop in a
/// cross-process Accessibility loop.
#[derive(Default, Resource, Debug)]
pub struct WindowConflictGuard {
    suppressed_until: Duration,
    last_writes: EntityHashMap<RecentWrite>,
    samples: Vec<ConflictSample>,
    tripped: bool,
}

impl WindowConflictGuard {
    /// Suppresses conflict detection until `until` and discards earlier writes
    /// so post-transition frames are not compared against pre-transition slots.
    pub fn suppress_until(&mut self, until: Duration) {
        if until > self.suppressed_until {
            self.suppressed_until = until;
        }
        self.last_writes.clear();
        self.samples.clear();
    }

    #[must_use]
    pub fn is_suppressed(&self, now: Duration) -> bool {
        now < self.suppressed_until
    }

    #[must_use]
    pub fn is_tripped(&self) -> bool {
        self.tripped
    }

    /// Stops the engine as after a clash, because another window manager has
    /// started.
    pub fn stop_now(&mut self, exit: &mut MessageWriter<AppExit>) {
        warn!("another window manager has started; stopping engine to yield control");
        self.tripped = true;
        write_conflict_exit(exit);
    }

    /// Clears tracked write state for `entity` after user-driven drag/resize or
    /// adopting an external frame so later observations do not compare against a stale slot.
    pub fn clear_write(&mut self, entity: Entity) {
        self.last_writes.remove(&entity);
    }

    /// Records a committed AX write to tiled `entity`.
    pub fn record_write(&mut self, entity: Entity, target: IRect) {
        if self.tripped {
            return;
        }
        // Keep the map bounded even across long sessions with many closed windows.
        if self.last_writes.len() >= 256 && !self.last_writes.contains_key(&entity) {
            self.last_writes.clear();
        }
        self.last_writes.insert(
            entity,
            RecentWrite {
                target,
                observed_mismatch: false,
            },
        );
    }

    /// Evaluates a settled observed frame for tiled `entity` when no user
    /// gesture, engine animation, or display transition is active.
    ///
    /// Returns `true` on the sample that trips the circuit breaker.
    pub fn observe_frame(
        &mut self,
        entity: Entity,
        window_id: WinID,
        observed: IRect,
        now: Duration,
    ) -> bool {
        self.observe_frame_with_context(entity, window_id, observed, now, false)
    }

    /// Variant of [`Self::observe_frame`] that records whether `observed`
    /// arrived during a macOS native tile-restore hold on `entity`. Multi-window
    /// conflicts still trip normally; single-window macOS tile-hold animations
    /// do not trip the single-window threshold because `TilingRestore` bounds
    /// them directly.
    pub fn observe_frame_with_context(
        &mut self,
        entity: Entity,
        window_id: WinID,
        observed: IRect,
        now: Duration,
        macos_tile_hold: bool,
    ) -> bool {
        if self.tripped || self.is_suppressed(now) {
            return false;
        }
        let Some(write) = self.last_writes.get_mut(&entity) else {
            return false;
        };
        if write.observed_mismatch {
            return false;
        }

        let pos_delta = (observed.min - write.target.min).abs().max_element();
        let size_delta = (observed.size() - write.target.size()).abs().max_element();
        if pos_delta < POS_CONFLICT_MIN_PX && size_delta < SIZE_CONFLICT_MIN_PX {
            return false;
        }

        // A window that stays where it was put but takes another size limits
        // its size, as terminals and windows with a minimum width do. It does
        // so on every write, and the layout makes room for it.
        if pos_delta <= SIZE_ONLY_ORIGIN_TOLERANCE_PX {
            return false;
        }

        // Mark this write as already observed so duplicate AX notifications
        // from one external move never inflate the reversal count.
        write.observed_mismatch = true;

        self.samples
            .retain(|sample| now.saturating_sub(sample.at) <= CONFLICT_WINDOW);
        self.samples.push(ConflictSample {
            entity,
            window_id,
            at: now,
            macos_tile_hold,
        });

        let mut per_window: EntityHashMap<usize> = EntityHashMap::default();
        let mut streaks: EntityHashMap<(Duration, usize)> = EntityHashMap::default();
        let mut max_single_window_streak = 0usize;
        for sample in &self.samples {
            *per_window.entry(sample.entity).or_insert(0) += 1;
            if !sample.macos_tile_hold {
                let entry = streaks
                    .entry(sample.entity)
                    .and_modify(|(prev, count)| {
                        if sample.at.saturating_sub(*prev) <= SINGLE_WINDOW_STREAK_GAP {
                            *count += 1;
                        } else {
                            *count = 1;
                        }
                        *prev = sample.at;
                    })
                    .or_insert((sample.at, 1));
                max_single_window_streak = max_single_window_streak.max(entry.1);
            }
        }

        let repeated_windows = per_window
            .values()
            .filter(|count| **count >= MULTI_WINDOW_REVERSALS_EACH)
            .count();
        let total = self.samples.len();

        if repeated_windows >= MULTI_WINDOW_MIN_WINDOWS
            || max_single_window_streak >= SINGLE_WINDOW_REVERSALS
        {
            self.tripped = true;
            let mut window_ids: Vec<WinID> = self.samples.iter().map(|s| s.window_id).collect();
            window_ids.sort_unstable();
            window_ids.dedup();
            warn!(
                total_reversals = total,
                repeated_windows,
                max_single_window_streak,
                ?window_ids,
                exit_code = WINDOW_CONFLICT_EXIT_CODE,
                "external window conflict detected; stopping engine to yield control"
            );
            return true;
        }

        false
    }
}

/// Suppresses window-conflict counting across macOS display changes, Space
/// switches, and system wake events.
pub fn note_conflict_transitions(
    mut events: MessageReader<Event>,
    mut conflict: ResMut<WindowConflictGuard>,
    time: Res<Time>,
) {
    let suppress = events.read().any(|event| {
        matches!(
            event,
            Event::DisplayAdded { .. }
                | Event::DisplayRemoved { .. }
                | Event::DisplayMoved { .. }
                | Event::DisplayChanged
                | Event::SpaceChanged
                | Event::SpaceCurrentChanged { .. }
                | Event::ScreenUnlocked
                | Event::SystemWoke { .. }
        )
    });
    if suppress {
        conflict.suppress_until(time.elapsed() + TRANSITION_GRACE);
    }
}

/// Run condition that returns `true` once [`WindowConflictGuard`] has tripped.
#[must_use]
pub fn conflict_tripped(conflict: Option<Res<WindowConflictGuard>>) -> bool {
    conflict.is_some_and(|guard| guard.is_tripped())
}

/// Writes the dedicated conflict exit status when the circuit breaker trips.
pub fn write_conflict_exit(exit: &mut MessageWriter<AppExit>) {
    exit.write(AppExit::from_code(WINDOW_CONFLICT_EXIT_CODE));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entity(index: u32) -> Entity {
        Entity::from_raw_u32(index).expect("non-zero test entity")
    }

    #[test]
    fn multi_window_repeated_reversals_trip_guard() {
        let mut guard = WindowConflictGuard::default();
        let a = entity(1);
        let b = entity(2);
        let slot_a = IRect::new(0, 0, 500, 800);
        let slot_b = IRect::new(500, 0, 1000, 800);
        let foreign_a = IRect::new(100, 0, 600, 800);
        let foreign_b = IRect::new(600, 0, 1100, 800);

        guard.record_write(a, slot_a);
        guard.record_write(b, slot_b);
        assert!(!guard.observe_frame(a, 10, foreign_a, Duration::from_millis(200)));
        assert!(!guard.observe_frame(b, 20, foreign_b, Duration::from_millis(200)));

        // Second round of writes + reversals across both windows trips.
        guard.record_write(a, slot_a);
        guard.record_write(b, slot_b);
        assert!(!guard.observe_frame(a, 10, foreign_a, Duration::from_millis(400)));
        assert!(guard.observe_frame(b, 20, foreign_b, Duration::from_millis(400)));
        assert!(guard.is_tripped());
    }

    #[test]
    fn eight_window_one_shot_wave_does_not_trip() {
        let mut guard = WindowConflictGuard::default();
        let t1 = Duration::from_millis(250);
        for i in 1..=8 {
            let e = entity(i);
            let id = i32::try_from(i).expect("small");
            let x = id * 300;
            guard.record_write(e, IRect::new(x, 0, x + 300, 800));
            assert!(!guard.observe_frame(e, id, IRect::new(x + 100, 0, x + 400, 800), t1));
        }
        assert!(!guard.is_tripped());
    }

    #[test]
    fn single_window_sustained_ping_pong_trips_at_threshold() {
        let mut guard = WindowConflictGuard::default();
        let a = entity(1);
        let slot = IRect::new(0, 0, 500, 800);
        let foreign = IRect::new(200, 0, 700, 800);

        for round in 0..SINGLE_WINDOW_REVERSALS {
            let t_write = Duration::from_millis(u64::try_from(round).expect("small") * 200);
            let t_obs = t_write + Duration::from_millis(80);
            guard.record_write(a, slot);
            let tripped = guard.observe_frame(a, 10, foreign, t_obs);
            assert_eq!(tripped, round + 1 == SINGLE_WINDOW_REVERSALS);
        }
        assert!(guard.is_tripped());
    }

    #[test]
    fn spaced_single_window_snaps_over_one_second_apart_do_not_trip() {
        let mut guard = WindowConflictGuard::default();
        let a = entity(1);
        let slot = IRect::new(0, 0, 500, 800);
        let foreign = IRect::new(200, 0, 700, 800);

        for round in 0..5u64 {
            let t = Duration::from_millis(round * 1100 + 100);
            guard.record_write(a, slot);
            assert!(!guard.observe_frame(a, 10, foreign, t));
        }
        assert!(!guard.is_tripped());
    }

    #[test]
    fn duplicate_notifications_for_one_write_count_once() {
        let mut guard = WindowConflictGuard::default();
        let a = entity(1);
        let slot = IRect::new(0, 0, 500, 800);
        let foreign = IRect::new(200, 0, 700, 800);

        guard.record_write(a, slot);
        for i in 0..20 {
            let t = Duration::from_millis(150 + i * 10);
            assert!(!guard.observe_frame(a, 10, foreign, t));
        }
        assert!(!guard.is_tripped());
    }

    #[test]
    fn windows_that_limit_their_size_on_every_write_do_not_trip() {
        let mut guard = WindowConflictGuard::default();
        for round in 1..=8u64 {
            let at = Duration::from_millis(round * 200);
            for i in 1..=4 {
                let e = entity(i);
                let id = i32::try_from(i).expect("small");
                let x = id * 400;
                guard.record_write(e, IRect::new(x, 0, x + 400, 800));
                assert!(!guard.observe_frame(e, id, IRect::new(x, 0, x + 520, 740), at));
            }
        }
        assert!(!guard.is_tripped());
    }

    #[test]
    fn a_move_after_a_limited_size_still_counts() {
        let mut guard = WindowConflictGuard::default();
        let slot = |x| IRect::new(x, 0, x + 400, 800);
        for round in 1..=2u64 {
            let at = Duration::from_millis(round * 200);
            for (i, x) in [(1, 0), (2, 400)] {
                let id = i32::try_from(i).expect("small");
                guard.record_write(entity(i), slot(x));
                guard.observe_frame(entity(i), id, IRect::new(x, 0, x + 520, 800), at);
                guard.observe_frame(entity(i), id, slot(x + 200), at);
            }
        }
        assert!(guard.is_tripped());
    }

    #[test]
    fn transition_grace_suppresses_and_clears_earlier_writes() {
        let mut guard = WindowConflictGuard::default();
        let t0 = Duration::from_millis(100);
        for i in 1..=3 {
            let e = entity(i);
            guard.record_write(e, IRect::new(0, 0, 400, 800));
        }
        guard.suppress_until(t0 + TRANSITION_GRACE);
        for i in 1..=3 {
            let id = i32::try_from(i).expect("small");
            assert!(!guard.observe_frame(
                entity(i),
                id,
                IRect::new(300, 0, 700, 800),
                t0 + Duration::from_millis(500),
            ));
        }
        assert!(!guard.is_tripped());
    }

    #[test]
    fn space_current_changed_triggers_conflict_transition_grace() {
        let mut app = bevy::app::App::new();
        app.add_message::<Event>()
            .init_resource::<WindowConflictGuard>()
            .init_resource::<Time>()
            .add_systems(bevy::app::Update, note_conflict_transitions);

        {
            let mut guard = app.world_mut().resource_mut::<WindowConflictGuard>();
            for i in 1..=3 {
                guard.record_write(entity(i), IRect::new(0, 0, 400, 800));
            }
        }
        app.world_mut()
            .write_message(Event::SpaceCurrentChanged { space_id: 2 });
        app.update();

        let mut guard = app.world_mut().resource_mut::<WindowConflictGuard>();
        for i in 1..=3 {
            let id = i32::try_from(i).expect("small");
            assert!(!guard.observe_frame(
                entity(i),
                id,
                IRect::new(300, 0, 700, 800),
                Duration::from_millis(500),
            ));
        }
        assert!(!guard.is_tripped());
    }

    #[test]
    fn screen_unlocked_triggers_conflict_transition_grace() {
        let mut app = bevy::app::App::new();
        app.add_message::<Event>()
            .init_resource::<WindowConflictGuard>()
            .init_resource::<Time>()
            .add_systems(bevy::app::Update, note_conflict_transitions);

        {
            let mut guard = app.world_mut().resource_mut::<WindowConflictGuard>();
            for i in 1..=3 {
                guard.record_write(entity(i), IRect::new(0, 0, 400, 800));
            }
        }
        app.world_mut().write_message(Event::ScreenUnlocked);
        app.update();

        let mut guard = app.world_mut().resource_mut::<WindowConflictGuard>();
        for i in 1..=3 {
            let id = i32::try_from(i).expect("small");
            assert!(!guard.observe_frame(
                entity(i),
                id,
                IRect::new(300, 0, 700, 800),
                Duration::from_millis(500),
            ));
        }
        assert!(!guard.is_tripped());
    }
}
