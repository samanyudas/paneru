//! Settling the strip after a swipe, and the minimal shift that keyboard focus
//! makes, with Miri's configuration: `auto_center` unset.

use std::time::Duration;

use bevy::prelude::*;

use crate::assert_focused;
use crate::commands::{Direction, Operation, Side};
use crate::config::{Config, MainOptions};
use crate::ecs::Scrolling;
use crate::events::Event;
use crate::manager::Window;
use crate::platform::{WinID, WorkspaceId};

use super::*;

/// Long enough for any settle or strip animation to finish.
const SETTLE: Duration = Duration::from_secs(3);

/// A frame after the input, before the fingers count as lifted.
const ONE_FRAME: Duration = Duration::from_millis(20);

fn miri_config(animation_speed: Option<f64>) -> Config {
    (
        MainOptions {
            swipe_gesture_fingers: Some(3),
            animation_speed,
            ..Default::default()
        },
        vec![],
    )
        .into()
}

fn harness_with_widths(widths: &[i32], animation_speed: Option<f64>) -> TestHarness {
    harness_with_config(widths, miri_config(animation_speed))
}

fn harness_with_config(widths: &[i32], config: Config) -> TestHarness {
    let mut harness = TestHarness::new().with_config(config);
    for (id, width) in (0..).zip(widths.iter().copied()) {
        harness = harness.with_window(id, move |window| {
            window.frame.max.x = window.frame.min.x + width;
        });
    }
    harness.run(vec![
        Event::MenuOpened { window_id: 0 },
        focus(Direction::First),
    ]);
    harness
}

fn focus(direction: Direction) -> Event {
    window_command(Operation::Focus(direction))
}

fn swipe(delta: f64) -> Event {
    Event::Swipe {
        delta,
        fingers: 3,
        distance_cm: 0.0,
    }
}

fn send(harness: &mut TestHarness, event: Event) {
    harness.world().write_message::<Event>(event);
}

fn is_scrolling(world: &mut World) -> bool {
    world.query::<&Scrolling>().iter(world).next().is_some()
}

/// A flick that stops with the viewport center in a partly hidden column
/// lands on that column: the strip moves only until the column's right edge
/// meets the viewport edge, and the column takes focus.
#[test]
fn swipe_settles_a_partly_hidden_column_flush_with_the_viewport_edge() {
    // Miri animates at 14; unset means instant. The focus change the settle
    // makes must not start a strip animation that fights it either way.
    for animation_speed in [None, Some(14.0)] {
        let mut harness = harness_with_widths(&[700, 700, 700, 700], animation_speed);
        assert_eq!(window_x(harness.world(), 0), 0);

        send(&mut harness, swipe(0.05));
        harness.advance(SETTLE);

        assert!(!is_scrolling(harness.world()), "the settle has finished");
        assert_focused!(harness.world(), 1);
        assert_eq!(window_x(harness.world(), 1), TEST_DISPLAY_WIDTH - 700);
        assert_eq!(window_x(harness.world(), 0), TEST_DISPLAY_WIDTH - 1400);
    }
}

/// A flick past the end of the strip lands on the last column, and the strip
/// end comes back to the viewport edge. Continuous swipe lets the fingers
/// pull the last column toward the far edge, against resistance, but no
/// settle leaves empty space beside an overflowing strip.
#[test]
fn swipe_past_the_end_settles_with_the_strip_end_on_the_viewport_edge() {
    for animation_speed in [None, Some(14.0)] {
        let mut harness = harness_with_widths(&[400, 400, 400, 400, 400], animation_speed);
        // Above every window, so focus follows mouse never picks a window the
        // strip slides under the pointer.
        harness.mock_state.set_cursor_position(IVec2::new(1000, 5));

        assert_focused!(harness.world(), 0);
        send(&mut harness, swipe(0.3));
        harness.advance(SETTLE);

        assert!(!is_scrolling(harness.world()), "the settle has finished");
        assert_focused!(harness.world(), 4);
        assert_eq!(window_x(harness.world(), 4), TEST_DISPLAY_WIDTH - 400);
    }
}

#[test]
fn application_termination_during_swipe_preserves_landing() {
    for animation_speed in [None, Some(14.0)] {
        let run = |terminate: bool| {
            let mut harness = TestHarness::new()
                .with_config(miri_config(animation_speed))
                .with_app(2, "background", "Background", |_| {});
            let state = harness.mock_state.clone();
            let windows = (0..5)
                .map(|id| {
                    state.spawn_window(
                        if id == 1 { 2 } else { TEST_PROCESS_ID },
                        TEST_WORKSPACE_ID,
                        id,
                        IRect::new(id * 400, 24, id * 400 + 400, 764),
                    )
                })
                .collect();
            harness.existed_at_launch(0..5);
            harness
                .world()
                .trigger(crate::ecs::SpawnWindowTrigger(windows));
            harness.run(vec![
                Event::MenuOpened { window_id: 0 },
                focus(Direction::First),
            ]);
            state.set_cursor_position(IVec2::new(1000, 5));

            send(&mut harness, Event::TouchpadDown);
            send(&mut harness, swipe(0.6));
            harness.advance(ONE_FRAME * 2);
            assert_focused!(harness.world(), 0);
            assert!(
                state.create_window(0).frame().min.x < -350,
                "the old focused window must be parked off-screen, got {:?}",
                state.create_window(0).frame()
            );
            if terminate {
                send(
                    &mut harness,
                    Event::ApplicationTerminated {
                        psn: crate::platform::ProcessSerialNumber { high: 0, low: 2 },
                    },
                );
            }
            harness.advance(ONE_FRAME);
            send(&mut harness, Event::TouchpadUp);
            harness.advance(SETTLE);

            let frames = [0, 2, 3, 4].map(|id| state.create_window(id).frame());
            (harness, frames)
        };
        let (mut control, expected) = run(false);
        assert_focused!(control.world(), 4);
        assert_eq!(expected[3].max.x, TEST_DISPLAY_WIDTH);
        let (mut terminated, actual) = run(true);
        assert_eq!(
            actual, expected,
            "termination changed the swipe landing; animation_speed={animation_speed:?}"
        );
        assert_focused!(terminated.world(), 4);
        assert_eq!(
            terminated.mock_state.focused_window_id(TEST_PROCESS_ID),
            Some(4)
        );
        let world = terminated.world();
        assert!(
            world
                .query::<&Window>()
                .iter(world)
                .all(|window| window.id() != 1)
        );
    }
}

fn terminate_predecessor_after_landing_focus() -> TestHarness {
    let mut harness = TestHarness::new()
        .with_config(miri_config(Some(14.0)))
        .with_app(2, "predecessor", "Predecessor", |_| {});
    let state = harness.mock_state.clone();
    let windows = (0..4)
        .map(|id| {
            state.spawn_window(
                if id == 0 { 2 } else { TEST_PROCESS_ID },
                TEST_WORKSPACE_ID,
                id,
                IRect::new(id * 700, 24, id * 700 + 700, 764),
            )
        })
        .collect();
    harness.existed_at_launch(0..4);
    harness
        .world()
        .trigger(crate::ecs::SpawnWindowTrigger(windows));
    harness.run(vec![
        Event::MenuOpened { window_id: 0 },
        focus(Direction::First),
    ]);
    state.set_cursor_position(IVec2::new(1000, 5));

    send(&mut harness, swipe(0.05));
    for _ in 0..50 {
        harness.advance(ONE_FRAME);
        if state.focused_window_id(TEST_PROCESS_ID) == Some(1) {
            break;
        }
    }
    harness.advance(ONE_FRAME * 2);
    assert_focused!(harness.world(), 1);
    assert_eq!(state.focused_window_id(TEST_PROCESS_ID), Some(1));
    let world = harness.world();
    assert_eq!(
        world
            .query_filtered::<Entity, (
                With<crate::ecs::FocusedMarker>,
                Or<(
                    With<crate::ecs::EnsureVisibleMarker>,
                    With<crate::ecs::ReshuffleAroundMarker>,
                )>,
            )>()
            .iter(world)
            .count(),
        0,
        "landing focus has no pending layout request before removal"
    );
    assert!(
        is_scrolling(harness.world()),
        "landing focus selected during scrolling"
    );
    send(
        &mut harness,
        Event::ApplicationTerminated {
            psn: crate::platform::ProcessSerialNumber { high: 0, low: 2 },
        },
    );
    harness.advance(ONE_FRAME);
    assert!(
        is_scrolling(harness.world()),
        "removal occurred during settling"
    );
    harness
}

fn assert_native_focus_inside_viewport(harness: &mut TestHarness, id: WinID) {
    assert_focused!(harness.world(), id);
    assert_eq!(
        harness.mock_state.focused_window_id(TEST_PROCESS_ID),
        Some(id)
    );
    let frame = harness.mock_state.create_window(id).frame();
    let viewport = IRect::new(
        0,
        TEST_MENUBAR_HEIGHT,
        TEST_DISPLAY_WIDTH,
        TEST_DISPLAY_HEIGHT,
    );
    assert_eq!(frame.size(), IVec2::new(700, 748));
    assert!(
        frame.min.cmpge(viewport.min).all() && frame.max.cmple(viewport.max).all(),
        "focused survivor must be fully inside viewport, got {frame:?}"
    );
}

#[test]
fn application_termination_after_landing_focus_keeps_survivor_visible() {
    let mut harness = terminate_predecessor_after_landing_focus();
    harness.advance(SETTLE);

    assert!(!is_scrolling(harness.world()), "the settle has finished");
    assert_native_focus_inside_viewport(&mut harness, 1);
}

#[test]
fn removal_during_settle_uses_current_focus_after_keyboard_switch() {
    let mut harness = terminate_predecessor_after_landing_focus();
    send(&mut harness, focus(Direction::Last));
    harness.advance(SETTLE);

    assert!(!is_scrolling(harness.world()), "the settle has finished");
    assert_native_focus_inside_viewport(&mut harness, 3);
    assert_eq!(window_x(harness.world(), 3), TEST_DISPLAY_WIDTH - 700);
}

/// The mirror case: a flick back past the start lands on the first column
/// with the strip start on the left viewport edge.
#[test]
fn swipe_past_the_start_settles_with_the_strip_start_on_the_viewport_edge() {
    let mut harness = harness_with_widths(&[400, 400, 400, 400, 400], None);
    harness.mock_state.set_cursor_position(IVec2::new(1000, 5));
    harness.run(vec![focus(Direction::Last)]);
    assert_eq!(window_x(harness.world(), 4), TEST_DISPLAY_WIDTH - 400);

    send(&mut harness, swipe(-0.3));
    harness.advance(SETTLE);

    assert!(!is_scrolling(harness.world()), "the settle has finished");
    assert_focused!(harness.world(), 0);
    assert_eq!(window_x(harness.world(), 0), 0);
}

/// Landing on a stack focuses the window in it that had focus last, not the
/// stack's top window.
#[test]
fn swipe_onto_a_stack_focuses_its_last_focused_window() {
    let mut harness = harness_with_widths(&[700, 700, 400, 400], None);
    harness.run(vec![
        focus(Direction::East),
        // Column 0 becomes [0, 1], with window 1 focused at the bottom.
        window_command(Operation::Stack(Side::West)),
        focus(Direction::Last),
    ]);
    assert_focused!(harness.world(), 3);
    assert_eq!(window_x(harness.world(), 3), TEST_DISPLAY_WIDTH - 400);

    send(&mut harness, swipe(-0.1));
    harness.advance(SETTLE);

    assert!(!is_scrolling(harness.world()), "the settle has finished");
    assert_focused!(harness.world(), 1);
    let x = window_x(harness.world(), 1);
    assert!(
        x >= 0 && x + 700 <= TEST_DISPLAY_WIDTH,
        "the stack is fully visible, got x {x}"
    );
}

/// A strip that fits the display gives a little under the fingers, never
/// following them freely, then springs back to where it was. Focus stays.
#[test]
fn swipe_on_a_fitting_strip_resists_and_springs_back() {
    let mut harness = harness_with_widths(&[400, 400], None);
    assert_focused!(harness.world(), 0);

    send(&mut harness, swipe(0.3));
    harness.advance(ONE_FRAME * 2);
    let stretched = window_x(harness.world(), 0);
    assert!(
        stretched < 0 && stretched > -TEST_DISPLAY_WIDTH / 4,
        "the strip gives a little with resistance, got x {stretched}"
    );

    harness.advance(SETTLE);
    assert!(!is_scrolling(harness.world()), "the settle has finished");
    assert_eq!(window_x(harness.world(), 0), 0);
    assert_eq!(window_x(harness.world(), 1), 400);
    assert_focused!(harness.world(), 0);
}

