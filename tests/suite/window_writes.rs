//! Window writes reach each app on that app's own writer, so a slow app
//! holds up neither the engine frame nor any other app's windows.

use std::time::{Duration, Instant};

use bevy::prelude::*;

use crate::commands::{Direction, Operation};
use crate::config::{Config, MainOptions};
use crate::ecs::SpawnWindowTrigger;
use crate::events::Event;
use crate::manager::{Origin, Size, Window};
use crate::platform::{Pid, WinID};

use super::*;

/// Owns windows 0 and 2.
const SLOW_APP: Pid = TEST_PROCESS_ID;
/// Owns window 1.
const OTHER_APP: Pid = 2;

const WINDOW_WIDTH: i32 = 700;
/// How long each of the slow app's writes takes, like Helium mid-swipe.
const SLOW_WRITE: Duration = Duration::from_millis(200);
/// How long the other app's write may take to land while the slow app is
/// stuck.
const OTHER_APP_LANDING: Duration = Duration::from_millis(500);
/// Simulated time per frame, as the harness runs it.
const FRAME: Duration = Duration::from_millis(20);
const FLUSH: Duration = Duration::from_secs(5);

/// Three columns, wider together than the display, whose apps take their
/// writes through the engine's per-app writers, settled at the strip start.
fn harness() -> TestHarness {
    harness_with(|harness| harness)
}

/// [`harness`], with `setup` applied before any window opens.
fn harness_with(setup: impl FnOnce(TestHarness) -> TestHarness) -> TestHarness {
    let config: Config = (
        MainOptions {
            swipe_gesture_fingers: Some(3),
            ..Default::default()
        },
        vec![],
    )
        .into();
    let mut harness = setup(TestHarness::new().with_config(config).with_app(
        OTHER_APP,
        "other",
        "OtherApp",
        |_| {},
    ));
    harness.mock_state.queue_writes(SLOW_APP);
    harness.mock_state.queue_writes(OTHER_APP);
    for (id, pid) in [(0, SLOW_APP), (1, OTHER_APP), (2, SLOW_APP)] {
        let frame = IRect::new(0, 0, WINDOW_WIDTH, TEST_WINDOW_HEIGHT);
        let window = harness
            .mock_state
            .spawn_window(pid, TEST_WORKSPACE_ID, id, frame);
        harness.existed_at_launch([id]);
        harness.world().trigger(SpawnWindowTrigger(vec![window]));
    }
    harness.run(vec![
        Event::MenuOpened { window_id: 0 },
        window_command(Operation::Focus(Direction::First)),
    ]);
    assert!(harness.mock_state.flush_writes(FLUSH));
    harness
}

fn swipe(harness: &mut TestHarness) {
    harness.world().write_message::<Event>(Event::Swipe {
        delta: 0.3,
        fingers: 3,
        distance_cm: 0.0,
    });
}

/// The frame the engine asked window `id` to have.
fn engine_frame(world: &mut World, id: WinID) -> IRect {
    world
        .query::<&Window>()
        .iter(world)
        .find(|window| window.id() == id)
        .expect("window not found")
        .frame()
}

fn position_writes(mock_state: &MockState, id: WinID) -> usize {
    let mut writes = 0;
    mock_state.update_window(id, |window| writes = window.position_writes);
    writes
}

fn run_frames(harness: &mut TestHarness, frames: usize) {
    for _ in 0..frames {
        harness.advance(FRAME);
    }
}

/// Waits up to `timeout` for `done`, polling.
fn eventually(timeout: Duration, mut done: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        if done() {
            return true;
        }
        if Instant::now() > deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
}

/// Every write to the slow app takes 200ms, yet no engine frame of the swipe
/// waits for one, and once the app catches up every window is where the
/// engine put it.
#[test]
fn a_slow_app_does_not_hold_up_the_engine_frame() {
    let mut harness = harness();
    harness.mock_state.set_write_delay(SLOW_APP, SLOW_WRITE);
    let before = engine_frame(harness.world(), 0);

    swipe(&mut harness);
    assert_no_frame_waited(&mut harness, 15);

    assert_ne!(
        engine_frame(harness.world(), 0),
        before,
        "the swipe moved the slow app's window"
    );
    assert!(harness.mock_state.flush_writes(FLUSH));
    for id in 0..3 {
        assert_eq!(
            harness.mock_state.ax_frame(id),
            engine_frame(harness.world(), id),
            "window {id} landed where the engine put it"
        );
    }
}

/// While the slow app is stuck inside a write, the other app's window still
/// gets its frame at once.
#[test]
fn other_apps_get_their_writes_while_one_app_is_stuck() {
    let mut harness = harness();
    let stuck_at = harness.mock_state.ax_frame(0);
    harness.mock_state.hold_writes(SLOW_APP);

    swipe(&mut harness);
    run_frames(&mut harness, 3);

    let other = engine_frame(harness.world(), 1);
    let landed = eventually(OTHER_APP_LANDING, || {
        harness.mock_state.ax_frame(1) == other
    });
    let slow_app_frame = harness.mock_state.ax_frame(0);
    harness.mock_state.release_writes(SLOW_APP);

    assert!(landed, "the other app's window reached {other:?}");
    assert_eq!(
        slow_app_frame, stuck_at,
        "the stuck app had not applied its write yet"
    );
    assert!(harness.mock_state.flush_writes(FLUSH));
    assert_eq!(
        harness.mock_state.ax_frame(0),
        engine_frame(harness.world(), 0)
    );
}

/// Focusing a window raises it, and its app answers the raise on its main
/// thread: a busy app took up to 206 ms (miri#326). The frame that starts
/// the slide to it does not wait for the answer, and the raise lands once
/// the app is free.
#[test]
fn a_raise_the_app_is_slow_to_answer_does_not_hold_up_the_slide() {
    let mut harness = harness();
    let raises = harness.mock_state.raise_count();
    let other_before = engine_frame(harness.world(), 1);
    harness.mock_state.hold_writes(SLOW_APP);

    harness
        .world()
        .write_message::<Event>(window_command(Operation::Focus(Direction::Last)));
    assert_no_frame_waited(&mut harness, 1);

    let other = engine_frame(harness.world(), 1);
    assert_ne!(
        other, other_before,
        "the first frame moved the other app's window"
    );
    let landed = eventually(OTHER_APP_LANDING, || {
        harness.mock_state.ax_frame(1) == other
    });
    let raised_while_held = harness.mock_state.raise_count() - raises;
    harness.mock_state.release_writes(SLOW_APP);

    assert!(landed, "the other app's window reached {other:?}");
    assert_eq!(
        raised_while_held, 0,
        "the held app had not answered the raise"
    );
    assert!(harness.mock_state.flush_writes(FLUSH));
    assert_eq!(harness.mock_state.raise_count() - raises, 1);
    assert_eq!(harness.mock_state.window_order(&[0, 1, 2]).last(), Some(&2));
}

/// A held app stays stuck until the test releases it, backed by a hold limit
/// far longer than any test run.
#[test]
fn a_held_app_stays_stuck_until_released() {
    assert!(
        MockState::write_hold_limit() >= Duration::from_secs(30),
        "write hold limit must outlast any slow CI test frame"
    );
    let mut harness = harness();
    let stuck_at = harness.mock_state.ax_frame(0);
    harness.mock_state.hold_writes(SLOW_APP);

    swipe(&mut harness);
    run_frames(&mut harness, 3);
    assert!(
        harness.mock_state.wait_until_stuck(SLOW_APP, FLUSH),
        "the slow app is stuck in its first write"
    );

    let held_frame = harness.mock_state.ax_frame(0);
    harness.mock_state.release_writes(SLOW_APP);
    assert_eq!(
        held_frame, stuck_at,
        "the held app had not applied its write"
    );
    assert!(harness.mock_state.flush_writes(FLUSH));
    assert_eq!(
        harness.mock_state.ax_frame(0),
        engine_frame(harness.world(), 0)
    );
}

