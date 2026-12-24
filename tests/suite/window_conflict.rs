//! External window-conflict circuit breaker integration tests.

use std::time::Duration;

use bevy::app::AppExit;
use bevy::ecs::system::RunSystemOnce as _;
use bevy::math::IRect;

use crate::commands::{Command, Direction, Operation};
use crate::ecs::conflict::WindowConflictGuard;
use crate::events::Event;
use crate::manager::WINDOW_CONFLICT_EXIT_CODE;

use super::*;

#[test]
fn external_window_manager_fighting_two_windows_trips_conflict_exit() {
    let mut harness = TestHarness::new().with_windows(2).with_focused_window(0);
    harness.advance(Duration::from_millis(200));

    // Trigger a layout write so both windows have recorded engine writes.
    harness.run(vec![Event::Command {
        command: Command::Window(Operation::Focus(Direction::East)),
    }]);
    harness.advance(Duration::from_millis(100));

    let slot_0 = window_frame(harness.world(), 0);
    let slot_1 = window_frame(harness.world(), 1);
    let foreign_0 = IRect::new(
        slot_0.min.x + 120,
        slot_0.min.y,
        slot_0.max.x + 120,
        slot_0.max.y,
    );
    let foreign_1 = IRect::new(
        slot_1.min.x + 120,
        slot_1.min.y,
        slot_1.max.x + 120,
        slot_1.max.y,
    );

    // Simulate a competing WM repeatedly displacing both windows after Miri writes them back.
    for _ in 0..4 {
        harness
            .mock_state
            .update_window(0, |window| window.frame = foreign_0);
        harness
            .mock_state
            .update_window(1, |window| window.frame = foreign_1);
        harness.run(vec![
            Event::WindowMoved { window_id: 0 },
            Event::WindowMoved { window_id: 1 },
        ]);
        harness.advance(Duration::from_millis(60));
        if harness
            .world()
            .resource::<WindowConflictGuard>()
            .is_tripped()
        {
            break;
        }
    }

    assert!(
        harness
            .world()
            .resource::<WindowConflictGuard>()
            .is_tripped(),
        "repeated multi-window reversals must trip WindowConflictGuard"
    );
}

#[test]
fn single_window_snap_does_not_trip_conflict_exit() {
    let mut harness = TestHarness::new().with_windows(2).with_focused_window(0);
    harness.advance(Duration::from_millis(200));
    harness.run(vec![Event::Command {
        command: Command::Window(Operation::Focus(Direction::East)),
    }]);
    harness.advance(Duration::from_millis(100));

    // One-off move on a single window (e.g. snapping app shortcut) must not stop Miri.
    let slot_0 = window_frame(harness.world(), 0);
    harness.mock_state.update_window(0, |window| {
        window.frame = IRect::new(
            slot_0.min.x + 200,
            slot_0.min.y,
            slot_0.max.x + 200,
            slot_0.max.y,
        );
    });
    harness.run(vec![Event::WindowMoved { window_id: 0 }]);
    harness.advance(Duration::from_millis(100));

    assert!(
        !harness
            .world()
            .resource::<WindowConflictGuard>()
            .is_tripped(),
        "a single external move must not trip WindowConflictGuard"
    );
}

#[test]
fn display_change_grace_suppresses_conflict_exit() {
    let mut harness = TestHarness::new().with_windows(3).with_focused_window(0);
    harness.advance(Duration::from_millis(200));
    harness.run(vec![Event::Command {
        command: Command::Window(Operation::Focus(Direction::East)),
    }]);
    harness.advance(Duration::from_millis(100));

    // A Space change arms the transition grace window, so simultaneous window
    // relocations by macOS do not trip the conflict guard.
    harness.run(vec![Event::SpaceChanged]);
    for id in 0..3 {
        let slot = window_frame(harness.world(), id);
        harness.mock_state.update_window(id, |window| {
            window.frame = IRect::new(slot.min.x + 250, slot.min.y, slot.max.x + 250, slot.max.y);
        });
    }
    harness.run(vec![
        Event::WindowMoved { window_id: 0 },
        Event::WindowMoved { window_id: 1 },
        Event::WindowMoved { window_id: 2 },
    ]);
    harness.advance(Duration::from_millis(100));

    assert!(
        !harness
            .world()
            .resource::<WindowConflictGuard>()
            .is_tripped(),
        "Space/display transitions must suppress WindowConflictGuard"
    );
}

