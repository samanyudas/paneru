use super::*;
use crate::test_support::{prop_multiplier, prop_seed};

/// One swipe and the contacts that it follows.
struct SwipeAccumulator<I> {
    contacts: Contacts<I>,
    swipe: Swipe,
}

impl<I> Default for SwipeAccumulator<I> {
    fn default() -> Self {
        Self {
            contacts: Contacts::default(),
            swipe: Swipe::default(),
        }
    }
}

impl<I> SwipeAccumulator<I> {
    fn sample(
        &mut self,
        touches: Vec<SwipeSample<I>>,
        fingers: usize,
        vertical: bool,
        now: Instant,
        same_identity: impl Fn(&I, &I) -> bool,
    ) -> SwipeSampleOutcome {
        self.contacts.follow(touches, now, &same_identity);
        let axes = [SwipeAxis::Horizontal, SwipeAxis::Vertical];
        let axes = &axes[..=usize::from(vertical)];
        self.swipe.sample(&mut self.contacts, fingers, axes, now)
    }

    fn is_active(&self) -> bool {
        self.swipe.is_active()
    }
}

fn three_fingers(x: f64) -> Vec<SwipeSample<usize>> {
    // 360 pt wide (~127 mm), 240 pt tall (~84.7 mm): typical MacBook trackpad.
    (0..3)
        .map(|identity| SwipeSample {
            identity,
            x,
            y: 0.0,
            device_width_points: 360.0,
            device_height_points: 240.0,
            resting: false,
        })
        .collect()
}

fn three_fingers_144(x: f64) -> Vec<SwipeSample<usize>> {
    // 144 pt wide = 50.8 mm; 0.05 normalized = 2.54 mm (> ARM_DISTANCE_MM).
    (0..3)
        .map(|identity| SwipeSample {
            identity,
            x,
            y: 0.0,
            device_width_points: 144.0,
            device_height_points: 144.0,
            resting: false,
        })
        .collect()
}

fn assert_horizontal(outcome: SwipeSampleOutcome, expected: f64) {
    let SwipeSampleOutcome::Movement {
        movement: SwipeMovement::Horizontal { delta, .. },
        ..
    } = outcome
    else {
        panic!("expected horizontal swipe, got {outcome:?}");
    };
    assert!((delta - expected).abs() < 1e-12, "{delta} != {expected}");
}

/// Commits a horizontal swipe on `swipe` using `three_fingers_144` so
/// subsequent assertions can test active-state continuation behavior.
fn commit_horizontal(swipe: &mut SwipeAccumulator<usize>, now: Instant) -> f64 {
    assert_eq!(
        swipe.sample(three_fingers_144(0.0), 3, false, now, |a, b| a == b),
        SwipeSampleOutcome::Pending
    );
    // 0.05 * 50.8 mm = 2.54 mm >= ARM_DISTANCE_MM (2.2 mm)
    let outcome = swipe.sample(three_fingers_144(0.05), 3, false, now, |a, b| a == b);
    assert!(matches!(
        outcome,
        SwipeSampleOutcome::Movement {
            movement: SwipeMovement::Horizontal { .. },
            just_committed: true
        }
    ));
    0.05
}

#[test]
fn commit_emits_smooth_frame_delta_and_full_arming_physical_distance() {
    let now = Instant::now();
    let mut swipe = SwipeAccumulator::default();
    assert_eq!(
        swipe.sample(three_fingers_144(0.0), 3, false, now, |a, b| a == b),
        SwipeSampleOutcome::Pending
    );
    // 0.04 * 50.8 mm = 2.032 mm (still arming)
    assert_eq!(
        swipe.sample(three_fingers_144(0.04), 3, false, now, |a, b| a == b),
        SwipeSampleOutcome::Pending
    );
    // 0.05 * 50.8 mm = 2.54 mm (commits on this 0.01 step)
    let outcome = swipe.sample(three_fingers_144(0.05), 3, false, now, |a, b| a == b);
    let SwipeSampleOutcome::Movement {
        movement: SwipeMovement::Horizontal { delta, distance_cm },
        just_committed,
    } = outcome
    else {
        panic!("expected horizontal commit, got {outcome:?}");
    };
    assert!(just_committed);
    // Continuous delta is only the final frame (prev 0.04 -> cur 0.05), avoiding a velocity spike.
    assert!((delta + 0.03).abs() < 1e-12, "got {delta}");
    // Paging physical distance preserves the full 2.54 mm = 0.254 cm travel from start_anchors.
    let cm = distance_cm.expect("valid distance_cm");
    assert!((cm + 0.254).abs() < 1e-12, "got {cm}");
}

#[test]
fn slow_finger_motion_accumulates_after_commit() {
    let now = Instant::now();
    let mut swipe = SwipeAccumulator::default();
    let base = commit_horizontal(&mut swipe, now);
    assert_eq!(
        swipe.sample(three_fingers_144(base + 0.0002), 3, false, now, |a, b| a
            == b),
        SwipeSampleOutcome::Pending
    );
    assert_eq!(
        swipe.sample(three_fingers_144(base + 0.0004), 3, false, now, |a, b| a
            == b),
        SwipeSampleOutcome::Pending
    );
    assert_horizontal(
        swipe.sample(three_fingers_144(base + 0.0006), 3, false, now, |a, b| {
            a == b
        }),
        -0.0018,
    );
    assert_eq!(
        swipe.sample(three_fingers_144(base + 0.0008), 3, false, now, |a, b| a
            == b),
        SwipeSampleOutcome::Pending
    );
    assert_horizontal(
        swipe.sample(three_fingers_144(base + 0.0012), 3, false, now, |a, b| {
            a == b
        }),
        -0.0018,
    );
}

#[test]
fn subthreshold_reversal_cancels_without_emitting_a_swipe() {
    let now = Instant::now();
    let mut swipe = SwipeAccumulator::default();
    swipe.sample(three_fingers(0.0), 3, false, now, |a, b| a == b);
    assert_eq!(
        swipe.sample(three_fingers(0.005), 3, false, now, |a, b| a == b),
        SwipeSampleOutcome::Pending
    );
    assert_eq!(
        swipe.sample(three_fingers(0.001), 3, false, now, |a, b| a == b),
        SwipeSampleOutcome::Pending
    );
    assert_eq!(
        swipe.sample(three_fingers(0.0), 3, false, now, |a, b| a == b),
        SwipeSampleOutcome::Pending
    );
}

#[test]
fn new_gesture_discards_unconsumed_motion() {
    let now = Instant::now();
    let mut swipe = SwipeAccumulator::default();
    swipe.sample(three_fingers_144(0.0), 3, false, now, |a, b| a == b);
    assert_eq!(
        swipe.sample(three_fingers_144(0.04), 3, false, now, |a, b| a == b),
        SwipeSampleOutcome::Pending
    );
    swipe = SwipeAccumulator::default();
    assert_eq!(
        swipe.sample(three_fingers_144(0.04), 3, false, now, |a, b| a == b),
        SwipeSampleOutcome::Pending
    );
    assert_eq!(
        swipe.sample(three_fingers_144(0.05), 3, false, now, |a, b| a == b),
        SwipeSampleOutcome::Pending
    );
}

#[test]
fn finger_replacement_ends_active_swipe() {
    let now = Instant::now();
    let mut swipe = SwipeAccumulator::default();
    let base = commit_horizontal(&mut swipe, now);
    let mut replacement = three_fingers_144(base + 0.002);
    replacement[2].identity = 3;
    assert_eq!(
        swipe.sample(replacement, 3, false, now, |a, b| a == b),
        SwipeSampleOutcome::Ended
    );
    assert!(!swipe.is_active());
}

#[test]
fn finger_order_changes_do_not_reset_a_slow_swipe() {
    let now = Instant::now();
    let mut swipe = SwipeAccumulator::default();
    let base = commit_horizontal(&mut swipe, now);
    let mut first = three_fingers_144(base + 0.0003);
    first.reverse();
    assert_eq!(
        swipe.sample(first, 3, false, now, |a, b| a == b),
        SwipeSampleOutcome::Pending
    );
    assert_horizontal(
        swipe.sample(three_fingers_144(base + 0.0006), 3, false, now, |a, b| {
            a == b
        }),
        -0.0018,
    );
}

#[test]
fn sustained_swipe_continues_when_one_finger_lags() {
    let now = Instant::now();
    let mut swipe = SwipeAccumulator::default();
    let base = commit_horizontal(&mut swipe, now);

    let mut next = three_fingers_144(base + 0.002);
    next[2].x = base;
    assert_horizontal(swipe.sample(next, 3, false, now, |a, b| a == b), -0.004);

    let mut next = three_fingers_144(base + 0.004);
    next[2].x = base;
    assert_horizontal(swipe.sample(next, 3, false, now, |a, b| a == b), -0.004);
}

#[test]
fn stationary_thumb_with_two_moving_fingers_never_arms() {
    let now = Instant::now();
    let mut swipe = SwipeAccumulator::default();
    // Thumb is finger 0 at top-left (0.05, 0.92), stationary.
    let mut start = three_fingers(0.5);
    start[0].x = 0.05;
    start[0].y = 0.92;
    assert_eq!(
        swipe.sample(start.clone(), 3, false, now, |a, b| a == b),
        SwipeSampleOutcome::Pending
    );

    // Two scrolling fingers drift 4 mm horizontally while thumb stays still.
    let mut step1 = start.clone();
    step1[1].x += 0.032; // ~4.1 mm on 127 mm pad
    step1[2].x += 0.032;
    assert_eq!(
        swipe.sample(step1, 3, false, now, |a, b| a == b),
        SwipeSampleOutcome::Pending
    );
    assert!(!swipe.is_active());

    // Continued 2-finger horizontal scroll (> 8 mm) latches Rejected.
    let mut step2 = start;
    step2[1].x += 0.08; // ~10.2 mm
    step2[2].x += 0.08;
    assert_eq!(
        swipe.sample(step2, 3, false, now, |a, b| a == b),
        SwipeSampleOutcome::Rejected
    );
    assert!(!swipe.is_active());
}

#[test]
fn passive_thumb_roll_below_coherence_ratio_never_arms() {
    let now = Instant::now();
    let mut swipe = SwipeAccumulator::default();
    let start = three_fingers(0.5);
    swipe.sample(start.clone(), 3, false, now, |a, b| a == b);

    // Two fingers move 6 mm horizontally while thumb passively rolls 1 mm (< 25% of 6 mm).
    let mut next = start;
    next[0].x += 1.0 / 127.0;
    next[1].x += 6.0 / 127.0;
    next[2].x += 6.0 / 127.0;
    assert_eq!(
        swipe.sample(next, 3, false, now, |a, b| a == b),
        SwipeSampleOutcome::Pending
    );
    assert!(!swipe.is_active());
}

#[test]
fn vertical_two_finger_scroll_with_thumb_latches_rejected_against_later_wobble() {
    let now = Instant::now();
    let mut swipe = SwipeAccumulator::default();
    let start = three_fingers(0.5);
    swipe.sample(start.clone(), 3, false, now, |a, b| a == b);

    // Vertical scroll: two fingers move 5 mm vertically with vertical disabled.
    let mut vertical = start.clone();
    vertical[1].y += 5.0 / 84.7;
    vertical[2].y += 5.0 / 84.7;
    assert_eq!(
        swipe.sample(vertical.clone(), 3, false, now, |a, b| a == b),
        SwipeSampleOutcome::Rejected
    );

    // Subsequent horizontal wobble of all 3 fingers stays Rejected until lift.
    let mut wobble = vertical;
    for f in &mut wobble {
        f.x += 5.0 / 127.0;
    }
    assert_eq!(
        swipe.sample(wobble, 3, false, now, |a, b| a == b),
        SwipeSampleOutcome::Rejected
    );
    assert!(!swipe.is_active());
}