/// The engine asks for a new frame every swipe frame while the slow app is
/// stuck in its first write. Once it answers, it gets the newest frame only,
/// not every frame it missed.
#[test]
fn a_stuck_app_gets_only_the_newest_frame_once_it_answers() {
    let mut harness = harness();
    let before = position_writes(&harness.mock_state, 0);
    harness.mock_state.hold_writes(SLOW_APP);

    swipe(&mut harness);
    let mut asked = Vec::new();
    for _ in 0..10 {
        run_frames(&mut harness, 1);
        let frame = engine_frame(harness.world(), 0);
        if asked.last() != Some(&frame) {
            asked.push(frame);
        }
        // The writer thread may wake late on a loaded machine. Frames asked
        // for before it takes the first one would replace that one.
        assert!(
            harness.mock_state.wait_until_stuck(SLOW_APP, FLUSH),
            "the slow app is stuck in its first write"
        );
    }
    harness.mock_state.release_writes(SLOW_APP);
    assert!(harness.mock_state.flush_writes(FLUSH));

    assert!(
        asked.len() > 2,
        "the swipe asked for {} frames",
        asked.len()
    );
    assert_eq!(
        position_writes(&harness.mock_state, 0) - before,
        2,
        "the write in flight, then the newest frame"
    );
    assert_eq!(harness.mock_state.ax_frame(0), *asked.last().unwrap());
}

/// The engine process ends as soon as the exit cleanup returns, so every
/// window must have its exit frame by then, even from an app that answers
/// later than a frame read waits for.
#[test]
fn exit_cleanup_returns_only_once_a_slow_app_has_its_exit_frames() {
    use std::sync::{Arc, Mutex};

    use crate::manager::window_writer::LANDING_TIMEOUT;

    let mut harness = harness();
    let parked = engine_frame(harness.world(), 2);
    harness.mock_state.hold_writes(SLOW_APP);
    let waited_timeout = Arc::new(Mutex::new(None));
    {
        let observed = waited_timeout.clone();
        harness
            .mock_state
            .on_next_wait_writes_landed(move |mock_state, timeout| {
                assert!(
                    mock_state.wait_until_stuck(SLOW_APP, FLUSH),
                    "the slow app is stuck in its exit write"
                );
                assert_eq!(
                    mock_state.ax_frame(2),
                    parked,
                    "the parked window has not moved before the hold releases"
                );
                *observed.lock().unwrap() = Some(timeout);
                mock_state.release_writes(SLOW_APP);
            });
    }

    run_exit_cleanup(harness.world());
    harness.mock_state.release_writes(SLOW_APP);
    let landed = harness.mock_state.ax_frame(2);

    let waited = *waited_timeout.lock().unwrap();
    assert!(
        waited.is_some_and(|timeout| timeout > LANDING_TIMEOUT * 2),
        "exit cleanup must wait on writes with a budget past both per-window read timeouts, got {waited:?}"
    );
    let exit_frame = engine_frame(harness.world(), 2);
    assert_ne!(exit_frame, parked, "the exit moved the parked window");
    assert_eq!(landed, exit_frame);
}

/// Regression for Sol R4 S9 / Sol R5 S10: even when one app's blocked raise
/// consumes the exit retry budget (leaving responsive apps' exit targets
/// unchecked and in `keep_open`), the final flush gets a bounded grace period
/// covering the 250 ms AX restore timeout and verification read (here a
/// 225 ms finish delay exceeds the old 200 ms grace) so responsive apps still
/// restore their sinks (`finish()`) before cleanup returns.
#[test]
fn exit_cleanup_finishes_responsive_app_sink_when_another_app_raise_is_blocked() {
    let long = Duration::from_secs(60);
    let config: Config = (
        MainOptions {
            swipe_gesture_fingers: Some(3),
            ..Default::default()
        },
        vec![],
    )
        .into();
    let mut harness = TestHarness::with_writer_timing(long, long)
        .with_config(config)
        .with_app(OTHER_APP, "other", "OtherApp", |_| {});
    harness.mock_state.queue_writes(SLOW_APP);
    harness.mock_state.queue_writes(OTHER_APP);
    for (id, pid) in [(0, SLOW_APP), (1, OTHER_APP), (2, SLOW_APP)] {
        let frame = IRect::new(0, 0, WINDOW_WIDTH, TEST_WINDOW_HEIGHT);
        let window = harness
            .mock_state
            .spawn_window(pid, TEST_WORKSPACE_ID, id, frame);
        harness.existed_at_launch([id]);
        harness.world().trigger(SpawnWindowTrigger(vec![window]));
    }
    harness.run(vec![
        Event::MenuOpened { window_id: 0 },
        window_command(Operation::Focus(Direction::First)),
    ]);
    assert!(harness.mock_state.flush_writes(FLUSH));

    harness
        .mock_state
        .set_finish_delay(OTHER_APP, Duration::from_millis(225));
    let finishes_before = harness.mock_state.sink_finish_count(OTHER_APP);

    // Block SLOW_APP inside a raise so `wait_window_writes_landed` consumes
    // the full exit retry budget while OTHER_APP still has an exit target.
    harness.mock_state.hold_writes(SLOW_APP);
    harness
        .world()
        .write_message::<Event>(window_command(Operation::Focus(Direction::Last)));
    harness.advance(FRAME);

    run_exit_cleanup(harness.world());
    let finishes_at_return = harness.mock_state.sink_finish_count(OTHER_APP);

    harness.mock_state.release_writes(SLOW_APP);
    assert!(harness.mock_state.flush_writes(FLUSH));

    assert!(
        finishes_at_return > finishes_before,
        "exit cleanup must grant final flush grace so responsive apps finish their sinks even when another app's raise blocks the retry deadline"
    );
}

// --- Readers of a window's frame while the engine's write to it is pending ---

/// Holds the slow app, then has the engine move window `id` right by `dx`, so
/// that write stays pending until the test releases the app. Returns the
/// frame the engine asked for.
fn pend_move(harness: &mut TestHarness, id: WinID, dx: i32) -> IRect {
    harness.mock_state.hold_writes(SLOW_APP);
    let entity = find_window_entity(id, harness.world());
    harness
        .world()
        .get_mut::<crate::ecs::Position>(entity)
        .expect("a tiled window has a position")
        .0
        .x += dx;
    // The layout moves a window's slot with it.
    harness
        .world()
        .get_mut::<crate::ecs::PresentedOrigin>(entity)
        .expect("a tiled window has a slot")
        .0
        .x += dx;
    harness.advance(FRAME);
    let asked = engine_frame(harness.world(), id);
    assert_ne!(
        harness.mock_state.ax_frame(id),
        asked,
        "the write is pending"
    );
    asked
}

/// Releases the slow app and waits until its writes land.
fn release_slow_app(harness: &mut TestHarness) {
    harness.mock_state.release_writes(SLOW_APP);
    assert!(harness.mock_state.flush_writes(FLUSH));
}

