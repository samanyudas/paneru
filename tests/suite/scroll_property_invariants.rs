//! Stateful randomized property tests for Paneru's Swipe / Paging / Settling
//! state machine, mirroring `verification/swipe-settle/SwipeSettle.tla`.
//!
//! Covers:
//! - `PageGestureState` (`PageInFlight::{Dispatched, AwaitingFocus}`,
//!   `PAGE_GESTURE_TIMEOUT`, `VERIFY_FOCUS_TIMEOUT`, bounded net-direction queue)
//! - Generation / epoch invalidation across `TouchpadDown`, `Config` reloads,
//!   Space switches, and Mission Control
//! - `Scrolling` (`ScrollInput::{Gesture, Wheel}`), `SettleEase`,
//!   `ManualStripOffset`, and `CoverSwipe` -> `CoverSlide` handoff across
//!   irregular `dt` spikes, finger lifts, dropped lifts (`HELD_FINGERS_TIMEOUT`),
//!   keyboard command interruptions, Space switches, and capture refusals.

use std::cell::RefCell;
use std::collections::HashSet;
use std::rc::Rc;
use std::time::Duration;

use bevy::math::{IRect, IVec2};
use bevy::prelude::*;
use bevy::time::TimeUpdateStrategy;
use objc2_core_foundation::CFRetained;
use objc2_core_graphics::{
    CGBitmapContextCreate, CGBitmapContextCreateImage, CGColorSpace, CGDirectDisplayID, CGImage,
    CGImageAlphaInfo,
};

use crate::assert_focused;
use crate::commands::{Command, Direction, Operation, Side};
use crate::config::Config;
use crate::ecs::layout::LayoutStrip;
use crate::ecs::scroll::{PageFocusRequest, PageGestureSnapshot, page_gesture_snapshot};
use crate::ecs::slice_photos::{Digest, Photo, PhotoError};
use crate::ecs::strip_cover::{
    CoverMorph, CoverScene, CoverScreen, CoverScreenHandle, CoverSlide, CoverSubject, CoverSwipe,
};
use crate::ecs::{
    ActiveWorkspaceMarker, FocusedMarker, ManualStripOffset, Position, RepositionMarker,
    ScrollInput, Scrolling, Unmanaged, VerifyFocus,
};
use crate::events::Event as PaneruEvent;
use crate::manager::Window;
use crate::platform::{WinID, WorkspaceId};

use super::*;

const SECOND_SPACE_ID: WorkspaceId = TEST_WORKSPACE_ID + 1;
const MAX_PENDING_PAGE_STEPS: u64 = 64;

#[derive(Clone)]
struct SplitMix64(u64);

impl SplitMix64 {
    fn new(seed: u64) -> Self {
        Self(seed)
    }

    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn bool(&mut self) -> bool {
        self.next_u64() & 1 == 1
    }

    fn usize(&mut self, bound: usize) -> usize {
        if bound == 0 {
            return 0;
        }
        usize::try_from(self.next_u64() % u64::try_from(bound).unwrap()).unwrap()
    }

    fn pick<'a, T>(&mut self, items: &'a [T]) -> &'a T {
        &items[self.usize(items.len())]
    }
}

/// Delta-shrinks a failing action sequence to a minimal reproducing subsequence.
fn shrink_sequence<A: Clone>(
    initial: &[A],
    mut fails: impl FnMut(&[A]) -> Option<String>,
) -> (Vec<A>, String) {
    let mut best = initial.to_vec();
    let mut reason = fails(&best).unwrap_or_default();
    let mut changed = true;
    while changed && best.len() > 1 {
        changed = false;
        for remove_idx in 0..best.len() {
            let mut candidate = best.clone();
            candidate.remove(remove_idx);
            if let Some(msg) = fails(&candidate) {
                best = candidate;
                reason = msg;
                changed = true;
                break;
            }
        }
    }
    (best, reason)
}

/// Runs one Bevy frame with an explicit `dt`, optionally dropping OS focus
/// confirmations to exercise `VERIFY_FOCUS_TIMEOUT` recovery.
fn step_frame(harness: &mut TestHarness, dt: Duration, drop_focus_events: bool) {
    *harness.world().resource_mut::<TimeUpdateStrategy>() = TimeUpdateStrategy::ManualDuration(dt);
    harness.app.update();
    let events = harness.mock_state.drain_events();
    for event in events {
        if drop_focus_events
            && matches!(
                event,
                PaneruEvent::WindowFocused { .. } | PaneruEvent::ApplicationFrontSwitched { .. }
            )
        {
            continue;
        }
        harness.world().write_message::<PaneruEvent>(event);
    }
}

fn active_space_id(world: &mut World) -> WorkspaceId {
    world
        .query_filtered::<&LayoutStrip, With<ActiveWorkspaceMarker>>()
        .single(world)
        .expect("one active workspace")
        .id()
}

fn focused_window_id(world: &mut World) -> Option<WinID> {
    world
        .query_filtered::<&Window, With<FocusedMarker>>()
        .iter(world)
        .next()
        .map(|w| w.id())
}

fn make_paging_config(enabled: bool, reversed: bool, page_distance_cm: f64) -> Config {
    let dir = if reversed { "Reversed" } else { "Natural" };
    Config::try_from(
        format!(
            "[options]\nanimation_speed = 14.0\n[swipe.gesture]\nfingers_count = 3\npaging = {enabled}\ndirection = \"{dir}\"\npage_distance_cm = {page_distance_cm}\nhaptics = false\n"
        )
        .as_str(),
    )
    .expect("valid paging config")
}

fn two_space_paging_harness(initial_config: Config) -> TestHarness {
    let mut harness = TestHarness::new().with_config(initial_config);
    harness.mock_state.add_display(
        TEST_DISPLAY_ID,
        IRect::new(0, 0, TEST_DISPLAY_WIDTH, TEST_DISPLAY_HEIGHT),
        vec![TEST_WORKSPACE_ID, SECOND_SPACE_ID],
    );
    for id in 0..4 {
        harness = harness.with_workspace_window(id, TEST_WORKSPACE_ID, |window| {
            let x = id * 500;
            window.frame = IRect::new(x, TEST_MENUBAR_HEIGHT, x + 500, TEST_DISPLAY_HEIGHT);
        });
    }
    for id in 10..14 {
        harness = harness.with_workspace_window(id, SECOND_SPACE_ID, |window| {
            let x = (id - 10) * 500;
            window.frame = IRect::new(x, TEST_MENUBAR_HEIGHT, x + 500, TEST_DISPLAY_HEIGHT);
        });
    }
    harness.mock_state.set_cursor_position(IVec2::new(500, 5));
    harness.run(vec![
        PaneruEvent::MenuOpened { window_id: 0 },
        PaneruEvent::Command {
            command: Command::Window(Operation::Focus(Direction::First)),
        },
    ]);
    harness.advance(Duration::from_millis(200));
    harness
}

// ============================================================================
// Part 1: Randomized Stateful Property Test for Paging (`PageGestureState`)
// ============================================================================

#[derive(Clone, Debug)]
enum PagingAction {
    TouchDown,
    TouchUp,
    SwipeBurst { distance_cm: f64, fingers: usize },
    OpposingBurst,
    KeyboardFocus(Direction),
    SameFrameSwipeAndKeyFocus { distance_cm: f64, dir: Direction },
    DoubleFrameKeyPreempt { distance_cm: f64 },
    InjectStalePageRequest { gen_offset: u64, dir: Direction },
    SwitchSpace,
    ReloadConfig { enabled: bool, reversed: bool },
    ToggleMissionControl(bool),
    SetStallFocus(bool),
    AdvanceMs(u64),
}

#[derive(Default)]
struct PagingPropStats {
    dispatches: usize,
    stalled_timeouts: usize,
    double_key_preempts: usize,
    space_switches: usize,
    config_reloads: usize,
    mission_control_cancels: usize,
    opposing_reversals: usize,
}

fn check_paging_invariants(
    world: &mut World,
    config_paging_enabled: bool,
    step_label: &str,
) -> Result<PageGestureSnapshot, String> {
    let snap = page_gesture_snapshot(world);
    if !snap.accumulated_cm.is_finite() {
        return Err(format!(
            "{step_label}: accumulated_cm is non-finite ({})",
            snap.accumulated_cm
        ));
    }
    if snap.pending_runs > 1 {
        return Err(format!(
            "{step_label}: NoUnboundedPendingQueue violated: pending_runs={} > 1 (steps={})",
            snap.pending_runs, snap.pending_steps
        ));
    }
    if snap.pending_steps > MAX_PENDING_PAGE_STEPS {
        return Err(format!(
            "{step_label}: NoUnboundedPendingQueue violated: pending_steps={} > {MAX_PENDING_PAGE_STEPS}",
            snap.pending_steps
        ));
    }
    if !config_paging_enabled && (snap.pending_steps > 0 || snap.in_flight_dispatched) {
        return Err(format!(
            "{step_label}: NoUnboundedPendingQueue violated: paging disabled with pending_steps={} dispatched={}",
            snap.pending_steps, snap.in_flight_dispatched
        ));
    }
    Ok(snap)
}