/// Past the end of a strip that overflows the display, the fingers stretch
/// the strip with resistance, never pulling it freely, and when they lift it
/// springs back from where it shows, with no jump.
#[test]
fn swipe_past_the_end_of_an_overflowing_strip_resists_and_springs_back() {
    let mut harness = harness_with_widths(&[400, 400, 400, 400, 400], Some(14.0));
    harness.mock_state.set_cursor_position(IVec2::new(1000, 5));
    harness.run(vec![focus(Direction::Last)]);
    harness.advance(SETTLE);
    let end = TEST_DISPLAY_WIDTH - 400;
    assert_eq!(window_x(harness.world(), 4), end);

    send(&mut harness, Event::TouchpadDown);
    move_fingers(&mut harness, 0.02, 20);
    let stretched = end - window_x(harness.world(), 4);
    assert!(
        stretched > 0 && stretched < TEST_DISPLAY_WIDTH / 4,
        "the strip gives a little with resistance, got {stretched}"
    );

    send(&mut harness, Event::TouchpadUp);
    harness.advance(ONE_FRAME * 4);
    let first = end - window_x(harness.world(), 4);
    assert!(
        first <= stretched,
        "the settle starts from where the strip shows, got {first} after {stretched}"
    );
    assert_focused!(harness.world(), 4);

    // Fingers that catch the strip on its way back hold it where it shows.
    harness.advance(ONE_FRAME);
    let caught = window_x(harness.world(), 4);
    assert!(caught < end, "still past the end, got x {caught}");
    send(&mut harness, Event::TouchpadDown);
    harness.advance(ONE_FRAME);
    assert_eq!(
        window_x(harness.world(), 4),
        caught,
        "the catch does not jump"
    );
    send(&mut harness, Event::TouchpadUp);

    // Fingers that touch down again after the lift, before the settle
    // starts, hold the strip where it shows too.
    let mut harness = harness_with_widths(&[400, 400, 400, 400, 400], Some(14.0));
    harness.mock_state.set_cursor_position(IVec2::new(1000, 5));
    harness.run(vec![focus(Direction::Last)]);
    harness.advance(SETTLE);
    send(&mut harness, Event::TouchpadDown);
    move_fingers(&mut harness, 0.02, 19);
    send(&mut harness, swipe(0.02));
    send(&mut harness, Event::TouchpadUp);
    harness.advance(ONE_FRAME * 3);
    let held = window_x(harness.world(), 4);
    assert!(held < end, "still past the end, got x {held}");
    send(&mut harness, Event::TouchpadDown);
    harness.advance(ONE_FRAME);
    assert_eq!(
        window_x(harness.world(), 4),
        held,
        "the touch-down does not jump"
    );
    send(&mut harness, Event::TouchpadUp);

    // A wheel tick catches the strip on its way back where it shows too.
    let mut harness = harness_with_widths(&[400, 400, 400, 400, 400], Some(14.0));
    harness.mock_state.set_cursor_position(IVec2::new(1000, 5));
    harness.run(vec![focus(Direction::Last)]);
    harness.advance(SETTLE);
    send(&mut harness, Event::TouchpadDown);
    move_fingers(&mut harness, 0.02, 20);
    send(&mut harness, Event::TouchpadUp);
    harness.advance(ONE_FRAME * 5);
    let caught = window_x(harness.world(), 4);
    assert!(caught < end, "still past the end, got x {caught}");
    send(&mut harness, Event::Scroll { delta: 1.0 });
    harness.advance(ONE_FRAME);
    let moved = window_x(harness.world(), 4) - caught;
    assert!(
        (-10..=0).contains(&moved),
        "a wheel tick moves the caught strip on a little, never back, got {moved}"
    );

    // A movement that arrives with the touch-down resists from the start.
    let mut harness = harness_with_widths(&[400, 400, 400, 400, 400], Some(14.0));
    harness.mock_state.set_cursor_position(IVec2::new(1000, 5));
    harness.run(vec![focus(Direction::Last)]);
    harness.advance(SETTLE);
    send(&mut harness, Event::TouchpadDown);
    move_fingers(&mut harness, 0.02, 20);
    send(&mut harness, Event::TouchpadUp);
    harness.advance(ONE_FRAME * 5);
    let caught = window_x(harness.world(), 4);
    assert!(caught < end, "still past the end, got x {caught}");
    send(&mut harness, Event::TouchpadDown);
    send(&mut harness, swipe(0.05));
    harness.advance(ONE_FRAME);
    let moved = caught - window_x(harness.world(), 4);
    let fingers = 0.05 * f64::from(TEST_DISPLAY_WIDTH) * 0.35;
    assert!(
        moved > 0 && f64::from(moved) < fingers * 0.75,
        "the strip moves {moved} with resistance, the fingers {fingers}"
    );

    harness.advance(SETTLE);
    assert!(!is_scrolling(harness.world()), "the settle has finished");
    assert_eq!(window_x(harness.world(), 4), end);
}

/// A full-width end column stretches past the end with resistance too, and a
/// flick onto it swings a little past it and back.
#[test]
fn a_full_width_end_column_stretches_and_a_flick_onto_it_swings_past() {
    let widths = [TEST_DISPLAY_WIDTH; 3];
    let mut harness = harness_with_widths(&widths, Some(14.0));
    harness.mock_state.set_cursor_position(IVec2::new(1000, 5));
    harness.run(vec![focus(Direction::Last)]);
    harness.advance(SETTLE);
    assert_eq!(window_x(harness.world(), 2), 0);

    send(&mut harness, Event::TouchpadDown);
    move_fingers(&mut harness, 0.02, 20);
    let stretched = -window_x(harness.world(), 2);
    assert!(
        stretched > 0 && stretched < TEST_DISPLAY_WIDTH / 4,
        "the strip gives a little with resistance, got {stretched}"
    );
    send(&mut harness, Event::TouchpadUp);
    harness.advance(SETTLE);
    assert_eq!(window_x(harness.world(), 2), 0);

    let mut harness = harness_with_widths(&widths, Some(14.0));
    harness.mock_state.set_cursor_position(IVec2::new(1000, 5));
    harness.run(vec![focus(Direction::East)]);
    harness.advance(SETTLE);
    let start = window_x(harness.world(), 2);
    send(&mut harness, swipe(0.3));
    let past = furthest_past(&mut harness, 2, start, 0);
    assert_focused!(harness.world(), 2);
    assert_eq!(window_x(harness.world(), 2), 0);
    assert!(
        past > 0 && past < 30,
        "a flick swings a little past the end, by {past}"
    );
}

/// Steps `harness` one frame at a time until the strip stops scrolling, and
/// returns how far `id` ever went past `landing`, coming from `start`.
fn furthest_past(harness: &mut TestHarness, id: WinID, start: i32, landing: i32) -> i32 {
    let mut past = 0;
    for _ in 0..150 {
        harness.advance(ONE_FRAME);
        let x = window_x(harness.world(), id);
        past = past.max((x - landing) * (landing - start).signum());
        if !is_scrolling(harness.world()) {
            return past;
        }
    }
    panic!("the settle has finished");
}

/// A flick swings the strip a little past the column it lands on and back,
/// as a thrown object would. A slow lift lands without passing it.
#[test]
fn a_flick_swings_a_little_past_its_landing_and_a_slow_lift_does_not() {
    let mut harness = harness_with_widths(&[700, 700, 700, 700], Some(14.0));
    let landing = TEST_DISPLAY_WIDTH - 700;
    send(&mut harness, swipe(0.05));
    let past = furthest_past(&mut harness, 1, 700, landing);
    assert!(
        past > 0 && past < 20,
        "a flick swings a little past, by {past}"
    );
    assert_focused!(harness.world(), 1);
    assert_eq!(window_x(harness.world(), 1), landing);

    let mut harness = harness_with_widths(&[700, 700, 700, 700], Some(14.0));
    // Slow fingers carry the strip most of the way to the next column, too
    // slowly to throw it.
    send(&mut harness, Event::TouchpadDown);
    move_fingers(&mut harness, 0.01, 30);
    let lifted = window_x(harness.world(), 1);
    let landing = TEST_DISPLAY_WIDTH - 700;
    assert!(
        lifted < 700 && lifted > landing,
        "the fingers moved the strip short of the next column, got x {lifted}"
    );
    send(&mut harness, Event::TouchpadUp);
    let past = furthest_past(&mut harness, 1, lifted, landing);
    assert_eq!(past, 0, "a slow lift never passes its landing");
    assert_focused!(harness.world(), 1);
    assert_eq!(window_x(harness.world(), 1), landing);

    // Fingers that hold still after a fast move settle the strip under them,
    // which throws nothing.
    let mut harness = harness_with_widths(&[700, 700, 700, 700], Some(14.0));
    send(&mut harness, Event::TouchpadDown);
    move_fingers(&mut harness, 0.05, 1);
    let start = window_x(harness.world(), 1);
    let past = furthest_past(&mut harness, 1, start, TEST_DISPLAY_WIDTH - 700);
    assert_eq!(past, 0, "held fingers never swing the strip past");
    send(&mut harness, Event::TouchpadUp);

    // Fingers that pause, then lift just as the pause settles the strip,
    // threw nothing either.
    for held in 2..=4 {
        let mut harness = harness_with_widths(&[700, 700, 700, 700], Some(14.0));
        send(&mut harness, Event::TouchpadDown);
        move_fingers(&mut harness, 0.05, 1);
        let start = window_x(harness.world(), 1);
        harness.advance(ONE_FRAME * held);
        send(&mut harness, Event::TouchpadUp);
        let past = furthest_past(&mut harness, 1, start, TEST_DISPLAY_WIDTH - 700);
        assert_eq!(
            past, 0,
            "a lift after {held} still frames never swings past"
        );
    }

    // A finger that lifts and touches down again for a moment moves nothing,
    // so the pause runs from the fingers' last movement.
    let mut harness = harness_with_widths(&[700, 700, 700, 700], Some(14.0));
    send(&mut harness, Event::TouchpadDown);
    move_fingers(&mut harness, 0.05, 1);
    let start = window_x(harness.world(), 1);
    send(&mut harness, Event::TouchpadUp);
    harness.advance(ONE_FRAME);
    send(&mut harness, Event::TouchpadDown);
    harness.advance(ONE_FRAME * 2);
    send(&mut harness, Event::TouchpadUp);
    let past = furthest_past(&mut harness, 1, start, TEST_DISPLAY_WIDTH - 700);
    assert_eq!(past, 0, "a retouch and a pause never swing past");
}

/// Modifier-scroll with a mouse wheel arrives as separate ticks. A short gap
/// between ticks does not settle the strip. After a longer pause the strip
/// settles on the column nearest the center, which is fully visible here, so
/// the strip stays where the ticks left it.
#[test]
fn wheel_scroll_settles_after_a_short_pause() {
    let mut harness = harness_with_widths(&[400, 400, 400, 400, 400], None);

    send(&mut harness, Event::Scroll { delta: 30.0 });
    harness.advance(Duration::from_millis(100));
    assert!(is_scrolling(harness.world()), "a 100 ms gap is not a pause");
    assert_focused!(harness.world(), 0);
    send(&mut harness, Event::Scroll { delta: 30.0 });
    harness.advance(ONE_FRAME);
    let scrolled = window_x(harness.world(), 2);
    harness.advance(SETTLE);

    assert!(!is_scrolling(harness.world()), "the settle has finished");
    assert_focused!(harness.world(), 2);
    assert_eq!(scrolled, 146);
    assert_eq!(window_x(harness.world(), 2), 146, "fully visible: no move");
}

/// Keyboard focus moves the strip only as far as needed to show the newly
/// focused column fully, and not at all when it is already fully visible.
#[test]
fn keyboard_focus_moves_the_strip_only_to_show_the_column() {
    let mut harness = harness_with_widths(&[400, 400, 400, 400, 400], None);
    let step = |harness: &mut TestHarness, direction: Direction| {
        harness.run(vec![focus(direction)]);
        harness.advance(SETTLE);
    };

    step(&mut harness, Direction::East);
    assert_focused!(harness.world(), 1);
    assert_eq!(window_x(harness.world(), 1), 400, "fully visible: no move");

    step(&mut harness, Direction::East);
    assert_focused!(harness.world(), 2);
    assert_eq!(window_x(harness.world(), 2), 624, "right edge on the edge");

    step(&mut harness, Direction::East);
    assert_eq!(window_x(harness.world(), 3), 624, "right edge on the edge");

    step(&mut harness, Direction::West);
    assert_focused!(harness.world(), 2);
    assert_eq!(window_x(harness.world(), 2), 224, "fully visible: no move");

    step(&mut harness, Direction::Last);
    assert_eq!(window_x(harness.world(), 4), 624, "right edge on the edge");

    step(&mut harness, Direction::Nth(2));
    assert_focused!(harness.world(), 2);
    assert_eq!(window_x(harness.world(), 2), 0, "left edge on the edge");

    step(&mut harness, Direction::First);
    assert_eq!(window_x(harness.world(), 0), 0, "left edge on the edge");
}

/// Rapid keyboard focus during a strip animation lands where slow presses
/// would: each press measures against where the strip is going.
#[test]
fn rapid_keyboard_focus_during_animation_matches_slow_presses() {
    let mut harness = harness_with_widths(&[400, 400, 400, 400, 400], Some(14.0));
    for _ in 0..3 {
        send(&mut harness, focus(Direction::East));
        harness.advance(ONE_FRAME * 3);
    }
    harness.advance(SETTLE);

    assert_focused!(harness.world(), 3);
    assert_eq!(window_x(harness.world(), 3), 624);
}

/// Window centering stays an explicit command that centers on demand.
#[test]
fn center_command_still_centers() {
    let mut harness = harness_with_widths(&[400, 400, 400, 400, 400], None);
    harness.run(vec![
        focus(Direction::East),
        window_command(Operation::Center),
    ]);
    harness.advance(SETTLE);

    assert_eq!(window_x(harness.world(), 1), (TEST_DISPLAY_WIDTH - 400) / 2);
}

/// Fingers that touch down mid-settle catch the strip where it is, and
/// lifting them again settles from there.
#[test]
fn touch_down_mid_settle_catches_the_strip() {
    // Only an animated settle can be caught partway.
    let mut harness = harness_with_widths(&[700, 700, 700, 700], Some(14.0));

    send(&mut harness, swipe(0.05));
    // Past the middle of the ease, so the strip is nearer column 1.
    harness.advance(ONE_FRAME * 8);
    assert!(is_scrolling(harness.world()), "still settling");
    send(&mut harness, Event::TouchpadDown);
    harness.advance(ONE_FRAME);
    let caught = window_x(harness.world(), 1);
    harness.advance(ONE_FRAME);
    assert_eq!(
        window_x(harness.world(), 1),
        caught,
        "the strip holds still"
    );

    harness.advance(SETTLE);
    assert!(!is_scrolling(harness.world()), "the settle has finished");
    assert_focused!(harness.world(), 1);
    assert_eq!(window_x(harness.world(), 1), TEST_DISPLAY_WIDTH - 700);
}

/// Without an animation speed (Reduce Motion or Miri's disable-animation
/// setting), the settle is instant: the strip is on its landing as soon as the
/// swipe ends, not partway along a spring.
#[test]
fn swipe_settles_instantly_without_animation() {
    let mut harness = harness_with_widths(&[700, 700, 700, 700], None);
    send(&mut harness, swipe(0.05));
    harness.advance(std::time::Duration::from_millis(100));

    assert!(!is_scrolling(harness.world()), "the settle is instant");
    assert_focused!(harness.world(), 1);
    assert_eq!(window_x(harness.world(), 1), TEST_DISPLAY_WIDTH - 700);
}