/// Counts the engine's waits on an app's writer instead of timing frames, as
/// a loaded machine can stall a frame that never waited.
fn assert_no_frame_waited(harness: &mut TestHarness, frames: usize) {
    let before = harness.mock_state.engine_waits();
    run_frames(harness, frames);
    assert_eq!(
        harness.mock_state.engine_waits() - before,
        0,
        "engine waits on an app's writer"
    );
}

fn has<C: Component>(world: &mut World, id: WinID) -> bool {
    let entity = find_window_entity(id, world);
    world.get::<C>(entity).is_some()
}

/// `window_frame_update`: an app resizes its own window while the engine's
/// move to it is still on its way. The frame read must wait for the move
/// to land, without holding up any engine frame, and then the app's width
/// is adopted. The column keeps its full height.
#[test]
fn a_frame_notification_during_a_pending_write_is_read_once_the_write_lands() {
    let mut harness = harness();
    pend_move(&mut harness, 0, 40);
    let native = Size::new(WINDOW_WIDTH - 120, TEST_WINDOW_HEIGHT - 300);
    harness.mock_state.os_resize_window(0, native);

    assert_no_frame_waited(&mut harness, 5);
    release_slow_app(&mut harness);
    harness.advance(Duration::from_secs(1));

    let entity = find_window_entity(0, harness.world());
    assert_eq!(
        harness
            .world()
            .get::<crate::ecs::Bounds>(entity)
            .unwrap()
            .0
            .x,
        native.x,
        "the engine adopted the width the app chose"
    );
}

/// `verify_window_position`: a check of the engine's own pending move waits
/// for it to land instead of reading the frame the window is leaving, and
/// spends none of its attempts meanwhile.
#[test]
fn position_verification_waits_for_the_engines_pending_write() {
    let mut harness = harness();
    let asked = pend_move(&mut harness, 0, 40);
    let entity = find_window_entity(0, harness.world());
    harness
        .world()
        .entity_mut(entity)
        .insert(crate::ecs::VerifyWindowPosition::default());

    assert_no_frame_waited(&mut harness, 5);
    assert!(
        has::<crate::ecs::VerifyWindowPosition>(harness.world(), 0),
        "the check waits for the write"
    );

    release_slow_app(&mut harness);
    harness.advance(FRAME * 2);
    assert!(!has::<crate::ecs::VerifyWindowPosition>(harness.world(), 0));
    assert_eq!(harness.mock_state.ax_frame(0), asked);
}

/// `window_resize_verifier`: the app refuses the narrower size the engine is
/// still writing. The check waits for the write to land, then adopts the
/// width the app kept.
#[test]
fn size_verification_waits_for_the_engines_pending_write() {
    let mut harness = harness();
    let minimum = Size::new(WINDOW_WIDTH - 100, 100);
    harness
        .mock_state
        .update_window(0, |window| window.minimum_size = Some(minimum));
    harness.mock_state.hold_writes(SLOW_APP);
    let entity = find_window_entity(0, harness.world());
    harness
        .world()
        .get_mut::<crate::ecs::Bounds>(entity)
        .unwrap()
        .0
        .x = WINDOW_WIDTH - 300;
    harness.advance(FRAME);
    harness
        .world()
        .entity_mut(entity)
        .insert(crate::ecs::VerifyWindowSize::default());

    assert_no_frame_waited(&mut harness, 5);
    release_slow_app(&mut harness);
    harness.advance(Duration::from_secs(1));

    assert_eq!(
        harness
            .world()
            .get::<crate::ecs::Bounds>(entity)
            .unwrap()
            .0
            .x,
        minimum.x,
        "the engine adopted the width the app kept"
    );
}

/// `fix_window_size_on_focus`: focus arrives while the engine's write is
/// pending. The refresh does not wait, and stays due for a later focus.
#[test]
fn a_focus_size_refresh_waits_for_a_later_focus_while_a_write_is_pending() {
    use crate::ecs::{FocusedMarker, RefreshWindowSizeOnFocus};

    let mut harness = harness();
    pend_move(&mut harness, 0, 40);
    let entity = find_window_entity(0, harness.world());
    harness.world().entity_mut(entity).remove::<FocusedMarker>();
    harness.advance(FRAME);
    harness
        .world()
        .entity_mut(entity)
        .insert((RefreshWindowSizeOnFocus, FocusedMarker));

    assert_no_frame_waited(&mut harness, 3);
    assert!(has::<RefreshWindowSizeOnFocus>(harness.world(), 0));
    release_slow_app(&mut harness);
}

/// `poll_pressed_window`: a press on a window whose engine move is pending
/// is polled every frame. The poll must neither wait for the move nor
/// report it as the user dragging the window.
#[test]
fn a_pressed_window_is_not_polled_while_the_engines_write_is_pending() {
    use crate::ecs::drag::DragState;
    use crate::events::MouseButton;
    use crate::platform::Modifiers;
    use objc2_core_foundation::CGPoint;

    let mut harness = harness();
    let start = harness.mock_state.ax_frame(0);
    pend_move(&mut harness, 0, 40);
    let press = start.min + IVec2::new(100, 10);
    let cg = |point: IVec2| CGPoint::new(point.x.into(), point.y.into());
    harness.mock_state.set_left_button_down(true);
    harness.world().write_message(Event::MouseDown {
        point: cg(press),
        modifiers: Modifiers::empty(),
        button: MouseButton::Left,
        window_id: Some(0),
        clicks: 1,
        hold: None,
    });
    harness.advance(FRAME);
    harness.world().write_message(Event::MouseDragged {
        point: cg(press + IVec2::new(60, 0)),
        delta_y: 0,
        timestamp: std::time::Instant::now(),
        modifiers: Modifiers::empty(),
        button: MouseButton::Left,
    });

    assert_no_frame_waited(&mut harness, 5);
    assert!(
        !matches!(
            harness.world().resource::<DragState>(),
            DragState::Dragging(_)
        ),
        "the engine's own move is no drag"
    );
    harness.mock_state.set_left_button_down(false);
    release_slow_app(&mut harness);
}

/// `recover_window_handles`: a window awaiting a handle whose engine write
/// is pending is not read until the write lands, then gets its frame.
#[test]
fn handle_recovery_waits_for_the_engines_pending_write() {
    use crate::ecs::AwaitingHandle;
    use bevy::time::{Timer, TimerMode};

    let mut harness = harness();
    let asked = pend_move(&mut harness, 0, 40);
    let entity = find_window_entity(0, harness.world());
    harness
        .world()
        .entity_mut(entity)
        .insert(AwaitingHandle(Timer::new(
            Duration::from_secs(5),
            TimerMode::Once,
        )));

    assert_no_frame_waited(&mut harness, 5);
    assert!(has::<AwaitingHandle>(harness.world(), 0));
    release_slow_app(&mut harness);
    harness.advance(FRAME * 2);
    assert!(!has::<AwaitingHandle>(harness.world(), 0));
    assert_eq!(harness.mock_state.ax_frame(0), asked);
}

/// `resize_window`: a width command on a window whose engine write is
/// pending steps from the frame the engine asked for, without waiting.
#[test]
fn a_width_command_does_not_wait_for_a_pending_write() {
    let mut harness = harness();
    pend_move(&mut harness, 0, 40);
    harness
        .world()
        .write_message(window_command(Operation::Resize(
            crate::commands::ResizeDirection::Grow,
        )));

    assert_no_frame_waited(&mut harness, 3);
    release_slow_app(&mut harness);
}