#[expect(
    clippy::too_many_lines,
    reason = "stateful paging property driver kept cohesive in one function"
)]
fn run_paging_actions(
    initial_stall_focus: bool,
    actions: &[PagingAction],
    stats: Option<&mut PagingPropStats>,
) -> Option<String> {
    let mut paging_enabled = true;
    let mut reversed = false;
    let mut harness = two_space_paging_harness(make_paging_config(paging_enabled, reversed, 2.0));
    let mut stall_focus = initial_stall_focus;
    let mut mission_control = false;
    let mut local_stats = PagingPropStats::default();

    for (idx, action) in actions.iter().enumerate() {
        let label = format!("step {idx} ({action:?})");
        match *action {
            PagingAction::TouchDown => {
                harness.world().write_message(PaneruEvent::TouchpadDown);
                step_frame(&mut harness, Duration::from_millis(16), stall_focus);
            }
            PagingAction::TouchUp => {
                harness.world().write_message(PaneruEvent::TouchpadUp);
                step_frame(&mut harness, Duration::from_millis(16), stall_focus);
            }
            PagingAction::SwipeBurst {
                distance_cm,
                fingers,
            } => {
                harness.world().write_message(PaneruEvent::Swipe {
                    delta: if distance_cm.is_finite() {
                        distance_cm * 0.05
                    } else {
                        0.0
                    },
                    fingers,
                    distance_cm,
                });
                step_frame(&mut harness, Duration::from_millis(16), stall_focus);
            }
            PagingAction::OpposingBurst => {
                local_stats.opposing_reversals += 1;
                for &cm in &[4.2, -2.1, 4.2, -6.3, 2.1, -2.1] {
                    harness.world().write_message(PaneruEvent::Swipe {
                        delta: cm * 0.05,
                        fingers: 3,
                        distance_cm: cm,
                    });
                }
                step_frame(&mut harness, Duration::from_millis(16), stall_focus);
            }
            PagingAction::KeyboardFocus(ref dir) => {
                harness.world().write_message(PaneruEvent::Command {
                    command: Command::Window(Operation::Focus(dir.clone())),
                });
                step_frame(&mut harness, Duration::from_millis(16), stall_focus);
            }
            PagingAction::SameFrameSwipeAndKeyFocus {
                distance_cm,
                ref dir,
            } => {
                harness.world().write_message(PaneruEvent::Command {
                    command: Command::Window(Operation::Focus(dir.clone())),
                });
                harness.world().write_message(PaneruEvent::Swipe {
                    delta: distance_cm * 0.05,
                    fingers: 3,
                    distance_cm,
                });
                step_frame(&mut harness, Duration::from_millis(16), stall_focus);
            }
            PagingAction::DoubleFrameKeyPreempt { distance_cm } => {
                local_stats.double_key_preempts += 1;
                harness.world().write_message(PaneruEvent::Swipe {
                    delta: distance_cm * 0.05,
                    fingers: 3,
                    distance_cm,
                });
                harness.world().write_message(PaneruEvent::Command {
                    command: Command::Window(Operation::Focus(Direction::East)),
                });
                step_frame(&mut harness, Duration::from_millis(16), stall_focus);
                harness.world().write_message(PaneruEvent::Command {
                    command: Command::Window(Operation::Focus(Direction::West)),
                });
                step_frame(&mut harness, Duration::from_millis(16), stall_focus);
            }
            PagingAction::InjectStalePageRequest {
                gen_offset,
                ref dir,
            } => {
                let current_gen = page_gesture_snapshot(harness.world()).generation;
                let stale_gen = current_gen.wrapping_sub(gen_offset.max(1));
                let before_focus = focused_window_id(harness.world());
                let before_snap = page_gesture_snapshot(harness.world());
                // A strip that an ordinary swipe moves focuses the column it lands on.
                let world = harness.world();
                let strip_moving = world.query::<&Scrolling>().iter(world).next().is_some();
                harness.world().write_message(PageFocusRequest {
                    direction: dir.clone(),
                    generation: stale_gen,
                });
                step_frame(&mut harness, Duration::from_millis(16), stall_focus);
                // If no valid request was in flight, a stale injected request must never
                // mutate focus or transition in_flight into awaiting.
                if !before_snap.in_flight_dispatched
                    && !before_snap.in_flight_awaiting
                    && before_snap.pending_steps == 0
                {
                    let after_snap = page_gesture_snapshot(harness.world());
                    let after_focus = focused_window_id(harness.world());
                    let request_moved_focus = !strip_moving && after_focus != before_focus;
                    if after_snap.in_flight_awaiting || request_moved_focus {
                        return Some(format!(
                            "{label}: StaleGenerationNeverDispatches violated: stale gen {stale_gen} (current {current_gen}) mutated focus {before_focus:?} -> {after_focus:?}"
                        ));
                    }
                }
            }
            PagingAction::SwitchSpace => {
                local_stats.space_switches += 1;
                let current = active_space_id(harness.world());
                let next_space = if current == TEST_WORKSPACE_ID {
                    SECOND_SPACE_ID
                } else {
                    TEST_WORKSPACE_ID
                };
                harness
                    .mock_state
                    .activate_workspace(TEST_DISPLAY_ID, next_space, false);
                harness.world().write_message(PaneruEvent::SpaceChanged);
                step_frame(&mut harness, Duration::from_millis(16), stall_focus);
                // After Space switch, any previous workspace's paging steps/in-flight must be cleared.
                let after = page_gesture_snapshot(harness.world());
                if after.pending_steps > 0 || after.in_flight_dispatched || after.in_flight_awaiting
                {
                    return Some(format!(
                        "{label}: StaleGenerationNeverDispatches violated: Space switch {current} -> {next_space} kept paging state {after:?}"
                    ));
                }
            }
            PagingAction::ReloadConfig {
                enabled,
                reversed: next_rev,
            } => {
                local_stats.config_reloads += 1;
                let changed = enabled != paging_enabled || next_rev != reversed;
                paging_enabled = enabled;
                reversed = next_rev;
                let cfg = make_paging_config(paging_enabled, reversed, 2.0);
                harness.world().insert_resource(cfg);
                step_frame(&mut harness, Duration::from_millis(16), stall_focus);
                if changed && !mission_control {
                    let after = page_gesture_snapshot(harness.world());
                    if after.pending_steps > 0
                        || after.in_flight_dispatched
                        || after.in_flight_awaiting
                    {
                        return Some(format!(
                            "{label}: StaleGenerationNeverDispatches violated: config reload kept paging state {after:?}"
                        ));
                    }
                }
            }
            PagingAction::ToggleMissionControl(enter) => {
                mission_control = enter;
                if enter {
                    local_stats.mission_control_cancels += 1;
                    harness
                        .world()
                        .write_message(PaneruEvent::MissionControlShowAllWindows);
                } else {
                    harness
                        .world()
                        .write_message(PaneruEvent::MissionControlExit);
                }
                step_frame(&mut harness, Duration::from_millis(16), stall_focus);
                if enter {
                    let after = page_gesture_snapshot(harness.world());
                    if after.pending_steps > 0
                        || after.in_flight_dispatched
                        || after.in_flight_awaiting
                    {
                        return Some(format!(
                            "{label}: Mission Control entry left paging state {after:?}"
                        ));
                    }
                }
            }
            PagingAction::SetStallFocus(stall) => {
                stall_focus = stall;
            }
            PagingAction::AdvanceMs(dt_ms) => {
                let before = page_gesture_snapshot(harness.world());
                step_frame(&mut harness, Duration::from_millis(dt_ms), stall_focus);
                let after = page_gesture_snapshot(harness.world());
                if (before.in_flight_awaiting || before.in_flight_dispatched)
                    && !after.in_flight_awaiting
                    && !after.in_flight_dispatched
                    && stall_focus
                {
                    local_stats.stalled_timeouts += 1;
                }
            }
        }

        let snap = match check_paging_invariants(harness.world(), paging_enabled, &label) {
            Ok(snap) => snap,
            Err(err) => return Some(err),
        };
        if snap.in_flight_dispatched || snap.in_flight_awaiting {
            local_stats.dispatches += 1;
        }
    }

    // Exit Mission Control if still active so paging systems can drain cleanly.
    if mission_control {
        harness
            .world()
            .write_message(PaneruEvent::MissionControlExit);
        step_frame(&mut harness, Duration::from_millis(20), stall_focus);
    }

    // Liveness check (`InFlightEventuallyClears`): even if `stall_focus` stays true
    // (dropping OS focus confirmations) or double-frame keyboard preemption dropped
    // `PageFocusRequest`, bounded frame advancement must clear `in_flight`, `pending`,
    // and `active` cleanly without wedging.
    for _ in 0..120 {
        let before = page_gesture_snapshot(harness.world());
        step_frame(&mut harness, Duration::from_millis(25), stall_focus);
        let after = match check_paging_invariants(harness.world(), paging_enabled, "drain") {
            Ok(snap) => snap,
            Err(err) => return Some(err),
        };
        if (before.in_flight_awaiting || before.in_flight_dispatched)
            && !after.in_flight_awaiting
            && !after.in_flight_dispatched
            && stall_focus
        {
            local_stats.stalled_timeouts += 1;
        }
        if !after.in_flight_dispatched
            && !after.in_flight_awaiting
            && after.pending_steps == 0
            && !after.active
        {
            break;
        }
    }
    let final_snap = page_gesture_snapshot(harness.world());
    if final_snap.in_flight_dispatched
        || final_snap.in_flight_awaiting
        || final_snap.pending_steps > 0
        || final_snap.active
    {
        return Some(format!(
            "InFlightEventuallyClears violated after 3s drain (stall_focus={stall_focus}): {final_snap:?}"
        ));
    }

    if let Some(out) = stats {
        out.dispatches += local_stats.dispatches;
        out.stalled_timeouts += local_stats.stalled_timeouts;
        out.double_key_preempts += local_stats.double_key_preempts;
        out.space_switches += local_stats.space_switches;
        out.config_reloads += local_stats.config_reloads;
        out.mission_control_cancels += local_stats.mission_control_cancels;
        out.opposing_reversals += local_stats.opposing_reversals;
    }
    None
}

#[test]
fn a_swipe_that_lands_may_move_focus_as_a_stale_page_request_arrives() {
    // Paging is off, so the swipe scrolls the strip, and focus follows it when it lands.
    // Shrunk from seed 1100106.
    let actions = [
        PagingAction::ReloadConfig {
            enabled: false,
            reversed: true,
        },
        PagingAction::SwipeBurst {
            distance_cm: -2.2,
            fingers: 3,
        },
        PagingAction::AdvanceMs(160),
        PagingAction::InjectStalePageRequest {
            gen_offset: 3,
            dir: Direction::East,
        },
    ];
    assert_eq!(run_paging_actions(true, &actions, None), None);
}

#[test]
fn prop_paging_state_machine_invariants() {
    let mut stats = PagingPropStats::default();
    for seed in prop_seeds(25) {
        let initial_stall_focus = seed % 3 == 0;
        let mut rng = SplitMix64::new(0x5041_4745_0001 ^ seed);
        let actions: Vec<PagingAction> = (0..26)
            .map(|_| match rng.usize(16) {
                0 => PagingAction::TouchDown,
                1 => PagingAction::TouchUp,
                2..=4 => {
                    let distance_cm = *rng.pick(&[
                        0.6,
                        2.0,
                        4.5,
                        -2.2,
                        -6.5,
                        180.0,
                        1e12,
                        f64::NAN,
                        f64::INFINITY,
                    ]);
                    let fingers = if rng.usize(6) == 0 { 4 } else { 3 };
                    PagingAction::SwipeBurst {
                        distance_cm,
                        fingers,
                    }
                }
                5 => PagingAction::OpposingBurst,
                6 => PagingAction::KeyboardFocus(if rng.bool() {
                    Direction::East
                } else {
                    Direction::West
                }),
                7 => PagingAction::SameFrameSwipeAndKeyFocus {
                    distance_cm: if rng.bool() { 2.2 } else { -4.4 },
                    dir: if rng.bool() {
                        Direction::East
                    } else {
                        Direction::West
                    },
                },
                8 => PagingAction::DoubleFrameKeyPreempt {
                    distance_cm: if rng.bool() { 4.2 } else { -2.2 },
                },
                9 => PagingAction::InjectStalePageRequest {
                    gen_offset: u64::try_from(rng.usize(3) + 1).unwrap(),
                    dir: if rng.bool() {
                        Direction::East
                    } else {
                        Direction::West
                    },
                },
                10 => PagingAction::SwitchSpace,
                11 => PagingAction::ReloadConfig {
                    enabled: rng.usize(4) != 0,
                    reversed: rng.bool(),
                },
                12 => PagingAction::ToggleMissionControl(rng.bool()),
                13 => PagingAction::SetStallFocus(rng.bool()),
                _ => PagingAction::AdvanceMs(*rng.pick(&[1, 16, 40, 160, 350])),
            })
            .collect();

        if run_paging_actions(initial_stall_focus, &actions, Some(&mut stats)).is_some() {
            let (minimal, reason) = shrink_sequence(&actions, |seq| {
                run_paging_actions(initial_stall_focus, seq, None)
            });
            panic!(
                "Paging state-machine invariant failed (seed={seed}, initial_stall={initial_stall_focus}): {reason}\nminimal actions: {minimal:?}"
            );
        }
    }

    assert!(
        stats.dispatches > 0
            && stats.stalled_timeouts > 0
            && stats.double_key_preempts > 0
            && stats.space_switches > 0
            && stats.config_reloads > 0
            && stats.mission_control_cancels > 0
            && stats.opposing_reversals > 0,
        "Paging property suite must exercise dispatches ({}), stalled timeouts ({}), double-key preempts ({}), space switches ({}), config reloads ({}), mission control ({}), and opposing reversals ({})",
        stats.dispatches,
        stats.stalled_timeouts,
        stats.double_key_preempts,
        stats.space_switches,
        stats.config_reloads,
        stats.mission_control_cancels,
        stats.opposing_reversals
    );
}