#[test]
fn resting_palm_plus_three_moving_fingers_commits_and_ignores_palm() {
    let now = Instant::now();
    let mut swipe = SwipeAccumulator::default();
    // Palm is identity 99 at bottom-left, stationary; fingers 0, 1, 2 swipe.
    let mut start = three_fingers(0.5);
    start.push(SwipeSample {
        identity: 99,
        x: 0.05,
        y: 0.05,
        device_width_points: 360.0,
        device_height_points: 240.0,
        resting: false,
    });
    assert_eq!(
        swipe.sample(start.clone(), 3, false, now, |a, b| a == b),
        SwipeSampleOutcome::Pending
    );

    // Three fingers move 3 mm horizontally; palm stays still.
    let mut moved = start.clone();
    for f in &mut moved[0..3] {
        f.x += 3.0 / 127.0;
    }
    let outcome = swipe.sample(moved.clone(), 3, false, now, |a, b| a == b);
    assert!(matches!(
        outcome,
        SwipeSampleOutcome::Movement {
            movement: SwipeMovement::Horizontal { .. },
            just_committed: true
        }
    ));
    assert!(swipe.is_active());

    // Palm lifts mid-swipe while the 3 committed fingers keep moving: swipe continues.
    let mut palm_lifted = moved[0..3].to_vec();
    for f in &mut palm_lifted {
        f.x += 2.0 / 127.0;
    }
    assert!(matches!(
        swipe.sample(palm_lifted, 3, false, now, |a, b| a == b),
        SwipeSampleOutcome::Movement {
            movement: SwipeMovement::Horizontal { .. },
            just_committed: false
        }
    ));
}

#[test]
fn four_coherent_moving_fingers_do_not_trigger_three_finger_swipe() {
    let now = Instant::now();
    let mut swipe = SwipeAccumulator::default();
    let four = |x| {
        (0..4)
            .map(|identity| SwipeSample {
                identity,
                x,
                y: 0.5,
                device_width_points: 360.0,
                device_height_points: 240.0,
                resting: false,
            })
            .collect::<Vec<_>>()
    };
    swipe.sample(four(0.5), 3, false, now, |a, b| a == b);
    assert_eq!(
        swipe.sample(four(0.5 + 4.0 / 127.0), 3, false, now, |a, b| a == b),
        SwipeSampleOutcome::Outnumbered
    );
    assert!(!swipe.is_active());
    assert_eq!(
        swipe.sample(four(0.5 + 10.0 / 127.0), 3, false, now, |a, b| a == b),
        SwipeSampleOutcome::Rejected
    );
    assert!(!swipe.is_active());
}

#[test]
fn edge_flicker_retouch_within_window_recommits_immediately() {
    let t0 = Instant::now();
    let mut swipe = SwipeAccumulator::default();
    commit_horizontal(&mut swipe, t0);
    assert_eq!(
        swipe.sample(
            Vec::new(),
            3,
            false,
            t0 + Duration::from_millis(10),
            |a, b| a == b
        ),
        SwipeSampleOutcome::Ended
    );

    // Fingers return 20 ms later (within 40 ms RETOUCH_WINDOW).
    let t_retouch = t0 + Duration::from_millis(30);
    assert_eq!(
        swipe.sample(three_fingers_144(0.2), 3, false, t_retouch, |a, b| a == b),
        SwipeSampleOutcome::Resumed
    );
    assert!(swipe.is_active());
    assert_horizontal(
        swipe.sample(three_fingers_144(0.201), 3, false, t_retouch, |a, b| a == b),
        -0.003,
    );
}

#[test]
fn retouch_after_window_requires_arming_again() {
    let t0 = Instant::now();
    let mut swipe = SwipeAccumulator::default();
    commit_horizontal(&mut swipe, t0);
    assert_eq!(
        swipe.sample(Vec::new(), 3, false, t0, |a, b| a == b),
        SwipeSampleOutcome::Ended
    );

    // Fingers return 100 ms later (past 40 ms RETOUCH_WINDOW).
    let t_later = t0 + Duration::from_millis(100);
    assert_eq!(
        swipe.sample(three_fingers_144(0.2), 3, false, t_later, |a, b| a == b),
        SwipeSampleOutcome::Pending
    );
    assert!(!swipe.is_active());
}

#[test]
fn fast_vertical_motion_commits_when_vertical_enabled() {
    let now = Instant::now();
    let mut swipe = SwipeAccumulator::default();
    let vertical = |y| {
        (0..3)
            .map(|identity| SwipeSample {
                identity,
                x: 0.0,
                y,
                device_width_points: 144.0,
                device_height_points: 144.0,
                resting: false,
            })
            .collect()
    };
    swipe.sample(vertical(0.0), 3, true, now, |a, b| a == b);
    let outcome = swipe.sample(vertical(0.05), 3, true, now, |a, b| a == b);
    let SwipeSampleOutcome::Movement {
        movement: SwipeMovement::Vertical(delta),
        just_committed,
    } = outcome
    else {
        panic!("expected vertical swipe, got {outcome:?}");
    };
    assert!(just_committed);
    assert!((delta + 0.15).abs() < 1e-12);
}

#[test]
fn thumb_that_rolls_then_stops_does_not_commit_with_two_scrolling_fingers() {
    let now = Instant::now();
    let mut swipe = SwipeAccumulator::default();
    let start = three_fingers(0.5);
    swipe.sample(start.clone(), 3, false, now, |a, b| a == b);

    // Frame 1: thumb rolls 1.0 mm, two fingers move 1.5 mm.
    let mut step1 = start.clone();
    step1[0].x += 1.0 / 127.0;
    step1[1].x += 1.5 / 127.0;
    step1[2].x += 1.5 / 127.0;
    assert_eq!(
        swipe.sample(step1.clone(), 3, false, now, |a, b| a == b),
        SwipeSampleOutcome::Pending
    );

    // Frame 2: thumb barely drifts 0.01 mm while two scrolling fingers reach 3.0 mm
    // (mean 2.34 mm >= 2.2 mm, min 1.01 mm >= 0.8 mm and >= 25% of 3.0 mm, but
    // frame drift 0.01 mm < 25% of the scrolling fingers' 1.5 mm frame step).
    let mut step2 = step1;
    step2[0].x += 0.01 / 127.0;
    step2[1].x = start[1].x + 3.0 / 127.0;
    step2[2].x = start[2].x + 3.0 / 127.0;
    assert_eq!(
        swipe.sample(step2.clone(), 3, false, now, |a, b| a == b),
        SwipeSampleOutcome::Pending
    );
    assert!(!swipe.is_active());

    // Frames 3..18: as the 2-finger scroll slows, all three contacts drift 0.01 mm
    // together every 10 ms for 16 frames. Because RECENT_MOTION_WINDOW (60 ms)
    // bounds accumulation, it never reaches MIN_COMMIT_FRAME_MM and never commits.
    let mut step = step2;
    for frame in 1..=16 {
        for f in &mut step {
            f.x += 0.01 / 127.0;
        }
        assert_eq!(
            swipe.sample(
                step.clone(),
                3,
                false,
                now + Duration::from_millis(frame * 10),
                |a, b| a == b
            ),
            SwipeSampleOutcome::Pending
        );
        assert!(!swipe.is_active());
    }

    // Frame 19: after a 160 ms gap, a single 0.16 mm drift on all three contacts
    // expires the stale reference before checking commit, so it still does not commit.
    for f in &mut step {
        f.x += 0.16 / 127.0;
    }
    assert_eq!(
        swipe.sample(step, 3, false, now + Duration::from_millis(320), |a, b| a
            == b),
        SwipeSampleOutcome::Pending
    );
    assert!(!swipe.is_active());
}

#[test]
fn fourth_contact_moving_vertically_blocks_three_finger_horizontal_commit() {
    let now = Instant::now();
    let mut swipe = SwipeAccumulator::default();
    let mut start = three_fingers(0.5);
    start.push(SwipeSample {
        identity: 99,
        x: 0.2,
        y: 0.5,
        device_width_points: 360.0,
        device_height_points: 240.0,
        resting: false,
    });
    swipe.sample(start.clone(), 3, false, now, |a, b| a == b);

    let mut moved = start;
    for f in &mut moved[0..3] {
        f.x += 3.0 / 127.0;
    }
    moved[3].y += 3.0 / 84.7;
    assert_eq!(
        swipe.sample(moved, 3, false, now, |a, b| a == b),
        SwipeSampleOutcome::Pending
    );
    assert!(!swipe.is_active());
}

#[test]
fn extra_contact_joining_mid_swipe_ends_active_swipe() {
    let now = Instant::now();
    let mut swipe = SwipeAccumulator::default();
    let mut start = three_fingers(0.5);
    start.push(SwipeSample {
        identity: 99,
        x: 0.05,
        y: 0.05,
        device_width_points: 360.0,
        device_height_points: 240.0,
        resting: false,
    });
    swipe.sample(start.clone(), 3, false, now, |a, b| a == b);

    let mut moved = start;
    for f in &mut moved[0..3] {
        f.x += 3.0 / 127.0;
    }
    assert!(matches!(
        swipe.sample(moved.clone(), 3, false, now, |a, b| a == b),
        SwipeSampleOutcome::Movement {
            just_committed: true,
            ..
        }
    ));

    // Now the 4th contact starts moving >= ARM_DISTANCE_MM.
    moved[3].x += 3.0 / 127.0;
    assert_eq!(
        swipe.sample(moved.clone(), 3, false, now, |a, b| a == b),
        SwipeSampleOutcome::Outnumbered
    );
    assert!(!swipe.is_active());

    // Same four contacts stay rejected even if the 4th pauses while the other 3 keep moving.
    for f in &mut moved[0..3] {
        f.x += 4.0 / 127.0;
    }
    assert_eq!(
        swipe.sample(moved, 3, false, now, |a, b| a == b),
        SwipeSampleOutcome::Rejected
    );
    assert!(!swipe.is_active());
}

#[test]
fn retouch_without_began_flag_emits_resumed() {
    let t0 = Instant::now();
    let mut swipe = SwipeAccumulator::default();
    commit_horizontal(&mut swipe, t0);
    assert_eq!(
        swipe.sample(
            Vec::new(),
            3,
            false,
            t0 + Duration::from_millis(10),
            |a, b| a == b
        ),
        SwipeSampleOutcome::Ended
    );

    let t_retouch = t0 + Duration::from_millis(25);
    assert_eq!(
        swipe.sample(three_fingers_144(0.2), 3, false, t_retouch, |a, b| a == b),
        SwipeSampleOutcome::Resumed
    );
    assert!(swipe.is_active());
}

#[test]
fn uneven_vertical_frame_stays_pending_and_commits_on_next_coherent_frame() {
    let now = Instant::now();
    let mut swipe = SwipeAccumulator::default();
    let mut start = three_fingers(0.5);
    start.push(SwipeSample {
        identity: 99,
        x: 0.05,
        y: 0.05,
        device_width_points: 360.0,
        device_height_points: 240.0,
        resting: false,
    });
    swipe.sample(start.clone(), 3, true, now, |a, b| a == b);

    // Frame 1: all 3 fingers move 2.0 mm vertically (still < 2.2 mm).
    let mut step1 = start.clone();
    for f in &mut step1[0..3] {
        f.y += 2.0 / 84.7;
    }
    assert_eq!(
        swipe.sample(step1, 3, true, now, |a, b| a == b),
        SwipeSampleOutcome::Pending
    );

    // Frame 2: uneven jump to [8.1, 8.1, 2.8] mm with 8.1 mm sideways on finger 0;
    // still vertically dominant, fails only recent-motion coherence, so it must stay
    // Pending (not fall through to horizontal rejection).
    let mut step2 = start;
    step2[0].x += 8.1 / 127.0;
    step2[0].y += 8.1 / 84.7;
    step2[1].y += 8.1 / 84.7;
    step2[2].y += 2.8 / 84.7;
    assert_eq!(
        swipe.sample(step2.clone(), 3, true, now, |a, b| a == b),
        SwipeSampleOutcome::Pending
    );

    // Frame 3: all 3 fingers move 1.0 mm vertically together -> commits cleanly.
    let mut step3 = step2;
    for f in &mut step3[0..3] {
        f.y += 1.0 / 84.7;
    }
    assert!(matches!(
        swipe.sample(step3, 3, true, now, |a, b| a == b),
        SwipeSampleOutcome::Movement {
            movement: SwipeMovement::Vertical(_),
            just_committed: true
        }
    ));
}