/// Drag tiling: macOS tiles a window, and the engine restores its slot
/// while the app is too busy to take the restore. No engine frame waits
/// for the restore, and once the app answers the window is back in its
/// slot.
#[test]
fn a_tile_restore_to_a_busy_app_holds_up_no_frame() {
    let mut harness = harness();
    let slot = engine_frame(harness.world(), 0);
    let tile = IRect::new(0, TEST_MENUBAR_HEIGHT, 512, TEST_DISPLAY_HEIGHT);
    harness.mock_state.hold_writes(SLOW_APP);
    harness
        .mock_state
        .update_window(0, |window| window.frame = tile);
    harness
        .world()
        .write_message(Event::WindowMoved { window_id: 0 });
    harness
        .world()
        .write_message(Event::WindowResized { window_id: 0 });
    harness.advance(FRAME);
    assert_eq!(
        engine_frame(harness.world(), 0),
        slot,
        "the engine restores the slot"
    );
    assert_eq!(
        harness.mock_state.ax_frame(0),
        tile,
        "the restore is pending"
    );

    // Past the tile hold, which reads the frame back when it ends.
    assert_no_frame_waited(&mut harness, 60);
    release_slow_app(&mut harness);
    harness.advance(Duration::from_secs(2));
    assert!(harness.mock_state.flush_writes(FLUSH));

    assert_eq!(engine_frame(harness.world(), 0), slot);
    assert_eq!(harness.mock_state.ax_frame(0), slot);
}

/// Native membership: macOS reports a window in the space of another
/// display while the engine's write that brings it back to its own strip is
/// still pending. The frame the engine wrote is the evidence, so the stale
/// report moves nothing, and reading it waits on no app.
#[test]
fn a_stale_space_report_during_a_pending_write_keeps_the_window_in_its_strip() {
    let ext = IRect::new(
        TEST_DISPLAY_WIDTH,
        0,
        TEST_DISPLAY_WIDTH + EXT_DISPLAY_WIDTH,
        EXT_DISPLAY_HEIGHT,
    );
    let mut harness =
        harness_with(|harness| harness.with_display(EXT_DISPLAY_ID, ext, vec![EXT_WORKSPACE_ID]));
    crate::assert_on_workspace!(harness.world(), 0, TEST_WORKSPACE_ID);

    pend_move(&mut harness, 0, 40);
    // Still on the other display, where a refused drop left it, as far as
    // macOS knows.
    harness.mock_state.update_window(0, |window| {
        window.workspace_id = EXT_WORKSPACE_ID;
        window.frame = IRect::from_corners(
            ext.min + IVec2::new(100, 20),
            ext.min + IVec2::new(100 + WINDOW_WIDTH, 20 + 700),
        );
    });
    harness.mock_state.os_activate_display(EXT_DISPLAY_ID);

    assert_no_frame_waited(&mut harness, 10);
    crate::assert_on_workspace!(harness.world(), 0, TEST_WORKSPACE_ID);
    release_slow_app(&mut harness);
}

/// `apply_window_defaults`: a window opens with a configured width while
/// its app is too busy to take the resize in time. The engine keeps the
/// configured width instead of the width the window opened with.
#[test]
fn a_configured_width_survives_a_busy_app() {
    use crate::config::{InitialWindowWidth, WindowParams};

    let mut harness = harness_with(|harness| {
        let mut params = WindowParams::new(".*", None);
        params.width = Some(InitialWindowWidth::Ratio(0.5));
        harness.with_config(
            (
                MainOptions {
                    swipe_gesture_fingers: Some(3),
                    ..Default::default()
                },
                vec![params],
            )
                .into(),
        )
    });
    harness.mock_state.hold_writes(SLOW_APP);
    let frame = IRect::new(0, 0, WINDOW_WIDTH, TEST_WINDOW_HEIGHT);
    let window = harness
        .mock_state
        .spawn_window(SLOW_APP, TEST_WORKSPACE_ID, 3, frame);
    harness.world().trigger(SpawnWindowTrigger(vec![window]));
    harness.advance(FRAME);
    release_slow_app(&mut harness);
    harness.advance(Duration::from_secs(1));
    assert!(harness.mock_state.flush_writes(FLUSH));

    let entity = find_window_entity(3, harness.world());
    let bounds = harness.world().get::<crate::ecs::Bounds>(entity).unwrap().0;
    assert_eq!(bounds.x, TEST_DISPLAY_WIDTH / 2);
    assert_eq!(
        harness.mock_state.ax_frame(3).width(),
        TEST_DISPLAY_WIDTH / 2
    );
}

/// The same, for a window that is in full screen. macOS keeps its size, and the
/// engine does not take that for the narrowest the app allows.
#[test]
fn a_configured_width_teaches_no_limit_in_full_screen() {
    use crate::config::{InitialWindowWidth, WindowParams};

    let mut harness = harness_with(|harness| {
        let mut params = WindowParams::new(".*", None);
        params.width = Some(InitialWindowWidth::Ratio(0.5));
        harness.with_config((MainOptions::default(), vec![params]).into())
    });
    harness.mock_state.hold_writes(SLOW_APP);
    let frame = IRect::new(0, 0, TEST_DISPLAY_WIDTH, TEST_DISPLAY_HEIGHT);
    let window = harness
        .mock_state
        .spawn_window(SLOW_APP, TEST_WORKSPACE_ID, 3, frame);
    harness
        .mock_state
        .update_window(3, |window| window.is_full_screen = true);
    harness.world().trigger(SpawnWindowTrigger(vec![window]));
    harness.advance(FRAME);
    release_slow_app(&mut harness);
    harness.advance(Duration::from_secs(2));
    assert!(harness.mock_state.flush_writes(FLUSH));

    let entity = find_window_entity(3, harness.world());
    let limits = harness.world().get::<crate::ecs::WidthLimits>(entity);
    assert_eq!(limits.and_then(|limits| limits.min), None);
}

// --- Questions for a busy app go to its writer ---

/// Holds the slow app, whose frame and focus reads then wait as its writes
/// do, like an app busy on its main thread. A read on the engine's thread
/// fails the test.
fn hold_slow_app_reads(harness: &mut TestHarness) {
    harness.mock_state.hold_reads_with_writes(SLOW_APP);
    harness.mock_state.hold_writes(SLOW_APP);
}

/// `window_frame_update`: a busy app moves its own window while no write of
/// the engine's is on its way. The engine reads the frame on the app's
/// writer, so no frame waits for the app, as one did for each 250 ms read
/// that Helium left unanswered while the strip slid to its stack. Once the
/// app answers, the engine puts the window back in its slot.
#[test]
fn a_move_notification_from_a_busy_app_holds_up_no_frame() {
    let mut harness = harness();
    let slot = engine_frame(harness.world(), 0);
    let moved = IRect::from_corners(slot.min + IVec2::new(60, 0), slot.max + IVec2::new(60, 0));
    hold_slow_app_reads(&mut harness);
    harness
        .mock_state
        .update_window(0, |window| window.frame = moved);
    harness
        .world()
        .write_message(Event::WindowMoved { window_id: 0 });

    run_frames(&mut harness, 5);
    assert!(
        has::<crate::ecs::systems::DeferredFrameRead>(harness.world(), 0),
        "the read waits for the app's answer"
    );
    release_slow_app(&mut harness);
    harness.advance(Duration::from_secs(1));
    assert!(harness.mock_state.flush_writes(FLUSH));

    assert!(!has::<crate::ecs::systems::DeferredFrameRead>(
        harness.world(),
        0
    ));
    assert_eq!(harness.mock_state.ax_frame(0), slot, "back in its slot");
}