// ============================================================================
// Part 2: Randomized Stateful Property Test for Swipe, SettleEase,
//         ManualStripOffset, and CoverSwipe Handoff
// ============================================================================

#[derive(Default)]
struct SwipeCoverLog {
    denied: bool,
    cover_shown: bool,
    shows: usize,
    hides: usize,
    slides: usize,
    places: usize,
    asks: Vec<(CoverSubject, u32)>,
}

struct PropSwipeScreen(Rc<RefCell<SwipeCoverLog>>);

impl CoverScreen for PropSwipeScreen {
    fn may_photograph(&self) -> bool {
        !self.0.borrow().denied
    }

    fn photograph_window(
        &mut self,
        window: WinID,
        _size: IVec2,
        _display: CGDirectDisplayID,
        generation: u32,
    ) {
        self.0
            .borrow_mut()
            .asks
            .push((CoverSubject::Window(window), generation));
    }

    fn photograph_desktop(
        &mut self,
        display: CGDirectDisplayID,
        _excluding: &[WinID],
        generation: u32,
    ) {
        self.0
            .borrow_mut()
            .asks
            .push((CoverSubject::Desktop(display), generation));
    }

    fn show(&mut self, _scene: &CoverScene) {
        let mut log = self.0.borrow_mut();
        log.cover_shown = true;
        log.shows += 1;
    }

    fn slide(&mut self, _display: CGDirectDisplayID, _path: &[f64], _step: f64) {
        self.0.borrow_mut().slides += 1;
    }

    fn place(&mut self, _display: CGDirectDisplayID, _x: f64) {
        self.0.borrow_mut().places += 1;
    }

    fn morph(
        &mut self,
        _display: CGDirectDisplayID,
        _frames: &[(WinID, IRect, IRect)],
        _shares: &[f64],
        _step: f64,
    ) {
    }

    fn replace_picture(
        &mut self,
        _display: CGDirectDisplayID,
        _window: WinID,
        _size: IVec2,
        _photo: &Photo,
    ) -> bool {
        true
    }

    fn open(&mut self, _display: CGDirectDisplayID, _window: WinID) {}

    fn head_picture(
        &mut self,
        _display: CGDirectDisplayID,
        _window: WinID,
        _size: IVec2,
        _photo: &Photo,
    ) -> bool {
        true
    }

    fn morph_share(&self, _display: CGDirectDisplayID) -> Option<f64> {
        None
    }

    fn showing(&self, _display: CGDirectDisplayID) -> Option<f64> {
        None
    }

    fn shown(&self) -> Vec<CGDirectDisplayID> {
        if self.0.borrow().cover_shown {
            vec![TEST_DISPLAY_ID]
        } else {
            Vec::new()
        }
    }

    fn hide(&mut self, _display: CGDirectDisplayID) {
        let mut log = self.0.borrow_mut();
        log.cover_shown = false;
        log.hides += 1;
    }

    fn forget(&mut self, _window: Option<WinID>) {}
}

fn prop_pixel_image() -> CFRetained<CGImage> {
    let space = CGColorSpace::new_device_rgb().expect("rgb color space");
    let mut pixel = [0x80_u8, 0x80, 0x80, 0xff];
    // SAFETY: `pixel` holds 4 bytes matching a 1x1 32-bit RGBA bitmap context.
    let context = unsafe {
        CGBitmapContextCreate(
            pixel.as_mut_ptr().cast(),
            1,
            1,
            8,
            4,
            Some(&space),
            CGImageAlphaInfo::PremultipliedLast.0,
        )
    }
    .expect("bitmap context");
    CGBitmapContextCreateImage(Some(&context)).expect("cgimage")
}

fn make_swipe_config(
    animation_speed: Option<f64>,
    window_landing: bool,
    auto_center: bool,
    slide_pictures: bool,
) -> Config {
    let speed = animation_speed.map_or(String::new(), |s| format!("animation_speed = {s}\n"));
    Config::try_from(
        format!(
            "[options]\n{speed}auto_center = {auto_center}\nslide_window_pictures = {slide_pictures}\n[swipe.gesture]\nfingers_count = 3\nwindow_landing = {window_landing}\nhaptics = false\n[bindings]\n"
        )
        .as_str(),
    )
    .expect("valid swipe config")
}

fn prime_swipe_cover_photos(harness: &mut TestHarness, log: &Rc<RefCell<SwipeCoverLog>>) {
    let mut answered: HashSet<u32> = HashSet::new();
    let mut digest_id = 1_u64;
    for _ in 0..40 {
        harness.advance(Duration::from_millis(120));
        let pending: Vec<_> = log
            .borrow()
            .asks
            .iter()
            .copied()
            .filter(|&(_, generation)| answered.insert(generation))
            .collect();
        if pending.is_empty() && !answered.is_empty() {
            break;
        }
        for (subject, generation) in pending {
            digest_id += 1;
            harness.world().write_message(PaneruEvent::CoverPhoto {
                subject,
                generation,
                result: Ok(Photo {
                    digest: Digest(digest_id),
                    image: prop_pixel_image(),
                    edge_color: None,
                }),
                excluded: None,
            });
        }
    }
    harness.advance(Duration::from_millis(40));
}

#[derive(Clone, Debug)]
enum SwipeSettleAction {
    TouchDown,
    TouchUp,
    GestureDelta(f64),
    WheelDelta(f64),
    RetouchFlicker,
    KeyboardFocus(Direction),
    KeyboardCenter,
    KeyboardSnap,
    AdvanceIrregularUs(u64),
    ReloadConfig {
        animation_speed: Option<f64>,
        window_landing: bool,
        auto_center: bool,
        slide_pictures: bool,
    },
    SwitchSpace,
    ToggleMissionControl(bool),
    RefuseCapture,
}

#[derive(Default)]
struct SwipePropStats {
    gesture_swipes: usize,
    wheel_scrolls: usize,
    cover_swipes_seen: usize,
    settle_eases_seen: usize,
    manual_offsets_cleared: usize,
    keyboard_interrupts: usize,
    dt_spikes: usize,
    retouches: usize,
    space_switches: usize,
    config_reloads: usize,
    mission_control_cancels: usize,
    held_timeouts_drained: usize,
}

fn check_swipe_invariants(
    world: &mut World,
    log: &Rc<RefCell<SwipeCoverLog>>,
    step_label: &str,
) -> Result<(bool, bool, bool), String> {
    let mut saw_cover_swipe = false;
    let mut saw_settle_ease = false;
    let mut any_scrolling = false;

    let mut q = world.query_filtered::<(
        Entity,
        &Position,
        Option<&Scrolling>,
        Option<&ManualStripOffset>,
        Option<&RepositionMarker>,
        Option<&CoverSwipe>,
        Option<&CoverSlide>,
        Option<&CoverMorph>,
    ), (With<LayoutStrip>, Without<Window>)>();

    for (entity, pos, scrolling, manual, reposition, cover_swipe, cover_slide, cover_morph) in
        q.iter(world)
    {
        if let Some(scroll) = scrolling {
            any_scrolling = true;
            if !scroll.position.is_finite()
                || !scroll.velocity.is_finite()
                || !scroll.anchor.is_finite()
                || !scroll.origin.is_finite()
                || !scroll.slope.is_finite()
                || scroll.settle.is_some_and(|v| !v.is_finite())
            {
                return Err(format!(
                    "{step_label}: non-finite Scrolling state on {entity:?}: {scroll:?}"
                ));
            }
            if let Some(ease) = scroll.ease {
                saw_settle_ease = true;
                if !ease.from.is_finite()
                    || !ease.start.is_finite()
                    || !ease.elapsed.is_finite()
                    || !ease.animation_speed.is_finite()
                    || ease.flick.is_some_and(|v| !v.is_finite())
                {
                    return Err(format!(
                        "{step_label}: non-finite SettleEase on {entity:?}: {ease:?}"
                    ));
                }
            }
            // NoOvershootOrDriftOnCancel:
            // 1. Active scrolling must never coexist with an orphaned ManualStripOffset.
            if manual.is_some() {
                return Err(format!(
                    "{step_label}: NoOvershootOrDriftOnCancel violated: Scrolling and ManualStripOffset coexist on {entity:?}"
                ));
            }
            // 2. Uncovered strip must never have Scrolling fighting RepositionMarker.
            if reposition.is_some()
                && cover_swipe.is_none()
                && cover_slide.is_none()
                && cover_morph.is_none()
            {
                return Err(format!(
                    "{step_label}: NoOvershootOrDriftOnCancel violated: uncovered Scrolling and RepositionMarker coexist on {entity:?} (pos={:?}, target={:?})",
                    pos.0, reposition
                ));
            }
        }

        // 3. CoverSwipe must never survive without Scrolling.
        if cover_swipe.is_some() {
            saw_cover_swipe = true;
            if scrolling.is_none() {
                return Err(format!(
                    "{step_label}: NoOvershootOrDriftOnCancel violated: orphaned CoverSwipe without Scrolling on {entity:?}"
                ));
            }
        }
    }

    // 4. CoverScreen visibility must never stay shown when no cover component exists.
    let any_cover = world
        .query_filtered::<Entity, Or<(With<CoverSwipe>, With<CoverSlide>, With<CoverMorph>)>>()
        .iter(world)
        .next()
        .is_some();
    if !any_cover && log.borrow().cover_shown {
        return Err(format!(
            "{step_label}: NoOvershootOrDriftOnCancel violated: CoverScreen remains shown with no CoverSwipe/CoverSlide/CoverMorph component"
        ));
    }

    Ok((any_scrolling, saw_cover_swipe, saw_settle_ease))
}