#[test]
fn participating_fourth_contact_rejects_vertical_swipe_even_if_it_returns() {
    let now = Instant::now();
    let mut swipe = SwipeAccumulator::default();
    let mut start = three_fingers(0.5);
    start.push(SwipeSample {
        identity: 99,
        x: 0.2,
        y: 0.5,
        device_width_points: 360.0,
        device_height_points: 240.0,
        resting: false,
    });
    swipe.sample(start.clone(), 3, true, now, |a, b| a == b);

    // Four contacts at vertical offsets [9, 9, 9, -4] mm after a 100 ms gap
    // (past RECENT_MOTION_WINDOW) -> 4th contact is moving, so this must still
    // Reject rather than returning Pending on reference expiry.
    let mut step1 = start.clone();
    for f in &mut step1[0..3] {
        f.y += 9.0 / 84.7;
    }
    step1[3].y -= 4.0 / 84.7;
    assert_eq!(
        swipe.sample(step1, 3, true, now + Duration::from_millis(100), |a, b| a
            == b),
        SwipeSampleOutcome::Rejected
    );

    // Even if the 4th contact returns to 0 on the next frame ([10, 10, 10, 0] mm),
    // the rejected touch set stays rejected.
    let mut step2 = start;
    for f in &mut step2[0..3] {
        f.y += 10.0 / 84.7;
    }
    assert_eq!(
        swipe.sample(step2, 3, true, now + Duration::from_millis(110), |a, b| a
            == b),
        SwipeSampleOutcome::Rejected
    );
    assert!(!swipe.is_active());
}

#[test]
fn ambiguous_diagonal_vertical_candidate_stays_pending_then_commits() {
    let now = Instant::now();
    let mut swipe = SwipeAccumulator::default();
    let mut start = three_fingers(0.5);
    start.push(SwipeSample {
        identity: 99,
        x: 0.05,
        y: 0.05,
        device_width_points: 360.0,
        device_height_points: 240.0,
        resting: false,
    });
    swipe.sample(start.clone(), 3, true, now, |a, b| a == b);

    // 3 fingers reach 7 mm sideways and 9 mm vertically with a stationary palm:
    // fails AXIS_DOMINANCE (9 < 1.5 * 7 = 10.5), must stay Pending (not Rejected).
    let mut step1 = start;
    for f in &mut step1[0..3] {
        f.x += 7.0 / 127.0;
        f.y += 9.0 / 84.7;
    }
    assert_eq!(
        swipe.sample(step1.clone(), 3, true, now, |a, b| a == b),
        SwipeSampleOutcome::Pending
    );

    // Next frame moves 3 mm further vertically (12 mm >= 1.5 * 7 = 10.5 mm) -> commits.
    let mut step2 = step1;
    for f in &mut step2[0..3] {
        f.y += 3.0 / 84.7;
    }
    assert!(matches!(
        swipe.sample(step2, 3, true, now, |a, b| a == b),
        SwipeSampleOutcome::Movement {
            movement: SwipeMovement::Vertical(_),
            just_committed: true
        }
    ));
}

#[test]
fn participating_fourth_contact_rejects_horizontal_swipe_even_if_it_returns() {
    let now = Instant::now();
    let mut swipe = SwipeAccumulator::default();
    let mut start = three_fingers(0.5);
    start.push(SwipeSample {
        identity: 99,
        x: 0.2,
        y: 0.5,
        device_width_points: 360.0,
        device_height_points: 240.0,
        resting: false,
    });
    swipe.sample(start.clone(), 3, false, now, |a, b| a == b);

    // Horizontal offsets [9, 9, 9, -4] mm -> 4th contact moved, must Reject.
    let mut step1 = start.clone();
    for f in &mut step1[0..3] {
        f.x += 9.0 / 127.0;
    }
    step1[3].x -= 4.0 / 127.0;
    assert_eq!(
        swipe.sample(step1, 3, false, now, |a, b| a == b),
        SwipeSampleOutcome::Rejected
    );

    // Even if the 4th contact returns to 0 on the next frame ([10, 10, 10, 0] mm),
    // the rejected touch set stays rejected.
    let mut step2 = start;
    for f in &mut step2[0..3] {
        f.x += 10.0 / 127.0;
    }
    assert_eq!(
        swipe.sample(step2, 3, false, now, |a, b| a == b),
        SwipeSampleOutcome::Rejected
    );
    assert!(!swipe.is_active());
}

fn horizontal_key(verb: &str, side: crate::commands::Side, repeat: bool) -> Event {
    let chord = if verb == "swap" {
        "ctrl+alt+shift"
    } else {
        "ctrl+alt"
    };
    let (key, code) = if side == crate::commands::Side::West {
        ("leftarrow", 123)
    } else {
        ("rightarrow", 124)
    };
    let config = Config::try_from(
        format!(
            "[options]\n[bindings]\nwindow_{verb}_{} = '{chord}-{key}'\n",
            side.token()
        )
        .as_str(),
    )
    .expect("valid keyboard config");
    let (sender, receiver) = EventSender::new();
    let trust = crate::manager::AccessibilityTrust::for_test(
        std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
        || true,
    );
    let handler = InputHandler::new(sender, config, trust);
    let flags = if verb == "swap" {
        0x00ae_0023
    } else {
        0x00ac_0021
    };
    assert!(handler.handle_keypress(code, CGEventFlags(flags), repeat));
    receiver.try_recv().expect("keyboard command")
}

/// What the engine gets for a key that is bound to `verb`, when it is pressed
/// and while it is held.
fn press_and_hold(verb: &str) -> [Option<Event>; 2] {
    let config = Config::try_from(
        format!("[options]\n[bindings]\nwindow_{verb} = 'ctrl+alt-rightarrow'\n").as_str(),
    )
    .expect("valid keyboard config");
    let (sender, receiver) = EventSender::new();
    let trust = crate::manager::AccessibilityTrust::for_test(
        std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
        || true,
    );
    let handler = InputHandler::new(sender, config, trust);
    [false, true].map(|repeat| {
        assert!(handler.handle_keypress(124, CGEventFlags(0x00ac_0021), repeat));
        receiver.try_recv().ok()
    })
}

#[test]
fn keys_reach_the_desktop_commands() {
    use crate::ecs::workspace::desktops::is_desktop_operation;
    for verb in [
        "virtual_south",
        "virtualnum_2",
        "virtualadd",
        "virtualclose",
        "virtualmove_2",
        "virtualsend_south",
    ] {
        let [pressed, _] = press_and_hold(verb);
        assert!(
            matches!(
                &pressed,
                Some(Event::Command { command: Command::Window(operation) })
                    if is_desktop_operation(operation)
            ),
            "`{verb}` sends {pressed:?}"
        );
    }
}

/// macOS repeats a key that is held. One press adds or closes one desktop.
#[test]
fn a_held_key_adds_or_closes_one_desktop() {
    for verb in ["virtualadd", "virtualclose"] {
        let [pressed, held] = press_and_hold(verb);
        assert!(pressed.is_some(), "`{verb}` sends its command");
        assert!(held.is_none(), "`{verb}` sends {held:?} while it is held");
    }
}

#[test]
fn plain_focus_key_crosses_a_touching_display_at_the_strip_end() {
    use crate::commands::Side;
    use crate::tests::*;
    use bevy::math::{IRect, IVec2};
    for side in [Side::West, Side::East] {
        let x = if side == Side::West {
            -EXT_DISPLAY_WIDTH
        } else {
            TEST_DISPLAY_WIDTH
        };
        let bounds = IRect::from_corners(
            IVec2::new(x, 0),
            IVec2::new(x + EXT_DISPLAY_WIDTH, EXT_DISPLAY_HEIGHT),
        );
        let mut harness = TestHarness::new()
            .with_windows(1)
            .with_display(EXT_DISPLAY_ID, bounds, vec![EXT_WORKSPACE_ID])
            .with_window(100, |window| {
                window.workspace_id = EXT_WORKSPACE_ID;
                window.frame = bounds;
            });
        harness.run(vec![
            Event::MenuOpened { window_id: 0 },
            horizontal_key("focus", side, false),
        ]);
        crate::assert_focused!(harness.world(), 100);
    }
}

#[test]
fn plain_move_key_crosses_a_touching_display_at_the_strip_end() {
    use crate::commands::Side;
    use crate::ecs::layout::LayoutStrip;
    use crate::tests::*;
    use bevy::math::{IRect, IVec2};
    for side in [Side::West, Side::East] {
        let x = if side == Side::West {
            -EXT_DISPLAY_WIDTH
        } else {
            TEST_DISPLAY_WIDTH
        };
        let bounds = IRect::from_corners(
            IVec2::new(x, 0),
            IVec2::new(x + EXT_DISPLAY_WIDTH, EXT_DISPLAY_HEIGHT),
        );
        let mut harness = TestHarness::new().with_windows(1).with_display(
            EXT_DISPLAY_ID,
            bounds,
            vec![EXT_WORKSPACE_ID],
        );
        harness.run(vec![
            Event::MenuOpened { window_id: 0 },
            horizontal_key("swap", side, false),
        ]);
        let world = harness.world();
        let entity = find_window_entity(0, world);
        assert!(
            world
                .query::<&LayoutStrip>()
                .iter(world)
                .any(|strip| strip.id() == EXT_WORKSPACE_ID && strip.contains(entity)),
            "plain move crosses {side:?}"
        );
        crate::assert_focused!(world, 0);
    }
}

#[test]
fn repeated_plain_keyboard_events_do_not_cross_a_touching_display() {
    use crate::commands::Side;
    use crate::ecs::layout::LayoutStrip;
    use crate::tests::*;
    use bevy::math::{IRect, IVec2};
    for side in [Side::West, Side::East] {
        for verb in ["focus", "swap"] {
            let x = if side == Side::West {
                -EXT_DISPLAY_WIDTH
            } else {
                TEST_DISPLAY_WIDTH
            };
            let bounds = IRect::from_corners(
                IVec2::new(x, 0),
                IVec2::new(x + EXT_DISPLAY_WIDTH, EXT_DISPLAY_HEIGHT),
            );
            let mut harness = TestHarness::new()
                .with_windows(1)
                .with_display(EXT_DISPLAY_ID, bounds, vec![EXT_WORKSPACE_ID])
                .with_window(100, |window| {
                    window.workspace_id = EXT_WORKSPACE_ID;
                    window.frame = bounds;
                });
            harness.run(vec![
                Event::MenuOpened { window_id: 0 },
                horizontal_key(verb, side, true),
            ]);
            let world = harness.world();
            let entity = find_window_entity(0, world);
            assert!(
                world
                    .query::<&LayoutStrip>()
                    .iter(world)
                    .any(|strip| strip.id() == TEST_WORKSPACE_ID && strip.contains(entity))
            );
            crate::assert_focused!(world, 0);
        }
    }
}

fn step_config(extra: &str) -> Config {
    Config::try_from(
        format!(
            "[options]\n[bindings]\n[swipe.scroll]\nmodifier = 'alt'\nwindow_step = true\n{extra}"
        )
        .as_str(),
    )
    .expect("valid test config")
}