/// `front_switched_trigger`: a busy app comes to the front. The engine asks
/// it for its focused window on its writer, so no frame waits for the app,
/// and once it answers the engine focuses that window.
#[test]
fn a_front_switch_to_a_busy_app_holds_up_no_frame() {
    let mut harness = harness();
    harness.mock_state.focus_window_unreported(2);
    hold_slow_app_reads(&mut harness);
    harness.mock_state.activate_app(SLOW_APP);

    run_frames(&mut harness, 5);
    let waiting = {
        let world = harness.world();
        world
            .query::<&crate::ecs::FrontSwitchQuestion>()
            .iter(world)
            .count()
    };
    assert_eq!(waiting, 1, "the question waits for the app's answer");
    release_slow_app(&mut harness);
    harness.advance(Duration::from_secs(1));

    assert!(has::<crate::ecs::FocusedMarker>(harness.world(), 2));
}

/// `detect_focus_rejection`: the engine checks that a busy app focused the
/// window it asked for. The check asks the app on its writer, so no frame
/// waits for the app, and the check ends once the app answers.
#[test]
fn a_focus_check_of_a_busy_app_holds_up_no_frame() {
    let mut harness = harness();
    harness
        .world()
        .write_message::<Event>(window_command(Operation::Focus(Direction::Last)));
    run_frames(&mut harness, 1);
    assert!(has::<crate::ecs::VerifyFocus>(harness.world(), 2));
    hold_slow_app_reads(&mut harness);

    // Past the time the check waits before it asks.
    run_frames(&mut harness, 25);
    assert!(
        has::<crate::ecs::VerifyFocus>(harness.world(), 2),
        "the check waits for the app's answer"
    );
    release_slow_app(&mut harness);
    harness.advance(Duration::from_secs(1));

    assert!(!has::<crate::ecs::VerifyFocus>(harness.world(), 2));
    assert!(has::<crate::ecs::FocusedMarker>(harness.world(), 2));
}

/// `window_focused_trigger`: a focus notification from a busy app waits on the
/// app's writer for its real focused window instead of skipping stale-focus
/// and native-tab redirection, without blocking any engine frame.
#[test]
fn a_focus_notification_from_a_busy_app_waits_for_its_answer_and_follows_redirect() {
    let mut harness = harness();
    assert!(has::<crate::ecs::FocusedMarker>(harness.world(), 0));

    // SLOW_APP is frontmost and actually focuses window 2, while a focus
    // notification names window 0 (like a native tab group or stale event).
    harness.mock_state.focus_window_unreported(2);
    hold_slow_app_reads(&mut harness);
    harness
        .world()
        .write_message(Event::WindowFocused { window_id: 0 });

    run_frames(&mut harness, 5);
    let waiting = {
        let world = harness.world();
        world
            .query::<&crate::ecs::WindowFocusQuestion>()
            .iter(world)
            .count()
    };
    assert_eq!(waiting, 1, "the focus check waits for the app's answer");
    assert!(
        has::<crate::ecs::FocusedMarker>(harness.world(), 0),
        "focus waits for the app's answer instead of dropping the check"
    );

    release_slow_app(&mut harness);
    harness.advance(Duration::from_secs(1));

    let remaining = {
        let world = harness.world();
        world
            .query::<&crate::ecs::WindowFocusQuestion>()
            .iter(world)
            .count()
    };
    assert_eq!(remaining, 0);
    assert!(
        has::<crate::ecs::FocusedMarker>(harness.world(), 2),
        "focus must follow the window the app actually reported"
    );
}

/// Two `ApplicationFrontSwitched` events in one frame leave only one
/// `FrontSwitchQuestion` for the newest app.
#[test]
fn two_front_switches_in_one_frame_leave_one_question() {
    let mut harness = harness();
    harness.mock_state.focus_window_unreported(2);
    harness.mock_state.hold_reads_with_writes(OTHER_APP);
    harness.mock_state.hold_writes(OTHER_APP);
    hold_slow_app_reads(&mut harness);
    harness.mock_state.activate_app(OTHER_APP);
    harness.mock_state.activate_app(SLOW_APP);

    run_frames(&mut harness, 2);
    let waiting = {
        let world = harness.world();
        world
            .query::<&crate::ecs::FrontSwitchQuestion>()
            .iter(world)
            .count()
    };
    harness.mock_state.release_writes(OTHER_APP);
    release_slow_app(&mut harness);
    assert_eq!(waiting, 1, "only the newest front switch keeps a question");
}

/// A delayed `FrontSwitchQuestion` answer sampled an earlier moment on the
/// writer thread; it must not be cached into `ConfirmedAppFocus` to override a
/// newer `WindowFocused` notification arriving in the same frame.
#[test]
fn a_delayed_front_switch_answer_does_not_override_newer_window_focus() {
    let mut harness = harness();
    harness.mock_state.focus_window_unreported(0);
    hold_slow_app_reads(&mut harness);
    harness.mock_state.activate_app(SLOW_APP);

    run_frames(&mut harness, 2);
    let waiting = {
        let world = harness.world();
        world
            .query::<&crate::ecs::FrontSwitchQuestion>()
            .iter(world)
            .count()
    };
    assert_eq!(waiting, 1, "the front switch question waits for SLOW_APP");

    // Let the pending front-switch question resolve with window 0 on the writer
    // thread without advancing a frame, then move focus to window 2 before the
    // next frame drains both the deferred answer and WindowFocused(2).
    release_slow_app(&mut harness);
    assert!(harness.mock_state.flush_writes(FLUSH));

    harness.mock_state.focus_window_unreported(2);
    harness
        .world()
        .write_message(Event::WindowFocused { window_id: 2 });
    harness.advance(Duration::from_secs(2));

    assert!(
        has::<crate::ecs::FocusedMarker>(harness.world(), 2),
        "delayed front-switch answer for window 0 must not redirect newer WindowFocused(2)"
    );
}

/// A newer `WindowFocused` notification in the same frame supersedes even a
/// ready deferred `WindowFocusQuestion`, so the older answer never mutates
/// focus history or active focus while the newer notification is pending.
#[test]
fn a_newer_focus_notification_supersedes_a_ready_deferred_focus_answer() {
    let mut harness = harness();
    let app_entity = {
        let world = harness.world();
        world
            .query::<(Entity, &crate::manager::Application)>()
            .iter(world)
            .find(|(_, app)| app.pid() == SLOW_APP)
            .expect("slow app")
            .0
    };
    let timeout = crate::ecs::Timeout::new(
        Duration::from_secs(2),
        None,
        &mut harness.world().commands(),
    );
    harness.world().spawn((
        timeout,
        crate::ecs::WindowFocusQuestion {
            window_id: 2,
            app: app_entity,
            answer: crate::manager::Answer::ready(Ok(2)),
            suppressed_visit: None,
        },
    ));
    harness.world().flush();

    // A newer notification for window 0 arrives while SLOW_APP is held, so
    // window 0's confirmation is pending and the ready question for window 2
    // must be dropped without moving focus to 2.
    harness.mock_state.focus_window_unreported(0);
    hold_slow_app_reads(&mut harness);
    harness
        .world()
        .write_message(Event::WindowFocused { window_id: 0 });

    run_frames(&mut harness, 2);
    assert!(
        has::<crate::ecs::FocusedMarker>(harness.world(), 0),
        "ready deferred answer for window 2 must not override the newer notification"
    );
    assert!(
        !has::<crate::ecs::FocusedMarker>(harness.world(), 2),
        "stale ready answer must be discarded"
    );
    release_slow_app(&mut harness);
    harness.advance(Duration::from_secs(1));
    assert!(has::<crate::ecs::FocusedMarker>(harness.world(), 0));
}