#[expect(
    clippy::too_many_lines,
    reason = "stateful swipe/settle/cover property driver kept cohesive in one function"
)]
fn run_swipe_settle_actions(
    actions: &[SwipeSettleAction],
    stats: Option<&mut SwipePropStats>,
) -> Option<String> {
    let log = Rc::new(RefCell::new(SwipeCoverLog::default()));
    let mut harness =
        TestHarness::new().with_config(make_swipe_config(Some(14.0), false, false, true));
    harness.mock_state.add_display(
        TEST_DISPLAY_ID,
        IRect::new(0, 0, TEST_DISPLAY_WIDTH, TEST_DISPLAY_HEIGHT),
        vec![TEST_WORKSPACE_ID, SECOND_SPACE_ID],
    );
    for id in 0..4 {
        harness = harness.with_workspace_window(id, TEST_WORKSPACE_ID, |window| {
            let x = id * 600;
            window.frame = IRect::new(x, TEST_MENUBAR_HEIGHT, x + 600, TEST_DISPLAY_HEIGHT);
        });
    }
    for id in 10..13 {
        harness = harness.with_workspace_window(id, SECOND_SPACE_ID, |window| {
            let x = (id - 10) * 600;
            window.frame = IRect::new(x, TEST_MENUBAR_HEIGHT, x + 600, TEST_DISPLAY_HEIGHT);
        });
    }
    harness
        .world()
        .insert_non_send(CoverScreenHandle(Box::new(PropSwipeScreen(log.clone()))));
    harness.mock_state.set_cursor_position(IVec2::new(500, 5));
    harness.run(vec![
        PaneruEvent::MenuOpened { window_id: 0 },
        PaneruEvent::Command {
            command: Command::Window(Operation::Focus(Direction::First)),
        },
    ]);
    harness.advance(Duration::from_millis(200));
    prime_swipe_cover_photos(&mut harness, &log);

    let mut local_stats = SwipePropStats::default();
    let mut mission_control = false;

    for (idx, action) in actions.iter().enumerate() {
        let label = format!("step {idx} ({action:?})");
        let had_manual_before = harness
            .world()
            .query::<&ManualStripOffset>()
            .iter(harness.world())
            .next()
            .is_some();

        match *action {
            SwipeSettleAction::TouchDown => {
                harness.world().write_message(PaneruEvent::TouchpadDown);
                step_frame(&mut harness, Duration::from_millis(16), false);
            }
            SwipeSettleAction::TouchUp => {
                harness.world().write_message(PaneruEvent::TouchpadUp);
                step_frame(&mut harness, Duration::from_millis(16), false);
            }
            SwipeSettleAction::GestureDelta(delta) => {
                local_stats.gesture_swipes += 1;
                harness.world().write_message(PaneruEvent::Swipe {
                    delta,
                    fingers: 3,
                    distance_cm: 0.0,
                });
                step_frame(&mut harness, Duration::from_millis(16), false);
                if had_manual_before
                    && harness
                        .world()
                        .query::<&ManualStripOffset>()
                        .iter(harness.world())
                        .next()
                        .is_none()
                {
                    local_stats.manual_offsets_cleared += 1;
                }
            }
            SwipeSettleAction::WheelDelta(delta) => {
                local_stats.wheel_scrolls += 1;
                harness.world().write_message(PaneruEvent::Scroll { delta });
                step_frame(&mut harness, Duration::from_millis(16), false);
                if had_manual_before
                    && harness
                        .world()
                        .query::<&ManualStripOffset>()
                        .iter(harness.world())
                        .next()
                        .is_none()
                {
                    local_stats.manual_offsets_cleared += 1;
                }
            }
            SwipeSettleAction::RetouchFlicker => {
                local_stats.retouches += 1;
                harness.world().write_message(PaneruEvent::TouchpadUp);
                step_frame(&mut harness, Duration::from_millis(5), false);
                harness.world().write_message(PaneruEvent::TouchpadDown);
                step_frame(&mut harness, Duration::from_millis(5), false);
            }
            SwipeSettleAction::KeyboardFocus(ref dir) => {
                local_stats.keyboard_interrupts += 1;
                harness.world().write_message(PaneruEvent::Command {
                    command: Command::Window(Operation::Focus(dir.clone())),
                });
                step_frame(&mut harness, Duration::from_millis(16), false);
            }
            SwipeSettleAction::KeyboardCenter => {
                local_stats.keyboard_interrupts += 1;
                harness.world().write_message(PaneruEvent::Command {
                    command: Command::Window(Operation::Center),
                });
                step_frame(&mut harness, Duration::from_millis(16), false);
            }
            SwipeSettleAction::KeyboardSnap => {
                local_stats.keyboard_interrupts += 1;
                harness.world().write_message(PaneruEvent::Command {
                    command: Command::Window(Operation::Snap),
                });
                step_frame(&mut harness, Duration::from_millis(16), false);
            }
            SwipeSettleAction::AdvanceIrregularUs(us) => {
                if us <= 1_000 || us >= 250_000 {
                    local_stats.dt_spikes += 1;
                }
                step_frame(&mut harness, Duration::from_micros(us), false);
            }
            SwipeSettleAction::ReloadConfig {
                animation_speed,
                window_landing,
                auto_center,
                slide_pictures,
            } => {
                local_stats.config_reloads += 1;
                let cfg =
                    make_swipe_config(animation_speed, window_landing, auto_center, slide_pictures);
                harness.world().insert_resource(cfg);
                step_frame(&mut harness, Duration::from_millis(16), false);
            }
            SwipeSettleAction::SwitchSpace => {
                local_stats.space_switches += 1;
                let current = active_space_id(harness.world());
                let next_space = if current == TEST_WORKSPACE_ID {
                    SECOND_SPACE_ID
                } else {
                    TEST_WORKSPACE_ID
                };
                harness
                    .mock_state
                    .activate_workspace(TEST_DISPLAY_ID, next_space, false);
                harness.world().write_message(PaneruEvent::SpaceChanged);
                step_frame(&mut harness, Duration::from_millis(16), false);
            }
            SwipeSettleAction::ToggleMissionControl(enter) => {
                mission_control = enter;
                if enter {
                    local_stats.mission_control_cancels += 1;
                    harness
                        .world()
                        .write_message(PaneruEvent::MissionControlShowAllWindows);
                } else {
                    harness
                        .world()
                        .write_message(PaneruEvent::MissionControlExit);
                }
                step_frame(&mut harness, Duration::from_millis(16), false);
            }
            SwipeSettleAction::RefuseCapture => {
                log.borrow_mut().denied = true;
                if let Some((subject, generation)) = log.borrow().asks.last().copied() {
                    harness.world().write_message(PaneruEvent::CoverPhoto {
                        subject,
                        generation,
                        result: Err(PhotoError::Refused),
                        excluded: None,
                    });
                }
                step_frame(&mut harness, Duration::from_millis(16), false);
            }
        }

        let (_, saw_cover, saw_ease) = match check_swipe_invariants(harness.world(), &log, &label) {
            Ok(v) => v,
            Err(err) => return Some(err),
        };
        if saw_cover {
            local_stats.cover_swipes_seen += 1;
        }
        if saw_ease {
            local_stats.settle_eases_seen += 1;
        }
    }

    if mission_control {
        harness
            .world()
            .write_message(PaneruEvent::MissionControlExit);
        step_frame(&mut harness, Duration::from_millis(20), false);
    }

    // Liveness check (`SettlingEventuallyIdle`): intentionally do NOT send
    // `TouchpadUp` before draining so dropped lifts must still recover via
    // `HELD_FINGERS_TIMEOUT` (2s) and settle cleanly back to idle with no
    // lingering `Scrolling`, `CoverSwipe`, `CoverSlide`, or shown cover!
    let had_held_fingers_at_drain_start = harness
        .world()
        .query::<&Scrolling>()
        .iter(harness.world())
        .any(|s| s.fingers_down);

    for _ in 0..220 {
        step_frame(&mut harness, Duration::from_millis(20), false);
        let (any_scrolling, saw_cover, saw_ease) =
            match check_swipe_invariants(harness.world(), &log, "drain") {
                Ok(v) => v,
                Err(err) => return Some(err),
            };
        if saw_cover {
            local_stats.cover_swipes_seen += 1;
        }
        if saw_ease {
            local_stats.settle_eases_seen += 1;
        }
        let any_cover = harness
            .world()
            .query_filtered::<Entity, Or<(With<CoverSwipe>, With<CoverSlide>, With<CoverMorph>)>>()
            .iter(harness.world())
            .next()
            .is_some();
        if !any_scrolling && !any_cover && !log.borrow().cover_shown {
            if had_held_fingers_at_drain_start {
                local_stats.held_timeouts_drained += 1;
            }
            break;
        }
    }

    let remaining_scrolling = harness
        .world()
        .query::<&Scrolling>()
        .iter(harness.world())
        .count();
    let remaining_covers = harness
        .world()
        .query_filtered::<Entity, Or<(With<CoverSwipe>, With<CoverSlide>, With<CoverMorph>)>>()
        .iter(harness.world())
        .count();
    if remaining_scrolling > 0 || remaining_covers > 0 || log.borrow().cover_shown {
        return Some(format!(
            "SettlingEventuallyIdle violated after 4.4s drain (scrolling={remaining_scrolling}, covers={remaining_covers}, cover_shown={})",
            log.borrow().cover_shown
        ));
    }

    // Check active strip did not drift to an invalid/unclamped scroll input state.
    let active_strip_wheel_or_gesture_left = harness
        .world()
        .query::<&Scrolling>()
        .iter(harness.world())
        .any(|s| matches!(s.input, ScrollInput::Gesture | ScrollInput::Wheel));
    if active_strip_wheel_or_gesture_left {
        return Some("SettlingEventuallyIdle violated: Scrolling remained after drain".to_string());
    }

    if let Some(out) = stats {
        out.gesture_swipes += local_stats.gesture_swipes;
        out.wheel_scrolls += local_stats.wheel_scrolls;
        out.cover_swipes_seen += local_stats.cover_swipes_seen;
        out.settle_eases_seen += local_stats.settle_eases_seen;
        out.manual_offsets_cleared += local_stats.manual_offsets_cleared;
        out.keyboard_interrupts += local_stats.keyboard_interrupts;
        out.dt_spikes += local_stats.dt_spikes;
        out.retouches += local_stats.retouches;
        out.space_switches += local_stats.space_switches;
        out.config_reloads += local_stats.config_reloads;
        out.mission_control_cancels += local_stats.mission_control_cancels;
        out.held_timeouts_drained += local_stats.held_timeouts_drained;
    }
    None
}