#[test]
fn wheel_steps_use_delta_sign_and_configured_direction() {
    for reversed in [false, true] {
        let config = step_config(if reversed {
            "[swipe.gesture]\ndirection = 'Reversed'\n"
        } else {
            ""
        });
        for delta in [0.1, 1.0, 3.0, 120.0] {
            for signed_delta in [delta, -delta] {
                let direction = scroll_step_direction(&config, signed_delta);
                let expected = if (signed_delta > 0.0) == reversed {
                    Direction::West
                } else {
                    Direction::East
                };
                assert_eq!(direction, expected);
            }
        }
    }
}

#[test]
fn horizontal_scroll_delta_matches_swipe_sign_across_macos_direction_settings() {
    // Trackpad fingers moving left:
    // - macOS Natural scrolling ON (`inverted = true`): CGEvent reports h_delta < 0.
    // - macOS Natural scrolling OFF (`inverted = false`): CGEvent reports h_delta > 0.
    // Both must normalize to positive, matching `Event::Swipe` (previous.x - current.x > 0).
    assert!((horizontal_scroll_delta(-2.5, 0.0, true, true) - 2.5).abs() < f64::EPSILON);
    assert!((horizontal_scroll_delta(2.5, 0.0, true, false) - 2.5).abs() < f64::EPSILON);

    // Trackpad fingers moving right normalize to negative.
    assert!((horizontal_scroll_delta(2.5, 0.0, true, true) + 2.5).abs() < f64::EPSILON);
    assert!((horizontal_scroll_delta(-2.5, 0.0, true, false) + 2.5).abs() < f64::EPSILON);

    // Discrete mouse horizontal/vertical wheels: negative macOS delta means forward -> positive.
    assert!((horizontal_scroll_delta(-1.0, 0.0, false, false) - 1.0).abs() < f64::EPSILON);
    assert!((horizontal_scroll_delta(0.0, -1.0, false, false) - 1.0).abs() < f64::EPSILON);
    assert!((horizontal_scroll_delta(0.0, -1.0, true, true) - 1.0).abs() < f64::EPSILON);
    assert!((horizontal_scroll_delta(0.0, 1.0, false, false) + 1.0).abs() < f64::EPSILON);

    // Sub-threshold noise yields 0.0.
    assert!(horizontal_scroll_delta(0.0005, -0.0005, true, true).abs() < f64::EPSILON);
}

#[test]
fn horizontal_scroll_and_swipe_step_in_the_same_direction() {
    let mut acc = SwipeAccumulator::default();
    let sample = |x| {
        [0usize, 1, 2]
            .into_iter()
            .map(|identity| SwipeSample {
                identity,
                x,
                y: 0.5,
                device_width_points: 144.0,
                device_height_points: 100.0,
                resting: false,
            })
            .collect::<Vec<_>>()
    };
    let t0 = Instant::now();
    // Fingers move left: x decreases from 0.6 to 0.4.
    let _ = acc.sample(sample(0.6), 3, false, t0, |a, b| a == b);
    let SwipeSampleOutcome::Movement {
        movement: SwipeMovement::Horizontal {
            delta: swipe_left, ..
        },
        ..
    } = acc.sample(
        sample(0.4),
        3,
        false,
        t0 + Duration::from_millis(10),
        |a, b| a == b,
    )
    else {
        panic!("expected horizontal swipe");
    };

    for reversed in [false, true] {
        let config = step_config(if reversed {
            "[swipe.gesture]\ndirection = 'Reversed'\n"
        } else {
            ""
        });
        let swipe_dir = focus_direction(config.swipe_gesture_direction(), swipe_left);
        for (h_delta, inverted) in [(-2.0, true), (2.0, false)] {
            let scroll_delta = horizontal_scroll_delta(h_delta, 0.0, true, inverted);
            assert_eq!(
                scroll_step_direction(&config, scroll_delta),
                swipe_dir,
                "reversed={reversed}, inverted={inverted}"
            );
        }
    }
}

#[test]
fn physical_swipe_distance_averages_finger_travel_and_preserves_sign() {
    // 144 device points at 72 ppi is 5.08 cm wide; half its width is 2.54 cm.
    let left = [(0.5, 144.0); 3];
    assert_eq!(physical_swipe_distance_cm(left), Some(2.54));
    let right = [(-0.5, 144.0); 4];
    assert_eq!(physical_swipe_distance_cm(right), Some(-2.54));
    assert_eq!(physical_swipe_distance_cm([(0.5, 0.0)]), None);
}

#[test]
fn wheel_scroll_stays_free_unless_step_mode_is_enabled() {
    assert!(!Config::default().swipe_scroll_window_step());
    let disabled = Config::try_from("[swipe.scroll]\nwindow_step = false\n").unwrap();
    assert!(!disabled.swipe_scroll_window_step());
    let enabled = Config::try_from("[swipe.scroll]\nwindow_step = true\n").unwrap();
    assert!(enabled.swipe_scroll_window_step());
}

#[test]
fn wheel_steps_limit_repeats_but_allow_immediate_reversal() {
    let now = Instant::now();
    let mut last = None;
    assert!(accept_window_scroll(
        &mut last,
        &Direction::East,
        false,
        now
    ));
    assert!(!accept_window_scroll(
        &mut last,
        &Direction::East,
        false,
        now + Duration::from_millis(100)
    ));
    assert!(accept_window_scroll(
        &mut last,
        &Direction::East,
        false,
        now + WINDOW_SCROLL_INTERVAL
    ));
    assert!(accept_window_scroll(
        &mut last,
        &Direction::West,
        false,
        now + WINDOW_SCROLL_INTERVAL
    ));
}

#[test]
fn wheel_momentum_does_not_select_a_window_or_delay_the_next_input() {
    let now = Instant::now();
    let mut last = None;
    assert!(!accept_window_scroll(
        &mut last,
        &Direction::East,
        true,
        now
    ));
    assert!(last.is_none());
    assert!(accept_window_scroll(
        &mut last,
        &Direction::East,
        false,
        now
    ));
    assert!(!accept_window_scroll(
        &mut last,
        &Direction::West,
        true,
        now
    ));
    assert!(accept_window_scroll(
        &mut last,
        &Direction::East,
        false,
        now + WINDOW_SCROLL_INTERVAL
    ));
}

#[test]
fn wheel_steps_focus_adjacent_windows_and_stop_at_strip_edges() {
    use crate::tests::TestHarness;

    let config = step_config("");
    let mut harness = TestHarness::new()
        .with_config(config.clone())
        .with_windows(3);
    let check = |world: &mut bevy::prelude::World, expected| {
        crate::assert_focused!(world, expected);
        assert_eq!(
            world.query::<&crate::ecs::Scrolling>().iter(world).count(),
            0
        );
    };
    harness.settle();
    check(harness.world(), 0);
    for (delta, expected) in [
        (120.0, 1),
        (3.0, 2),
        (3.0, 2),
        (-120.0, 1),
        (-3.0, 0),
        (-3.0, 0),
    ] {
        harness.run_cmd(Operation::Focus(scroll_step_direction(&config, delta)));
        check(harness.world(), expected);
    }
}

const NX_DEVICELALTKEYMASK: u64 = 0x0000_0020;
const NX_DEVICERALTKEYMASK: u64 = 0x0000_0040;
const NX_DEVICELSHIFTKEYMASK: u64 = 0x0000_0002;
const NX_DEVICERSHIFTKEYMASK: u64 = 0x0000_0004;
const NX_DEVICELCMDKEYMASK: u64 = 0x0000_0008;
const NX_DEVICERCMDKEYMASK: u64 = 0x0000_0010;
const NX_DEVICELCTLKEYMASK: u64 = 0x0000_0001;
const NX_DEVICERCTLKEYMASK: u64 = 0x0000_2000;

#[test]
fn no_modifiers() {
    assert_eq!(get_modifiers(CGEventFlags(0)), Modifiers::empty());
}

#[test]
fn fn_modifier() {
    assert_eq!(
        get_modifiers(CGEventFlags(NX_DEVICEFNKEYMASK)),
        Modifiers::FN
    );
}

#[test]
fn single_left_modifier() {
    assert_eq!(
        get_modifiers(CGEventFlags(NX_DEVICELALTKEYMASK)),
        Modifiers::LALT
    );
    assert_eq!(
        get_modifiers(CGEventFlags(NX_DEVICELSHIFTKEYMASK)),
        Modifiers::LSHIFT
    );
    assert_eq!(
        get_modifiers(CGEventFlags(NX_DEVICELCMDKEYMASK)),
        Modifiers::LCMD
    );
    assert_eq!(
        get_modifiers(CGEventFlags(NX_DEVICELCTLKEYMASK)),
        Modifiers::LCTRL
    );
}

#[test]
fn single_right_modifier() {
    assert_eq!(
        get_modifiers(CGEventFlags(NX_DEVICERALTKEYMASK)),
        Modifiers::RALT
    );
    assert_eq!(
        get_modifiers(CGEventFlags(NX_DEVICERSHIFTKEYMASK)),
        Modifiers::RSHIFT
    );
    assert_eq!(
        get_modifiers(CGEventFlags(NX_DEVICERCMDKEYMASK)),
        Modifiers::RCMD
    );
    assert_eq!(
        get_modifiers(CGEventFlags(NX_DEVICERCTLKEYMASK)),
        Modifiers::RCTRL
    );
}

#[test]
fn both_sides_of_same_modifier() {
    let flags = NX_DEVICELALTKEYMASK | NX_DEVICERALTKEYMASK;
    assert_eq!(get_modifiers(CGEventFlags(flags)), Modifiers::ALT);
}

#[test]
fn multiple_different_modifiers() {
    let flags = NX_DEVICELCTLKEYMASK | NX_DEVICELALTKEYMASK;
    assert_eq!(
        get_modifiers(CGEventFlags(flags)),
        Modifiers::LCTRL | Modifiers::LALT
    );
}

#[test]
fn mixed_sides_across_groups() {
    let flags = NX_DEVICELCMDKEYMASK | NX_DEVICERALTKEYMASK | NX_DEVICERSHIFTKEYMASK;
    assert_eq!(
        get_modifiers(CGEventFlags(flags)),
        Modifiers::LCMD | Modifiers::RALT | Modifiers::RSHIFT
    );
}

#[test]
fn device_independent_flags_ignored() {
    let generic_alt: u64 = 0x0008_0000;
    assert_eq!(get_modifiers(CGEventFlags(generic_alt)), Modifiers::empty());
}

// kCGEventFlagMaskControl and kCGEventFlagMaskAlternate, with no device bit.
const GENERIC_CONTROL: u64 = 0x0004_0000;
const GENERIC_OPTION: u64 = 0x0008_0000;

#[test]
fn generic_control_option_flags_match_a_control_option_shortcut() {
    let event = get_binding_modifiers(CGEventFlags(GENERIC_CONTROL | GENERIC_OPTION));
    let shortcut = Modifiers::CTRL | Modifiers::ALT;
    assert!(
        shortcut.matches(event),
        "a Control-Option shortcut must match a key event that carries only the generic flags, got {event:?}"
    );
}

#[test]
fn device_bits_still_tell_modifier_sides_apart() {
    let left = get_binding_modifiers(CGEventFlags(GENERIC_CONTROL | NX_DEVICELCTLKEYMASK));
    assert!(Modifiers::LCTRL.matches(left), "{left:?}");
    assert!(!Modifiers::RCTRL.matches(left), "{left:?}");

    let right = get_binding_modifiers(CGEventFlags(GENERIC_CONTROL | NX_DEVICERCTLKEYMASK));
    assert!(Modifiers::RCTRL.matches(right), "{right:?}");
    assert!(!Modifiers::LCTRL.matches(right), "{right:?}");
}

#[test]
fn shared_mouse_alt_scroll_matches_generic_binding() {
    // Deskflow uses the group flag for scroll events from Windows Alt.
    let modifiers = get_binding_modifiers(CGEventFlags(0x2008_0000));
    assert!(Modifiers::ALT.matches(modifiers));
    // The event does not identify a side. Do not select one.
    assert!(!Modifiers::LALT.matches(modifiers));
    assert!(!Modifiers::RALT.matches(modifiers));
}