/// A keyboard focus command cancels any pending `WindowFocusQuestion`, so an
/// older deferred answer cannot pull `FocusedMarker` back before macOS reports
/// the new focus.
#[test]
fn a_focus_command_cancels_a_pending_window_focus_question() {
    let mut harness = harness();
    harness.mock_state.focus_window_unreported(0);
    hold_slow_app_reads(&mut harness);
    harness
        .world()
        .write_message(Event::WindowFocused { window_id: 0 });
    run_frames(&mut harness, 2);
    assert_eq!(
        harness
            .world()
            .query::<&crate::ecs::WindowFocusQuestion>()
            .iter(harness.world())
            .count(),
        1
    );

    // Focus window 2 via keyboard command while window 0's question is pending.
    harness
        .world()
        .write_message::<Event>(window_command(Operation::Focus(Direction::Last)));
    run_frames(&mut harness, 1);

    assert_eq!(
        harness
            .world()
            .query::<&crate::ecs::WindowFocusQuestion>()
            .iter(harness.world())
            .count(),
        0,
        "a newer focus command must cancel pending WindowFocusQuestion"
    );
    assert!(has::<crate::ecs::FocusedMarker>(harness.world(), 2));
    release_slow_app(&mut harness);
    harness.advance(Duration::from_secs(1));
    assert!(has::<crate::ecs::FocusedMarker>(harness.world(), 2));
}

/// An untracked `WindowFocused` notification (e.g. a newly opened dialog)
/// invalidates an older pending `WindowFocusQuestion` while keeping the stray
/// retry.
#[test]
fn an_untracked_focus_notification_invalidates_a_pending_focus_question() {
    let mut harness = harness();
    let app_entity = {
        let world = harness.world();
        world
            .query::<(Entity, &crate::manager::Application)>()
            .iter(world)
            .find(|(_, app)| app.pid() == SLOW_APP)
            .expect("slow app")
            .0
    };
    let timeout = crate::ecs::Timeout::new(
        Duration::from_secs(2),
        None,
        &mut harness.world().commands(),
    );
    harness.world().spawn((
        timeout,
        crate::ecs::WindowFocusQuestion {
            window_id: 2,
            app: app_entity,
            answer: crate::manager::Answer::ready(Ok(2)),
            suppressed_visit: None,
        },
    ));
    harness.world().flush();

    // Window 999 is untracked and arrives after window 2 in the same frame;
    // neither the older ready question nor the earlier same-frame tracked
    // notification for window 2 may apply, and StrayFocusEvent(999) stays.
    harness.mock_state.focus_window_unreported(2);
    harness
        .world()
        .write_message(Event::WindowFocused { window_id: 2 });
    harness
        .world()
        .write_message(Event::WindowFocused { window_id: 999 });
    run_frames(&mut harness, 1);

    assert!(
        has::<crate::ecs::FocusedMarker>(harness.world(), 0),
        "ready deferred answer for window 2 must not apply after an untracked focus event"
    );
    assert_eq!(
        harness
            .world()
            .query::<&crate::ecs::WindowFocusQuestion>()
            .iter(harness.world())
            .count(),
        0
    );
    assert_eq!(
        harness
            .world()
            .query::<&crate::ecs::StrayFocusEvent>()
            .iter(harness.world())
            .filter(|stray| stray.0 == 999)
            .count(),
        1
    );
}

// --- WindowWriter protocol invariant regressions (#607, #608, #609) ---

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SinkOp {
    Position(Origin),
    Size(Size),
}

struct ScriptedState {
    frame: IRect,
    right_limit: Option<i32>,
    ops: Vec<SinkOp>,
    finishes: Vec<Pid>,
    held: bool,
    drop_next_size: bool,
    hold_next_raise: bool,
    entered: Option<std::sync::mpsc::Sender<()>>,
}

struct ScriptedSink {
    pid: Option<Pid>,
    state: std::sync::Arc<std::sync::Mutex<ScriptedState>>,
    condvar: std::sync::Arc<std::sync::Condvar>,
    unanswered: bool,
}

impl crate::manager::window_writer::WriteSink for ScriptedSink {
    type Window = ();

    fn set_position(&mut self, (): &(), origin: Origin) {
        let mut state = self.state.lock().unwrap();
        state.ops.push(SinkOp::Position(origin));
        let size = state.frame.size();
        state.frame = IRect::from_corners(origin, origin + size);
    }

    fn set_size(&mut self, (): &(), size: Size) {
        let mut state = self.state.lock().unwrap();
        if state.drop_next_size {
            state.drop_next_size = false;
            if let Some(tx) = state.entered.take() {
                let _ = tx.send(());
            }
            let _guard = self.condvar.wait_while(state, |s| s.held).unwrap();
            self.unanswered = true;
            return;
        }
        let width = state.right_limit.map_or(size.x, |limit| {
            size.x.min((limit - state.frame.min.x).max(0))
        });
        let applied = Size::new(width, size.y);
        state.ops.push(SinkOp::Size(size));
        state.frame.max = state.frame.min + applied;
    }

    fn read_frame(&mut self, (): &()) -> Option<IRect> {
        Some(self.state.lock().unwrap().frame)
    }

    fn raise(&mut self, (): &()) {
        let mut state = self.state.lock().unwrap();
        if state.hold_next_raise {
            state.hold_next_raise = false;
            if let Some(tx) = state.entered.take() {
                let _ = tx.send(());
            }
            let _guard = self.condvar.wait_while(state, |s| s.held).unwrap();
        }
    }

    fn take_unanswered(&mut self) -> bool {
        std::mem::take(&mut self.unanswered)
    }

    fn finish(&mut self) {
        if let Some(pid) = self.pid {
            self.state.lock().unwrap().finishes.push(pid);
            self.condvar.notify_all();
        }
    }
}

fn scripted_pool(
    initial: IRect,
    right_limit: Option<i32>,
) -> (
    std::sync::Arc<crate::manager::window_writer::WindowWriters<ScriptedSink>>,
    std::sync::Arc<std::sync::Mutex<ScriptedState>>,
    std::sync::Arc<std::sync::Condvar>,
) {
    scripted_pool_with_settle(initial, right_limit, Duration::from_millis(10))
}

fn scripted_pool_with_settle(
    initial: IRect,
    right_limit: Option<i32>,
    settle: Duration,
) -> (
    std::sync::Arc<crate::manager::window_writer::WindowWriters<ScriptedSink>>,
    std::sync::Arc<std::sync::Mutex<ScriptedState>>,
    std::sync::Arc<std::sync::Condvar>,
) {
    let state = std::sync::Arc::new(std::sync::Mutex::new(ScriptedState {
        frame: initial,
        right_limit,
        ops: Vec::new(),
        finishes: Vec::new(),
        held: false,
        drop_next_size: false,
        hold_next_raise: false,
        entered: None,
    }));
    let condvar = std::sync::Arc::new(std::sync::Condvar::new());
    let pool = std::sync::Arc::new(crate::manager::window_writer::WindowWriters::new(
        Duration::from_secs(1).max(settle),
        settle,
        {
            let state = state.clone();
            let condvar = condvar.clone();
            move |pid| ScriptedSink {
                pid,
                state: state.clone(),
                condvar: condvar.clone(),
                unanswered: false,
            }
        },
    ));
    (pool, state, condvar)
}