#[test]
fn prop_swipe_settle_cover_and_manual_offset_invariants() {
    let mut stats = SwipePropStats::default();
    for seed in prop_seeds(20) {
        let mut rng = SplitMix64::new(0x5357_4950_4501 ^ seed);
        let actions: Vec<SwipeSettleAction> = (0..28)
            .map(|step| match rng.usize(18) {
                0 => SwipeSettleAction::TouchDown,
                1 => SwipeSettleAction::TouchUp,
                2..=4 => SwipeSettleAction::GestureDelta(*rng.pick(&[
                    0.02,
                    0.08,
                    0.35,
                    -0.02,
                    -0.12,
                    -0.4,
                    f64::NAN,
                    f64::INFINITY,
                ])),
                5 | 6 => {
                    SwipeSettleAction::WheelDelta(*rng.pick(&[8.0, -8.0, 45.0, -45.0, f64::NAN]))
                }
                7 => SwipeSettleAction::RetouchFlicker,
                8 => SwipeSettleAction::KeyboardFocus(if rng.bool() {
                    Direction::East
                } else {
                    Direction::West
                }),
                9 => SwipeSettleAction::KeyboardCenter,
                10 => SwipeSettleAction::KeyboardSnap,
                11..=13 => SwipeSettleAction::AdvanceIrregularUs(
                    *rng.pick(&[500, 16_000, 20_000, 60_000, 300_000, 1_500_000]),
                ),
                14 => SwipeSettleAction::ReloadConfig {
                    animation_speed: *rng.pick(&[None, Some(14.0), Some(40.0), Some(0.0)]),
                    window_landing: rng.bool(),
                    auto_center: rng.usize(4) == 0,
                    slide_pictures: rng.bool(),
                },
                15 => SwipeSettleAction::SwitchSpace,
                16 => SwipeSettleAction::ToggleMissionControl(rng.bool()),
                _ => {
                    if step >= 14 && rng.bool() {
                        SwipeSettleAction::RefuseCapture
                    } else {
                        SwipeSettleAction::GestureDelta(0.05)
                    }
                }
            })
            .collect();

        if run_swipe_settle_actions(&actions, Some(&mut stats)).is_some() {
            let (minimal, reason) =
                shrink_sequence(&actions, |seq| run_swipe_settle_actions(seq, None));
            panic!(
                "Swipe/Settle/Cover invariant failed (seed={seed}): {reason}\nminimal actions: {minimal:?}"
            );
        }
    }

    assert!(
        stats.gesture_swipes > 0
            && stats.wheel_scrolls > 0
            && stats.cover_swipes_seen > 0
            && stats.settle_eases_seen > 0
            && stats.manual_offsets_cleared > 0
            && stats.keyboard_interrupts > 0
            && stats.dt_spikes > 0
            && stats.retouches > 0
            && stats.space_switches > 0
            && stats.config_reloads > 0
            && stats.mission_control_cancels > 0
            && stats.held_timeouts_drained > 0,
        "Swipe/Settle property suite must exercise gestures ({}), wheel ({}), cover swipes ({}), settle eases ({}), manual offset clears ({}), keyboard interrupts ({}), dt spikes ({}), retouches ({}), space switches ({}), config reloads ({}), mission control ({}), and held-fingers timeout drains ({})",
        stats.gesture_swipes,
        stats.wheel_scrolls,
        stats.cover_swipes_seen,
        stats.settle_eases_seen,
        stats.manual_offsets_cleared,
        stats.keyboard_interrupts,
        stats.dt_spikes,
        stats.retouches,
        stats.space_switches,
        stats.config_reloads,
        stats.mission_control_cancels,
        stats.held_timeouts_drained
    );
}

// ============================================================================
// Part 3: Targeted Regression Tests for Uncovered SwipeSettle Bugs
// ============================================================================

/// Mutant `wedge_dispatched_on_key_preempt` (`InFlightEventuallyClears`):
/// Two consecutive frames of keyboard `Operation::Focus` while a `PageFocusRequest`
/// is buffered cause Bevy's double-buffered `Messages` to drop the unread request.
/// `PageInFlight::Dispatched` must recover and clear instead of wedging forever.
#[test]
fn regression_scroll_property_consecutive_keyboard_focus_does_not_wedge_dispatched_paging() {
    let mut harness = two_space_paging_harness(make_paging_config(true, false, 2.0));

    // Frame 1: paging swipe dispatches PageFocusRequest, preempted by keyboard Focus.
    harness.world().write_message(PaneruEvent::Swipe {
        delta: 0.2,
        fingers: 3,
        distance_cm: 4.0,
    });
    harness.world().write_message(PaneruEvent::Command {
        command: Command::Window(Operation::Focus(Direction::East)),
    });
    step_frame(&mut harness, Duration::from_millis(16), false);

    // Frame 2: second keyboard Focus preempts again, so Bevy evicts the unread
    // PageFocusRequest on Frame 3.
    harness.world().write_message(PaneruEvent::Command {
        command: Command::Window(Operation::Focus(Direction::West)),
    });
    step_frame(&mut harness, Duration::from_millis(16), false);

    // Drain up to 1s: in_flight must NOT remain wedged in Dispatched!
    for _ in 0..50 {
        step_frame(&mut harness, Duration::from_millis(20), false);
    }
    let snap = page_gesture_snapshot(harness.world());
    assert!(
        !snap.in_flight_dispatched && !snap.in_flight_awaiting && snap.pending_steps == 0,
        "PageInFlight::Dispatched wedged after consecutive keyboard preemption: {snap:?}"
    );
}

/// Mutant `keep_paging_on_workspace_switch` (`StaleGenerationNeverDispatches`):
/// Switching Spaces while `PageGestureState` holds queued steps must reset paging
/// state and never dispatch the previous Space's steps onto the new Space.
#[test]
fn regression_scroll_property_space_switch_clears_pending_paging_steps() {
    let mut harness = two_space_paging_harness(make_paging_config(true, false, 2.0));

    // Earn 3 steps on Space 1 while focus confirmation is stalled so 2 stay pending.
    harness.world().write_message(PaneruEvent::Swipe {
        delta: 0.3,
        fingers: 3,
        distance_cm: 6.0,
    });
    step_frame(&mut harness, Duration::from_millis(16), true);
    let before = page_gesture_snapshot(harness.world());
    assert!(
        before.pending_steps > 0,
        "expected queued pending steps on Space 1 before switch: {before:?}"
    );

    // Switch to Space 2.
    harness
        .mock_state
        .activate_workspace(TEST_DISPLAY_ID, SECOND_SPACE_ID, false);
    harness.world().write_message(PaneruEvent::SpaceChanged);
    step_frame(&mut harness, Duration::from_millis(16), false);

    let after = page_gesture_snapshot(harness.world());
    assert_eq!(
        after.pending_steps, 0,
        "Space switch must clear pending paging steps: {after:?}"
    );
    assert!(
        !after.in_flight_dispatched && !after.in_flight_awaiting,
        "Space switch must clear in-flight paging state: {after:?}"
    );
    assert!(
        after.generation > before.generation,
        "Space switch must bump paging generation ({} -> {})",
        before.generation,
        after.generation
    );
}

/// Mutant `unbounded_pending_queue` (`NoUnboundedPendingQueue`):
/// Alternating East/West bursts during stalled focus confirmation cancel opposing
/// steps and cap total pending steps, keeping `pending_runs <= 1` and bounded.
#[test]
fn regression_scroll_property_alternating_paging_burst_cancels_and_bounds_queue() {
    let mut harness = two_space_paging_harness(make_paging_config(true, false, 2.0));

    for i in 0..10 {
        let sign = if i % 2 == 0 { 1.0 } else { -1.0 };
        harness.world().write_message(PaneruEvent::Swipe {
            delta: 0.2 * sign,
            fingers: 3,
            distance_cm: 4.0 * sign,
        });
        step_frame(&mut harness, Duration::from_millis(16), true);
        let snap = page_gesture_snapshot(harness.world());
        assert!(
            snap.pending_runs <= 1 && snap.pending_steps <= MAX_PENDING_PAGE_STEPS,
            "alternating burst expanded pending queue unboundedly at iter {i}: {snap:?}"
        );
    }

    // Step 1: enter AwaitingFocus with 1 East step, queue 64 East steps while
    // awaiting focus, then earn 65 West steps in one sample; cancelling against
    // the full earned count must leave 1 West step instead of emptying the queue.
    harness.world().write_message(PaneruEvent::TouchpadDown);
    step_frame(&mut harness, Duration::from_millis(16), true);
    harness.world().write_message(PaneruEvent::Swipe {
        delta: 0.2,
        fingers: 3,
        distance_cm: 2.0, // 1 step dispatched -> in_flight_awaiting = true
    });
    step_frame(&mut harness, Duration::from_millis(16), true);
    harness.world().write_message(PaneruEvent::Swipe {
        delta: 1.0,
        fingers: 3,
        distance_cm: 128.0, // 64 steps queued East while awaiting focus
    });
    step_frame(&mut harness, Duration::from_millis(16), true);
    let queued_east = page_gesture_snapshot(harness.world());
    assert!(
        queued_east.in_flight_awaiting
            && queued_east.pending_runs == 1
            && queued_east.pending_steps == MAX_PENDING_PAGE_STEPS
            && queued_east.pending_direction == Some(Direction::East),
        "expected 64 East steps queued while awaiting focus: {queued_east:?}"
    );
    harness.world().write_message(PaneruEvent::Swipe {
        delta: -1.0,
        fingers: 3,
        distance_cm: -130.0, // 65 West steps cancel 64 East and leave 1 West
    });
    step_frame(&mut harness, Duration::from_millis(16), true);
    let reversed = page_gesture_snapshot(harness.world());
    assert_eq!(
        reversed.pending_direction,
        Some(Direction::West),
        "65 West steps against 64 queued East steps must reverse direction to West: {reversed:?}"
    );
    assert_eq!(
        reversed.pending_steps, 1,
        "65 West steps against 64 queued East steps must leave 1 net West step: {reversed:?}"
    );

    // Extreme finite distance must also stay bounded.
    harness.world().write_message(PaneruEvent::Swipe {
        delta: 1.0,
        fingers: 3,
        distance_cm: 1e12,
    });
    step_frame(&mut harness, Duration::from_millis(16), true);
    let snap = page_gesture_snapshot(harness.world());
    assert!(
        snap.pending_runs <= 1 && snap.pending_steps <= MAX_PENDING_PAGE_STEPS,
        "huge swipe distance exceeded pending step bound: {snap:?}"
    );
}