/// A strip that stops being active mid-settle, as when focus moves to another
/// display, still settles: the settle owns the strip until it lands.
#[test]
fn a_strip_that_loses_activation_mid_settle_still_settles() {
    let mut harness = harness_with_widths(&[700, 700, 700, 700], Some(14.0));
    send(&mut harness, swipe(0.05));
    harness.advance(ONE_FRAME * 6);

    let world = harness.app.world_mut();
    let (strip, target) = world
        .query_filtered::<(Entity, &Scrolling), With<crate::ecs::ActiveWorkspaceMarker>>()
        .iter(world)
        .find_map(|(entity, scroll)| scroll.settle.map(|target| (entity, target)))
        .expect("still settling");
    world
        .entity_mut(strip)
        .remove::<crate::ecs::ActiveWorkspaceMarker>();
    world.flush();
    assert!(
        world.get::<Scrolling>(strip).is_some(),
        "the settle goes on"
    );

    harness.advance(SETTLE);
    let world = harness.world();
    assert!(
        world.get::<Scrolling>(strip).is_none(),
        "no settle is left behind"
    );
    assert_eq!(
        world.get::<crate::ecs::Position>(strip).unwrap().x,
        crate::util::round_px(target)
    );
}

/// The external display, right of the test display.
fn ext_bounds() -> IRect {
    IRect::new(
        TEST_DISPLAY_WIDTH,
        0,
        TEST_DISPLAY_WIDTH + EXT_DISPLAY_WIDTH,
        EXT_DISPLAY_HEIGHT,
    )
}

/// Above the windows on the test display, so focus follows mouse would never
/// pick a window a strip slides under the pointer.
const POINTER_ON_TEST: IVec2 = IVec2::new(500, 5);
/// Above the windows on the external display.
const POINTER_ON_EXT: IVec2 = IVec2::new(TEST_DISPLAY_WIDTH + 900, 5);

/// Five 400-point windows, 0 to 4, on the test display and five 600-point
/// windows, 100 to 104, on the external display, each strip at its first
/// column, with window 0 focused and the test display active. The external
/// display shows `ext_spaces[0]`.
fn two_displays(config: Config, ext_spaces: Vec<WorkspaceId>) -> TestHarness {
    let mut harness = TestHarness::new().with_config(config).with_display(
        EXT_DISPLAY_ID,
        ext_bounds(),
        ext_spaces,
    );
    for id in 0..5 {
        harness = harness.with_workspace_window(id, TEST_WORKSPACE_ID, |window| {
            let x = id * 400;
            window.frame = IRect::new(x, TEST_MENUBAR_HEIGHT, x + 400, TEST_DISPLAY_HEIGHT);
        });
    }
    for id in 100..105 {
        harness = harness.with_workspace_window(id, EXT_WORKSPACE_ID, |window| {
            let x = TEST_DISPLAY_WIDTH + (id - 100) * 600;
            window.frame = IRect::new(x, TEST_MENUBAR_HEIGHT, x + 600, EXT_DISPLAY_HEIGHT);
        });
    }
    harness.run(vec![
        Event::MenuOpened { window_id: 0 },
        focus(Direction::First),
    ]);
    harness.advance(SETTLE);
    assert_focused!(harness.world(), 0);
    assert_eq!(window_x(harness.world(), 0), 0);
    assert_eq!(window_x(harness.world(), 100), TEST_DISPLAY_WIDTH);
    harness
}

fn swipe_target_config(target: &str, animation_speed: Option<f64>) -> Config {
    let speed = animation_speed.map_or(String::new(), |speed| {
        format!("animation_speed = {speed}\n")
    });
    Config::try_from(
        format!(
            "[options]\n{speed}[swipe.gesture]\nfingers_count = 3\ntarget = \"{target}\"\n[bindings]\n"
        )
        .as_str(),
    )
    .expect("config should parse")
}

/// The right edge of the external display, where its strip ends once it
/// settles on its last column.
const EXT_LAST_COLUMN_X: i32 = TEST_DISPLAY_WIDTH + EXT_DISPLAY_WIDTH - 600;

/// A swipe moves the strip on the display under the pointer, not the strip
/// with focus, and the window it lands on takes focus.
#[test]
fn swipe_moves_the_strip_under_the_pointer() {
    for animation_speed in [None, Some(14.0)] {
        let mut harness = two_displays(
            swipe_target_config("pointer", animation_speed),
            vec![EXT_WORKSPACE_ID],
        );
        harness.mock_state.set_cursor_position(POINTER_ON_EXT);

        send(&mut harness, swipe(0.3));
        harness.advance(SETTLE);

        assert!(!is_scrolling(harness.world()), "the settle has finished");
        assert_eq!(window_x(harness.world(), 0), 0, "the focused strip stays");
        assert_eq!(window_x(harness.world(), 104), EXT_LAST_COLUMN_X);
        assert_focused!(harness.world(), 104);
    }
}

/// With `target = "focused"`, a swipe moves the strip with focus, wherever
/// the pointer is.
#[test]
fn swipe_with_focused_target_moves_the_focused_strip() {
    let mut harness = two_displays(swipe_target_config("focused", None), vec![EXT_WORKSPACE_ID]);
    harness.mock_state.set_cursor_position(POINTER_ON_EXT);

    send(&mut harness, swipe(0.3));
    harness.advance(SETTLE);

    assert!(!is_scrolling(harness.world()), "the settle has finished");
    assert_eq!(
        window_x(harness.world(), 100),
        TEST_DISPLAY_WIDTH,
        "the strip under the pointer stays"
    );
    assert_eq!(window_x(harness.world(), 4), TEST_DISPLAY_WIDTH - 400);
    assert_focused!(harness.world(), 4);
}

/// miri#443: focus moves to the other display while the fingers still hold a
/// swipe past the end of the strip. The swiped strip still settles with its
/// end on the viewport edge, and no swipe is left on it.
#[test]
fn swipe_settles_when_the_active_display_changes_mid_swipe() {
    for animation_speed in [None, Some(14.0)] {
        let mut harness = two_displays(
            swipe_target_config("pointer", animation_speed),
            vec![EXT_WORKSPACE_ID],
        );
        harness.mock_state.set_cursor_position(POINTER_ON_TEST);

        send(&mut harness, Event::TouchpadDown);
        harness.advance(ONE_FRAME);
        // Far enough to pull the last column to the far edge.
        for frame in 0..15 {
            if frame == 10 {
                harness.mock_state.focus_window(100);
                harness.mock_state.os_activate_display(EXT_DISPLAY_ID);
            }
            send(&mut harness, swipe(0.2));
            harness.advance(ONE_FRAME);
        }
        assert_focused!(harness.world(), 100);
        assert_eq!(
            harness.mock_state.active_display(),
            EXT_DISPLAY_ID,
            "the other display is active"
        );
        assert!(
            window_x(harness.world(), 4) < TEST_DISPLAY_WIDTH - 400,
            "the fingers pulled the strip past its end"
        );
        send(&mut harness, Event::TouchpadUp);
        harness.advance(SETTLE);

        assert!(!is_scrolling(harness.world()), "no swipe is left behind");
        assert_eq!(
            window_x(harness.world(), 4),
            TEST_DISPLAY_WIDTH - 400,
            "the strip end is on the viewport edge"
        );
        assert_eq!(window_x(harness.world(), 100), TEST_DISPLAY_WIDTH);
        // The switch to the other display during the swipe stands.
        assert_focused!(harness.world(), 100);
    }
}

/// miri#443, inside the pause before a lifted swipe settles: focus moves to
/// the other display before the swipe counts as ended.
#[test]
fn swipe_settles_when_the_active_display_changes_before_the_settle() {
    for animation_speed in [None, Some(14.0)] {
        let mut harness = two_displays(
            swipe_target_config("pointer", animation_speed),
            vec![EXT_WORKSPACE_ID],
        );
        harness.mock_state.set_cursor_position(POINTER_ON_TEST);

        send(&mut harness, swipe(0.3));
        harness.advance(ONE_FRAME);
        harness.mock_state.focus_window(100);
        harness.mock_state.os_activate_display(EXT_DISPLAY_ID);
        harness.advance(SETTLE);

        assert!(!is_scrolling(harness.world()), "no swipe is left behind");
        assert_eq!(
            window_x(harness.world(), 4),
            TEST_DISPLAY_WIDTH - 400,
            "the strip end is on the viewport edge"
        );
        assert_eq!(window_x(harness.world(), 100), TEST_DISPLAY_WIDTH);
        assert_focused!(harness.world(), 100);
    }
}

/// With window landing, the window a swipe lands on takes focus only once the
/// strip has landed. A switch to the other display before then stands.
#[test]
fn window_landing_swipe_keeps_a_switch_to_the_other_display() {
    for switch in [false, true] {
        let config = Config::try_from(
            "[options]\nanimation_speed = 14\n[swipe.gesture]\nfingers_count = 3\nwindow_landing = true\nhaptics = false\ntarget = \"pointer\"\n[bindings]\n",
        )
        .expect("config should parse");
        let mut harness = two_displays(config, vec![EXT_WORKSPACE_ID]);
        harness.mock_state.set_cursor_position(POINTER_ON_TEST);

        send(&mut harness, Event::TouchpadDown);
        move_fingers(&mut harness, 0.008, 40);
        send(&mut harness, Event::TouchpadUp);
        harness.advance(ONE_FRAME);
        if switch {
            harness.mock_state.focus_window(100);
            harness.mock_state.os_activate_display(EXT_DISPLAY_ID);
        }
        harness.advance(SETTLE);

        assert!(!is_scrolling(harness.world()), "the settle has finished");
        if switch {
            assert_focused!(harness.world(), 100);
        } else {
            assert_focused!(harness.world(), 1);
        }
    }
}

/// Modifier-scroll with a mouse wheel moves the strip under the pointer too.
#[test]
fn wheel_scroll_moves_the_strip_under_the_pointer() {
    let mut harness = two_displays(swipe_target_config("pointer", None), vec![EXT_WORKSPACE_ID]);
    harness.mock_state.set_cursor_position(POINTER_ON_EXT);

    for _ in 0..4 {
        send(&mut harness, Event::Scroll { delta: 30.0 });
        harness.advance(ONE_FRAME);
    }
    assert!(
        window_x(harness.world(), 102) < TEST_DISPLAY_WIDTH + 1200,
        "the strip under the pointer moves"
    );
    assert_eq!(
        window_x(harness.world(), 100),
        TEST_DISPLAY_WIDTH + EXT_DISPLAY_WIDTH - 1,
        "window 100 tucks 1 point past the external display's free bottom-right corner"
    );
    harness.advance(SETTLE);

    assert!(!is_scrolling(harness.world()), "the settle has finished");
    assert_eq!(window_x(harness.world(), 0), 0, "the focused strip stays");
    let focused = harness
        .world()
        .query_filtered::<&Window, With<crate::ecs::FocusedMarker>>()
        .single(harness.world())
        .expect("a window has focus")
        .id();
    assert!(
        (100..105).contains(&focused),
        "a window on the external display has focus, not {focused}"
    );
}

/// The pointer moving to the other display mid-swipe does not take the swipe
/// with it.
#[test]
fn swipe_keeps_its_strip_when_the_pointer_moves_to_another_display() {
    let mut harness = two_displays(swipe_target_config("pointer", None), vec![EXT_WORKSPACE_ID]);
    harness.mock_state.set_cursor_position(POINTER_ON_EXT);

    send(&mut harness, Event::TouchpadDown);
    harness.advance(ONE_FRAME);
    for frame in 0..10 {
        if frame == 3 {
            harness.mock_state.set_cursor_position(POINTER_ON_TEST);
        }
        send(&mut harness, swipe(0.05));
        harness.advance(ONE_FRAME);
    }
    send(&mut harness, Event::TouchpadUp);
    harness.advance(SETTLE);

    assert!(!is_scrolling(harness.world()), "the settle has finished");
    assert_eq!(
        window_x(harness.world(), 0),
        0,
        "the strip now under the pointer stays"
    );
    assert_eq!(window_x(harness.world(), 104), EXT_LAST_COLUMN_X);
}

/// A new swipe on the other display, while the last swipe's strip still
/// settles, leaves that settle to finish where it was headed.
#[test]
fn swipe_on_another_display_leaves_a_settle_to_finish() {
    let mut harness = two_displays(
        swipe_target_config("pointer", Some(14.0)),
        vec![EXT_WORKSPACE_ID],
    );
    harness.mock_state.set_cursor_position(POINTER_ON_TEST);
    send(&mut harness, swipe(0.3));
    harness.advance(ONE_FRAME * 6);
    assert!(is_scrolling(harness.world()), "still settling");

    harness.mock_state.set_cursor_position(POINTER_ON_EXT);
    send(&mut harness, Event::TouchpadDown);
    harness.advance(ONE_FRAME);
    send(&mut harness, swipe(0.05));
    harness.advance(ONE_FRAME);
    let world = harness.world();
    assert_eq!(
        world.query::<&Scrolling>().iter(world).count(),
        2,
        "one strip settles while the other follows the fingers"
    );
    for _ in 0..4 {
        send(&mut harness, swipe(0.05));
        harness.advance(ONE_FRAME);
    }
    send(&mut harness, Event::TouchpadUp);
    harness.advance(SETTLE);

    assert!(!is_scrolling(harness.world()), "both settles have finished");
    assert_eq!(window_x(harness.world(), 4), TEST_DISPLAY_WIDTH - 400);
    assert!(
        window_x(harness.world(), 101) < TEST_DISPLAY_WIDTH + 600,
        "the second swipe moved the other strip"
    );
    assert_eq!(
        window_x(harness.world(), 100),
        TEST_DISPLAY_WIDTH + EXT_DISPLAY_WIDTH - 1,
        "window 100 tucks 1 point past the external display's free bottom-right corner"
    );
}