#[test]
fn shared_mouse_extra_modifier_does_not_trigger_alt_scroll() {
    let modifiers = get_binding_modifiers(CGEventFlags(0x200c_0000));
    assert!(!Modifiers::ALT.matches(modifiers));
    assert!((Modifiers::ALT | Modifiers::CTRL).matches(modifiers));
}

#[test]
fn physical_scroll_keeps_the_reported_modifier_side() {
    let modifiers = get_binding_modifiers(CGEventFlags(0x0008_0000 | NX_DEVICERALTKEYMASK));
    assert!(Modifiers::ALT.matches(modifiers));
    assert!(Modifiers::RALT.matches(modifiers));
    assert!(!Modifiers::LALT.matches(modifiers));
}

#[test]
fn ordinary_scroll_does_not_trigger_alt_scroll() {
    assert!(!Modifiers::ALT.matches(get_binding_modifiers(CGEventFlags(0x2000_0000))));
}

#[test]
fn shared_mouse_scroll_supports_other_modifier_groups() {
    for (group, flag) in [
        (Modifiers::SHIFT, 0x0002_0000),
        (Modifiers::CTRL, 0x0004_0000),
        (Modifiers::CMD, 0x0010_0000),
    ] {
        assert!(group.matches(get_binding_modifiers(CGEventFlags(flag))));
    }
}

#[test]
fn secondary_fn_flag_is_not_ignored() {
    // Ensure we don't accidentally filter out the fn mask as "device independent"
    assert_eq!(
        get_modifiers(CGEventFlags(NX_DEVICEFNKEYMASK)),
        Modifiers::FN
    );
}

#[test]
fn empty_intermediate_gesture_event_preserves_pending_movement() {
    let now = Instant::now();
    let mut swipe = SwipeAccumulator::default();
    let base = commit_horizontal(&mut swipe, now);
    // Skipping an empty intermediate raw event leaves the active accumulator intact.
    assert_horizontal(
        swipe.sample(three_fingers_144(base + 0.0006), 3, false, now, |a, b| {
            a == b
        }),
        -0.0018,
    );
    assert_horizontal(
        swipe.sample(three_fingers_144(base + 0.0012), 3, false, now, |a, b| {
            a == b
        }),
        -0.0018,
    );
}

#[test]
fn finger_count_change_ends_active_swipe() {
    let now = Instant::now();
    let mut swipe = SwipeAccumulator::default();
    commit_horizontal(&mut swipe, now);
    assert!(swipe.is_active());
    assert_eq!(
        swipe.sample(Vec::new(), 3, false, now, |a, b| a == b),
        SwipeSampleOutcome::Ended
    );
    assert!(!swipe.is_active());
}

#[test]
fn rearm_taps_exits_once_without_looping_when_accessibility_is_revoked() {
    use std::sync::Arc;
    use std::sync::atomic::AtomicBool;

    let (sender, receiver) = EventSender::new();
    let config = Config::defaults().expect("default config should parse");
    let trust =
        crate::manager::AccessibilityTrust::for_test(Arc::new(AtomicBool::new(false)), || false);
    let mut handler = InputHandler::new(sender, config, trust.clone());

    handler.rearm_taps();
    assert!(matches!(receiver.try_recv(), Ok(Event::Exit)));
    assert!(handler.events.is_none());
    assert!(trust.api_disabled());

    // Subsequent tap-disabled or health-check callbacks must not resend or loop.
    handler.rearm_taps();
    assert_eq!(handler.ensure_tap_alive(), TapHealth::PermissionRevoked);
    assert!(receiver.try_recv().is_err());
}

#[test]
fn rearm_taps_does_not_reenable_after_api_disabled_even_when_trust_probe_is_still_true() {
    use std::sync::Arc;
    use std::sync::atomic::AtomicBool;

    let (sender, receiver) = EventSender::new();
    let config = Config::defaults().expect("default config should parse");
    let trust =
        crate::manager::AccessibilityTrust::for_test(Arc::new(AtomicBool::new(false)), || true);
    trust.mark_api_disabled();
    let mut handler = InputHandler::new(sender, config, trust);

    handler.rearm_taps();
    assert!(matches!(receiver.try_recv(), Ok(Event::Exit)));
    assert!(handler.events.is_none());
    assert_eq!(handler.ensure_tap_alive(), TapHealth::PermissionRevoked);
    assert!(receiver.try_recv().is_err());
}

#[test]
fn rearm_taps_stays_revoked_after_ax_ffi_api_disabled_before_os_trust_updates() {
    let (sender, receiver) = EventSender::new();
    let config = Config::defaults().expect("default config should parse");
    let (_guard, trust) = crate::manager::AccessibilityTrust::install_for_test(|| true);
    let mut handler = InputHandler::new(sender, config, trust.clone());

    assert!(!trust.is_revoked());
    assert_eq!(
        crate::manager::ax_ffi::check_status(accessibility_sys::kAXErrorAPIDisabled),
        Err(accessibility_sys::kAXErrorAPIDisabled)
    );
    assert!(trust.api_disabled());
    assert!(trust.is_revoked());

    handler.rearm_taps();
    assert!(matches!(receiver.try_recv(), Ok(Event::Exit)));
    assert!(handler.events.is_none());
    assert_eq!(handler.ensure_tap_alive(), TapHealth::PermissionRevoked);
    assert!(receiver.try_recv().is_err());
}

#[test]
fn ensure_tap_alive_returns_permission_revoked_and_exits_when_untrusted() {
    use std::sync::Arc;
    use std::sync::atomic::AtomicBool;

    let (sender, receiver) = EventSender::new();
    let config = Config::defaults().expect("default config should parse");
    let trust =
        crate::manager::AccessibilityTrust::for_test(Arc::new(AtomicBool::new(false)), || false);
    let mut handler = InputHandler::new(sender, config, trust);

    assert_eq!(handler.ensure_tap_alive(), TapHealth::PermissionRevoked);
    assert!(matches!(receiver.try_recv(), Ok(Event::Exit)));
    assert!(handler.taps.is_none());
    assert!(handler.events.is_none());
}

#[test]
fn api_disabled_error_maps_to_permission_denied() {
    use crate::errors::Error;
    use crate::util::MacResult;

    let err = accessibility_sys::kAXErrorAPIDisabled
        .to_result("test")
        .expect_err("kAXErrorAPIDisabled must fail");
    assert!(matches!(err, Error::PermissionDenied(_)));
}

#[test]
fn non_finite_touch_samples_never_emit_nan_movement() {
    let now = Instant::now();
    let mut swipe = SwipeAccumulator::default();
    let base = commit_horizontal(&mut swipe, now);
    let mut corrupt = three_fingers_144(base + 0.02);
    corrupt[0].x = f64::NAN;
    let outcome = swipe.sample(corrupt, 3, false, now, |a, b| a == b);
    assert_eq!(
        outcome,
        SwipeSampleOutcome::Ended,
        "dropping a non-finite committed finger must end cleanly instead of emitting NaN"
    );
    assert!(!swipe.is_active());
}

fn next_prop_swipe_samples(
    seed: u64,
    step: u64,
    next_u64: &mut impl FnMut() -> u64,
    positions: &mut Vec<(usize, f64, f64)>,
) -> Vec<SwipeSample<usize>> {
    let to_samples = |pts: &[(usize, f64, f64)]| -> Vec<SwipeSample<usize>> {
        pts.iter()
            .map(|&(identity, x, y)| SwipeSample {
                identity,
                x,
                y,
                device_width_points: 360.0,
                device_height_points: 240.0,
                resting: false,
            })
            .collect()
    };

    match next_u64() % 10 {
        0 => Vec::new(),
        1 => {
            let dir = if (next_u64() & 1) == 0 { 0.03 } else { -0.03 };
            for (_, x, _) in positions.iter_mut() {
                *x += dir;
            }
            to_samples(positions)
        }
        2 => {
            let dir = if (next_u64() & 1) == 0 { 0.03 } else { -0.03 };
            for (_, _, y) in positions.iter_mut() {
                *y += dir;
            }
            to_samples(positions)
        }
        3 => {
            let extra_id = 100 + usize::try_from(step % 3).unwrap();
            if !positions.iter().any(|(id, _, _)| *id == extra_id) {
                positions.push((extra_id, 0.1, 0.1));
            } else if let Some((_, x, _)) = positions.iter_mut().find(|(id, _, _)| *id == extra_id)
            {
                *x += 0.05;
            }
            to_samples(positions)
        }
        4 => {
            let base_id = usize::try_from((seed * 50 + step) % 1000).unwrap();
            let count = usize::try_from(1 + (next_u64() % 4)).unwrap();
            *positions = (0..count).map(|i| (base_id + i, 0.5, 0.5)).collect();
            to_samples(positions)
        }
        5 => {
            let mut list = to_samples(positions);
            if let Some(first) = list.first_mut() {
                first.x = if (next_u64() & 1) == 0 {
                    f64::NAN
                } else {
                    f64::INFINITY
                };
            }
            list
        }
        _ => {
            if let Some((_, x, y)) = positions.first_mut() {
                *x += if (next_u64() & 1) == 0 { 0.004 } else { -0.004 };
                *y += if (next_u64() & 1) == 0 { 0.002 } else { -0.002 };
            }
            positions
                .iter()
                .map(|&(identity, x, y)| SwipeSample {
                    identity,
                    x,
                    y,
                    device_width_points: if next_u64().is_multiple_of(8) {
                        f64::NAN
                    } else {
                        360.0
                    },
                    device_height_points: 240.0,
                    resting: false,
                })
                .collect()
        }
    }
}

fn assert_prop_swipe_outcome(
    seed: u64,
    step: u64,
    configured_fingers: usize,
    vertical_enabled: bool,
    swipe: &SwipeAccumulator<usize>,
    outcome: SwipeSampleOutcome,
    locked_axis: &mut Option<SwipeAxis>,
) {
    match outcome {
        SwipeSampleOutcome::Movement {
            movement,
            just_committed,
        } => {
            assert!(swipe.is_active());
            assert!(swipe.swipe.fits(configured_fingers, vertical_enabled));
            let (axis, delta) = match movement {
                SwipeMovement::Horizontal { delta, distance_cm } => {
                    if let Some(cm) = distance_cm {
                        assert!(
                            cm.is_finite(),
                            "seed={seed} step={step}: non-finite distance_cm"
                        );
                    }
                    (SwipeAxis::Horizontal, delta)
                }
                SwipeMovement::Vertical(delta) => {
                    assert!(
                        vertical_enabled,
                        "seed={seed} step={step}: vertical swipe emitted while disabled"
                    );
                    (SwipeAxis::Vertical, delta)
                }
            };
            assert!(
                delta.is_finite(),
                "seed={seed} step={step}: non-finite swipe delta"
            );
            if !just_committed && let Some(prev_axis) = *locked_axis {
                assert_eq!(
                    prev_axis, axis,
                    "seed={seed} step={step}: committed axis flipped mid-swipe"
                );
            }
            *locked_axis = Some(axis);
        }
        SwipeSampleOutcome::Resumed => {
            assert!(swipe.is_active());
            *locked_axis = Some(if swipe.swipe.fits(configured_fingers, false) {
                SwipeAxis::Horizontal
            } else {
                SwipeAxis::Vertical
            });
        }
        SwipeSampleOutcome::Ended
        | SwipeSampleOutcome::Outnumbered
        | SwipeSampleOutcome::Rejected => {
            assert!(!swipe.is_active());
            *locked_axis = None;
        }
        SwipeSampleOutcome::Pending => {
            if !swipe.is_active() {
                *locked_axis = None;
            }
        }
    }
}