/// Mutant `keep_scrolling_on_keyboard_reposition` (`NoOvershootOrDriftOnCancel`):
/// Pressing `Operation::Center` during an uncovered active swipe must cancel
/// `Scrolling` immediately so the swipe neither fights nor snaps back over the
/// centered placement with an orphaned `ManualStripOffset`.
#[test]
fn regression_scroll_property_keyboard_center_during_uncovered_swipe_cancels_scrolling() {
    let mut harness = TestHarness::new().with_config(make_swipe_config(None, true, false, false));
    for id in 0..4 {
        harness = harness.with_window(id, move |window| {
            let x = id * 500;
            window.frame = IRect::new(x, TEST_MENUBAR_HEIGHT, x + 500, TEST_DISPLAY_HEIGHT);
        });
    }
    harness.mock_state.set_cursor_position(IVec2::new(500, 5));
    harness.run(vec![
        PaneruEvent::MenuOpened { window_id: 0 },
        PaneruEvent::Command {
            command: Command::Window(Operation::Focus(Direction::East)),
        },
    ]);
    assert_focused!(harness.world(), 1);

    // Start an uncovered window-landing swipe with fingers held down.
    harness.world().write_message(PaneruEvent::TouchpadDown);
    harness.world().write_message(PaneruEvent::Swipe {
        delta: 0.05,
        fingers: 3,
        distance_cm: 0.0,
    });
    step_frame(&mut harness, Duration::from_millis(16), false);
    assert!(
        harness
            .world()
            .query::<&Scrolling>()
            .iter(harness.world())
            .next()
            .is_some(),
        "swipe should be active"
    );

    // Press keyboard Center while fingers are still down (uncovered strip).
    harness.world().write_message(PaneruEvent::Command {
        command: Command::Window(Operation::Center),
    });
    step_frame(&mut harness, Duration::from_millis(16), false);

    // Scrolling must be cancelled and window 1 must remain centered on subsequent frames.
    let expected_center_x = (TEST_DISPLAY_WIDTH - 500) / 2;
    assert!(
        harness
            .world()
            .query::<&Scrolling>()
            .iter(harness.world())
            .next()
            .is_none(),
        "deliberate Center command must cancel active uncovered Scrolling"
    );
    step_frame(&mut harness, Duration::from_millis(20), false);
    step_frame(&mut harness, Duration::from_millis(20), false);
    assert_eq!(
        window_x(harness.world(), 1),
        expected_center_x,
        "strip must stay centered instead of reverting to pre-command swipe position"
    );
}

/// Real bug discovered by `prop_paging_state_machine_invariants` (minimal trace `[TouchDown]`):
/// `Event::TouchpadDown` set `active = true` without stamping `last_event`, so
/// `PAGE_GESTURE_TIMEOUT` could never fire if no `Swipe` or `TouchpadUp` followed.
#[test]
fn regression_scroll_property_touchpad_down_without_swipe_expires_after_timeout() {
    let mut harness = two_space_paging_harness(make_paging_config(true, false, 2.0));

    harness.world().write_message(PaneruEvent::TouchpadDown);
    step_frame(&mut harness, Duration::from_millis(16), false);
    assert!(
        page_gesture_snapshot(harness.world()).active,
        "TouchpadDown activates paging gesture"
    );

    // Advance past PAGE_GESTURE_TIMEOUT (150 ms) without TouchpadUp or Swipe.
    for _ in 0..12 {
        step_frame(&mut harness, Duration::from_millis(20), false);
    }
    let snap = page_gesture_snapshot(harness.world());
    assert!(
        !snap.active && !snap.in_flight_dispatched && !snap.in_flight_awaiting,
        "paging gesture must expire after PAGE_GESTURE_TIMEOUT when TouchpadDown has no follow-up: {snap:?}"
    );
}

/// Regression for S2 (`PreUpdate::Demux` boundary visibility):
/// Mission Control entry, `SpaceChanged`, and `ConfigRefresh` must reset paging
/// before `paging_gesture` or `command_move_focus` runs so zero focus side
/// effects reach macOS on the boundary frame.
#[test]
fn regression_scroll_property_boundary_events_block_same_frame_page_focus() {
    let cases: [(&str, PaneruEvent); 3] = [
        ("MissionControl", PaneruEvent::MissionControlShowAllWindows),
        ("SpaceChanged", PaneruEvent::SpaceChanged),
        ("ConfigRefresh", PaneruEvent::test_config_refresh()),
    ];

    for (name, boundary_event) in cases {
        let mut harness = two_space_paging_harness(make_paging_config(true, false, 2.0));
        assert_focused!(harness.world(), 0);
        let before_mock_focus = harness.mock_state.focused_window_id(TEST_PROCESS_ID);

        // Same frame carries a paging swipe AND the boundary event.
        harness.world().write_message(PaneruEvent::Swipe {
            delta: 0.2,
            fingers: 3,
            distance_cm: 2.5,
        });
        harness.world().write_message(boundary_event);
        step_frame(&mut harness, Duration::from_millis(16), false);

        assert_focused!(harness.world(), 0);
        assert_eq!(
            harness.mock_state.focused_window_id(TEST_PROCESS_ID),
            before_mock_focus,
            "{name}: boundary frame must never send a focus request to the OS"
        );
        let snap = page_gesture_snapshot(harness.world());
        assert!(
            !snap.in_flight_dispatched && !snap.in_flight_awaiting && snap.pending_steps == 0,
            "{name}: boundary frame must leave paging cleared: {snap:?}"
        );
    }
}

/// Regression for S3 (verified OS focus confirmation for `AwaitingFocus`):
/// Optimistic `FocusedMarker` insertion must NOT complete `AwaitingFocus` or
/// pulse haptics; the next pending page step must wait until macOS confirms
/// focus (or `VERIFY_FOCUS_TIMEOUT` expires without pulsing haptics).
#[test]
fn regression_scroll_property_awaiting_focus_waits_for_os_confirmation_or_timeout() {
    let config = Config::try_from(
        "[options]\nanimation_speed = 14.0\n[swipe.gesture]\nfingers_count = 3\npaging = true\ndirection = \"Natural\"\npage_distance_cm = 2.0\nhaptics = true\n",
    )
    .expect("valid paging config");
    let mut harness = two_space_paging_harness(config);
    let mut haptic_cursor =
        bevy::ecs::message::MessageCursor::<crate::ecs::focus::PageHapticRequest>::default();
    let count_haptics = |world: &World,
                         cursor: &mut bevy::ecs::message::MessageCursor<
        crate::ecs::focus::PageHapticRequest,
    >| {
        cursor
            .read(
                world
                    .resource::<bevy::ecs::message::Messages<crate::ecs::focus::PageHapticRequest>>(
                    ),
            )
            .count()
    };
    let _ = count_haptics(harness.world(), &mut haptic_cursor);

    // Earn 2 East steps while dropping OS WindowFocused confirmations.
    harness.world().write_message(PaneruEvent::Swipe {
        delta: 0.4,
        fingers: 3,
        distance_cm: 4.0,
    });
    step_frame(&mut harness, Duration::from_millis(16), true);

    // Frame 1 inserted FocusedMarker optimistically, but OS has not confirmed yet.
    let snap = page_gesture_snapshot(harness.world());
    assert!(
        snap.in_flight_awaiting,
        "AwaitingFocus must stay armed until OS confirms focus: {snap:?}"
    );
    assert_eq!(
        snap.pending_steps, 1,
        "second page step must stay queued while first awaits OS confirmation: {snap:?}"
    );
    assert_eq!(
        count_haptics(harness.world(), &mut haptic_cursor),
        0,
        "haptics must not pulse before OS confirms focus"
    );

    // Wait 100 ms (< VERIFY_FOCUS_TIMEOUT) without confirmation: still waiting.
    for _ in 0..5 {
        step_frame(&mut harness, Duration::from_millis(20), true);
    }
    let still_waiting = page_gesture_snapshot(harness.world());
    assert!(
        still_waiting.in_flight_awaiting && still_waiting.pending_steps == 1,
        "step 2 must stay queued while OS confirmation is delayed: {still_waiting:?}"
    );
    assert_eq!(count_haptics(harness.world(), &mut haptic_cursor), 0);

    // Deliver verified OS focus confirmation for window 1.
    harness
        .world()
        .write_message(PaneruEvent::WindowFocused { window_id: 1 });
    step_frame(&mut harness, Duration::from_millis(16), true);
    assert_eq!(
        count_haptics(harness.world(), &mut haptic_cursor),
        1,
        "verified OS focus must pulse exactly one haptic"
    );

    // Next frame dispatches step 2 (window 2), then OS refuses / drops confirmation.
    step_frame(&mut harness, Duration::from_millis(16), true);
    harness.mock_state.set_focused_window(1);
    let step2 = page_gesture_snapshot(harness.world());
    assert!(
        step2.in_flight_awaiting && step2.pending_steps == 0,
        "step 2 should dispatch after step 1 confirms: {step2:?}"
    );

    // Advance past VERIFY_FOCUS_TIMEOUT without confirmation: clears with no haptic.
    for _ in 0..25 {
        step_frame(&mut harness, Duration::from_millis(20), true);
    }
    let timed_out = page_gesture_snapshot(harness.world());
    assert!(
        !timed_out.in_flight_awaiting && !timed_out.in_flight_dispatched,
        "unconfirmed focus must clear on VERIFY_FOCUS_TIMEOUT: {timed_out:?}"
    );
    assert_eq!(
        count_haptics(harness.world(), &mut haptic_cursor),
        0,
        "timed-out focus must not pulse haptics"
    );
}