#[test]
fn conflict_exit_cleanup_skips_window_repositioning() {
    let mut harness = TestHarness::new().with_windows(2).with_focused_window(0);
    harness.advance(Duration::from_millis(200));

    // Place window 1 where a competing WM moved it (even partially off-screen).
    let competing_frame = IRect::new(TEST_DISPLAY_WIDTH - 10, 40, TEST_DISPLAY_WIDTH + 490, 740);
    harness
        .mock_state
        .update_window(1, |window| window.frame = competing_frame);

    let world = harness.world();
    world.write_message(AppExit::from_code(WINDOW_CONFLICT_EXIT_CODE));
    world
        .run_system_once(crate::ecs::systems::cleanup_on_exit)
        .expect("running cleanup_on_exit");

    let mut after = None;
    harness
        .mock_state
        .update_window(1, |window| after = Some(window.frame));
    assert_eq!(
        after,
        Some(competing_frame),
        "conflict exit cleanup must leave window positions untouched"
    );
}

#[test]
fn external_move_and_resize_fight_also_trips_conflict_exit() {
    let mut harness = TestHarness::new().with_windows(2).with_focused_window(0);
    harness.advance(Duration::from_millis(200));
    harness.run(vec![Event::Command {
        command: Command::Window(Operation::Focus(Direction::East)),
    }]);
    harness.advance(Duration::from_millis(100));

    let slot_0 = window_frame(harness.world(), 0);
    let slot_1 = window_frame(harness.world(), 1);
    let foreign_0 = IRect::new(
        slot_0.min.x + 150,
        slot_0.min.y,
        slot_0.min.x + 150 + 420,
        slot_0.max.y,
    );
    let foreign_1 = IRect::new(
        slot_1.min.x - 150,
        slot_1.min.y,
        slot_1.min.x - 150 + 420,
        slot_1.max.y,
    );

    for _ in 0..4 {
        harness
            .mock_state
            .update_window(0, |window| window.frame = foreign_0);
        harness
            .mock_state
            .update_window(1, |window| window.frame = foreign_1);
        harness.run(vec![
            Event::WindowMoved { window_id: 0 },
            Event::WindowResized { window_id: 0 },
            Event::WindowMoved { window_id: 1 },
            Event::WindowResized { window_id: 1 },
        ]);
        harness.advance(Duration::from_millis(250));
        if harness
            .world()
            .resource::<WindowConflictGuard>()
            .is_tripped()
        {
            break;
        }
    }

    assert!(
        harness
            .world()
            .resource::<WindowConflictGuard>()
            .is_tripped(),
        "move+resize tug-of-war across two windows must trip WindowConflictGuard"
    );
}

#[test]
fn single_window_move_only_burst_yields_without_stopping_engine() {
    let mut harness = TestHarness::new().with_windows(1).with_focused_window(0);
    harness.advance(Duration::from_millis(200));

    let slot = window_frame(harness.world(), 0);
    let foreign = IRect::new(slot.min.x + 120, slot.min.y, slot.max.x + 120, slot.max.y);

    // Per #489, a single window's same-display move-only burst gets at most
    // `FOREIGN_MOVE_ANSWERS` (3) answers and then yields that window instead of
    // shutting down the whole engine.
    for _ in 0..6 {
        harness
            .mock_state
            .update_window(0, |window| window.frame = foreign);
        harness.run(vec![Event::WindowMoved { window_id: 0 }]);
        harness.advance(Duration::from_millis(60));
    }

    assert!(
        !harness
            .world()
            .resource::<WindowConflictGuard>()
            .is_tripped(),
        "single-window same-display move-only burst must yield per #489 instead of tripping exit 78"
    );
    assert!(harness.app.should_exit().is_none());
}

#[test]
fn verify_position_placement_retries_do_not_trip_conflict_exit() {
    let mut harness = TestHarness::new().with_windows(2).with_focused_window(0);
    harness.advance(Duration::from_millis(200));

    let e0 = find_window_entity(0, harness.world());
    let e1 = find_window_entity(1, harness.world());
    let old_0 = IRect::new(100, 20, 500, 768);
    let old_1 = IRect::new(600, 20, 1000, 768);

    // Simulate two slow apps still reporting their old origins across several
    // VerifyWindowPosition retries without external WindowMoved fights.
    harness
        .world()
        .entity_mut(e0)
        .insert(crate::ecs::VerifyWindowPosition::default());
    harness
        .world()
        .entity_mut(e1)
        .insert(crate::ecs::VerifyWindowPosition::default());
    for _ in 0..3 {
        harness
            .mock_state
            .update_window(0, |window| window.frame = old_0);
        harness
            .mock_state
            .update_window(1, |window| window.frame = old_1);
        harness.advance(Duration::from_millis(40));
    }

    assert!(
        !harness
            .world()
            .resource::<WindowConflictGuard>()
            .is_tripped(),
        "ordinary VerifyWindowPosition retries must not trip WindowConflictGuard"
    );
}