/// A click on another display, while a swiped strip still settles, leaves
/// that settle to finish, so the strip never stays stretched past its end.
#[test]
fn click_on_another_display_leaves_a_settle_to_finish() {
    let mut harness = two_displays(
        swipe_target_config("pointer", Some(14.0)),
        vec![EXT_WORKSPACE_ID],
    );
    harness.mock_state.set_cursor_position(POINTER_ON_TEST);
    send(&mut harness, swipe(0.3));
    harness.advance(ONE_FRAME * 6);
    assert!(is_scrolling(harness.world()), "still settling");

    let point = POINTER_ON_EXT + IVec2::new(0, 300);
    send(
        &mut harness,
        Event::MouseDown {
            point: objc2_core_foundation::CGPoint::new(point.x.into(), point.y.into()),
            modifiers: crate::platform::Modifiers::empty(),
            button: crate::events::MouseButton::Left,
            window_id: Some(101),
            clicks: 1,
            hold: None,
        },
    );
    harness.advance(SETTLE);

    assert!(!is_scrolling(harness.world()), "the settle has finished");
    assert_eq!(window_x(harness.world(), 4), TEST_DISPLAY_WIDTH - 400);
}

/// A display that switches to another Space mid-swipe lands its swiped strip
/// at once, with no empty space beside it, and leaves no swipe on it.
#[test]
fn swipe_lands_when_its_display_switches_space() {
    let other_space = EXT_WORKSPACE_ID + 1;
    let mut harness = two_displays(
        swipe_target_config("pointer", Some(14.0)),
        vec![EXT_WORKSPACE_ID, other_space],
    );
    harness.mock_state.set_cursor_position(POINTER_ON_EXT);

    send(&mut harness, Event::TouchpadDown);
    harness.advance(ONE_FRAME);
    // Far enough to pull the last column to the far edge.
    for _ in 0..15 {
        send(&mut harness, swipe(0.2));
        harness.advance(ONE_FRAME);
    }
    assert!(is_scrolling(harness.world()), "the fingers hold the swipe");
    assert!(
        window_x(harness.world(), 104) < EXT_LAST_COLUMN_X,
        "the fingers pulled the strip past its end"
    );
    harness
        .mock_state
        .activate_workspace(EXT_DISPLAY_ID, other_space, false);
    send(&mut harness, Event::SpaceChanged);
    harness.advance(ONE_FRAME);

    assert!(!is_scrolling(harness.world()), "no swipe is left behind");
    let world = harness.world();
    let strip_x = world
        .query::<(&crate::ecs::layout::LayoutStrip, &crate::ecs::Position)>()
        .iter(world)
        .find_map(|(strip, position)| (strip.id() == EXT_WORKSPACE_ID).then_some(position.x))
        .expect("the swiped strip");
    // Window 104 sits 2400 points into its strip.
    assert_eq!(
        strip_x + 2400,
        EXT_LAST_COLUMN_X,
        "the strip landed at once"
    );
    harness.advance(SETTLE);
    assert_eq!(window_x(harness.world(), 104), EXT_LAST_COLUMN_X);
    assert_eq!(window_x(harness.world(), 0), 0);
}

/// When each trackpad pulse was requested.
#[derive(Resource, Default)]
struct Pulses(Vec<Duration>);

#[expect(
    clippy::needless_pass_by_value,
    reason = "Bevy system parameters are by-value by contract"
)]
fn record_pulses(
    mut requests: MessageReader<crate::ecs::focus::PageHapticRequest>,
    time: Res<Time>,
    mut pulses: ResMut<Pulses>,
) {
    for _ in requests.read() {
        pulses.0.push(time.elapsed());
    }
}

/// Miri's Window by window swipe on four 700-point columns, with column 0
/// focused at the left edge.
fn window_landing_harness(haptics: bool) -> TestHarness {
    window_landing_harness_with_widths(&[700, 700, 700, 700], haptics)
}

fn window_landing_harness_with_widths(widths: &[i32], haptics: bool) -> TestHarness {
    let config = Config::try_from(
        format!(
            "[options]\nanimation_speed = 14\n[swipe.gesture]\nfingers_count = 3\nwindow_landing = true\nhaptics = {haptics}\n"
        )
        .as_str(),
    )
    .unwrap();
    let mut harness = harness_with_config(widths, config);
    harness.app.init_resource::<Pulses>();
    harness.app.add_systems(PostUpdate, record_pulses);
    // Above every window, so focus follows mouse never picks a window the
    // strip slides under the pointer.
    harness.mock_state.set_cursor_position(IVec2::new(1000, 5));
    harness
}

fn pulses(harness: &mut TestHarness) -> usize {
    harness.world().resource::<Pulses>().0.len()
}

/// One swipe: the fingers touch down, move one small `delta` per frame,
/// `frames` times, and lift.
fn drag(harness: &mut TestHarness, delta: f64, frames: usize) {
    send(harness, Event::TouchpadDown);
    move_fingers(harness, delta, frames);
    send(harness, Event::TouchpadUp);
}

/// Moves fingers already down: one small `delta` per frame, `frames` times.
fn move_fingers(harness: &mut TestHarness, delta: f64, frames: usize) {
    for _ in 0..frames {
        send(harness, swipe(delta));
        harness.advance(ONE_FRAME);
    }
}

/// A slow drag that leaves the viewport center on the column it began on
/// lands back there, with no pulse.
#[test]
fn window_landing_short_drag_springs_back_to_its_column() {
    let mut harness = window_landing_harness(true);
    drag(&mut harness, 0.002, 10);
    let dragged = window_x(harness.world(), 0);
    assert!(
        dragged < 0,
        "the strip follows the fingers, got x {dragged}"
    );
    harness.advance(SETTLE);

    assert!(!is_scrolling(harness.world()), "the settle has finished");
    assert_focused!(harness.world(), 0);
    assert_eq!(window_x(harness.world(), 0), 0);
    assert_eq!(pulses(&mut harness), 0);
}

/// A slow drag that moves the strip far enough to step pulses once as it
/// does, and lands on the next column when the fingers lift, flush with the
/// viewport edge.
#[test]
fn window_landing_drag_pulses_once_it_has_moved_far_enough() {
    let mut harness = window_landing_harness(true);
    drag(&mut harness, 0.008, 40);
    assert_eq!(pulses(&mut harness), 1, "one detent while the fingers move");
    harness.advance(SETTLE);

    assert!(!is_scrolling(harness.world()), "the settle has finished");
    assert_focused!(harness.world(), 1);
    assert_eq!(window_x(harness.world(), 1), TEST_DISPLAY_WIDTH - 700);
    assert_eq!(pulses(&mut harness), 1, "the landing adds no pulse");
}

/// A quick flick lands on the next column even though the fingers barely
/// moved, and a hard one never glides past it. The landing pulses, since no
/// detent named that column.
#[test]
fn window_landing_flick_lands_on_the_next_column_only() {
    for (delta, frames) in [(0.03, 3), (0.1, 2)] {
        let mut harness = window_landing_harness(true);
        drag(&mut harness, delta, frames);
        harness.advance(SETTLE);

        assert!(!is_scrolling(harness.world()), "the settle has finished");
        assert_focused!(harness.world(), 1);
        assert_eq!(window_x(harness.world(), 1), TEST_DISPLAY_WIDTH - 700);
        assert_eq!(pulses(&mut harness), 1, "flick of {delta}");
    }
}

/// A flick back toward the start lands on the previous column.
#[test]
fn window_landing_flick_back_lands_on_the_previous_column() {
    let mut harness = window_landing_harness(true);
    harness.run(vec![focus(Direction::Nth(2))]);
    harness.advance(SETTLE);
    assert_focused!(harness.world(), 2);
    let before = pulses(&mut harness);

    drag(&mut harness, -0.03, 3);
    harness.advance(SETTLE);

    assert_focused!(harness.world(), 1);
    assert_eq!(window_x(harness.world(), 1), 0);
    assert_eq!(pulses(&mut harness), before + 1);
}

/// Turning the pulses off keeps the landing and drops every pulse.
#[test]
fn window_landing_without_haptics_lands_with_no_pulse() {
    let mut harness = window_landing_harness(false);
    drag(&mut harness, 0.008, 40);
    harness.advance(SETTLE);
    drag(&mut harness, 0.03, 3);
    harness.advance(SETTLE);

    assert_focused!(harness.world(), 2);
    assert_eq!(pulses(&mut harness), 0);
}

/// Windows nearly as wide as the display step with the same short drag as
/// narrow ones, both ways. Waiting for the next one to reach the viewport
/// center would take most of a trackpad width.
#[test]
fn window_landing_steps_between_wide_windows_with_a_short_drag() {
    let mut harness = window_landing_harness_with_widths(&[820, 820, 820], true);
    drag(&mut harness, 0.004, 45);
    harness.advance(SETTLE);
    assert_focused!(harness.world(), 1);
    assert_eq!(window_x(harness.world(), 1), TEST_DISPLAY_WIDTH - 820);

    drag(&mut harness, -0.004, 45);
    harness.advance(SETTLE);
    assert_focused!(harness.world(), 0);
    assert_eq!(window_x(harness.world(), 0), 0);
    assert_eq!(pulses(&mut harness), 2);
}

/// A second swipe that catches the first one's settle steps on from where
/// the first was headed.
#[test]
fn window_landing_second_quick_swipe_steps_again() {
    let mut harness = window_landing_harness(true);
    drag(&mut harness, 0.03, 3);
    harness.advance(ONE_FRAME * 4);
    assert!(
        is_scrolling(harness.world()),
        "the first settle is still running"
    );
    drag(&mut harness, 0.03, 3);
    harness.advance(SETTLE);

    assert_focused!(harness.world(), 2);
    assert_eq!(window_x(harness.world(), 2), TEST_DISPLAY_WIDTH - 700);
    assert_eq!(pulses(&mut harness), 2);
}

/// Near its edge, the trackpad can report a finger lifted and touching down
/// again a few milliseconds apart, just before the real lift (miri#494).
fn lift_with_edge_flicker(harness: &mut TestHarness) {
    send(harness, Event::TouchpadUp);
    harness.advance(Duration::from_millis(5));
    send(harness, Event::TouchpadRetouch);
    harness.advance(Duration::from_millis(5));
    send(harness, Event::TouchpadUp);
}

/// A finger that the trackpad loses and finds again just before the lift
/// leaves the swipe as it was: a flick and a held drag from a full-width
/// column both still land on the next column, not back where they began.
#[test]
fn window_landing_keeps_a_swipe_through_a_lost_finger() {
    // A quick flick, then a slow drag held still for 250 ms before the lift.
    for (delta, frames, hold) in [(0.03, 8, 0), (0.009, 40, 250)] {
        let mut harness = window_landing_harness_with_widths(&[640, 1024, 512, 700], false);
        harness.run(vec![focus(Direction::Nth(1))]);
        harness.advance(SETTLE);
        assert_focused!(harness.world(), 1);

        send(&mut harness, Event::TouchpadDown);
        move_fingers(&mut harness, delta, frames);
        harness.advance(Duration::from_millis(hold));
        lift_with_edge_flicker(&mut harness);
        harness.advance(SETTLE);

        assert!(!is_scrolling(harness.world()), "the settle has finished");
        assert_focused!(harness.world(), 2);
        assert_eq!(
            window_x(harness.world(), 2),
            TEST_DISPLAY_WIDTH - 512,
            "drag of {delta} x {frames}, held {hold} ms"
        );
    }
}

/// The trackpad can lose and find a finger twice in a row, with the first
/// touch-down and the next lift in the same frame, as in Sam's capture:
/// lifted, back 1 ms later, lifted 4 ms later, back 12 ms later, then the
/// real lift. The swipe still lands on the next column.
#[test]
fn window_landing_keeps_a_swipe_through_a_finger_lost_twice() {
    let mut harness = window_landing_harness_with_widths(&[640, 1024, 512, 700], false);
    harness.run(vec![focus(Direction::Nth(1))]);
    harness.advance(SETTLE);

    send(&mut harness, Event::TouchpadDown);
    move_fingers(&mut harness, 0.03, 8);
    send(&mut harness, Event::TouchpadUp);
    harness.advance(Duration::from_millis(1));
    send(&mut harness, Event::TouchpadRetouch);
    send(&mut harness, Event::TouchpadUp);
    harness.advance(Duration::from_millis(12));
    send(&mut harness, Event::TouchpadRetouch);
    harness.advance(Duration::from_millis(7));
    send(&mut harness, Event::TouchpadUp);
    harness.advance(SETTLE);

    assert!(!is_scrolling(harness.world()), "the settle has finished");
    assert_focused!(harness.world(), 2);
    assert_eq!(window_x(harness.world(), 2), TEST_DISPLAY_WIDTH - 512);
}

/// The strip follows the fingers one to one, and a long drag stretches with
/// resistance once the next column shows in full, so the landing never jumps
/// back across columns the fingers pulled past. On lift it eases back from
/// where it shows, never from where the fingers went.
#[test]
fn window_landing_resists_past_the_next_column() {
    let mut harness = window_landing_harness(true);
    send(&mut harness, Event::TouchpadDown);
    move_fingers(&mut harness, 0.002, 10);
    // Ten moves of 0.002 of the trackpad at the default 0.35 sensitivity.
    let fingers = 7;
    assert_eq!(window_x(harness.world(), 0), -fingers, "one to one");

    move_fingers(&mut harness, 0.05, 40);
    let stretched = window_x(harness.world(), 1);
    let landed = TEST_DISPLAY_WIDTH - 700;
    assert!(
        stretched < landed && stretched > landed - TEST_DISPLAY_WIDTH / 4,
        "stretched only a little past the landing, got x {stretched}"
    );
    send(&mut harness, Event::TouchpadUp);
    let mut shown = stretched;
    for _ in 0..50 {
        harness.advance(ONE_FRAME);
        let x = window_x(harness.world(), 1);
        assert!(
            (shown..=landed).contains(&x),
            "eases from {shown} toward {landed}, got x {x}"
        );
        shown = x;
    }
    harness.advance(SETTLE);
    assert_focused!(harness.world(), 1);
    assert_eq!(window_x(harness.world(), 1), landed);
}

/// Fingers held still send no swipe events. The strip stays where they hold
/// it until they lift, and only then lands.
#[test]
fn window_landing_waits_for_held_fingers_to_lift() {
    let mut harness = window_landing_harness(true);
    send(&mut harness, Event::TouchpadDown);
    move_fingers(&mut harness, 0.008, 40);
    let held = window_x(harness.world(), 1);
    harness.advance(Duration::from_millis(500));
    assert_eq!(window_x(harness.world(), 1), held, "the strip stays held");
    assert_focused!(harness.world(), 0);
    assert_eq!(pulses(&mut harness), 1);

    send(&mut harness, Event::TouchpadUp);
    harness.advance(SETTLE);
    assert_focused!(harness.world(), 1);
    assert_eq!(window_x(harness.world(), 1), TEST_DISPLAY_WIDTH - 700);
    assert_eq!(pulses(&mut harness), 1);
}