/// Regression for S4 (same-frame `Center`/`Snap` + swipe delta):
/// When `Operation::Center` lands on the strip's current position in the same
/// frame as a swipe delta while fingers are down, `ManualStripOffset` must
/// survive `swipe_gesture` so arbitration cancels `Scrolling` instead of
/// dropping `RepositionMarker`.
#[test]
fn regression_scroll_property_same_frame_center_and_swipe_preserves_manual_offset() {
    let mut harness = TestHarness::new().with_config(make_swipe_config(None, true, false, false));
    for id in 0..4 {
        harness = harness.with_window(id, move |window| {
            let x = id * 500;
            window.frame = IRect::new(x, TEST_MENUBAR_HEIGHT, x + 500, TEST_DISPLAY_HEIGHT);
        });
    }
    harness.mock_state.set_cursor_position(IVec2::new(500, 5));
    harness.run(vec![
        PaneruEvent::MenuOpened { window_id: 0 },
        PaneruEvent::Command {
            command: Command::Window(Operation::Focus(Direction::East)),
        },
        PaneruEvent::Command {
            command: Command::Window(Operation::Center),
        },
    ]);
    harness.advance(Duration::from_millis(300));
    let expected_center_x = (TEST_DISPLAY_WIDTH - 500) / 2;
    assert_eq!(window_x(harness.world(), 1), expected_center_x);

    // Start an active swipe at the exact centered position (`delta = 0.0` so
    // `position.0` equals the Center target while fingers are down).
    harness.world().write_message(PaneruEvent::TouchpadDown);
    harness.world().write_message(PaneruEvent::Swipe {
        delta: 0.0,
        fingers: 3,
        distance_cm: 0.0,
    });
    step_frame(&mut harness, Duration::from_millis(16), false);
    assert!(
        harness
            .world()
            .query::<&Scrolling>()
            .iter(harness.world())
            .next()
            .is_some(),
        "swipe should be active before same-frame Center"
    );

    // Same frame: explicit Center (target == current position) + subpixel swipe delta.
    harness.world().write_message(PaneruEvent::Command {
        command: Command::Window(Operation::Center),
    });
    harness.world().write_message(PaneruEvent::Swipe {
        delta: 0.0001,
        fingers: 3,
        distance_cm: 0.0,
    });
    step_frame(&mut harness, Duration::from_millis(16), false);

    assert!(
        harness
            .world()
            .query::<&Scrolling>()
            .iter(harness.world())
            .next()
            .is_none(),
        "same-frame Center must cancel Scrolling even when target == current position"
    );
    assert!(
        harness
            .world()
            .query::<&ManualStripOffset>()
            .iter(harness.world())
            .next()
            .is_some(),
        "same-frame Center must keep ManualStripOffset intact"
    );
    assert_eq!(window_x(harness.world(), 1), expected_center_x);

    // A genuinely later swipe on the next frame clears ManualStripOffset as normal.
    harness.world().write_message(PaneruEvent::Swipe {
        delta: 0.05,
        fingers: 3,
        distance_cm: 0.0,
    });
    step_frame(&mut harness, Duration::from_millis(16), false);
    assert!(
        harness
            .world()
            .query::<&ManualStripOffset>()
            .iter(harness.world())
            .next()
            .is_none(),
        "a later swipe must clear ManualStripOffset once the placement frame ends"
    );
}

/// Regression for S6 (generation comparison with a valid dispatch in flight):
/// A stale `PageFocusRequest` sitting ahead of a valid `PageFocusRequest` in
/// `Messages<PageFocusRequest>` while `in_flight == Dispatched` must be skipped
/// by generation so the valid request executes instead.
#[test]
fn regression_scroll_property_stale_request_ahead_of_valid_dispatch_is_ignored() {
    let mut harness = two_space_paging_harness(make_paging_config(true, false, 2.0));
    // Start focused on window 1 so both West (window 0) and East (window 2) exist.
    harness.run(vec![PaneruEvent::Command {
        command: Command::Window(Operation::Focus(Direction::East)),
    }]);
    harness.advance(Duration::from_millis(100));
    assert_focused!(harness.world(), 1);

    let current_gen = page_gesture_snapshot(harness.world()).generation;
    let stale_gen = current_gen.wrapping_sub(1);
    // Inject stale West request ahead of a valid East swipe on the same frame.
    harness.world().write_message(PageFocusRequest {
        direction: Direction::West,
        generation: stale_gen,
    });
    harness.world().write_message(PaneruEvent::Swipe {
        delta: 0.2,
        fingers: 3,
        distance_cm: 2.0,
    });
    step_frame(&mut harness, Duration::from_millis(16), false);

    assert_focused!(harness.world(), 2);
}

/// Regression for S2 (boundary invalidates in-flight `VerifyFocus`):
/// When a `ConfigRefresh` boundary arrives right as a page-origin `VerifyFocus`
/// retry is due, the boundary reset must clear `VerifyFocus` before
/// `detect_focus_rejection` runs in `Update::Events` so no retry `FocusWindow`
/// reaches macOS on or after the boundary frame.
#[test]
fn regression_scroll_property_boundary_cancels_pending_page_verify_focus_retry() {
    let mut harness = two_space_paging_harness(make_paging_config(true, false, 2.0));
    let w1 = harness
        .world()
        .query::<(Entity, &Window)>()
        .iter(harness.world())
        .find_map(|(entity, window)| (window.id() == 1).then_some(entity))
        .expect("window 1 exists");

    // Step East to w1 while dropping OS confirmation, then simulate app staying on w0.
    harness.world().write_message(PaneruEvent::Swipe {
        delta: 0.2,
        fingers: 3,
        distance_cm: 2.0,
    });
    step_frame(&mut harness, Duration::from_millis(16), true);
    assert_eq!(
        harness.mock_state.focused_window_id(TEST_PROCESS_ID),
        Some(1)
    );
    harness.mock_state.set_focused_window(0);
    assert!(
        harness.world().get::<VerifyFocus>(w1).is_some(),
        "page focus step must arm VerifyFocus on target"
    );

    // Advance 280 ms (just under VERIFY_FOCUS_TIMEOUT = 300 ms).
    for _ in 0..14 {
        step_frame(&mut harness, Duration::from_millis(20), true);
    }
    assert_eq!(
        harness.mock_state.focused_window_id(TEST_PROCESS_ID),
        Some(0)
    );
    assert!(harness.world().get::<VerifyFocus>(w1).is_some());

    // Deliver ConfigRefresh on the frame the 300 ms retry would otherwise fire.
    harness
        .world()
        .write_message(PaneruEvent::test_config_refresh());
    step_frame(&mut harness, Duration::from_millis(20), true);
    step_frame(&mut harness, Duration::from_millis(20), true);

    assert_eq!(
        harness.mock_state.focused_window_id(TEST_PROCESS_ID),
        Some(0),
        "boundary frame must invalidate page VerifyFocus so no retry focus reaches macOS"
    );
    assert!(
        harness.world().get::<VerifyFocus>(w1).is_none(),
        "VerifyFocus must be removed on boundary reset"
    );
}

/// Regression for S2 Case 1 (confirmed page -> Space switch -> no bounce back):
/// Once OS focus confirms a page step, `PageGestureState::in_flight` clears to
/// `None` while `VerifyFocus` remains armed until 300 ms. Switching Spaces at
/// 200 ms must cancel that `VerifyFocus` so the 300 ms retry cannot re-focus
/// the old Space's window and yank the user back.
#[test]
fn regression_scroll_property_space_switch_after_confirmed_page_cancels_verify_focus() {
    let mut harness = two_space_paging_harness(make_paging_config(true, false, 2.0));
    let w1 = harness
        .world()
        .query::<(Entity, &Window)>()
        .iter(harness.world())
        .find_map(|(entity, window)| (window.id() == 1).then_some(entity))
        .expect("window 1 exists");

    // Step East to w1 with immediate OS confirmation (processed on the following
    // frame) so `in_flight` clears to None while `VerifyFocus` stays armed.
    harness.world().write_message(PaneruEvent::Swipe {
        delta: 0.2,
        fingers: 3,
        distance_cm: 2.0,
    });
    step_frame(&mut harness, Duration::from_millis(16), false);
    step_frame(&mut harness, Duration::from_millis(16), false);
    assert_focused!(harness.world(), 1);
    let after_confirm = page_gesture_snapshot(harness.world());
    assert!(
        !after_confirm.in_flight_awaiting && !after_confirm.in_flight_dispatched,
        "confirmed page clears in_flight while VerifyFocus is still armed: {after_confirm:?}"
    );
    assert!(harness.world().get::<VerifyFocus>(w1).is_some());

    // Advance 200 ms, then switch to SECOND_SPACE_ID where window 10 takes focus.
    for _ in 0..10 {
        step_frame(&mut harness, Duration::from_millis(20), false);
    }
    harness
        .mock_state
        .activate_workspace(TEST_DISPLAY_ID, SECOND_SPACE_ID, false);
    harness.mock_state.set_focused_window(10);
    harness.world().write_message(PaneruEvent::SpaceChanged);
    harness
        .world()
        .write_message(PaneruEvent::WindowFocused { window_id: 10 });
    step_frame(&mut harness, Duration::from_millis(20), false);
    assert!(
        harness.world().get::<VerifyFocus>(w1).is_none(),
        "SpaceChanged must cancel VerifyFocus even after in_flight cleared"
    );

    // Advance well past the 300 ms retry window; focus and Space must stay on window 10.
    for _ in 0..15 {
        step_frame(&mut harness, Duration::from_millis(20), false);
    }
    assert_eq!(
        harness.mock_state.focused_window_id(TEST_PROCESS_ID),
        Some(10),
        "stale VerifyFocus retry must not focus window 1 on the old Space"
    );
    assert_focused!(harness.world(), 10);
}

/// Regression for S2 Case 2 (`TouchpadDown` clears `in_flight` -> boundary before 300 ms):
/// Even when `TouchpadDown` clears `PageGestureState::in_flight` before a
/// `ConfigRefresh` boundary arrives at 280 ms, `VerifyFocus` must be cancelled
/// so the window is neither retried at 300 ms nor floated at 1,320 ms.
#[test]
fn regression_scroll_property_boundary_after_touchdown_cancels_verify_focus_and_prevents_float() {
    let mut harness = two_space_paging_harness(make_paging_config(true, false, 2.0));
    let w1 = harness
        .world()
        .query::<(Entity, &Window)>()
        .iter(harness.world())
        .find_map(|(entity, window)| (window.id() == 1).then_some(entity))
        .expect("window 1 exists");

    // Step East to w1 while app refuses focus (mock stays on w0).
    harness.world().write_message(PaneruEvent::Swipe {
        delta: 0.2,
        fingers: 3,
        distance_cm: 2.0,
    });
    step_frame(&mut harness, Duration::from_millis(16), true);
    harness.mock_state.set_focused_window(0);
    assert!(harness.world().get::<VerifyFocus>(w1).is_some());

    // At 200 ms, TouchpadDown resets paging in_flight to None.
    for _ in 0..10 {
        step_frame(&mut harness, Duration::from_millis(20), true);
    }
    harness.world().write_message(PaneruEvent::TouchpadDown);
    step_frame(&mut harness, Duration::from_millis(20), true);
    let after_td = page_gesture_snapshot(harness.world());
    assert!(
        !after_td.in_flight_awaiting && !after_td.in_flight_dispatched,
        "TouchpadDown clears in_flight: {after_td:?}"
    );
    assert!(harness.world().get::<VerifyFocus>(w1).is_some());

    // At 280 ms, ConfigRefresh boundary arrives and must cancel VerifyFocus.
    for _ in 0..3 {
        step_frame(&mut harness, Duration::from_millis(20), true);
    }
    harness
        .world()
        .write_message(PaneruEvent::test_config_refresh());
    step_frame(&mut harness, Duration::from_millis(20), true);
    assert!(harness.world().get::<VerifyFocus>(w1).is_none());

    // Advance past both retry (300 ms) and rejection float (1,320 ms) deadlines.
    for _ in 0..60 {
        step_frame(&mut harness, Duration::from_millis(20), true);
    }
    assert_eq!(
        harness.mock_state.focused_window_id(TEST_PROCESS_ID),
        Some(0),
        "no retry focus must reach macOS after boundary"
    );
    assert!(
        harness.world().get::<Unmanaged>(w1).is_none(),
        "w1 must remain tiled instead of being floated after boundary cancelled VerifyFocus"
    );
}