#[test]
fn prop_swipe_accumulator_invariants() {
    let multiplier = prop_multiplier();
    let mut rng = crate::test_support::SplitMix64::new(0x5357_4950_E001 ^ prop_seed());
    let mut next_u64 = || rng.next_u64();

    for seed in 0..(120 * multiplier) {
        let mut swipe = SwipeAccumulator::<usize>::default();
        let configured_fingers = usize::try_from(2 + (next_u64() % 3)).unwrap(); // 2..=4
        let vertical_enabled = (next_u64() & 1) == 1;
        let mut now = Instant::now();
        let mut positions: Vec<(usize, f64, f64)> =
            (0..configured_fingers).map(|id| (id, 0.5, 0.5)).collect();
        let mut locked_axis: Option<SwipeAxis> = None;

        for step in 0..40 {
            let dt_ms = [0, 8, 20, 45, 150, 300][usize::try_from(next_u64() % 6).unwrap()];
            now += Duration::from_millis(dt_ms);

            let samples = next_prop_swipe_samples(seed, step, &mut next_u64, &mut positions);
            let was_active = swipe.is_active();
            let empty = samples.is_empty();
            let outcome = swipe.sample(
                samples,
                configured_fingers,
                vertical_enabled,
                now,
                |a, b| a == b,
            );

            if empty {
                assert!(
                    !swipe.is_active(),
                    "seed={seed} step={step}: empty touches must leave accumulator inactive"
                );
                assert_eq!(
                    outcome == SwipeSampleOutcome::Ended,
                    was_active,
                    "seed={seed} step={step}: it ends an active swipe, and only that"
                );
                locked_axis = None;
                continue;
            }

            assert_prop_swipe_outcome(
                seed,
                step,
                configured_fingers,
                vertical_enabled,
                &swipe,
                outcome,
                &mut locked_axis,
            );
        }
    }
}

mod cheat_sheet_hold_tests {
    use super::*;

    const CTRL_ALT: Modifiers = Modifiers::CTRL.union(Modifiers::ALT);

    #[test]
    fn hold_delay_is_500_ms() {
        assert_eq!(CHEAT_SHEET_HOLD_DELAY, Duration::from_millis(500));
    }

    #[test]
    fn ordinary_modifiers_and_non_target_combos_stay_idle() {
        let mut tracker = CheatSheetHoldTracker::default();
        for mods in [
            Modifiers::empty(),
            Modifiers::LCTRL,
            Modifiers::RCTRL,
            Modifiers::LALT,
            Modifiers::RALT,
            Modifiers::LSHIFT,
            Modifiers::LCMD,
            Modifiers::FN,
            Modifiers::CTRL | Modifiers::SHIFT,
            Modifiers::ALT | Modifiers::CMD,
            CTRL_ALT | Modifiers::SHIFT,
            CTRL_ALT | Modifiers::CMD,
            CTRL_ALT | Modifiers::SHIFT | Modifiers::CMD,
        ] {
            assert_eq!(tracker.on_flags_changed(mods), HoldAction::None);
            assert_eq!(tracker.on_timer_fired(), HoldAction::None);
        }
    }

    #[test]
    fn clean_ctrl_option_hold_arms_shows_updates_modifiers_and_hides() {
        let mut tracker = CheatSheetHoldTracker::default();

        // Press Ctrl, then Option -> arms timer.
        assert_eq!(tracker.on_flags_changed(Modifiers::LCTRL), HoldAction::None);
        assert_eq!(
            tracker.on_flags_changed(Modifiers::LCTRL | Modifiers::LALT),
            HoldAction::ArmTimer
        );

        // Duplicate FlagsChanged while Pending does not re-arm or cancel.
        assert_eq!(
            tracker.on_flags_changed(Modifiers::LCTRL | Modifiers::RCTRL | Modifiers::LALT),
            HoldAction::None
        );
        assert_eq!(
            tracker.on_flags_changed(Modifiers::RCTRL | Modifiers::RALT | Modifiers::FN),
            HoldAction::None
        );

        // Timer fires -> visible with no extra modifiers.
        assert_eq!(
            tracker.on_timer_fired(),
            HoldAction::Emit {
                visible: true,
                shift: false,
                command: false,
            }
        );

        // Duplicate FlagsChanged while Visible with unchanged extras emits nothing.
        assert_eq!(tracker.on_flags_changed(CTRL_ALT), HoldAction::None);

        // Adding Shift updates overlay; duplicate Shift emits nothing.
        assert_eq!(
            tracker.on_flags_changed(CTRL_ALT | Modifiers::LSHIFT),
            HoldAction::Emit {
                visible: true,
                shift: true,
                command: false,
            }
        );
        assert_eq!(
            tracker.on_flags_changed(CTRL_ALT | Modifiers::RSHIFT),
            HoldAction::None
        );

        // Adding Command updates overlay.
        assert_eq!(
            tracker.on_flags_changed(CTRL_ALT | Modifiers::LSHIFT | Modifiers::LCMD),
            HoldAction::Emit {
                visible: true,
                shift: true,
                command: true,
            }
        );

        // Releasing Shift leaves Command active.
        assert_eq!(
            tracker.on_flags_changed(CTRL_ALT | Modifiers::LCMD),
            HoldAction::Emit {
                visible: true,
                shift: false,
                command: true,
            }
        );

        // Releasing Command returns to base Ctrl+Option view.
        assert_eq!(
            tracker.on_flags_changed(CTRL_ALT),
            HoldAction::Emit {
                visible: true,
                shift: false,
                command: false,
            }
        );

        // Releasing Option while Ctrl remains held hides and waits for full release.
        assert_eq!(
            tracker.on_flags_changed(Modifiers::LCTRL),
            HoldAction::Emit {
                visible: false,
                shift: false,
                command: false,
            }
        );

        // Re-pressing Option without releasing Ctrl first must NOT re-arm.
        assert_eq!(tracker.on_flags_changed(CTRL_ALT), HoldAction::None);

        // Releasing both returns to Idle; next clean hold arms again.
        assert_eq!(
            tracker.on_flags_changed(Modifiers::empty()),
            HoldAction::None
        );
        assert_eq!(tracker.on_flags_changed(CTRL_ALT), HoldAction::ArmTimer);
    }

    #[test]
    fn releasing_both_modifiers_while_visible_hides_and_returns_to_idle() {
        let mut tracker = CheatSheetHoldTracker::default();
        assert_eq!(tracker.on_flags_changed(CTRL_ALT), HoldAction::ArmTimer);
        assert_eq!(
            tracker.on_timer_fired(),
            HoldAction::Emit {
                visible: true,
                shift: false,
                command: false,
            }
        );

        assert_eq!(
            tracker.on_flags_changed(Modifiers::empty()),
            HoldAction::Emit {
                visible: false,
                shift: false,
                command: false,
            }
        );
        assert_eq!(tracker.on_flags_changed(CTRL_ALT), HoldAction::ArmTimer);
    }

    #[test]
    fn extra_modifier_before_delay_cancels_until_both_released() {
        for extra in [Modifiers::SHIFT, Modifiers::CMD] {
            let mut tracker = CheatSheetHoldTracker::default();
            assert_eq!(tracker.on_flags_changed(CTRL_ALT), HoldAction::ArmTimer);
            assert_eq!(
                tracker.on_flags_changed(CTRL_ALT | extra),
                HoldAction::CancelTimer
            );
            // Stale timer callback does nothing.
            assert_eq!(tracker.on_timer_fired(), HoldAction::None);
            // Dropping extra modifier while still holding Ctrl+Option must not re-arm.
            assert_eq!(tracker.on_flags_changed(CTRL_ALT), HoldAction::None);
            // Dropping only one of Ctrl/Option still waits.
            assert_eq!(tracker.on_flags_changed(Modifiers::CTRL), HoldAction::None);
            assert_eq!(tracker.on_flags_changed(CTRL_ALT), HoldAction::None);
            // Dropping both returns to Idle.
            assert_eq!(
                tracker.on_flags_changed(Modifiers::empty()),
                HoldAction::None
            );
            assert_eq!(tracker.on_flags_changed(CTRL_ALT), HoldAction::ArmTimer);
        }
    }

    #[test]
    fn lifting_modifiers_before_delay_cancels_timer() {
        // Lifting one key enters CancelledUntilRelease.
        let mut tracker = CheatSheetHoldTracker::default();
        assert_eq!(tracker.on_flags_changed(CTRL_ALT), HoldAction::ArmTimer);
        assert_eq!(
            tracker.on_flags_changed(Modifiers::ALT),
            HoldAction::CancelTimer
        );
        assert_eq!(tracker.on_flags_changed(CTRL_ALT), HoldAction::None);
        assert_eq!(
            tracker.on_flags_changed(Modifiers::empty()),
            HoldAction::None
        );
        assert_eq!(tracker.on_flags_changed(CTRL_ALT), HoldAction::ArmTimer);

        // Lifting both keys simultaneously returns directly to Idle.
        assert_eq!(
            tracker.on_flags_changed(Modifiers::empty()),
            HoldAction::CancelTimer
        );
        assert_eq!(tracker.on_flags_changed(CTRL_ALT), HoldAction::ArmTimer);
    }

    #[test]
    fn interrupt_in_pending_and_visible_states_cancels_or_hides() {
        let mut tracker = CheatSheetHoldTracker::default();

        // Interrupt while Idle with no Ctrl/Alt stays Idle.
        assert_eq!(tracker.on_interrupt(Modifiers::empty()), HoldAction::None);
        assert_eq!(tracker.on_interrupt(Modifiers::SHIFT), HoldAction::None);
        assert_eq!(tracker.on_flags_changed(CTRL_ALT), HoldAction::ArmTimer);

        // Quick shortcut while Pending cancels timer and blocks re-arm until release.
        assert_eq!(tracker.on_interrupt(CTRL_ALT), HoldAction::CancelTimer);
        assert_eq!(tracker.on_timer_fired(), HoldAction::None);
        assert_eq!(tracker.on_flags_changed(CTRL_ALT), HoldAction::None);
        assert_eq!(
            tracker.on_flags_changed(Modifiers::empty()),
            HoldAction::None
        );

        // Interrupt while Pending with neither Ctrl nor Alt returns directly to Idle.
        assert_eq!(tracker.on_flags_changed(CTRL_ALT), HoldAction::ArmTimer);
        assert_eq!(
            tracker.on_interrupt(Modifiers::empty()),
            HoldAction::CancelTimer
        );
        assert_eq!(tracker.on_flags_changed(CTRL_ALT), HoldAction::ArmTimer);

        // Show overlay, then press a bound shortcut -> hides and blocks re-arm.
        assert_eq!(
            tracker.on_timer_fired(),
            HoldAction::Emit {
                visible: true,
                shift: false,
                command: false,
            }
        );
        assert_eq!(
            tracker.on_interrupt(CTRL_ALT),
            HoldAction::Emit {
                visible: false,
                shift: false,
                command: false,
            }
        );
        assert_eq!(tracker.on_flags_changed(CTRL_ALT), HoldAction::None);
        assert_eq!(
            tracker.on_flags_changed(Modifiers::empty()),
            HoldAction::None
        );

        // Show overlay, then interrupt with neither Ctrl nor Alt -> hides to Idle.
        assert_eq!(tracker.on_flags_changed(CTRL_ALT), HoldAction::ArmTimer);
        assert_eq!(
            tracker.on_timer_fired(),
            HoldAction::Emit {
                visible: true,
                shift: false,
                command: false,
            }
        );
        assert_eq!(
            tracker.on_interrupt(Modifiers::empty()),
            HoldAction::Emit {
                visible: false,
                shift: false,
                command: false,
            }
        );
        assert_eq!(tracker.on_flags_changed(CTRL_ALT), HoldAction::ArmTimer);
    }