/// A quick move held still before the lift is no flick. Too short to step,
/// it springs back with no pulse.
#[test]
fn window_landing_hold_before_the_lift_is_no_flick() {
    let mut harness = window_landing_harness(true);
    send(&mut harness, Event::TouchpadDown);
    move_fingers(&mut harness, 0.03, 3);
    harness.advance(Duration::from_millis(500));
    send(&mut harness, Event::TouchpadUp);
    harness.advance(SETTLE);

    assert_focused!(harness.world(), 0);
    assert_eq!(window_x(harness.world(), 0), 0);
    assert_eq!(pulses(&mut harness), 0);
}

/// Where the next column already shows in full, the strip resists from the
/// start, so it shows less than the fingers moved. The detent still clicks
/// at the same finger travel that steps at release.
#[test]
fn window_landing_detent_clicks_where_the_release_steps() {
    let mut harness = window_landing_harness_with_widths(&[400, 400, 400], true);
    send(&mut harness, Event::TouchpadDown);
    // About 61 points of finger travel, past the 51-point step, which the
    // resistance shows as about 41.
    move_fingers(&mut harness, 0.002, 85);
    assert_eq!(pulses(&mut harness), 1, "the detent clicks before the lift");

    send(&mut harness, Event::TouchpadUp);
    harness.advance(SETTLE);
    assert_focused!(harness.world(), 1);
    assert_eq!(pulses(&mut harness), 1, "the landing adds no pulse");
}

/// The landing focuses its window once the strip has landed, so an app slow
/// to take focus never stalls the strip partway.
#[test]
fn window_landing_focuses_once_the_strip_lands() {
    let mut harness = window_landing_harness(true);
    drag(&mut harness, 0.008, 40);
    harness.advance(ONE_FRAME * 4);
    assert!(is_scrolling(harness.world()), "the settle is still running");
    assert_focused!(harness.world(), 0);
    harness.advance(SETTLE);
    assert_focused!(harness.world(), 1);
}

/// After landing on a narrow last column flush with the edge, the viewport
/// center still lies over the wide column beside it. A swipe on toward the
/// end starts from the landed column, so it springs back without a click
/// instead of clicking and stepping onto the column it already shows.
#[test]
fn window_landing_starts_from_the_column_it_landed_on() {
    let mut harness = window_landing_harness_with_widths(&[900, 400], true);
    drag(&mut harness, 0.008, 40);
    harness.advance(SETTLE);
    assert_focused!(harness.world(), 1);
    assert_eq!(window_x(harness.world(), 1), TEST_DISPLAY_WIDTH - 400);
    assert_eq!(pulses(&mut harness), 1);

    drag(&mut harness, 0.008, 40);
    harness.advance(SETTLE);
    assert_focused!(harness.world(), 1);
    assert_eq!(window_x(harness.world(), 1), TEST_DISPLAY_WIDTH - 400);
    assert_eq!(pulses(&mut harness), 1, "the strip end gives no click");

    drag(&mut harness, -0.008, 40);
    harness.advance(SETTLE);
    assert_focused!(harness.world(), 0);
    assert_eq!(window_x(harness.world(), 0), 0);
    assert_eq!(pulses(&mut harness), 2);
}

fn auto_center_window_landing_harness(widths: &[i32], continuous: bool) -> TestHarness {
    let config = Config::try_from(
        format!(
            "[options]\nanimation_speed = 14\nauto_center = true\n[swipe]\ncontinuous = {continuous}\n[swipe.gesture]\nfingers_count = 3\nwindow_landing = true\nhaptics = true\n"
        )
        .as_str(),
    )
    .unwrap();
    let mut harness = harness_with_config(widths, config);
    harness.app.init_resource::<Pulses>();
    harness.app.add_systems(PostUpdate, record_pulses);
    harness.mock_state.set_cursor_position(IVec2::new(1000, 5));
    harness
}

/// With `auto_center = true`, a window-landing swipe still steps strictly one
/// column at a time and centers the destination column instead of gliding
/// continuously with inertia.
#[test]
fn window_landing_with_auto_center_steps_one_column_and_centers() {
    let centered_x = (TEST_DISPLAY_WIDTH - 700) / 2;
    for (delta, frames) in [(0.03, 3), (0.15, 3)] {
        let mut harness = auto_center_window_landing_harness(&[700, 700, 700, 700], true);
        assert_eq!(window_x(harness.world(), 0), centered_x);

        drag(&mut harness, delta, frames);
        harness.advance(SETTLE);

        assert!(!is_scrolling(harness.world()), "the settle has finished");
        assert_focused!(harness.world(), 1);
        assert_eq!(
            window_x(harness.world(), 1),
            centered_x,
            "destination column is centered for flick {delta}"
        );
        assert_eq!(pulses(&mut harness), 1, "one pulse for flick {delta}");

        drag(&mut harness, -delta, frames);
        harness.advance(SETTLE);

        assert!(!is_scrolling(harness.world()), "the settle has finished");
        assert_focused!(harness.world(), 0);
        assert_eq!(
            window_x(harness.world(), 0),
            centered_x,
            "returning column is centered for flick -{delta}"
        );
        assert_eq!(pulses(&mut harness), 2, "second pulse for return -{delta}");
    }
}

/// With `auto_center = true`, a short drag below the step threshold springs
/// back to the centered starting column (never clamped to the left viewport
/// edge) and emits no haptic pulse.
#[test]
fn window_landing_with_auto_center_short_drag_springs_back_centered() {
    let centered_x = (TEST_DISPLAY_WIDTH - 700) / 2;
    let mut harness = auto_center_window_landing_harness(&[700, 700, 700, 700], true);
    assert_eq!(window_x(harness.world(), 0), centered_x);

    drag(&mut harness, 0.002, 10);
    let dragged = window_x(harness.world(), 0);
    assert!(
        dragged < centered_x,
        "the strip follows the fingers, got x {dragged}"
    );
    harness.advance(SETTLE);

    assert!(!is_scrolling(harness.world()), "the settle has finished");
    assert_focused!(harness.world(), 0);
    assert_eq!(window_x(harness.world(), 0), centered_x);
    assert_eq!(pulses(&mut harness), 0);
}

/// With `auto_center = true`, a long drag resists past the next column's
/// centered position and eases smoothly back there on release.
#[test]
fn window_landing_with_auto_center_resists_past_next_centered_column() {
    let centered_x = (TEST_DISPLAY_WIDTH - 700) / 2;
    let mut harness = auto_center_window_landing_harness(&[700, 700, 700, 700], true);
    send(&mut harness, Event::TouchpadDown);
    move_fingers(&mut harness, 0.05, 40);
    let stretched = window_x(harness.world(), 1);
    assert!(
        stretched < centered_x && stretched > centered_x - TEST_DISPLAY_WIDTH / 4,
        "stretched only a little past centered column 1 ({centered_x}), got x {stretched}"
    );
    send(&mut harness, Event::TouchpadUp);
    let mut shown = stretched;
    for _ in 0..50 {
        harness.advance(ONE_FRAME);
        let x = window_x(harness.world(), 1);
        assert!(
            (shown..=centered_x).contains(&x),
            "eases from {shown} toward {centered_x}, got x {x}"
        );
        shown = x;
    }
    harness.advance(SETTLE);
    assert!(!is_scrolling(harness.world()), "the settle has finished");
    assert_focused!(harness.world(), 1);
    assert_eq!(window_x(harness.world(), 1), centered_x);
}

/// With `auto_center = true`, two narrow windows whose combined width fits the
/// display still step between centered positions (both with `continuous = true`
/// and `continuous = false`), and pushing past the end springs back without a
/// click.
#[test]
fn window_landing_with_auto_center_steps_between_fitting_columns() {
    let centered_x = (TEST_DISPLAY_WIDTH - 400) / 2;
    for continuous in [true, false] {
        let mut harness = auto_center_window_landing_harness(&[400, 400], continuous);
        assert_eq!(window_x(harness.world(), 0), centered_x);

        drag(&mut harness, 0.008, 40);
        assert_eq!(
            pulses(&mut harness),
            1,
            "detent fires while dragging (continuous={continuous})"
        );
        harness.advance(SETTLE);
        assert!(!is_scrolling(harness.world()), "the settle has finished");
        assert_focused!(harness.world(), 1);
        assert_eq!(window_x(harness.world(), 1), centered_x);

        // Pushing past the last column resists and springs back with no click.
        drag(&mut harness, 0.008, 40);
        harness.advance(SETTLE);
        assert_focused!(harness.world(), 1);
        assert_eq!(window_x(harness.world(), 1), centered_x);
        assert_eq!(pulses(&mut harness), 1);

        drag(&mut harness, -0.008, 40);
        harness.advance(SETTLE);
        assert_focused!(harness.world(), 0);
        assert_eq!(window_x(harness.world(), 0), centered_x);
        assert_eq!(pulses(&mut harness), 2);
    }
}

/// With `auto_center = true`, a single-column strip resists around its centered
/// position and springs back without a pulse.
#[test]
fn window_landing_with_auto_center_single_column_springs_back_centered() {
    let centered_x = (TEST_DISPLAY_WIDTH - 400) / 2;
    let mut harness = auto_center_window_landing_harness(&[400], true);
    assert_eq!(window_x(harness.world(), 0), centered_x);

    send(&mut harness, Event::TouchpadDown);
    move_fingers(&mut harness, 0.02, 20);
    let stretched = window_x(harness.world(), 0);
    assert!(
        stretched < centered_x && stretched > centered_x - TEST_DISPLAY_WIDTH / 4,
        "resists past centered single column ({centered_x}), got x {stretched}"
    );
    send(&mut harness, Event::TouchpadUp);
    harness.advance(SETTLE);

    assert!(!is_scrolling(harness.world()), "the settle has finished");
    assert_focused!(harness.world(), 0);
    assert_eq!(window_x(harness.world(), 0), centered_x);
    assert_eq!(pulses(&mut harness), 0);
}

/// With `auto_center = true`, a second quick window-landing swipe catching the
/// first settle steps on from column 1 to column 2 centered.
#[test]
fn window_landing_with_auto_center_second_quick_swipe_steps_again() {
    let centered_x = (TEST_DISPLAY_WIDTH - 700) / 2;
    let mut harness = auto_center_window_landing_harness(&[700, 700, 700, 700], true);
    drag(&mut harness, 0.03, 3);
    harness.advance(ONE_FRAME * 4);
    assert!(
        is_scrolling(harness.world()),
        "the first settle is still running"
    );
    drag(&mut harness, 0.03, 3);
    harness.advance(SETTLE);

    assert!(!is_scrolling(harness.world()), "the settle has finished");
    assert_focused!(harness.world(), 2);
    assert_eq!(window_x(harness.world(), 2), centered_x);
    assert_eq!(pulses(&mut harness), 2);
}

/// With `auto_center = true` and asymmetric horizontal padding (or a side
/// Dock), a window-landing swipe clamps the centered column into the viewport
/// identically to `compute_reshuffled_origin`, so focusing after landing never
/// jumps.
#[test]
fn window_landing_with_auto_center_clamps_to_asymmetric_viewport() {
    let config = Config::try_from(
        "[options]\nanimation_speed = 14\nauto_center = true\n[padding]\nleft = 200\n[swipe.gesture]\nfingers_count = 3\nwindow_landing = true\nhaptics = false\n",
    )
    .unwrap();
    let mut harness = harness_with_config(&[700, 700, 700], config);
    harness.mock_state.set_cursor_position(IVec2::new(1000, 5));
    // bounds.center().x (512) - 350 = 162, clamped into viewport [200, 1024 - 700].
    assert_eq!(window_x(harness.world(), 0), 200);

    drag(&mut harness, 0.03, 3);
    for _ in 0..150 {
        harness.advance(ONE_FRAME);
        if !is_scrolling(harness.world()) {
            break;
        }
    }
    assert!(!is_scrolling(harness.world()), "the settle has finished");
    // Assert immediately when Scrolling clears, before post-focus reshuffle
    // could mask an off-center landing.
    assert_eq!(window_x(harness.world(), 1), 200);
    for _ in 0..20 {
        harness.advance(ONE_FRAME);
        assert_eq!(
            window_x(harness.world(), 1),
            200,
            "focusing after landing must not shift the strip"
        );
    }
    assert_focused!(harness.world(), 1);
}

/// With `auto_center = true` and Reduce Motion (`animation_speed` unset), a
/// window-landing swipe settles immediately to the centered destination column.
#[test]
fn window_landing_with_auto_center_settles_instantly_without_animation() {
    let centered_x = (TEST_DISPLAY_WIDTH - 700) / 2;
    let config = Config::try_from(
        "[options]\nauto_center = true\n[swipe.gesture]\nfingers_count = 3\nwindow_landing = true\nhaptics = false\n",
    )
    .unwrap();
    let mut harness = harness_with_config(&[700, 700, 700], config);
    harness.mock_state.set_cursor_position(IVec2::new(1000, 5));
    assert_eq!(window_x(harness.world(), 0), centered_x);

    drag(&mut harness, 0.03, 3);
    harness.advance(Duration::from_millis(120));

    assert!(!is_scrolling(harness.world()), "the settle is instant");
    assert_focused!(harness.world(), 1);
    assert_eq!(window_x(harness.world(), 1), centered_x);
}