#[test]
fn mixed_success_and_conflict_exit_messages_skip_repositioning() {
    let mut harness = TestHarness::new().with_windows(2).with_focused_window(0);
    harness.advance(Duration::from_millis(200));

    let competing_frame = IRect::new(TEST_DISPLAY_WIDTH - 10, 40, TEST_DISPLAY_WIDTH + 490, 740);
    harness
        .mock_state
        .update_window(1, |window| window.frame = competing_frame);

    let world = harness.world();
    world.write_message(AppExit::Success);
    world.write_message(AppExit::from_code(WINDOW_CONFLICT_EXIT_CODE));
    world
        .run_system_once(crate::ecs::systems::cleanup_on_exit)
        .expect("running cleanup_on_exit");

    let mut after = None;
    harness
        .mock_state
        .update_window(1, |window| after = Some(window.frame));
    assert_eq!(
        after,
        Some(competing_frame),
        "conflict exit must govern cleanup even when an earlier AppExit::Success arrived in the same frame"
    );
}

#[test]
fn repeated_off_display_stranding_trips_conflict_exit() {
    let mut harness = TestHarness::new().with_windows(1).with_focused_window(0);
    harness.advance(Duration::from_millis(200));

    let slot = window_frame(harness.world(), 0);
    let size = slot.size();
    let off_display = IRect::new(-2000, -2000, -2000 + size.x, -2000 + size.y);

    for _ in 0..(crate::ecs::conflict::SINGLE_WINDOW_REVERSALS + 2) {
        harness
            .mock_state
            .update_window(0, |window| window.frame = off_display);
        harness.run(vec![Event::WindowMoved { window_id: 0 }]);
        harness.advance(Duration::from_millis(100));
        if harness
            .world()
            .resource::<WindowConflictGuard>()
            .is_tripped()
        {
            break;
        }
    }

    assert!(
        harness
            .world()
            .resource::<WindowConflictGuard>()
            .is_tripped(),
        "repeated off-display stranding must record verifier writes and trip WindowConflictGuard"
    );
}

/// Lifts each window hanging below its display to where macOS holds it, and
/// reports the move, as the window server does.
fn clamp_hanging_windows(harness: &TestHarness, count: i32, padding: i32) {
    let highest = TEST_DISPLAY_HEIGHT - TEST_BOTTOM_KEEP - padding;
    for id in 0..count {
        let mut origin = None;
        harness
            .mock_state
            .update_window(id, |window| origin = Some(window.frame.min));
        let mut origin = origin.expect("window exists");
        if origin.y > highest {
            origin.y = highest;
            harness.mock_state.os_move_window(id, origin);
        }
    }
}

/// Scrolling back and forth past a display edge shared with another display
/// tucks the same windows again and again. No other app moves them, so the
/// engine keeps running.
#[test]
fn scrolling_back_and_forth_past_a_shared_edge_does_not_trip_conflict_exit() {
    const COUNT: i32 = 5;
    const PADDING: i32 = 4;
    let left = IRect::new(-EXT_DISPLAY_WIDTH, 0, 0, EXT_DISPLAY_HEIGHT);
    let mut harness = TestHarness::new()
        .with_display(EXT_DISPLAY_ID, left, vec![EXT_WORKSPACE_ID])
        .with_windows(COUNT);
    harness.mock_state.queue_writes(TEST_PROCESS_ID);
    for id in 0..COUNT {
        harness.mock_state.update_window(id, |window| {
            window.horizontal_padding = PADDING;
            window.vertical_padding = PADDING;
        });
    }
    harness.run(vec![Event::MenuOpened { window_id: 0 }]);
    harness.advance(Duration::from_secs(3));

    let mut tucks = 0;
    for step in 0..8 {
        let direction = if step % 2 == 0 {
            Direction::Last
        } else {
            Direction::First
        };
        harness.run(vec![Event::Command {
            command: Command::Window(Operation::Focus(direction)),
        }]);
        harness.advance(Duration::from_millis(200));
        assert!(harness.mock_state.flush_writes(Duration::from_secs(5)));
        clamp_hanging_windows(&harness, COUNT, PADDING);
        harness.advance(Duration::from_millis(200));

        let hanging = (0..COUNT)
            .filter(|id| window_frame(harness.world(), *id).min.y > TEST_DISPLAY_HEIGHT / 2)
            .count();
        tucks += hanging;
        assert!(
            !harness
                .world()
                .resource::<WindowConflictGuard>()
                .is_tripped(),
            "step {step}: macOS holding tucked windows up is not another window manager"
        );
    }
    assert!(tucks >= 4, "the scrolls tuck windows: {tucks}");
}