    #[test]
    fn interrupt_while_idle_with_tracked_ctrl_or_alt_blocks_hold_until_release() {
        for held in [
            Modifiers::CTRL,
            Modifiers::ALT,
            Modifiers::CTRL | Modifiers::SHIFT,
            Modifiers::ALT | Modifiers::CMD,
            CTRL_ALT | Modifiers::SHIFT,
        ] {
            let mut tracker = CheatSheetHoldTracker::default();
            assert_eq!(tracker.on_flags_changed(held), HoldAction::None);
            assert_eq!(tracker.on_interrupt(held), HoldAction::None);
            assert_eq!(tracker.on_flags_changed(CTRL_ALT), HoldAction::None);
            assert_eq!(
                tracker.on_flags_changed(Modifiers::empty()),
                HoldAction::None
            );
            assert_eq!(tracker.on_flags_changed(CTRL_ALT), HoldAction::ArmTimer);
        }
    }

    #[test]
    fn synthetic_interrupt_in_idle_without_prior_flags_changed_does_not_strand_tracker() {
        for synthetic_mods in [Modifiers::CTRL, Modifiers::ALT, CTRL_ALT] {
            let mut tracker = CheatSheetHoldTracker::default();
            // Synthetic AppleScript KeyDown carries modifier flags without any
            // physical FlagsChanged preceding or following it.
            assert_eq!(tracker.on_interrupt(synthetic_mods), HoldAction::None);
            // The next real Control+Option hold must still arm immediately.
            assert_eq!(tracker.on_flags_changed(CTRL_ALT), HoldAction::ArmTimer);
        }
    }

    #[test]
    fn reset_clears_every_state_cleanly() {
        // Idle
        let mut tracker = CheatSheetHoldTracker::default();
        assert_eq!(tracker.on_reset(), HoldAction::None);

        // Pending
        assert_eq!(tracker.on_flags_changed(CTRL_ALT), HoldAction::ArmTimer);
        assert_eq!(tracker.on_reset(), HoldAction::CancelTimer);
        assert_eq!(tracker.on_timer_fired(), HoldAction::None);
        assert_eq!(tracker.on_flags_changed(CTRL_ALT), HoldAction::ArmTimer);

        // Visible
        assert_eq!(
            tracker.on_timer_fired(),
            HoldAction::Emit {
                visible: true,
                shift: false,
                command: false,
            }
        );
        assert_eq!(
            tracker.on_reset(),
            HoldAction::Emit {
                visible: false,
                shift: false,
                command: false,
            }
        );
        assert_eq!(tracker.on_flags_changed(CTRL_ALT), HoldAction::ArmTimer);

        // CancelledUntilRelease
        assert_eq!(tracker.on_interrupt(CTRL_ALT), HoldAction::CancelTimer);
        assert_eq!(tracker.on_reset(), HoldAction::None);
        assert_eq!(tracker.on_flags_changed(CTRL_ALT), HoldAction::ArmTimer);
    }

    #[test]
    fn cg_event_group_flags_work_with_hold_tracker() {
        let mut tracker = CheatSheetHoldTracker::default();
        let ctrl_alt =
            get_binding_modifiers(CGEventFlags::MaskControl | CGEventFlags::MaskAlternate);
        let ctrl_alt_shift = get_binding_modifiers(
            CGEventFlags::MaskControl | CGEventFlags::MaskAlternate | CGEventFlags::MaskShift,
        );
        let ctrl_alt_cmd = get_binding_modifiers(
            CGEventFlags::MaskControl | CGEventFlags::MaskAlternate | CGEventFlags::MaskCommand,
        );

        assert!(CheatSheetHoldTracker::is_exact_ctrl_alt(ctrl_alt));
        assert!(!CheatSheetHoldTracker::is_exact_ctrl_alt(ctrl_alt_shift));
        assert!(!CheatSheetHoldTracker::is_exact_ctrl_alt(ctrl_alt_cmd));
        assert!(!CheatSheetHoldTracker::is_exact_ctrl_alt(Modifiers::CTRL));

        assert_eq!(tracker.on_flags_changed(ctrl_alt), HoldAction::ArmTimer);
        assert_eq!(
            tracker.on_timer_fired(),
            HoldAction::Emit {
                visible: true,
                shift: false,
                command: false,
            }
        );
        assert_eq!(
            tracker.on_flags_changed(ctrl_alt_shift),
            HoldAction::Emit {
                visible: true,
                shift: true,
                command: false,
            }
        );
        assert_eq!(
            tracker.on_flags_changed(ctrl_alt_cmd),
            HoldAction::Emit {
                visible: true,
                shift: false,
                command: true,
            }
        );
        assert_eq!(
            tracker.on_flags_changed(get_binding_modifiers(CGEventFlags::empty())),
            HoldAction::Emit {
                visible: false,
                shift: false,
                command: false,
            }
        );
    }

    #[test]
    fn other_mouse_down_interrupts_without_swallowing_and_momentum_scroll_does_not() {
        use objc2_core_foundation::CGPoint;
        use objc2_core_graphics::{CGMouseButton, CGScrollEventUnit};
        use std::sync::Arc;
        use std::sync::atomic::AtomicBool;

        let (sender, receiver) = EventSender::new();
        let config = Config::defaults().expect("default config should parse");
        let trust =
            crate::manager::AccessibilityTrust::for_test(Arc::new(AtomicBool::new(false)), || true);
        let mut handler = InputHandler::new(sender, config, trust);

        // Momentum scroll wheel tick must NOT interrupt a pending hold.
        let momentum_scroll =
            CGEvent::new_scroll_wheel_event2(None, CGScrollEventUnit::Pixel, 2, -10, 0, 0)
                .expect("in-memory scroll event");
        CGEvent::set_integer_value_field(
            Some(&momentum_scroll),
            CGEventField::ScrollWheelEventMomentumPhase,
            2,
        );
        assert!(!should_interrupt_hold_on_pointer(
            CGEventType::ScrollWheel,
            &momentum_scroll
        ));

        // Fresh (non-momentum) scroll wheel tick DOES interrupt.
        let fresh_scroll =
            CGEvent::new_scroll_wheel_event2(None, CGScrollEventUnit::Pixel, 2, -10, 0, 0)
                .expect("in-memory scroll event");
        CGEvent::set_integer_value_field(
            Some(&fresh_scroll),
            CGEventField::ScrollWheelEventMomentumPhase,
            0,
        );
        assert!(should_interrupt_hold_on_pointer(
            CGEventType::ScrollWheel,
            &fresh_scroll
        ));

        // OtherMouseDown hides a visible cheat sheet and returns false (never swallowed).
        assert_eq!(
            handler.cheat_sheet_hold.on_flags_changed(CTRL_ALT),
            HoldAction::ArmTimer
        );
        assert_eq!(
            handler.cheat_sheet_hold.on_timer_fired(),
            HoldAction::Emit {
                visible: true,
                shift: false,
                command: false,
            }
        );
        let other_down = CGEvent::new_mouse_event(
            None,
            CGEventType::OtherMouseDown,
            CGPoint::new(100.0, 100.0),
            CGMouseButton::Center,
        )
        .expect("in-memory other mouse event");
        CGEvent::set_flags(
            Some(&other_down),
            CGEventFlags::MaskControl | CGEventFlags::MaskAlternate,
        );
        assert!(!handler.input_handler(CGEventType::OtherMouseDown, &other_down));
        assert!(matches!(
            receiver.try_recv(),
            Ok(Event::CheatSheetHold {
                visible: false,
                shift: false,
                command: false,
            })
        ));
        assert!(receiver.try_recv().is_err());
    }

    #[test]
    fn reset_tap_state_emits_hide_when_cheat_sheet_is_visible() {
        use std::sync::Arc;
        use std::sync::atomic::AtomicBool;

        let (sender, receiver) = EventSender::new();
        let config = Config::defaults().expect("default config should parse");
        let trust =
            crate::manager::AccessibilityTrust::for_test(Arc::new(AtomicBool::new(false)), || true);
        let mut handler = InputHandler::new(sender, config, trust);

        assert_eq!(
            handler.cheat_sheet_hold.on_flags_changed(CTRL_ALT),
            HoldAction::ArmTimer
        );
        assert_eq!(
            handler.cheat_sheet_hold.on_timer_fired(),
            HoldAction::Emit {
                visible: true,
                shift: false,
                command: false,
            }
        );

        handler.reset_tap_state();

        assert!(matches!(
            receiver.try_recv(),
            Ok(Event::CheatSheetHold {
                visible: false,
                shift: false,
                command: false,
            })
        ));
        assert!(receiver.try_recv().is_err());

        // A second reset while Idle emits nothing.
        handler.reset_tap_state();
        assert!(receiver.try_recv().is_err());
    }

    #[test]
    fn bound_chord_keypress_interrupts_pending_and_visible_cheat_sheet_hold() {
        use crate::commands::{Reach, Side};
        use std::sync::Arc;
        use std::sync::atomic::AtomicBool;

        let (sender, receiver) = EventSender::new();
        let config =
            Config::try_from("[options]\n[bindings]\nwindow_focus_east = 'ctrl + alt - h'\n")
                .expect("valid keyboard config");
        let trust =
            crate::manager::AccessibilityTrust::for_test(Arc::new(AtomicBool::new(false)), || true);
        let mut handler = InputHandler::new(sender, config, trust);

        let key_event =
            CGEvent::new_keyboard_event(None, 4, true).expect("in-memory keyboard event");
        let flags = CGEventFlags(0x00ac_0021);
        CGEvent::set_flags(Some(&key_event), flags);

        // Pending: bound chord swallows the key, dispatches the command, and
        // cancels the hold without emitting CheatSheetHold.
        assert_eq!(
            handler.cheat_sheet_hold.on_flags_changed(CTRL_ALT),
            HoldAction::ArmTimer
        );
        assert!(handler.input_handler(CGEventType::KeyDown, &key_event));
        assert!(matches!(
            receiver.try_recv(),
            Ok(Event::Command {
                command: Command::Window(Operation::FocusStep(Side::East, Reach::Display)),
            })
        ));
        assert!(receiver.try_recv().is_err());
        assert_eq!(handler.cheat_sheet_hold.on_timer_fired(), HoldAction::None);
        assert_eq!(
            handler.cheat_sheet_hold.on_flags_changed(CTRL_ALT),
            HoldAction::None
        );

        // Release both modifiers to return to Idle, then show the overlay.
        assert_eq!(
            handler
                .cheat_sheet_hold
                .on_flags_changed(Modifiers::empty()),
            HoldAction::None
        );
        assert_eq!(
            handler.cheat_sheet_hold.on_flags_changed(CTRL_ALT),
            HoldAction::ArmTimer
        );
        assert_eq!(
            handler.cheat_sheet_hold.on_timer_fired(),
            HoldAction::Emit {
                visible: true,
                shift: false,
                command: false,
            }
        );

        // Visible: bound chord hides the overlay first, then dispatches the command.
        assert!(handler.input_handler(CGEventType::KeyDown, &key_event));
        assert!(matches!(
            receiver.try_recv(),
            Ok(Event::CheatSheetHold {
                visible: false,
                shift: false,
                command: false,
            })
        ));
        assert!(matches!(
            receiver.try_recv(),
            Ok(Event::Command {
                command: Command::Window(Operation::FocusStep(Side::East, Reach::Display)),
            })
        ));
        assert!(receiver.try_recv().is_err());
        assert_eq!(
            handler.cheat_sheet_hold.on_flags_changed(CTRL_ALT),
            HoldAction::None
        );
    }
}

/// What the tap does with input while the window overview is open. (miri#809)
mod overview_tests {
    use objc2_core_foundation::CGPoint;
    use objc2_core_graphics::{CGMouseButton, CGScrollEventUnit};

    use super::super::overview::set_overview_open;
    use super::*;
    use crate::commands::{Direction, Reach, Side};
    use crate::ecs::overview::Input;

    const RETURN: u16 = 36;
    const ESCAPE: u16 = 53;
    const RIGHT: u16 = 124;
    const A: u16 = 0;
    const L: u16 = 0x25;

    /// Closes the overview again for the next test on this thread.
    struct Open;

    impl Open {
        fn new() -> Self {
            set_overview_open(true);
            Self
        }
    }

