//! Windows of a hidden desktop stay out of sight, and a window that is not
//! where Miri put it goes there later.

use std::time::Duration;

use bevy::math::IRect;

use crate::ecs::conflict::WindowConflictGuard;
use crate::events::Event;
use crate::manager::{Origin, Size};
use crate::platform::WinID;

use super::virtual_workspaces::{
    all_parked, desktops, focus_window, focused, frames, run, scrolled_desktop,
};
use super::*;

/// How much of a window macOS keeps above the bottom edge of its display.
const BOTTOM_KEEP: i32 = 32;

/// Whether the windows show no more than what macOS makes them show.
fn hidden(harness: &TestHarness, windows: impl IntoIterator<Item = WinID>) -> bool {
    frames(harness, windows).iter().all(|frame| {
        frame.min.y >= TEST_DISPLAY_HEIGHT - BOTTOM_KEEP && frame.min.x >= TEST_DISPLAY_WIDTH - 10
    })
}

fn stopped_by_a_clash(harness: &mut TestHarness) -> bool {
    harness
        .world()
        .resource::<WindowConflictGuard>()
        .is_tripped()
}

/// Five windows on desktop 1, which is scrolled, with desktop 2 in view for so
/// long that the clash guard counts again. Returns the frames of desktop 1.
fn parked() -> (TestHarness, Vec<IRect>) {
    let mut harness = scrolled_desktop();
    harness.mock_state.set_bottom_keep(BOTTOM_KEEP);
    harness.mock_state.set_writes_are_reported(true);
    let before = frames(&harness, 0..5);
    run(&mut harness, "virtual last");
    harness.advance(Duration::from_secs(3));
    assert!(hidden(&harness, 0..5), "{:?}", frames(&harness, 0..5));
    (harness, before)
}

fn assert_back(harness: &mut TestHarness, before: &[IRect]) {
    run(harness, "virtual first");
    assert_eq!(frames(harness, 0..5), before, "every window is back");
    assert_eq!(focused(harness), Some(2));
}

/// macOS holds a parked window a little higher than Miri asked. That is no
/// escape, so nothing writes to it again.
#[test]
fn a_parked_window_that_macos_holds_higher_is_left_alone() {
    let (mut harness, before) = parked();
    assert!(!all_parked(&harness, 0..5), "macOS lifted them");

    let writes = harness.mock_state.position_writes();
    for id in 0..5 {
        harness.run(vec![Event::WindowMoved { window_id: id }]);
    }
    harness.advance(Duration::from_secs(5));
    assert_eq!(harness.mock_state.position_writes(), writes);
    assert!(!stopped_by_a_clash(&mut harness));
    assert_back(&mut harness, &before);
}

/// An app can put its parked window back on screen, also with another size.
/// The window is parked again, and that is no fight with another window
/// manager.
#[test]
fn a_parked_window_that_its_app_shows_is_parked_again() {
    let (mut harness, before) = parked();
    for round in 0..8 {
        for id in [0, 1, 3] {
            harness.mock_state.os_move_window(id, Origin::new(300, 200));
            if id == 1 {
                let width = before[1].width() - 40 * (round % 2);
                let size = Size::new(width, before[1].height());
                harness.mock_state.os_resize_window(id, size);
            }
        }
        harness.advance(Duration::from_millis(300));
        assert!(hidden(&harness, 0..5), "round {round}");
        harness.advance(Duration::from_secs(1));
    }
    assert!(!stopped_by_a_clash(&mut harness));
    assert_eq!(
        desktops(&mut harness),
        [(vec![0, 1, 2, 3, 4], false), (vec![], true)]
    );

    harness.mock_state.os_resize_window(1, before[1].size());
    harness.advance(Duration::from_secs(1));
    assert_back(&mut harness, &before);
}

/// An app that always shows its window again does not get an answer in every
/// frame, and does not stop the engine. Once it gives up, the window hides.
#[test]
fn an_app_that_keeps_showing_its_window_starts_no_endless_fight() {
    let (mut harness, before) = parked();
    let writes = harness.mock_state.position_writes();
    for _ in 0..600 {
        if hidden(&harness, [0]) {
            harness.mock_state.os_move_window(0, Origin::new(300, 200));
        }
        harness.advance(Duration::from_millis(16));
    }
    let writes = harness.mock_state.position_writes() - writes;
    assert!(writes <= 50, "{writes} writes in 10 seconds");
    assert!(!stopped_by_a_clash(&mut harness));

    harness.advance(Duration::from_secs(3));
    assert!(hidden(&harness, 0..5));
    assert_back(&mut harness, &before);
}