/// Regression for miri#607: merging an unanswered write into a newer queued
/// write preserves the last-applied `from` frame so offscreen width staging
/// and `narrows` ordering compare against the real window frame.
#[test]
fn merging_an_unanswered_write_into_a_newer_write_preserves_applied_from() {
    use crate::manager::window_writer::FrameWrites;

    // Part A: offscreen width staging (`resize_staging_origin`).
    let f0 = IRect::new(1000, 40, 1400, 640);
    let f1 = IRect::new(1000, 40, 2600, 640);
    let f2 = IRect::new(1050, 40, 2650, 640);
    let (pool, state, condvar) = scripted_pool(f0, Some(1900));
    let mut writes = FrameWrites::new(pool.clone()).starting_at(f0);

    let (tx, rx) = std::sync::mpsc::channel();
    {
        let mut s = state.lock().unwrap();
        s.held = true;
        s.drop_next_size = true;
        s.entered = Some(tx);
    }
    writes.resize(Some(1), || (), f1.size());
    assert_eq!(rx.recv_timeout(FLUSH), Ok(()));
    writes.reposition(Some(1), || (), f2.min);
    {
        let mut s = state.lock().unwrap();
        s.held = false;
        condvar.notify_all();
    }
    assert!(pool.flush(FLUSH));

    let (final_frame, ops) = {
        let s = state.lock().unwrap();
        (s.frame, s.ops.clone())
    };
    assert!(
        ops.contains(&SinkOp::Position(Origin::new(300, 40))),
        "merged write should stage offscreen from F0 (width 400 -> 1600); ops={ops:?}"
    );
    assert_eq!(
        final_frame, f2,
        "merged write should reach full target frame {f2:?}, got {final_frame:?}"
    );

    // Part B: `narrows` move-before-size ordering.
    let f0 = IRect::new(100, 40, 1100, 640);
    let f1 = IRect::new(100, 40, 600, 640);
    let f2 = IRect::new(300, 40, 800, 640);
    let (pool, state, condvar) = scripted_pool(f0, None);
    let mut writes = FrameWrites::new(pool.clone()).starting_at(f0);

    let (tx, rx) = std::sync::mpsc::channel();
    {
        let mut s = state.lock().unwrap();
        s.held = true;
        s.drop_next_size = true;
        s.entered = Some(tx);
    }
    writes.resize(Some(1), || (), f1.size());
    assert_eq!(rx.recv_timeout(FLUSH), Ok(()));
    writes.reposition(Some(1), || (), f2.min);
    {
        let mut s = state.lock().unwrap();
        s.held = false;
        condvar.notify_all();
    }
    assert!(pool.flush(FLUSH));

    let ops = state.lock().unwrap().ops.clone();
    assert_eq!(
        ops,
        vec![SinkOp::Position(f2.min), SinkOp::Size(f2.size())],
        "merged write that narrows relative to F0 must move before resizing"
    );
}

/// Regression for miri#608: reading or tracking an external frame clears stale
/// `size_limited` state so a subsequent position-only `reposition()` does not
/// issue a stale `set_size`.
#[test]
fn external_frame_reads_clear_stale_size_limited_before_reposition() {
    use std::task::Poll;

    use crate::manager::window_writer::FrameWrites;

    let initial = IRect::new(0, 40, 500, 640);
    let clamped_target = Size::new(800, 600);
    let external = IRect::new(0, 40, 650, 640);
    let moved_origin = Origin::new(120, 40);

    for (idx, kind) in [
        "update_frame",
        "poll_frame",
        "poll_frame_inline",
        "poll_frame_deferred",
        "track",
    ]
    .into_iter()
    .enumerate()
    {
        let pid = Pid::try_from(idx + 10).unwrap();
        let (pool, state, condvar) = scripted_pool(initial, Some(500));
        let mut writes = FrameWrites::new(pool.clone()).starting_at(initial);

        // Clamp the resize so `FrameWrites.size_limited` becomes `Some(500x600)`.
        writes.resize(Some(pid), || (), clamped_target);
        assert!(pool.flush(FLUSH));

        // Simulate an external size change and lift the clamp before reading.
        {
            let mut s = state.lock().unwrap();
            s.right_limit = None;
            s.frame = external;
        }

        match kind {
            "update_frame" => {
                assert_eq!(
                    writes.update_frame(Some(pid), || Ok(external)).ok(),
                    Some(external)
                );
            }
            "poll_frame" => {
                let deadline = Instant::now() + FLUSH;
                let mut got = None;
                while Instant::now() < deadline {
                    if let Poll::Ready(res) =
                        writes.poll_frame(Some(pid), false, move || Ok(external))
                    {
                        got = Some(res.ok());
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(2));
                }
                assert_eq!(got, Some(Some(external)));
            }
            "poll_frame_inline" => {
                assert!(matches!(
                    writes.poll_frame(None, false, move || Ok(external)),
                    Poll::Ready(Ok(frame)) if frame == external
                ));
            }
            "poll_frame_deferred" => {
                let (tx, rx) = std::sync::mpsc::channel();
                {
                    let mut s = state.lock().unwrap();
                    s.held = true;
                    s.hold_next_raise = true;
                    s.entered = Some(tx);
                }
                writes.raise(Some(pid), ());
                assert_eq!(rx.recv_timeout(FLUSH), Ok(()));
                assert!(
                    writes
                        .poll_frame(Some(pid), false, move || Ok(external))
                        .is_pending()
                );
                {
                    let mut s = state.lock().unwrap();
                    s.held = false;
                    condvar.notify_all();
                }
                let deadline = Instant::now() + FLUSH;
                let mut got = None;
                while Instant::now() < deadline {
                    if let Poll::Ready(res) =
                        writes.poll_frame(Some(pid), false, move || Ok(external))
                    {
                        got = Some(res.ok());
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(2));
                }
                assert_eq!(got, Some(Some(external)));
            }
            "track" => writes.track(external),
            _ => unreachable!(),
        }

        state.lock().unwrap().ops.clear();
        writes.reposition(Some(pid), || (), moved_origin);
        assert!(pool.flush(FLUSH));

        let ops = state.lock().unwrap().ops.clone();
        assert_eq!(
            ops,
            vec![SinkOp::Position(moved_origin)],
            "{kind} must clear stale size_limited so position-only reposition emits no set_size"
        );
    }
}

struct QuestionRelease {
    gate: std::sync::Arc<(std::sync::Mutex<bool>, std::sync::Condvar)>,
}

impl QuestionRelease {
    fn release(self) {
        drop(self);
    }
}

impl Drop for QuestionRelease {
    fn drop(&mut self) {
        let (lock, cv) = &*self.gate;
        *lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = true;
        cv.notify_all();
    }
}