/// With `auto_center = "wide"`, a single session containing both a wide 21:9
/// external display and a narrower 16:10 built-in display centers keyboard
/// focus changes (including strip ends) on the wide display while keeping
/// normal reveal behavior (and flush strip ends) on the narrower display.
/// Manual `Operation::Center` still centers on the narrower display.
#[test]
fn wide_auto_center_centers_on_wide_display_and_reveals_on_narrow_display() {
    const NARROW_DISPLAY: u32 = TEST_DISPLAY_ID;
    const NARROW_SPACE: WorkspaceId = TEST_WORKSPACE_ID;
    const WIDE_DISPLAY: u32 = 2;
    const WIDE_SPACE: WorkspaceId = 200;

    let narrow_bounds = IRect::new(0, 0, 2048, 1332);
    let wide_bounds = IRect::new(2048, 0, 2048 + 3440, 1440);
    let config = Config::try_from("[options]\nauto_center = \"wide\"\n").unwrap();

    let mut harness = TestHarness::new().with_config(config);
    harness.mock_state.remove_display(TEST_DISPLAY_ID);
    harness
        .mock_state
        .add_display(NARROW_DISPLAY, narrow_bounds, vec![NARROW_SPACE]);
    harness
        .mock_state
        .add_display(WIDE_DISPLAY, wide_bounds, vec![WIDE_SPACE]);
    harness.mock_state.activate_display(WIDE_DISPLAY);
    harness.mock_state.set_spaces_follow_frames(true);

    let spawn_on =
        |harness: &TestHarness, space: WorkspaceId, ids: &[WinID], bounds: IRect, width: i32| {
            for (idx, &id) in ids.iter().enumerate() {
                let x = bounds.min.x + i32::try_from(idx).unwrap() * width;
                let frame = IRect::new(
                    x,
                    bounds.min.y + TEST_MENUBAR_HEIGHT,
                    x + width,
                    bounds.max.y,
                );
                harness
                    .mock_state
                    .spawn_window(TEST_PROCESS_ID, space, id, frame);
            }
        };
    spawn_on(&harness, NARROW_SPACE, &[10, 11, 12], narrow_bounds, 900);
    spawn_on(&harness, WIDE_SPACE, &[20, 21, 22], wide_bounds, 1200);
    harness.advance(SETTLE);

    // Wide display: first, middle, and last columns all center on wide_bounds.
    let wide_centered_x = wide_bounds.center().x - 1200 / 2;
    harness.mock_state.focus_window(20);
    harness.mock_state.os_activate_display(WIDE_DISPLAY);
    harness.advance(SETTLE);
    assert_focused!(harness.world(), 20);
    assert_eq!(
        window_x(harness.world(), 20),
        wide_centered_x,
        "first column centers on wide display"
    );

    send(&mut harness, focus(Direction::East));
    harness.advance(SETTLE);
    assert_focused!(harness.world(), 21);
    assert_eq!(
        window_x(harness.world(), 21),
        wide_centered_x,
        "middle column centers on wide display"
    );

    send(&mut harness, focus(Direction::East));
    harness.advance(SETTLE);
    assert_focused!(harness.world(), 22);
    assert_eq!(
        window_x(harness.world(), 22),
        wide_centered_x,
        "last column centers on wide display"
    );

    // Narrow 16:10 display: normal reveal keeps strip ends flush with display edges.
    harness.mock_state.focus_window(10);
    harness.mock_state.os_activate_display(NARROW_DISPLAY);
    harness.advance(SETTLE);
    assert_focused!(harness.world(), 10);
    assert_eq!(
        window_x(harness.world(), 10),
        0,
        "first column stays flush at left edge on narrow display"
    );

    send(&mut harness, focus(Direction::East));
    harness.advance(SETTLE);
    assert_focused!(harness.world(), 11);
    assert_eq!(
        window_x(harness.world(), 11),
        900,
        "fully visible middle column stays in place on narrow display"
    );

    send(&mut harness, focus(Direction::East));
    harness.advance(SETTLE);
    assert_focused!(harness.world(), 12);
    assert_eq!(
        window_x(harness.world(), 12),
        narrow_bounds.width() - 900,
        "last column lands flush with right edge on narrow display"
    );

    // Manual Centre column still centers on the narrow display.
    send(&mut harness, window_command(Operation::Center));
    harness.advance(SETTLE);
    assert_eq!(
        window_x(harness.world(), 12),
        narrow_bounds.center().x - 900 / 2,
        "manual Centre column works on narrow display in wide mode"
    );
}

/// Cross-display keyboard focus (`Operation::FocusDisplay`) inserts
/// `FocusedMarker` on the destination window before `ActiveDisplayMarker` moves
/// to the destination display. `autocenter_window_on_focus` must evaluate
/// `auto_center_for` against the focused window's own display so switching from
/// a wide display to a narrow display never yanks the narrow window toward the
/// wide display's center, and switching from narrow to wide still centers.
#[test]
fn wide_auto_center_cross_display_focus_uses_target_display_bounds() {
    const NARROW_DISPLAY: u32 = TEST_DISPLAY_ID;
    const NARROW_SPACE: WorkspaceId = TEST_WORKSPACE_ID;
    const WIDE_DISPLAY: u32 = 2;
    const WIDE_SPACE: WorkspaceId = 200;

    let narrow_bounds = IRect::new(0, 0, 2048, 1332);
    let wide_bounds = IRect::new(2048, 0, 2048 + 3440, 1440);
    let config =
        Config::try_from("[options]\nanimation_speed = 14\nauto_center = \"wide\"\n").unwrap();

    let mut harness = TestHarness::new().with_config(config);
    harness.mock_state.remove_display(TEST_DISPLAY_ID);
    harness
        .mock_state
        .add_display(NARROW_DISPLAY, narrow_bounds, vec![NARROW_SPACE]);
    harness
        .mock_state
        .add_display(WIDE_DISPLAY, wide_bounds, vec![WIDE_SPACE]);
    harness.mock_state.activate_display(WIDE_DISPLAY);
    harness.mock_state.set_spaces_follow_frames(true);

    for (space, bounds, width, ids) in [
        (NARROW_SPACE, narrow_bounds, 900, &[10, 11][..]),
        (WIDE_SPACE, wide_bounds, 1200, &[20, 21][..]),
    ] {
        for (idx, &id) in ids.iter().enumerate() {
            let x = bounds.min.x + i32::try_from(idx).unwrap() * width;
            let frame = IRect::new(
                x,
                bounds.min.y + TEST_MENUBAR_HEIGHT,
                x + width,
                bounds.max.y,
            );
            harness
                .mock_state
                .spawn_window(TEST_PROCESS_ID, space, id, frame);
        }
    }
    harness.advance(SETTLE);

    // Establish window 10 as the narrow display's remembered focus, then start
    // focused on the wide display (window 20 centered).
    let wide_centered_x = wide_bounds.center().x - 1200 / 2;
    harness.mock_state.focus_window(10);
    harness.mock_state.os_activate_display(NARROW_DISPLAY);
    harness.advance(SETTLE);
    assert_focused!(harness.world(), 10);
    assert_eq!(window_x(harness.world(), 10), 0);

    harness.mock_state.focus_window(20);
    harness.mock_state.os_activate_display(WIDE_DISPLAY);
    harness.advance(SETTLE);
    assert_focused!(harness.world(), 20);
    assert_eq!(window_x(harness.world(), 20), wide_centered_x);
    assert_eq!(window_x(harness.world(), 10), 0);

    // Focus west onto the narrow display via keyboard command.
    send(
        &mut harness,
        window_command(Operation::FocusDisplay(Direction::West)),
    );
    harness.advance(ONE_FRAME);
    assert_eq!(
        window_x(harness.world(), 10),
        0,
        "narrow window must not jump toward wide display center on focus-display transition"
    );
    harness.advance(SETTLE);
    assert_focused!(harness.world(), 10);
    assert_eq!(
        window_x(harness.world(), 10),
        0,
        "narrow window stays flush at left edge after focusing from wide display"
    );

    // Complete macOS display activation on the narrow display, then focus east
    // back onto the wide display while ActiveDisplayMarker is still narrow.
    harness.mock_state.os_activate_display(NARROW_DISPLAY);
    harness.advance(ONE_FRAME);
    send(
        &mut harness,
        window_command(Operation::FocusDisplay(Direction::East)),
    );
    harness.advance(SETTLE);
    assert_focused!(harness.world(), 20);
    assert_eq!(
        window_x(harness.world(), 20),
        wide_centered_x,
        "wide window remains centered after focusing from narrow display"
    );
}

/// With `auto_center = "wide"`, an oversized column wider than a wide display's
/// viewport stays clamped so it covers the entire viewport without leaving an
/// empty gap on either side.
#[test]
fn wide_auto_center_clamps_oversized_column_to_cover_viewport() {
    let wide_bounds = IRect::new(0, 0, 3440, 1440);
    let config = Config::try_from("[options]\nauto_center = \"wide\"\n").unwrap();
    let mut harness = TestHarness::new().with_config(config);
    harness.mock_state.remove_display(TEST_DISPLAY_ID);
    harness
        .mock_state
        .add_display(TEST_DISPLAY_ID, wide_bounds, vec![TEST_WORKSPACE_ID]);
    harness.mock_state.activate_display(TEST_DISPLAY_ID);

    for (id, width) in [(0, 1000), (1, 4000), (2, 1000)] {
        harness = harness.with_window(id, move |window| {
            window.frame = IRect::new(0, TEST_MENUBAR_HEIGHT, width, wide_bounds.max.y);
            window.minimum_size = Some(IVec2::new(width, 200));
        });
    }
    harness.run(vec![
        Event::MenuOpened { window_id: 0 },
        focus(Direction::First),
    ]);
    send(&mut harness, focus(Direction::East));
    harness.advance(SETTLE);

    assert_focused!(harness.world(), 1);
    let x = window_x(harness.world(), 1);
    assert!(x <= 0, "oversized column covers left edge (x={x})");
    assert!(
        x + 4000 >= wide_bounds.width(),
        "oversized column covers right edge (x={x})"
    );
}

fn auto_center_swipe_harness(
    bounds: IRect,
    auto_center: &str,
    window_landing: bool,
) -> TestHarness {
    let config = Config::try_from(
        format!(
            "[options]\nanimation_speed = 14\nauto_center = {auto_center}\n[swipe.gesture]\nfingers_count = 3\nwindow_landing = {window_landing}\nhaptics = false\n"
        )
        .as_str(),
    )
    .unwrap();
    let mut harness = TestHarness::new().with_config(config);
    harness.mock_state.remove_display(TEST_DISPLAY_ID);
    harness
        .mock_state
        .add_display(TEST_DISPLAY_ID, bounds, vec![TEST_WORKSPACE_ID]);
    harness.mock_state.activate_display(TEST_DISPLAY_ID);
    for id in 0..3 {
        harness = harness.with_window(id, move |window| {
            window.frame = IRect::new(0, TEST_MENUBAR_HEIGHT, 1200, bounds.max.y);
        });
    }
    harness.run(vec![
        Event::MenuOpened { window_id: 0 },
        focus(Direction::First),
    ]);
    harness.mock_state.set_cursor_position(IVec2::new(1000, 5));
    harness
}

/// With `auto_center = "wide"`, window-landing and continuous swipes follow
/// auto-center on a wide display (21:9) and normal reveal on a narrow display
/// (16:10).
#[test]
fn wide_auto_center_applies_to_swipes_per_display() {
    let wide_bounds = IRect::new(0, 0, 3440, 1440);
    let narrow_bounds = IRect::new(0, 0, 2048, 1332);
    let wide_centered_x = (wide_bounds.width() - 1200) / 2;

    // Wide display + window_landing = true: steps one column and centers it.
    let mut harness = auto_center_swipe_harness(wide_bounds, "\"wide\"", true);
    assert_eq!(window_x(harness.world(), 0), wide_centered_x);
    drag(&mut harness, 0.08, 3);
    harness.advance(SETTLE);
    assert!(!is_scrolling(harness.world()));
    assert_focused!(harness.world(), 1);
    assert_eq!(window_x(harness.world(), 1), wide_centered_x);

    // Narrow 16:10 display + window_landing = true: steps one column with edge-flush reveal.
    let mut harness = auto_center_swipe_harness(narrow_bounds, "\"wide\"", true);
    assert_eq!(window_x(harness.world(), 0), 0);
    drag(&mut harness, 0.08, 3);
    harness.advance(SETTLE);
    assert!(!is_scrolling(harness.world()));
    assert_focused!(harness.world(), 1);
    assert_eq!(
        window_x(harness.world(), 1),
        narrow_bounds.width() - 1200,
        "narrow display reveals column flush with right edge instead of centering"
    );

    // Narrow 16:10 display + continuous swipe: settles on column 1 flush with the right edge (not centered).
    let mut harness = auto_center_swipe_harness(narrow_bounds, "\"wide\"", false);
    send(&mut harness, swipe(0.02));
    harness.advance(SETTLE);
    assert!(!is_scrolling(harness.world()));
    assert_focused!(harness.world(), 1);
    assert_eq!(window_x(harness.world(), 1), narrow_bounds.width() - 1200);

    // Wide 21:9 display + continuous swipe: matches `auto_center = true` exactly (magnetic snap toward center).
    let mut wide_harness = auto_center_swipe_harness(wide_bounds, "\"wide\"", false);
    let mut always_harness = auto_center_swipe_harness(wide_bounds, "true", false);
    assert_eq!(window_x(wide_harness.world(), 0), wide_centered_x);
    drag(&mut wide_harness, 0.08, 3);
    wide_harness.advance(SETTLE);
    drag(&mut always_harness, 0.08, 3);
    always_harness.advance(SETTLE);
    assert_eq!(
        window_x(wide_harness.world(), 1),
        window_x(always_harness.world(), 1),
        "wide continuous swipe must match auto_center = true"
    );
}