/// An app that was too busy to move its window gets the move later, in both
/// directions. A window of the shown desktop goes to its place in the scrolled
/// strip.
#[test]
fn a_window_that_missed_its_move_gets_it_later() {
    let mut harness = scrolled_desktop();
    let before = frames(&harness, 0..5);
    let busy = |harness: &TestHarness, writes| {
        for id in [1, 2] {
            harness
                .mock_state
                .update_window(id, |window| window.dropped_positions = writes);
        }
    };

    busy(&harness, u16::MAX);
    run(&mut harness, "virtual last");
    harness.advance(Duration::from_secs(5));
    assert_eq!(frames(&harness, [1, 2]), before[1..3], "test setup");
    busy(&harness, 0);
    harness.advance(Duration::from_secs(2));
    assert!(hidden(&harness, 0..5), "{:?}", frames(&harness, 0..5));

    busy(&harness, u16::MAX);
    run(&mut harness, "virtual first");
    harness.advance(Duration::from_secs(5));
    assert!(hidden(&harness, [1, 2]), "test setup");
    busy(&harness, 0);
    harness.advance(Duration::from_secs(2));
    assert_eq!(frames(&harness, 0..5), before);
}

/// A display below, as wide as this one, takes both bottom corners.
#[test]
fn windows_above_another_display_park_on_their_own() {
    let below = IRect::new(
        0,
        TEST_DISPLAY_HEIGHT,
        TEST_DISPLAY_WIDTH,
        TEST_DISPLAY_HEIGHT + EXT_DISPLAY_HEIGHT,
    );
    let mut harness = TestHarness::new()
        .with_display(EXT_DISPLAY_ID, below, vec![EXT_WORKSPACE_ID])
        .with_windows(3);
    harness.mock_state.set_spaces_follow_frames(true);
    harness.settle();
    run(&mut harness, "focus first");
    let before = frames(&harness, 0..3);
    run(&mut harness, "virtualadd");
    harness.advance(Duration::from_secs(3));
    assert_eq!(
        desktops(&mut harness),
        [(vec![0, 1, 2], false), (vec![], true)]
    );
    let shown = IRect::new(0, 0, TEST_DISPLAY_WIDTH - 10, below.max.y);
    for frame in frames(&harness, 0..3) {
        assert!(
            shown.intersect(frame).is_empty(),
            "{frame:?} is out of sight"
        );
        assert!(below.intersect(frame).is_empty(), "{frame:?}");
    }
    run(&mut harness, "virtual first");
    assert_eq!(frames(&harness, 0..3), before);
}

/// An app is too busy to move its window back while the last other desktop
/// closes. The window comes back later, as after a switch.
#[test]
fn a_window_that_missed_its_move_comes_back_after_its_desktop_closed() {
    for back in ["virtual first", "virtualclose"] {
        let mut harness = TestHarness::new().with_windows(2);
        harness.settle();
        focus_window(&mut harness, 0);
        harness.mock_state.lag_like_macos(TEST_PROCESS_ID);
        harness.mock_state.set_writes_are_reported(true);
        run(&mut harness, "virtualadd");
        harness
            .mock_state
            .update_window(0, |window| window.dropped_positions = 1);
        run(&mut harness, back);
        harness.advance(Duration::from_secs(5));
        assert_eq!(harness.mock_state.front_window(), Some(0));
        assert!(!hidden(&harness, [0]), "{back}: window 0 stays away");
    }
}

/// A floating window is on every desktop, so one that floats while its desktop
/// is hidden shows.
#[test]
fn a_hidden_window_that_floats_comes_into_view() {
    let mut harness = TestHarness::new().with_windows(2);
    harness.settle();
    focus_window(&mut harness, 0);
    run(&mut harness, "virtualadd");
    run(&mut harness, "float id 1");
    assert_eq!(
        desktops(&mut harness),
        [(vec![0], false), (vec![], true)],
        "test setup"
    );
    harness.advance(Duration::from_secs(4));
    let display = IRect::new(0, 0, TEST_DISPLAY_WIDTH, TEST_DISPLAY_HEIGHT);
    let frame = harness.mock_state.ax_frame(1);
    assert!(
        display.contains(frame.min) && display.contains(frame.max),
        "{frame:?}"
    );
}