/// Regression for S3 (same-column stacked window is NOT a native tab sibling):
/// When `w1` and `w2` are vertically stacked in the same column (distinct frames,
/// not a native tab group), an OS focus notification for `w1` whose live app
/// query reports `w2` must NOT falsely confirm `AwaitingFocus { target: w1 }`,
/// pulse haptics, or release the next queued page step.
#[test]
fn regression_scroll_property_stacked_sibling_does_not_confirm_page_focus() {
    let config = Config::try_from(
        "[options]\nanimation_speed = 14.0\n[swipe.gesture]\nfingers_count = 3\npaging = true\ndirection = \"Natural\"\npage_distance_cm = 2.0\nhaptics = true\n",
    )
    .expect("valid paging config");
    let mut harness = two_space_paging_harness(config);
    let mut haptic_cursor =
        bevy::ecs::message::MessageCursor::<crate::ecs::focus::PageHapticRequest>::default();
    let count_haptics = |world: &World,
                         cursor: &mut bevy::ecs::message::MessageCursor<
        crate::ecs::focus::PageHapticRequest,
    >| {
        cursor
            .read(
                world
                    .resource::<bevy::ecs::message::Messages<crate::ecs::focus::PageHapticRequest>>(
                    ),
            )
            .count()
    };

    // Focus window 2 and stack it vertically onto window 1 (same column, distinct frames).
    harness.run(vec![
        PaneruEvent::Command {
            command: Command::Window(Operation::Focus(Direction::East)),
        },
        PaneruEvent::Command {
            command: Command::Window(Operation::Focus(Direction::East)),
        },
        PaneruEvent::Command {
            command: Command::Window(Operation::Stack(Side::West)),
        },
        PaneruEvent::Command {
            command: Command::Window(Operation::Focus(Direction::West)),
        },
    ]);
    harness.advance(Duration::from_millis(300));
    assert_focused!(harness.world(), 0);
    let _ = count_haptics(harness.world(), &mut haptic_cursor);

    // Earn 2 East steps while dropping OS confirmations; step 1 targets column 1's window (w1 or w2).
    harness.world().write_message(PaneruEvent::Swipe {
        delta: 0.4,
        fingers: 3,
        distance_cm: 4.0,
    });
    step_frame(&mut harness, Duration::from_millis(16), true);

    let target_id = harness
        .world()
        .query::<(&Window, &FocusedMarker)>()
        .iter(harness.world())
        .next()
        .map(|(window, _)| window.id())
        .expect("optimistically focused stack member");
    assert!(
        target_id == 1 || target_id == 2,
        "expected step 1 to target the stacked column (w1 or w2), got {target_id}"
    );
    let other_stack_member = if target_id == 1 { 2 } else { 1 };
    let awaiting = page_gesture_snapshot(harness.world());
    assert!(
        awaiting.in_flight_awaiting && awaiting.pending_steps == 1,
        "expected AwaitingFocus with 1 queued step before notification: {awaiting:?}"
    );

    // App reports the OTHER window in the same vertical stack (not a native tab sibling).
    harness.mock_state.set_focused_window(other_stack_member);
    harness.world().write_message(PaneruEvent::WindowFocused {
        window_id: target_id,
    });
    step_frame(&mut harness, Duration::from_millis(16), true);

    let after = page_gesture_snapshot(harness.world());
    assert!(
        after.in_flight_awaiting && after.pending_steps == 1,
        "same-column vertical stack sibling must NOT confirm AwaitingFocus or release queued step: {after:?}"
    );
    assert_eq!(
        count_haptics(harness.world(), &mut haptic_cursor),
        0,
        "same-column vertical stack sibling must NOT pulse haptics"
    );
}

/// Regression for S9 (multiple boundary events in one frame):
/// Delivers `[SpaceChanged, ConfigRefresh]` from a `First` system ordered after
/// `MessageUpdateSystems` (matching production `pump_events` so unread events
/// survive Bevy's double-buffer swap into frame 2). Draining every event in the
/// batch ensures the second boundary event does not spill onto frame 2 and
/// suppress a fresh paging swipe.
#[test]
fn regression_scroll_property_batched_boundary_events_do_not_suppress_next_frame_swipe() {
    #[derive(Resource, Default)]
    struct FirstFrameEventQueue(Vec<PaneruEvent>);

    fn inject_first_events(
        mut queue: ResMut<FirstFrameEventQueue>,
        mut writer: MessageWriter<PaneruEvent>,
    ) {
        for event in queue.0.drain(..) {
            writer.write(event);
        }
    }

    let mut harness = two_space_paging_harness(make_paging_config(true, false, 2.0));
    harness.app.init_resource::<FirstFrameEventQueue>();
    harness.app.add_systems(
        First,
        inject_first_events.after(bevy::ecs::message::MessageUpdateSystems),
    );
    assert_focused!(harness.world(), 0);

    // Frame 1: two boundary events injected in `First` after `MessageUpdateSystems`.
    harness
        .world()
        .resource_mut::<FirstFrameEventQueue>()
        .0
        .extend([
            PaneruEvent::SpaceChanged,
            PaneruEvent::test_config_refresh(),
        ]);
    step_frame(&mut harness, Duration::from_millis(16), false);
    assert_focused!(harness.world(), 0);

    // Frame 2: clean frame with a fresh paging swipe East must execute normally.
    // With `.any(...)` early exit on frame 1, `ConfigRefresh` stayed unread across
    // the frame-2 buffer swap and suppressed this swipe.
    harness.world().write_message(PaneruEvent::Swipe {
        delta: 0.2,
        fingers: 3,
        distance_cm: 2.0,
    });
    step_frame(&mut harness, Duration::from_millis(16), false);
    assert_focused!(harness.world(), 1);
}

/// Regression for S11 (cross-Space shortcut retry survives its own `SpaceChanged`):
/// Focusing window 11 on `SECOND_SPACE_ID` via `FocusId` causes macOS to report
/// `SpaceChanged`. Because `VerifyFocus.page` is `false`, the boundary handler
/// must NOT cancel the shortcut's busy-app focus retry.
#[test]
fn regression_scroll_property_cross_space_shortcut_retry_survives_space_changed() {
    let mut harness = two_space_paging_harness(make_paging_config(true, false, 2.0));
    assert_focused!(harness.world(), 0);
    // Window 11 sits at x = 500..1000 (distinct from window 0's 0..500 so
    // `shares_a_tab_group` does not mistake them for native tabs).
    harness.world().write_message(PaneruEvent::Command {
        command: Command::Window(Operation::FocusId(11)),
    });
    step_frame(&mut harness, Duration::from_millis(16), true);

    // Busy app still reports window 0 after the first request, while macOS
    // reports the Space switch caused by focusing window 11.
    harness.mock_state.set_focused_window(0);
    harness
        .mock_state
        .activate_workspace(TEST_DISPLAY_ID, SECOND_SPACE_ID, false);
    harness.world().write_message(PaneruEvent::SpaceChanged);
    step_frame(&mut harness, Duration::from_millis(20), true);

    // Advance past VERIFY_FOCUS_TIMEOUT (300 ms); retry must still fire and
    // focus window 11 in macOS as well as the engine.
    for _ in 0..20 {
        step_frame(&mut harness, Duration::from_millis(20), true);
    }
    assert_eq!(
        harness.mock_state.focused_window_id(TEST_PROCESS_ID),
        Some(11),
        "cross-Space FocusId retry must survive its own SpaceChanged boundary"
    );
    assert_focused!(harness.world(), 11);
}

/// Regression for S11 (cross-display shortcut retry survives its own `DisplayChanged`):
/// Focusing window 11 on a second display via `FocusId` causes macOS to report
/// `DisplayChanged` (which also synthesizes `SpaceChanged`). Because
/// `VerifyFocus.page` is `false`, the boundary handler must NOT cancel the
/// shortcut's busy-app focus retry.
#[test]
fn regression_scroll_property_cross_display_shortcut_retry_survives_display_changed() {
    const SECOND_DISPLAY_ID: CGDirectDisplayID = TEST_DISPLAY_ID + 1;
    let mut harness = TestHarness::new().with_config(make_paging_config(true, false, 2.0));
    harness.mock_state.add_display(
        TEST_DISPLAY_ID,
        IRect::new(0, 0, TEST_DISPLAY_WIDTH, TEST_DISPLAY_HEIGHT),
        vec![TEST_WORKSPACE_ID],
    );
    harness.mock_state.add_display(
        SECOND_DISPLAY_ID,
        IRect::new(
            TEST_DISPLAY_WIDTH,
            0,
            TEST_DISPLAY_WIDTH * 2,
            TEST_DISPLAY_HEIGHT,
        ),
        vec![SECOND_SPACE_ID],
    );
    harness = harness.with_workspace_window(0, TEST_WORKSPACE_ID, |window| {
        window.frame = IRect::new(0, TEST_MENUBAR_HEIGHT, 500, TEST_DISPLAY_HEIGHT);
    });
    harness = harness.with_workspace_window(11, SECOND_SPACE_ID, |window| {
        window.frame = IRect::new(
            TEST_DISPLAY_WIDTH + 500,
            TEST_MENUBAR_HEIGHT,
            TEST_DISPLAY_WIDTH + 1000,
            TEST_DISPLAY_HEIGHT,
        );
    });
    harness.mock_state.set_cursor_position(IVec2::new(250, 5));
    harness.run(vec![
        PaneruEvent::MenuOpened { window_id: 0 },
        PaneruEvent::Command {
            command: Command::Window(Operation::Focus(Direction::First)),
        },
    ]);
    harness.advance(Duration::from_millis(200));
    assert_focused!(harness.world(), 0);

    harness.world().write_message(PaneruEvent::Command {
        command: Command::Window(Operation::FocusId(11)),
    });
    step_frame(&mut harness, Duration::from_millis(16), true);

    // Busy app still reports window 0 after the first request, while macOS
    // switches active display and posts DisplayChanged.
    harness.mock_state.set_focused_window(0);
    harness.mock_state.activate_display(SECOND_DISPLAY_ID);
    harness.world().write_message(PaneruEvent::DisplayChanged);
    step_frame(&mut harness, Duration::from_millis(20), true);

    for _ in 0..20 {
        step_frame(&mut harness, Duration::from_millis(20), true);
    }
    assert_eq!(
        harness.mock_state.focused_window_id(TEST_PROCESS_ID),
        Some(11),
        "cross-display FocusId retry must survive its own DisplayChanged boundary"
    );
    assert_focused!(harness.world(), 11);
}