/// A fourth finger that joins a swipe takes it back: the strip goes back to
/// where it was and focus stays, whether the strip lands on windows, glides,
/// or centers them. This also holds for fingers that the trackpad had just
/// lost, so the swipe had already ended for the engine.
#[test]
fn a_cancelled_swipe_goes_back_to_where_it_began() {
    for (options, gesture) in [
        ("auto_center = false", "window_landing = true"),
        ("auto_center = false", "window_landing = false"),
        ("auto_center = true", "window_landing = true"),
        ("auto_center = true", "window_landing = false"),
    ] {
        for animation in ["animation_speed = 14.0", ""] {
            for lifted_for in [None, Some(0), Some(20), Some(80), Some(2_000)] {
                let label = format!("{options}, {gesture}, {animation}, lifted {lifted_for:?} ms");
                let config = Config::try_from(
                    format!(
                        "[options]\n{options}\n{animation}\n[swipe.gesture]\nfingers_count = 3\n{gesture}\nhaptics = false\n[bindings]\n"
                    )
                    .as_str(),
                )
                .expect("valid config");
                let mut harness = harness_with_config(&[700, 700, 700, 700], config);
                harness.run(vec![focus(Direction::Nth(1))]);
                harness.advance(SETTLE);
                assert_focused!(harness.world(), 1);
                let before = window_x(harness.world(), 1);

                send(&mut harness, Event::TouchpadDown);
                move_fingers(&mut harness, 0.06, 3);
                assert_ne!(window_x(harness.world(), 1), before, "{label}: it moved");
                if let Some(ms) = lifted_for {
                    send(&mut harness, Event::TouchpadUp);
                    if ms > 0 {
                        harness.advance(Duration::from_millis(ms));
                    }
                }
                send(&mut harness, Event::SwipeCancel);
                harness.advance(SETTLE);

                assert!(!is_scrolling(harness.world()), "{label}: it ends");
                assert_eq!(window_x(harness.world(), 1), before, "{label}");
                assert_focused!(harness.world(), 1);
            }
        }
    }
}

/// The strip lands under fingers that hold still, and then they go on. That is
/// still one swipe, so taking it back undoes both parts.
#[test]
fn a_cancelled_swipe_goes_back_past_a_landing_under_resting_fingers() {
    for window_landing in [false, true] {
        for speed in ["", "animation_speed = 14.0"] {
            let label = format!("window_landing {window_landing}, {speed}");
            let config = Config::try_from(
                format!("[options]\n{speed}\n[swipe.gesture]\nfingers_count = 3\nwindow_landing = {window_landing}\nhaptics = false\n[bindings]\n")
                    .as_str(),
            )
            .expect("valid config");
            let mut harness = harness_with_config(&[700, 700, 700, 700], config);
            harness.run(vec![focus(Direction::Nth(1))]);
            harness.advance(SETTLE);
            let before = window_x(harness.world(), 1);

            send(&mut harness, Event::TouchpadDown);
            move_fingers(&mut harness, 0.06, 3);
            harness.advance(SETTLE);
            assert!(!is_scrolling(harness.world()), "{label}: it landed");
            assert_ne!(window_x(harness.world(), 1), before, "{label}: it moved");
            move_fingers(&mut harness, 0.06, 2);
            send(&mut harness, Event::SwipeCancel);
            harness.advance(SETTLE);

            assert_eq!(window_x(harness.world(), 1), before, "{label}");
            assert_focused!(harness.world(), 1);
        }
    }
}

/// A cancelled swipe that caught the settle of an earlier one goes on to where
/// that earlier swipe was headed, and focuses its window.
#[test]
fn a_cancelled_swipe_keeps_the_swipe_before_it() {
    for in_one_batch in [false, true] {
        let mut harness = window_landing_harness(false);
        drag(&mut harness, 0.03, 3);
        harness.advance(ONE_FRAME * 4);
        assert!(is_scrolling(harness.world()), "the first settle still runs");
        if in_one_batch {
            // A slow frame can hold the whole false start.
            for event in [Event::TouchpadDown, swipe(0.03), Event::SwipeCancel] {
                harness.world().write_message::<Event>(event);
            }
        } else {
            send(&mut harness, Event::TouchpadDown);
            move_fingers(&mut harness, 0.03, 3);
            send(&mut harness, Event::SwipeCancel);
        }
        harness.advance(SETTLE);

        assert!(!is_scrolling(harness.world()));
        assert_focused!(harness.world(), 1);
    }
}

fn focused_id(harness: &mut TestHarness) -> WinID {
    harness
        .world()
        .query_filtered::<&Window, With<crate::ecs::FocusedMarker>>()
        .single(harness.world())
        .expect("a focused window")
        .id()
}

/// Runs frames of 8 ms, finer than those of [`TestHarness::advance`].
fn short_frames(harness: &mut TestHarness, ms: u64) {
    use bevy::time::TimeUpdateStrategy;

    let usual = harness.world().remove_resource::<TimeUpdateStrategy>();
    let step = TimeUpdateStrategy::ManualDuration(Duration::from_millis(8));
    harness.world().insert_resource(step);
    // In frames of its own length, which leaves the step as it is.
    for _ in 0..ms / 8 {
        harness.advance(Duration::from_millis(1));
    }
    if let Some(usual) = usual {
        harness.world().insert_resource(usual);
    }
}

/// The first swipe lands on the second window. What a second swipe did is
/// taken back, whenever that one began and however its events reach a frame.
#[test]
fn a_cancelled_swipe_never_undoes_the_swipe_before_it() {
    let cancelled = [Event::TouchpadDown, swipe(0.03), Event::SwipeCancel];
    let flickered = [
        Event::TouchpadDown,
        swipe(0.03),
        Event::TouchpadUp,
        Event::SwipeCancel,
    ];
    let twice = [
        Event::TouchpadDown,
        swipe(0.03),
        Event::SwipeCancel,
        Event::SwipeCancel,
    ];
    let late_lift = [
        Event::TouchpadLost,
        Event::TouchpadDown,
        swipe(0.03),
        Event::SwipeCancel,
    ];
    for auto_center in [false, true] {
        for window_landing in [true, false] {
            for (what, lifts, events) in [
                ("cancelled", true, cancelled.as_slice()),
                ("flickered", true, flickered.as_slice()),
                ("twice", true, twice.as_slice()),
                ("late lift", false, late_lift.as_slice()),
            ] {
                for wait in [48, if lifts { 88 } else { 704 }] {
                    let run = |lifts: bool, events: &[Event], one_batch: bool| {
                        let config = Config::try_from(
                            format!("[options]\nanimation_speed = 14\nauto_center = {auto_center}\n[swipe.gesture]\nfingers_count = 3\nwindow_landing = {window_landing}\nhaptics = false\n")
                                .as_str(),
                        )
                        .expect("valid config");
                        let mut harness = harness_with_config(&[700, 700, 700, 700], config);
                        harness.mock_state.set_cursor_position(IVec2::new(1000, 5));
                        harness.advance(SETTLE);
                        send(&mut harness, Event::TouchpadDown);
                        for _ in 0..4 {
                            short_frames(&mut harness, 8);
                            send(&mut harness, swipe(0.05));
                        }
                        if lifts {
                            send(&mut harness, Event::TouchpadUp);
                        }
                        short_frames(&mut harness, wait);
                        for event in events {
                            send(&mut harness, event.clone());
                            if !one_batch {
                                short_frames(&mut harness, 8);
                            }
                        }
                        harness.advance(SETTLE);
                        assert!(!is_scrolling(harness.world()), "it ends");
                        let focused = focused_id(&mut harness);
                        (window_x(harness.world(), 0), focused)
                    };
                    // The first swipe alone, whose lift macOS reported.
                    let alone = run(true, &[], true);
                    let label = format!(
                        "{what} after {wait} ms, auto_center {auto_center}, landing {window_landing}"
                    );
                    assert_ne!(alone.0, 0, "{label}: the first swipe");
                    for one_batch in [true, false] {
                        let (x, focused) = run(lifts, events, one_batch);
                        // A strip that glides stops a little beside the center.
                        let near = if auto_center && !window_landing {
                            30
                        } else {
                            0
                        };
                        assert!(
                            (x - alone.0).abs() <= near && focused == alone.1,
                            "{label}, one batch {one_batch}: {x} and {focused}, not {alone:?}"
                        );
                    }
                }
            }
        }
    }
}

/// macOS did not report that a swipe lifted. The next one is a swipe of its
/// own, so the two go two columns on.
#[test]
fn a_swipe_after_a_lost_lift_report_stands_alone() {
    for one_batch in [false, true] {
        let mut harness = window_landing_harness(false);
        send(&mut harness, Event::TouchpadDown);
        move_fingers(&mut harness, 0.03, 3);
        harness.advance(Duration::from_millis(700));
        for event in [Event::TouchpadLost, Event::TouchpadDown] {
            send(&mut harness, event);
            if !one_batch {
                short_frames(&mut harness, 8);
            }
        }
        move_fingers(&mut harness, 0.03, 3);
        send(&mut harness, Event::TouchpadUp);
        harness.advance(SETTLE);
        assert_focused!(harness.world(), 2);
    }
}

/// A window closes during a swipe that is then taken back. The place from
/// before it is past the end of the shorter strip now, so the strip goes to its
/// end instead.
#[test]
fn a_cancelled_swipe_leaves_no_gap_after_a_window_closed() {
    for animation_speed in [None, Some(14.0)] {
        // At rest without animation, the engine leaves a strip where it is.
        for closes_later in [false, animation_speed.is_some()] {
            let mut harness = harness_with_widths(&[700, 700, 700, 700], animation_speed);
            harness.mock_state.set_cursor_position(IVec2::new(1000, 5));
            let close = |harness: &mut TestHarness| {
                harness.mock_state.os_close_window(3);
                harness.advance(Duration::from_millis(32));
            };
            send(&mut harness, focus(Direction::Last));
            harness.advance(SETTLE);
            send(&mut harness, focus(Direction::Nth(2)));
            harness.advance(SETTLE);
            assert_focused!(harness.world(), 2);
            assert_eq!(window_x(harness.world(), 2), 0);

            send(&mut harness, Event::TouchpadDown);
            move_fingers(&mut harness, -0.03, 3);
            if !closes_later {
                close(&mut harness);
            }
            send(&mut harness, Event::SwipeCancel);
            if closes_later {
                harness.advance(ONE_FRAME);
                close(&mut harness);
            }
            harness.advance(SETTLE);
            assert!(!is_scrolling(harness.world()));
            assert_focused!(harness.world(), 2);
            assert_eq!(
                window_x(harness.world(), 2),
                TEST_DISPLAY_WIDTH - 700,
                "{animation_speed:?}, closes later {closes_later}"
            );
        }
    }
}

/// Paging counts the distance of a cancelled swipe toward no page.
#[test]
fn a_cancelled_swipe_turns_no_page() {
    let config = Config::try_from(
        "[options]\nanimation_speed = 14.0\n[swipe.gesture]\nfingers_count = 3\npaging = true\npage_distance_cm = 2.0\nhaptics = false\n",
    )
    .expect("valid paging config");
    let mut harness = harness_with_config(&[900, 900, 900], config);
    harness.run(vec![focus(Direction::East)]);
    assert_focused!(harness.world(), 1);
    let page = |distance_cm| Event::Swipe {
        delta: -0.04,
        fingers: 3,
        distance_cm,
    };
    send(&mut harness, Event::TouchpadDown);
    send(&mut harness, page(-1.5));
    send(&mut harness, Event::SwipeCancel);
    send(&mut harness, page(-1.0));
    harness.advance(SETTLE);
    assert_focused!(harness.world(), 1);
}

/// Outcome 10. The trackpad loses the fingers for up to 40 ms, and the engine
/// hears of what comes next one or two frames later. By then the swipe settles
/// or has landed, and what comes next still belongs to it.
#[test]
fn a_swipe_that_settles_or_landed_still_goes_on_or_back() {
    for animation_speed in ["animation_speed = 14", ""] {
        for heard_after in [8, 40, 48, 56, 64, 400] {
            for (what, events, focused) in [
                ("one more", vec![Event::SwipeCancel], 0),
                (
                    "a retouch and then one more",
                    vec![Event::TouchpadRetouch, swipe(0.01), Event::SwipeCancel],
                    0,
                ),
                (
                    "a retouch",
                    vec![Event::TouchpadRetouch, swipe(0.01), Event::TouchpadUp],
                    1,
                ),
                (
                    "a retouch that turns back",
                    vec![
                        Event::TouchpadRetouch,
                        swipe(-0.4),
                        swipe(-0.4),
                        swipe(-0.4),
                        Event::TouchpadUp,
                    ],
                    0,
                ),
            ] {
                for one_batch in [false, true] {
                    let label = format!(
                        "{what} after {heard_after} ms, {animation_speed}, batch {one_batch}"
                    );
                    let config = Config::try_from(
                        format!("[options]\n{animation_speed}\n[swipe.gesture]\nfingers_count = 3\nwindow_landing = true\nhaptics = false\n")
                            .as_str(),
                    )
                    .expect("valid config");
                    let mut harness = harness_with_config(&[700, 700, 700, 700], config);
                    harness.mock_state.set_cursor_position(IVec2::new(1000, 5));
                    send(&mut harness, Event::TouchpadDown);
                    move_fingers(&mut harness, 0.06, 3);
                    // They hold still for a moment before the trackpad loses them.
                    short_frames(&mut harness, 48);
                    send(&mut harness, Event::TouchpadUp);
                    short_frames(&mut harness, heard_after);
                    for event in events.clone() {
                        send(&mut harness, event);
                        if !one_batch {
                            short_frames(&mut harness, 8);
                        }
                    }
                    harness.advance(SETTLE);
                    assert!(!is_scrolling(harness.world()), "{label}: it ends");
                    let x = window_x(harness.world(), focused);
                    let place = if focused == 0 {
                        0
                    } else {
                        TEST_DISPLAY_WIDTH - 700
                    };
                    assert_eq!(x, place, "{label}");
                    assert_focused!(harness.world(), focused);
                }
            }
        }
    }
}

/// Outcome 11. The last window closes during a swipe, a fourth finger takes
/// the swipe back, and macOS shows another Space before the strip is there.
#[test]
fn a_cancelled_swipe_leaves_no_gap_in_a_space_that_macos_left() {
    let other_space = EXT_WORKSPACE_ID + 1;
    for frames_before in [0, 1, 3] {
        let mut harness = two_displays(
            swipe_target_config("pointer", Some(14.0)),
            vec![EXT_WORKSPACE_ID, other_space],
        );
        harness.mock_state.set_cursor_position(POINTER_ON_EXT);
        send(&mut harness, swipe(0.9));
        harness.advance(SETTLE);
        assert_eq!(window_x(harness.world(), 104), EXT_LAST_COLUMN_X);

        send(&mut harness, Event::TouchpadDown);
        move_fingers(&mut harness, -0.03, 3);
        harness.mock_state.os_close_window(104);
        harness.advance(Duration::from_millis(32));
        send(&mut harness, Event::SwipeCancel);
        harness.advance(ONE_FRAME * frames_before);
        harness
            .mock_state
            .activate_workspace(EXT_DISPLAY_ID, other_space, false);
        send(&mut harness, Event::SpaceChanged);
        harness.advance(ONE_FRAME);
        let world = harness.world();
        let strip_x = world
            .query::<(&crate::ecs::layout::LayoutStrip, &crate::ecs::Position)>()
            .iter(world)
            .find_map(|(strip, position)| (strip.id() == EXT_WORKSPACE_ID).then_some(position.x))
            .expect("the swiped strip");
        assert!(!is_scrolling(harness.world()));
        // Window 103 sits 1800 points into its strip, and is the last one now.
        assert_eq!(strip_x + 1800, EXT_LAST_COLUMN_X, "{frames_before} frames");
    }
}