    impl Drop for Open {
        fn drop(&mut self) {
            set_overview_open(false);
        }
    }

    fn handler() -> (InputHandler, std::sync::mpsc::Receiver<Event>) {
        use std::sync::Arc;
        use std::sync::atomic::AtomicBool;

        let (sender, receiver) = EventSender::new();
        let config = Config::try_from("[bindings]\nwindow_focus_east = \"ctrl + alt - l\"\n")
            .expect("valid test config");
        let trust =
            crate::manager::AccessibilityTrust::for_test(Arc::new(AtomicBool::new(false)), || true);
        (InputHandler::new(sender, config, trust), receiver)
    }

    /// Whether the tap keeps a press of `key` from macOS and the apps.
    fn press(handler: &mut InputHandler, key: u16, flags: CGEventFlags, repeat: bool) -> bool {
        let event = CGEvent::new_keyboard_event(None, key, true).expect("an event");
        CGEvent::set_flags(Some(&event), flags);
        CGEvent::set_integer_value_field(
            Some(&event),
            CGEventField::KeyboardEventAutorepeat,
            repeat.into(),
        );
        handler.input_handler(CGEventType::KeyDown, &event)
    }

    fn mouse(handler: &mut InputHandler, kind: CGEventType) -> bool {
        let at = CGPoint::new(30.0, 40.0);
        let event =
            CGEvent::new_mouse_event(None, kind, at, CGMouseButton::Left).expect("an event");
        handler.input_handler(kind, &event)
    }

    fn scroll(handler: &mut InputHandler, x: i32, y: i32, phase: i64, momentum: i64) -> bool {
        let event = CGEvent::new_scroll_wheel_event2(None, CGScrollEventUnit::Pixel, 2, y, x, 0)
            .expect("an event");
        CGEvent::set_location(Some(&event), CGPoint::new(30.0, 40.0));
        for (field, value) in [
            (CGEventField::ScrollWheelEventScrollPhase, phase),
            (CGEventField::ScrollWheelEventMomentumPhase, momentum),
        ] {
            CGEvent::set_integer_value_field(Some(&event), field, value);
        }
        handler.input_handler(CGEventType::ScrollWheel, &event)
    }

    fn sent(receiver: &std::sync::mpsc::Receiver<Event>) -> Vec<Input> {
        std::iter::from_fn(|| receiver.try_recv().ok())
            .map(|event| match event {
                Event::Overview(input) => input,
                other => panic!("the overview takes all input, got {other:?}"),
            })
            .collect()
    }

    #[test]
    fn a_closed_overview_takes_nothing() {
        let (mut handler, receiver) = handler();
        for key in [RETURN, ESCAPE, RIGHT, A] {
            assert!(!press(&mut handler, key, CGEventFlags::empty(), false));
            assert!(!press(&mut handler, key, CGEventFlags::empty(), true));
        }
        assert!(receiver.try_recv().is_err());
    }

    #[test]
    fn its_keys_go_to_it_and_typing_goes_nowhere() {
        let (mut handler, receiver) = handler();
        let _open = Open::new();
        let none = CGEventFlags::empty();
        for key in [RIGHT, A, RETURN, ESCAPE] {
            assert!(press(&mut handler, key, none, false));
        }
        assert!(press(&mut handler, A, CGEventFlags::MaskShift, false));
        // The arrows repeat while they are held. Return and Escape do not.
        assert!(press(&mut handler, RIGHT, none, true));
        assert!(press(&mut handler, RETURN, none, true));
        assert_eq!(
            sent(&receiver),
            [
                Input::Step(Direction::East),
                Input::Pick,
                Input::Close,
                Input::Step(Direction::East),
            ]
        );
    }

    /// The key that closed the overview may still be held. Its repeats must
    /// not type a new line or cancel something in the app below.
    #[test]
    fn a_held_return_or_escape_does_not_reach_the_app_after_it_closes() {
        for key in [RETURN, ESCAPE] {
            let (mut handler, receiver) = handler();
            let none = CGEventFlags::empty();
            {
                let _open = Open::new();
                assert!(press(&mut handler, key, none, false));
            }
            assert!(press(&mut handler, key, none, true));
            assert!(press(&mut handler, key, none, true));
            assert_eq!(sent(&receiver).len(), 1);
            // A fresh press is the app's.
            assert!(!press(&mut handler, key, none, false));
            assert!(!press(&mut handler, key, none, true));
        }
    }

    /// A bound shortcut still runs, and one of macOS's, such as Command-Tab,
    /// still gets there.
    #[test]
    fn shortcuts_still_work() {
        let (mut handler, receiver) = handler();
        let _open = Open::new();
        let control_option = CGEventFlags::MaskControl | CGEventFlags::MaskAlternate;
        assert!(press(&mut handler, L, control_option, false));
        assert!(matches!(
            receiver.try_recv(),
            Ok(Event::Command {
                command: Command::Window(Operation::FocusStep(Side::East, Reach::Display)),
            })
        ));
        assert!(!press(&mut handler, 48, CGEventFlags::MaskCommand, false));
        assert!(receiver.try_recv().is_err());
    }

    /// The whole click is the overview's, also when the press closed it.
    #[test]
    fn a_click_does_not_reach_the_app_below() {
        let (mut handler, receiver) = handler();
        {
            let _open = Open::new();
            assert!(!mouse(&mut handler, CGEventType::MouseMoved));
            assert!(mouse(&mut handler, CGEventType::RightMouseDown));
            assert!(mouse(&mut handler, CGEventType::LeftMouseDown));
        }
        assert!(mouse(&mut handler, CGEventType::RightMouseDragged));
        assert!(mouse(&mut handler, CGEventType::RightMouseUp));
        assert!(mouse(&mut handler, CGEventType::LeftMouseDragged));
        assert!(mouse(&mut handler, CGEventType::LeftMouseUp));
        assert_eq!(sent(&receiver), [Input::Click(CGPoint::new(30.0, 40.0))]);
        _ = mouse(&mut handler, CGEventType::LeftMouseDown);
        assert!(matches!(receiver.try_recv(), Ok(Event::MouseDown { .. })));
    }

    fn mouse_button(handler: &mut InputHandler, kind: CGEventType, button: i64) -> bool {
        let at = CGPoint::new(30.0, 40.0);
        let event =
            CGEvent::new_mouse_event(None, kind, at, CGMouseButton::Center).expect("an event");
        CGEvent::set_integer_value_field(
            Some(&event),
            CGEventField::MouseEventButtonNumber,
            button,
        );
        handler.input_handler(kind, &event)
    }

    #[test]
    fn other_mouse_click_does_not_leak_drag_or_release_to_app_below() {
        let (mut handler, _receiver) = handler();
        {
            let _open = Open::new();
            assert!(mouse_button(&mut handler, CGEventType::OtherMouseDown, 2));
            assert!(mouse_button(&mut handler, CGEventType::OtherMouseDown, 3));
        }
        assert!(mouse_button(
            &mut handler,
            CGEventType::OtherMouseDragged,
            2
        ));
        assert!(mouse_button(&mut handler, CGEventType::OtherMouseUp, 2));
        // Releasing middle button (2) must keep side button (3) swallowed until released.
        assert!(mouse_button(
            &mut handler,
            CGEventType::OtherMouseDragged,
            3
        ));
        assert!(mouse_button(&mut handler, CGEventType::OtherMouseUp, 3));
        assert!(!mouse_button(&mut handler, CGEventType::OtherMouseDown, 2));
        assert!(!mouse_button(
            &mut handler,
            CGEventType::OtherMouseDragged,
            3
        ));
        assert!(!mouse_button(&mut handler, CGEventType::OtherMouseUp, 3));
    }

    #[test]
    fn a_scroll_pans_it_and_its_momentum_ends_with_it() {
        let (mut handler, receiver) = handler();
        {
            let _open = Open::new();
            assert!(scroll(&mut handler, -30, 4, CG_SCROLL_PHASE_BEGAN, 0));
            assert!(scroll(&mut handler, 0, -10, 0, 2));
        }
        let pan = |delta, coasting| Input::Pan {
            point: CGPoint::new(30.0, 40.0),
            delta,
            coasting,
        };
        assert_eq!(sent(&receiver), [pan(30.0, false), pan(10.0, true)]);
        // The rest of that scroll, and its momentum, are not the app's.
        assert!(scroll(&mut handler, -30, 0, 2, 0));
        assert!(scroll(&mut handler, -30, 0, 0, 2));
        assert!(!scroll(&mut handler, -30, 0, CG_SCROLL_PHASE_BEGAN, 0));
    }

    /// macOS makes a scroll out of four fingers that Miri does not use. The
    /// apps get it, but it neither moves the strip nor pans the overview,
    /// whatever modifier is down.
    #[test]
    fn a_four_finger_scroll_moves_neither_the_strip_nor_the_overview() {
        use objc2::runtime::NSObject;

        let (mut handler, receiver) = handler();
        handler.config = Config::try_from(
            "[bindings]\n[swipe.gesture]\nfingers_count = 3\n[swipe.scroll]\nmodifier = 'alt'\n",
        )
        .expect("valid test config");
        let scroll = |handler: &mut InputHandler, phase, momentum| {
            let event =
                CGEvent::new_scroll_wheel_event2(None, CGScrollEventUnit::Pixel, 2, 0, 30, 0)
                    .expect("an event");
            CGEvent::set_flags(Some(&event), CGEventFlags::MaskAlternate);
            for (field, value) in [
                (CGEventField::ScrollWheelEventScrollPhase, phase),
                (CGEventField::ScrollWheelEventMomentumPhase, momentum),
            ] {
                CGEvent::set_integer_value_field(Some(&event), field, value);
            }
            handler.input_handler(CGEventType::ScrollWheel, &event)
        };
        assert!(scroll(&mut handler, CG_SCROLL_PHASE_BEGAN, 0));
        assert!(matches!(receiver.try_recv(), Ok(Event::Scroll { .. })));

        let touches = (0..4)
            .map(|_| SwipeSample {
                identity: NSObject::new().into_super(),
                x: 0.5,
                y: 0.5,
                device_width_points: 360.0,
                device_height_points: 240.0,
                resting: false,
            })
            .collect();
        let frame = super::super::gesture::TouchFrame {
            touches,
            any_lifted: false,
        };
        let settings = GestureSettings::read(&handler.config);
        handler.gestures.step(
            GestureInput::Touches(frame),
            &settings,
            &mut handler.overview,
            Instant::now(),
            same_touch,
            &mut |event| panic!("four fingers made {event:?}"),
        );
        assert!(!scroll(&mut handler, CG_SCROLL_PHASE_BEGAN, 0));
        assert!(!scroll(&mut handler, 0, 2));
        let _open = Open::new();
        assert!(scroll(&mut handler, 0, 2), "the apps below get nothing");
        assert!(receiver.try_recv().is_err());
    }

    fn vertical(distance: f64, just_committed: bool) -> SwipeSampleOutcome {
        SwipeSampleOutcome::Movement {
            movement: SwipeMovement::Vertical(4.0 * distance),
            just_committed,
        }
    }

    #[test]
    fn a_swipe_up_opens_it_and_one_down_picks_a_card() {
        let mut tap = OverviewTap::default();
        assert_eq!(tap.swiped(&vertical(-0.04, true), 4), None);
        assert_eq!(tap.swiped(&vertical(-0.04, false), 4), Some(Input::Open));
        // The rest of the way up does nothing once it is open.
        let _open = Open::new();
        assert_eq!(tap.swiped(&vertical(-0.2, false), 4), None);
        // A new swipe starts from nothing.
        assert_eq!(tap.swiped(&vertical(0.04, true), 4), None);
        assert_eq!(tap.swiped(&vertical(0.04, false), 4), Some(Input::Pick));
        assert_eq!(tap.swiped(&SwipeSampleOutcome::Pending, 4), None);
    }
}