fn ask_blocked<T: Send + 'static>(
    pool: &crate::manager::window_writer::WindowWriters<ScriptedSink>,
    pid: Pid,
    value: T,
) -> (
    std::sync::mpsc::Receiver<()>,
    QuestionRelease,
    std::sync::Arc<std::sync::atomic::AtomicBool>,
    crate::manager::Answer<T>,
) {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Condvar, Mutex, PoisonError};

    let (entered_tx, entered_rx) = std::sync::mpsc::sync_channel(1);
    let gate = Arc::new((Mutex::new(false), Condvar::new()));
    let finished = Arc::new(AtomicBool::new(false));
    let answer = pool.ask(pid, {
        let gate = gate.clone();
        let finished = finished.clone();
        move || {
            let _ = entered_tx.send(());
            let (lock, cv) = &*gate;
            let guard = lock.lock().unwrap_or_else(PoisonError::into_inner);
            let _guard = cv
                .wait_timeout_while(guard, Duration::from_secs(5), |released| !*released)
                .unwrap_or_else(PoisonError::into_inner);
            finished.store(true, Ordering::SeqCst);
            value
        }
    });
    (entered_rx, QuestionRelease { gate }, finished, answer)
}

fn assert_flush_blocks_on_question<T: PartialEq + std::fmt::Debug>(
    pool: &std::sync::Arc<crate::manager::window_writer::WindowWriters<ScriptedSink>>,
    release: QuestionRelease,
    finished: &std::sync::Arc<std::sync::atomic::AtomicBool>,
    answer: &crate::manager::Answer<T>,
    expected: T,
    label: &str,
) {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    let flushed_while_blocked = pool.flush(Duration::from_millis(40));
    let flush_done = Arc::new(AtomicBool::new(false));
    let flush_thread = {
        let pool = pool.clone();
        let finished = finished.clone();
        let flush_done = flush_done.clone();
        std::thread::spawn(move || {
            let ok = pool.flush(FLUSH);
            let saw_finished = finished.load(Ordering::SeqCst);
            flush_done.store(true, Ordering::SeqCst);
            (ok, saw_finished)
        })
    };
    std::thread::sleep(Duration::from_millis(20));
    let returned_early = flush_done.load(Ordering::SeqCst);
    release.release();
    let (flushed_after_release, saw_finished) = flush_thread.join().unwrap();

    assert!(
        !flushed_while_blocked,
        "flush() must not return true while {label} is blocked"
    );
    assert!(
        !returned_early,
        "blocking flush() must wait until {label} finishes"
    );
    assert!(flushed_after_release);
    assert!(saw_finished);
    assert_eq!(answer.take(), Some(expected));
}

/// Regression for miri#609: `WindowWriters::flush()` must not return `true`
/// while queued Accessibility questions are still executing on the writer
/// thread (both question-only and write+question batches), while `wait_landed`
/// still returns as soon as writes land.
#[test]
fn flush_waits_for_in_flight_questions_to_finish() {
    use std::sync::Arc;

    use crate::manager::window_writer::{PendingWrite, WriteKey};

    let initial = IRect::new(0, 40, 400, 640);

    // Part A: question-only batch.
    let (pool, _state, _condvar) = scripted_pool(initial, None);
    let (entered, release, finished, answer) = ask_blocked(&pool, 1, 42_i32);
    assert_eq!(entered.recv_timeout(FLUSH), Ok(()));
    assert_flush_blocks_on_question(
        &pool,
        release,
        &finished,
        &answer,
        42,
        "a question-only batch",
    );

    // Part B: write + question batch (`wait_landed` returns before question,
    // `flush` waits until question completes).
    let (pool, state, condvar) = scripted_pool(initial, None);
    let (tx, rx) = std::sync::mpsc::channel();
    {
        let mut s = state.lock().unwrap();
        s.held = true;
        s.hold_next_raise = true;
        s.entered = Some(tx);
    }
    pool.raise(2, ());
    assert_eq!(rx.recv_timeout(FLUSH), Ok(()));

    let key = WriteKey::next();
    let moved = IRect::new(50, 40, 450, 640);
    pool.push(
        2,
        key,
        PendingWrite {
            window: (),
            from: initial,
            rollback_from: initial,
            to: moved,
            position: true,
            size: false,
            move_first: false,
            size_limited: Arc::default(),
        },
    );
    let (entered, release, finished, answer) = ask_blocked(&pool, 2, 7_i32);
    {
        let mut s = state.lock().unwrap();
        s.held = false;
        condvar.notify_all();
    }
    assert_eq!(entered.recv_timeout(FLUSH), Ok(()));

    assert!(
        pool.wait_landed(2, key, Duration::from_millis(200)),
        "wait_landed() must return as soon as the write lands without waiting on questions"
    );
    assert_flush_blocks_on_question(
        &pool,
        release,
        &finished,
        &answer,
        7,
        "a write+question batch question",
    );
    assert_eq!(
        state.lock().unwrap().ops,
        vec![SinkOp::Position(Origin::new(50, 40))]
    );
}

/// Regression for miri#609 / exit cleanup: `wait_writes_landed` returns once
/// all apps' frame writes have landed even while another app has a slow
/// Accessibility question in flight, whereas `flush` still waits for it.
#[test]
fn wait_writes_landed_ignores_blocked_question_while_flush_waits() {
    use crate::manager::window_writer::FrameWrites;

    let initial = IRect::new(0, 40, 400, 640);
    let moved = Origin::new(80, 40);
    let retry_pos = Origin::new(120, 40);
    // Ordinary settle stays well past the full test window so only
    // `finish_sinks_except` / `flush` can finish sinks.
    let (pool, state, condvar) = scripted_pool_with_settle(initial, None, Duration::from_secs(60));

    let (entered, release, _finished, answer) = ask_blocked(&pool, 1, 11_i32);
    assert_eq!(entered.recv_timeout(FLUSH), Ok(()));

    let mut writes_2 = FrameWrites::new(pool.clone()).starting_at(initial);
    writes_2.reposition(Some(2), || (), moved);
    let mut writes_3 = FrameWrites::new(pool.clone()).starting_at(initial);
    writes_3.reposition(Some(3), || (), moved);

    assert!(
        pool.wait_writes_landed(FLUSH),
        "wait_writes_landed must not block on another app's in-flight question"
    );
    assert!(
        state.lock().unwrap().finishes.is_empty(),
        "ordinary settle timer must not finish sinks within the observation window"
    );

    // App 2 has settled while app 3 still expects exit retries.
    pool.finish_sinks_except(&[3]);
    let guard = state.lock().unwrap();
    let (guard, timed_out) = condvar
        .wait_timeout_while(guard, Duration::from_secs(1), |s| !s.finishes.contains(&2))
        .unwrap();
    assert!(!timed_out.timed_out());
    assert_eq!(
        guard.finishes,
        vec![2],
        "finish_sinks_except must finish settled apps without finishing kept-open apps"
    );
    drop(guard);

    // App 3 can still receive retry writes without having finished early.
    writes_3.reposition(Some(3), || (), retry_pos);
    assert!(pool.wait_writes_landed(FLUSH));
    {
        let guard = state.lock().unwrap();
        assert!(!guard.finishes.contains(&3));
        assert_eq!(
            guard.ops,
            vec![
                SinkOp::Position(moved),
                SinkOp::Position(moved),
                SinkOp::Position(retry_pos),
            ]
        );
    }

    assert!(
        !pool.flush(Duration::from_millis(40)),
        "flush must still wait for the in-flight question"
    );

    release.release();
    assert!(pool.flush(FLUSH));
    assert!(state.lock().unwrap().finishes.contains(&3));
    assert_eq!(answer.take(), Some(11));
}