/// Outcome 13. A swipe on one display settles while a swipe on the other one,
/// which moves no strip, is cancelled.
#[test]
fn a_cancelled_swipe_that_moved_no_strip_changes_no_other_display() {
    let vertical = Event::VerticalSwipe {
        delta: 0.05,
        fingers: 3,
    };
    let run = |wait: u64, second: &[Event], one_batch: bool| {
        let config = Config::try_from(
            "[options]\nanimation_speed = 14\n[swipe.gesture]\nfingers_count = 3\nvertical = true\nwindow_landing = true\ntarget = \"pointer\"\nhaptics = false\n[bindings]\n",
        )
        .expect("valid config");
        let mut harness = two_displays(config, vec![EXT_WORKSPACE_ID]);
        harness.mock_state.set_cursor_position(POINTER_ON_EXT);
        while window_x(harness.world(), 104) != EXT_LAST_COLUMN_X {
            send(&mut harness, Event::TouchpadDown);
            send(&mut harness, swipe(0.9));
            send(&mut harness, Event::TouchpadUp);
            harness.advance(SETTLE);
        }
        send(&mut harness, Event::TouchpadDown);
        move_fingers(&mut harness, -0.1, 3);
        send(&mut harness, Event::TouchpadUp);
        short_frames(&mut harness, wait);
        harness.mock_state.set_cursor_position(POINTER_ON_TEST);
        for event in second {
            send(&mut harness, event.clone());
            if !one_batch {
                short_frames(&mut harness, 8);
            }
        }
        harness.advance(SETTLE);
        assert!(!is_scrolling(harness.world()));
        (window_x(harness.world(), 104), focused_id(&mut harness))
    };
    let alone = run(16, &[], true);
    assert_ne!(
        alone,
        (EXT_LAST_COLUMN_X, 104),
        "it lands on another column"
    );
    for one_batch in [false, true] {
        for wait in [16, 80, 160] {
            let second = [Event::TouchpadDown, vertical.clone(), Event::SwipeCancel];
            let both = run(wait, &second, one_batch);
            assert_eq!(both, alone, "{wait} ms, one batch {one_batch}");
        }
    }
}

/// The note of a swipe that landed follows its strip: a column that closes to
/// the left of where the swipe began moves the place that it goes back to.
#[test]
fn a_landed_swipe_goes_back_to_its_window_after_a_column_closed() {
    for animation_speed in ["animation_speed = 14", ""] {
        for closes in [0, 1] {
            let config = Config::try_from(
                format!("[options]\n{animation_speed}\n[swipe.gesture]\nfingers_count = 3\nwindow_landing = true\nhaptics = false\n")
                    .as_str(),
            )
            .expect("valid config");
            let mut harness = harness_with_config(&[700, 700, 700, 700, 700], config);
            harness.mock_state.set_cursor_position(IVec2::new(1000, 5));
            send(&mut harness, focus(Direction::Last));
            harness.advance(SETTLE);
            send(&mut harness, focus(Direction::Nth(2)));
            harness.advance(SETTLE);
            let before = window_x(harness.world(), 2);
            send(&mut harness, Event::TouchpadDown);
            move_fingers(&mut harness, 0.06, 3);
            send(&mut harness, Event::TouchpadUp);
            harness.advance(SETTLE);
            assert_focused!(harness.world(), 3);
            harness.mock_state.os_close_window(closes);
            harness.advance(SETTLE);
            send(&mut harness, Event::SwipeCancel);
            harness.advance(SETTLE);
            assert!(!is_scrolling(harness.world()));
            assert_eq!(window_x(harness.world(), 2), before, "{animation_speed}");
            assert_focused!(harness.world(), 2);
        }
    }
}

/// Outcome 16. After a swipe landed, something else places the strip or its
/// focus while three fingers still rest on the trackpad. Then the hand moves
/// again, and the late cancel undoes nothing of that.
#[test]
fn a_late_cancel_undoes_nothing_that_came_after_the_swipe() {
    type Then = (&'static str, bool, fn(&mut TestHarness));
    let then: [Then; 7] = [
        ("nothing", true, |_| {}),
        ("a keyboard focus", false, |harness| {
            send(harness, focus(Direction::Last));
        }),
        ("a keyboard focus on the same window", false, |harness| {
            let id = focused_id(harness);
            send(harness, focus(Direction::East));
            harness.advance(SETTLE);
            send(harness, focus(Direction::West));
            harness.advance(SETTLE);
            assert_eq!(focused_id(harness), id);
        }),
        ("a center command", false, |harness| {
            send(harness, window_command(Operation::Center));
        }),
        ("a click or an app", false, |harness| {
            harness.mock_state.focus_window(3);
        }),
        ("Mission Control", false, |harness| {
            send(harness, Event::MissionControlShowAllWindows);
            harness.advance(SETTLE);
            send(harness, Event::MissionControlExit);
        }),
        ("the wheel", false, |harness| {
            send(harness, Event::Scroll { delta: 0.4 });
        }),
    ];
    for animation in ["animation_speed = 14.0", ""] {
        for window_landing in [true, false] {
            for (what, goes_back, then) in then {
                let config = Config::try_from(
                    format!("[options]\n{animation}\n[swipe.gesture]\nfingers_count = 3\nwindow_landing = {window_landing}\nhaptics = false\n[bindings]\n")
                        .as_str(),
                )
                .expect("valid config");
                let mut harness = harness_with_config(&[700, 700, 700, 700, 700], config);
                harness.mock_state.set_cursor_position(IVec2::new(1000, 5));
                harness.advance(SETTLE);
                let before = (window_x(harness.world(), 0), focused_id(&mut harness));
                send(&mut harness, Event::TouchpadDown);
                move_fingers(&mut harness, 0.06, 3);
                send(&mut harness, Event::TouchpadUp);
                harness.advance(SETTLE);
                assert_ne!(window_x(harness.world(), 0), before.0, "the swipe lands");
                then(&mut harness);
                harness.advance(SETTLE);
                let expected = if goes_back {
                    before
                } else {
                    (window_x(harness.world(), 0), focused_id(&mut harness))
                };
                send(&mut harness, Event::SwipeCancel);
                harness.advance(SETTLE);
                assert!(!is_scrolling(harness.world()));
                assert_eq!(
                    (window_x(harness.world(), 0), focused_id(&mut harness)),
                    expected,
                    "{what}, {animation}, landing {window_landing}"
                );
            }
        }
    }
}

/// The same once macOS has shown another Space in between.
#[test]
fn a_late_cancel_moves_no_strip_that_macos_hid_since() {
    let other_space = EXT_WORKSPACE_ID + 1;
    let mut harness = two_displays(
        swipe_target_config("pointer", Some(14.0)),
        vec![EXT_WORKSPACE_ID, other_space],
    );
    harness.mock_state.set_cursor_position(POINTER_ON_EXT);
    send(&mut harness, Event::TouchpadDown);
    move_fingers(&mut harness, 0.3, 3);
    send(&mut harness, Event::TouchpadUp);
    harness.advance(SETTLE);
    let landed = window_x(harness.world(), 101);
    assert_ne!(landed, TEST_DISPLAY_WIDTH + 600);
    for space in [other_space, EXT_WORKSPACE_ID] {
        harness
            .mock_state
            .activate_workspace(EXT_DISPLAY_ID, space, false);
        send(&mut harness, Event::SpaceChanged);
        harness.advance(SETTLE);
    }
    send(&mut harness, Event::SwipeCancel);
    harness.advance(SETTLE);
    assert_eq!(window_x(harness.world(), 101), landed);
}

fn landing_config() -> Config {
    Config::try_from(
        "[options]\nanimation_speed = 14\n[swipe.gesture]\nfingers_count = 3\nwindow_landing = true\ntarget = \"pointer\"\nhaptics = false\n[bindings]\n",
    )
    .expect("valid config")
}

/// A swipe on the test display, and before it one on the external display,
/// each toward the next window of its strip. Both strips settle. Returns where
/// the test strip was.
fn two_settles(harness: &mut TestHarness) -> i32 {
    // From here, one column on moves the strip.
    send(harness, focus(Direction::Nth(2)));
    harness.advance(SETTLE);
    let before = window_x(harness.world(), 0);
    for pointer in [POINTER_ON_EXT, POINTER_ON_TEST] {
        harness.mock_state.set_cursor_position(pointer);
        send(harness, Event::TouchpadDown);
        move_fingers(harness, 0.1, 3);
        send(harness, Event::TouchpadUp);
        harness.advance(ONE_FRAME);
    }
    harness.advance(ONE_FRAME * 3);
    assert_focused!(harness.world(), 2);
    before
}

/// Lets the strips in `spaces` land in the next frame.
fn land_now(harness: &mut TestHarness, spaces: &[WorkspaceId]) {
    let world = harness.world();
    let mut landing = 0;
    for (strip, mut scroll) in world
        .query::<(&crate::ecs::layout::LayoutStrip, &mut Scrolling)>()
        .iter_mut(world)
        .filter(|(strip, _)| spaces.contains(&strip.id()))
    {
        let ease = scroll.ease.as_mut();
        ease.unwrap_or_else(|| panic!("strip {} settles", strip.id()))
            .elapsed = 100.0;
        landing += 1;
    }
    assert_eq!(landing, spaces.len());
    harness.advance(ONE_FRAME);
}

/// A strip on another display lands while the latest swipe can still be taken
/// back. That places nothing on the strip of the latest swipe and moves no
/// focus within it, so a late fourth finger still takes that swipe back.
#[test]
fn a_landing_on_another_strip_keeps_the_note_of_the_latest_swipe() {
    let orders: [&[&[WorkspaceId]]; 5] = [
        &[&[EXT_WORKSPACE_ID]],
        &[&[TEST_WORKSPACE_ID]],
        &[&[EXT_WORKSPACE_ID], &[TEST_WORKSPACE_ID]],
        &[&[TEST_WORKSPACE_ID], &[EXT_WORKSPACE_ID]],
        &[&[TEST_WORKSPACE_ID, EXT_WORKSPACE_ID]],
    ];
    for order in orders {
        let mut harness = two_displays(landing_config(), vec![EXT_WORKSPACE_ID]);
        let before = two_settles(&mut harness);
        for spaces in order {
            land_now(&mut harness, spaces);
        }
        // The focus of a landing takes one frame more to settle.
        harness.advance(ONE_FRAME);
        send(&mut harness, Event::SwipeCancel);
        harness.advance(SETTLE);
        assert!(!is_scrolling(harness.world()));
        assert_eq!(window_x(harness.world(), 0), before, "{order:?}");
    }
}

/// What the user does on the strip of the latest swipe drops its note, also
/// when another strip had the focus in between.
#[test]
fn a_late_cancel_undoes_nothing_on_its_strip_after_another_strip_landed() {
    type Then = (&'static str, bool, fn(&mut TestHarness));
    let then: [Then; 6] = [
        ("nothing", true, |_| {}),
        ("a click on the other strip", true, |harness| {
            harness.mock_state.focus_window(101);
        }),
        ("a click on another window of it", false, |harness| {
            harness.mock_state.focus_window(4);
        }),
        ("a click on the window it landed on", false, |harness| {
            harness.mock_state.focus_window(3);
        }),
        ("a new window in it", false, |harness| {
            let frame = IRect::new(0, TEST_MENUBAR_HEIGHT, 400, TEST_DISPLAY_HEIGHT);
            let window =
                harness
                    .mock_state
                    .spawn_window(TEST_PROCESS_ID, TEST_WORKSPACE_ID, 50, frame);
            harness
                .world()
                .trigger(crate::ecs::SpawnWindowTrigger(vec![window]));
            harness.mock_state.focus_window(50);
        }),
        ("a new window that macOS reports late", false, |harness| {
            let frame = IRect::new(0, TEST_MENUBAR_HEIGHT, 400, TEST_DISPLAY_HEIGHT);
            let window =
                harness
                    .mock_state
                    .spawn_window(TEST_PROCESS_ID, TEST_WORKSPACE_ID, 50, frame);
            harness.mock_state.focus_window(50);
            harness.advance(ONE_FRAME * 2);
            harness
                .world()
                .trigger(crate::ecs::SpawnWindowTrigger(vec![window]));
        }),
    ];
    for (what, goes_back, then) in then {
        for other_first in [false, true] {
            let mut harness = two_displays(landing_config(), vec![EXT_WORKSPACE_ID]);
            let before = two_settles(&mut harness);
            let mut order = [TEST_WORKSPACE_ID, EXT_WORKSPACE_ID];
            if other_first {
                order.reverse();
            }
            for space in order {
                land_now(&mut harness, &[space]);
            }
            harness.advance(SETTLE);
            harness.mock_state.focus_window(100);
            harness.mock_state.os_activate_display(EXT_DISPLAY_ID);
            harness.advance(SETTLE);
            assert_focused!(harness.world(), 100);
            then(&mut harness);
            harness.advance(SETTLE);
            let expected = if goes_back {
                before
            } else {
                window_x(harness.world(), 0)
            };
            let focused = focused_id(&mut harness);
            send(&mut harness, Event::SwipeCancel);
            harness.advance(SETTLE);
            assert!(!is_scrolling(harness.world()));
            let label = format!("{what}, other first {other_first}");
            assert_eq!(window_x(harness.world(), 0), expected, "{label}");
            if !goes_back {
                assert_eq!(focused_id(&mut harness), focused, "{label}");
            }
        }
    }
}
