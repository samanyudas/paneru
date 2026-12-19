//! Windows stacked in one column: their heights, and how many one column holds.

use std::time::Duration;

use bevy::prelude::*;

use crate::commands::{Direction, Operation, Side};
use crate::events::Event;
use crate::manager::{Size, Window};
use crate::platform::WinID;

use super::{window_command as command, window_frame as frame, *};

const SETTLE: Duration = Duration::from_secs(2);

/// Stacks windows 1 and 2 under window 0, so one column holds all three.
fn stack_three(harness: &mut TestHarness) {
    harness.run(vec![
        Event::MenuOpened { window_id: 0 },
        command(Operation::Focus(Direction::First)),
        command(Operation::Focus(Direction::East)),
        command(Operation::Stack(Side::West)),
    ]);
    // The two-window stack settles before the third window joins it.
    harness.advance(SETTLE);
    harness.run(vec![
        command(Operation::Focus(Direction::Last)),
        command(Operation::Stack(Side::West)),
    ]);
    harness.advance(SETTLE);
}

/// Each window's frame top to bottom, checking they stay in one column and
/// neither overlap nor leave a gap.
fn column(world: &mut World, ids: &[WinID]) -> Vec<IRect> {
    let frames = ids.iter().map(|id| frame(world, *id)).collect::<Vec<_>>();
    for pair in frames.windows(2) {
        assert_eq!(pair[0].min.x, pair[1].min.x, "one column: {frames:?}");
        assert_eq!(
            pair[0].max.y, pair[1].min.y,
            "no overlap or gap: {frames:?}"
        );
    }
    frames
}

/// A display as tall as a 14 inch laptop's, where an uneven split stays above
/// the minimum window height instead of falling back to an even one.
const TALL: i32 = 1290;
const COLUMN: i32 = TALL - TEST_MENUBAR_HEIGHT;

fn tall_harness() -> TestHarness {
    let harness = TestHarness::new();
    harness
        .mock_state
        .set_display_bounds(TEST_DISPLAY_ID, IRect::new(0, 0, TEST_DISPLAY_WIDTH, TALL));
    harness.with_windows(3)
}

fn heights(frames: &[IRect]) -> Vec<i32> {
    frames.iter().map(IRect::height).collect()
}

fn assert_even(heights: &[i32], total: i32) {
    assert_eq!(heights.iter().sum::<i32>(), total, "{heights:?}");
    assert!(
        heights.iter().max().unwrap() - heights.iter().min().unwrap() <= 1,
        "even split: {heights:?}"
    );
}

/// A window joining a stack gives every window in it an equal share. Keeping
/// the existing heights would leave the first window half the column and the
/// other two a quarter each.
#[test]
fn a_window_joining_a_stack_splits_the_column_evenly() {
    let mut harness = tall_harness();
    stack_three(&mut harness);

    let frames = column(harness.world(), &[0, 1, 2]);
    assert_even(&heights(&frames), COLUMN);
}

/// A window leaving a stack gives the windows that stay an equal share.
#[test]
fn a_window_leaving_a_stack_splits_the_rest_evenly() {
    let mut harness = tall_harness();
    stack_three(&mut harness);
    harness.run(vec![command(Operation::Unstack(Side::East))]);
    harness.advance(SETTLE);

    let frames = column(harness.world(), &[0, 1]);
    assert_even(&heights(&frames), COLUMN);
}

/// An app that applies a size after the write returns, as Chromium apps do,
/// still shows its old height when the engine first reads it back. That
/// height is not a minimum, so the stack splits evenly once the app catches up.
#[test]
fn a_window_that_resizes_late_gets_an_even_share() {
    let mut harness = tall_harness();
    harness.run(vec![
        Event::MenuOpened { window_id: 0 },
        command(Operation::Focus(Direction::First)),
        command(Operation::Focus(Direction::East)),
    ]);
    harness
        .mock_state
        .update_window(1, |window| window.dropped_resizes = u8::MAX);
    harness
        .world()
        .write_message(command(Operation::Stack(Side::West)));
    let dropped = |harness: &TestHarness| {
        let mut dropped = 0;
        harness
            .mock_state
            .update_window(1, |window| dropped = window.late_resizes.len());
        dropped
    };
    for _ in 0..50 {
        if dropped(&harness) > 0 {
            break;
        }
        harness.advance(Duration::from_millis(20));
    }
    assert!(dropped(&harness) > 0, "the stack asks window 1 to shrink");
    // The app catches up after the engine has read the old height back.
    harness.advance(Duration::from_millis(100));
    harness.mock_state.os_apply_late_resizes(1);
    harness.advance(SETTLE);

    let frames = column(harness.world(), &[0, 1]);
    assert_even(&heights(&frames), COLUMN);
}

/// A window that will not shrink to its share keeps the height it accepts,
/// and the windows below it move down instead of being covered.
#[test]
fn a_window_with_a_minimum_height_does_not_overlap_the_next() {
    let mut harness = tall_harness();
    harness.mock_state.update_window(1, |window| {
        window.minimum_size = Some(Size::new(0, 500));
    });
    stack_three(&mut harness);

    let frames = column(harness.world(), &[0, 1, 2]);
    assert_eq!(frames[1].height(), 500, "{frames:?}");
    assert_even(&[frames[0].height(), frames[2].height()], COLUMN - 500);
}

/// The last window gets what is left of the column, so when it is the one
/// with a minimum height, the windows above it must make room.
#[test]
fn a_last_window_with_a_minimum_height_stays_on_screen() {
    let mut harness = tall_harness();
    harness.mock_state.update_window(2, |window| {
        window.minimum_size = Some(Size::new(0, 500));
    });
    stack_three(&mut harness);

    let frames = column(harness.world(), &[0, 1, 2]);
    assert_eq!(frames[2].height(), 500, "{frames:?}");
    assert_eq!(
        frames[2].max.y, TALL,
        "it ends at the display bottom: {frames:?}"
    );
    assert_even(&heights(&frames[..2]), COLUMN - 500);
}

/// Windows with no known minimum shrink below the minimum window height
/// rather than overlap a tall window, as long as their apps accept it.
#[test]
fn windows_shrink_below_the_minimum_window_height_before_a_stack_overlaps() {
    let mut harness = tall_harness();
    set_minimum_height(&harness, 1, 900);
    stack_three(&mut harness);

    let frames = column(harness.world(), &[0, 1, 2]);
    assert_eq!(frames[1].height(), 900, "{frames:?}");
    assert_even(&[frames[0].height(), frames[2].height()], COLUMN - 900);
}

/// A window that refuses the height left for it records its minimum, and the
/// stack overlaps once the minimums and the top bars no longer fit.
#[test]
fn a_stack_overlaps_once_its_real_minimum_heights_do_not_fit() {
    let mut harness = tall_harness();
    set_minimum_height(&harness, 1, 900);
    set_minimum_height(&harness, 2, 400);
    stack_three(&mut harness);

    // 900 + 400 + window 0's 52 point top bar exceed the 1270 point column.
    assert_eq!(
        rows(harness.world(), &[0, 1, 2]),
        vec![(20, COLUMN), (390, 900), (890, 400)]
    );
}

/// A learned minimum is dropped once the window is seen smaller than it, so
/// an app that now accepts less gets an even share at the next split.
#[test]
fn a_minimum_height_is_dropped_when_the_window_is_seen_smaller() {
    let mut harness = tall_harness();
    harness.mock_state.update_window(1, |window| {
        window.minimum_size = Some(Size::new(0, 500));
    });
    stack_three(&mut harness);
    assert_eq!(frame(harness.world(), 1).height(), 500);

    harness
        .mock_state
        .update_window(1, |window| window.minimum_size = None);
    harness
        .mock_state
        .os_resize_window(1, Size::new(TEST_WINDOW_WIDTH, 300));
    harness.advance(SETTLE);
    harness.run(vec![command(Operation::Unstack(Side::East))]);
    harness.advance(SETTLE);
    harness.run(vec![command(Operation::Stack(Side::West))]);
    harness.advance(SETTLE);

    let frames = column(harness.world(), &[0, 1, 2]);
    assert_even(&heights(&frames), COLUMN);
}

/// Closing a stacked window leaves the others an equal share.
#[test]
fn closing_a_stacked_window_splits_the_rest_evenly() {
    let mut harness = tall_harness();
    stack_three(&mut harness);
    harness.mock_state.os_close_window(2);
    harness.advance(SETTLE);

    let frames = column(harness.world(), &[0, 1]);
    assert_even(&heights(&frames), COLUMN);
}

/// Stacking with no column to join changes nothing, so heights the user set
/// stay.
#[test]
fn a_stack_command_that_changes_nothing_keeps_set_heights() {
    let mut harness = tall_harness();
    stack_three(&mut harness);
    harness.run(vec![
        command(Operation::Focus(Direction::North)),
        command(Operation::Focus(Direction::North)),
        command(Operation::ResizeVerticalStep(
            crate::commands::ResizeDirection::Grow,
        )),
    ]);
    harness.advance(SETTLE);
    let before = heights(&column(harness.world(), &[0, 1, 2]));
    assert!(before[0] > before[1], "the resize took effect: {before:?}");

    harness.run(vec![command(Operation::Stack(Side::West))]);
    harness.advance(SETTLE);

    assert_eq!(heights(&column(harness.world(), &[0, 1, 2])), before);
}

/// Minimizing a stacked window leaves the others an equal share, like
/// closing it.
#[test]
fn minimizing_a_stacked_window_splits_the_rest_evenly() {
    let mut harness = tall_harness();
    stack_three(&mut harness);
    harness.mock_state.os_minimize_window(2, true);
    harness.advance(SETTLE);

    let frames = column(harness.world(), &[0, 1]);
    assert_even(&heights(&frames), COLUMN);
}

/// A column 1278 points tall, where one resize step is 64 points.
const STEP_COLUMN: i32 = 1278;

/// Three stacked windows on a display with a 1278 point column. Window 1
/// refuses less than 628 points, so the others start with 325 each.
fn step_stack(minimums: &[(WinID, i32)]) -> TestHarness {
    let harness = TestHarness::new();
    harness.mock_state.set_display_bounds(
        TEST_DISPLAY_ID,
        IRect::new(0, 0, TEST_DISPLAY_WIDTH, STEP_COLUMN + TEST_MENUBAR_HEIGHT),
    );
    let mut harness = harness.with_windows(3);
    set_minimum_height(&harness, 1, 628);
    for (id, height) in minimums {
        set_minimum_height(&harness, *id, *height);
    }
    stack_three(&mut harness);
    assert_eq!(
        heights(&column(harness.world(), &[0, 1, 2])),
        [325, 628, 325]
    );
    harness
}

fn step(direction: crate::commands::ResizeDirection) -> Event {
    command(Operation::ResizeVerticalStep(direction))
}

/// A window that refuses part of a shrink step gives the refused part back
/// to the window that received the step, and the rest of the stack keeps
/// its heights.
#[test]
fn a_refused_shrink_step_returns_the_height_to_its_partner() {
    let mut harness = step_stack(&[(0, 308)]);
    harness.run(vec![
        command(Operation::Focus(Direction::North)),
        command(Operation::Focus(Direction::North)),
        step(crate::commands::ResizeDirection::Shrink),
    ]);
    harness.advance(SETTLE);

    assert_eq!(
        heights(&column(harness.world(), &[0, 1, 2])),
        [308, 645, 325]
    );
}

/// A window that refuses part of a grow step gives the refused part back to
/// the window it took the step from.
#[test]
fn a_refused_grow_step_returns_the_height_to_its_partner() {
    let mut harness = step_stack(&[]);
    harness.mock_state.update_window(2, |window| {
        window.maximum_size = Some(Size::new(TEST_DISPLAY_WIDTH, 350));
    });
    harness.run(vec![step(crate::commands::ResizeDirection::Grow)]);
    harness.advance(SETTLE);

    assert_eq!(
        heights(&column(harness.world(), &[0, 1, 2])),
        [300, 628, 350]
    );
}

/// A window that refuses part of the height a grow step takes from it keeps
/// the refused part, and the growing window gives it up instead of a taller
/// window outside the step.
#[test]
fn a_donor_that_refuses_a_grow_step_takes_the_height_from_the_grower() {
    let harness = TestHarness::new();
    harness.mock_state.set_display_bounds(
        TEST_DISPLAY_ID,
        IRect::new(0, 0, TEST_DISPLAY_WIDTH, STEP_COLUMN + TEST_MENUBAR_HEIGHT),
    );
    let mut harness = harness.with_windows(3);
    set_minimum_height(&harness, 2, 400);
    stack_three(&mut harness);
    harness.run(vec![
        command(Operation::Focus(Direction::North)),
        command(Operation::Focus(Direction::North)),
        step(crate::commands::ResizeDirection::Grow),
        step(crate::commands::ResizeDirection::Grow),
    ]);
    harness.advance(SETTLE);
    assert_eq!(
        heights(&column(harness.world(), &[0, 1, 2])),
        [554, 298, 426]
    );
    harness.run(vec![
        command(Operation::Focus(Direction::South)),
        step(crate::commands::ResizeDirection::Grow),
    ]);
    harness.advance(SETTLE);

    assert_eq!(
        heights(&column(harness.world(), &[0, 1, 2])),
        [554, 324, 400]
    );
}

/// A window whose minimum the engine learned keeps it when it rejoins a
/// stack, and the windows without one share the rest evenly.
#[test]
fn a_learned_minimum_leaves_the_other_windows_an_even_share() {
    let mut harness = step_stack(&[(0, 308)]);
    harness.run(vec![
        command(Operation::Focus(Direction::North)),
        command(Operation::Focus(Direction::North)),
        step(crate::commands::ResizeDirection::Shrink),
    ]);
    harness.advance(SETTLE);
    assert_eq!(frame(harness.world(), 0).height(), 308, "minimum learned");
    harness.run(vec![command(Operation::Unstack(Side::East))]);
    harness.advance(SETTLE);
    harness.run(vec![command(Operation::Stack(Side::West))]);
    harness.advance(SETTLE);

    let order = layout(harness.world()).remove(0);
    let frames = column(harness.world(), &order);
    let height = |id: WinID| frames[order.iter().position(|o| *o == id).unwrap()].height();
    assert_eq!(
        (height(0), height(1), height(2)),
        (325, 628, 325),
        "{order:?}"
    );
}

/// A grow step takes height from the nearest window that has room above its
/// minimum, so a neighbour at its minimum does not stop it.
#[test]
fn a_grow_step_takes_height_past_a_neighbour_at_its_minimum() {
    let mut harness = step_stack(&[]);
    harness.run(vec![step(crate::commands::ResizeDirection::Grow)]);
    harness.advance(SETTLE);
    assert_eq!(
        heights(&column(harness.world(), &[0, 1, 2])),
        [261, 628, 389],
        "the last window grows"
    );

    harness.run(vec![
        command(Operation::Focus(Direction::North)),
        command(Operation::Focus(Direction::North)),
        step(crate::commands::ResizeDirection::Grow),
    ]);
    harness.advance(SETTLE);
    assert_eq!(
        heights(&column(harness.world(), &[0, 1, 2])),
        [325, 628, 325],
        "the first window grows"
    );
}

fn animated_tall_harness() -> TestHarness {
    use crate::config::{Config, MainOptions};

    let config: Config = (
        MainOptions {
            animation_speed: Some(14.0),
            ..Default::default()
        },
        vec![],
    )
        .into();
    let harness = TestHarness::new().with_config(config);
    harness
        .mock_state
        .set_display_bounds(TEST_DISPLAY_ID, IRect::new(0, 0, TEST_DISPLAY_WIDTH, TALL));
    harness.with_windows(3)
}

fn assert_settled(world: &mut World) {
    use crate::ecs::{ResizeMarker, VerifyWindowSize};
    assert!(
        world
            .query_filtered::<(), Or<(With<ResizeMarker>, With<VerifyWindowSize>)>>()
            .iter(world)
            .next()
            .is_none(),
        "every resize has finished"
    );
}

/// Shrinking or equalizing never asks a window for less than its known
/// minimum, so the animation ends instead of fighting the layout.
#[test]
fn shrinking_and_equalizing_below_a_minimum_settle() {
    for operation in [
        Operation::ResizeVerticalStep(crate::commands::ResizeDirection::Shrink),
        Operation::Equalize,
    ] {
        let mut harness = animated_tall_harness();
        harness.mock_state.update_window(0, |window| {
            window.minimum_size = Some(Size::new(0, 700));
        });
        stack_three(&mut harness);
        harness.advance(SETTLE);
        harness.run(vec![
            command(Operation::Focus(Direction::North)),
            command(Operation::Focus(Direction::North)),
            command(operation),
        ]);
        harness.advance(SETTLE);

        let world = harness.world();
        assert_settled(world);
        let frames = column(world, &[0, 1, 2]);
        assert!(frames[0].height() >= 700, "{frames:?}");
        assert_eq!(heights(&frames).iter().sum::<i32>(), COLUMN, "{frames:?}");
    }
}

/// With animation on, a stack holding a window with a known minimum
/// settles: the split already leaves that window its minimum, so no resize
/// keeps fighting the layout.
#[test]
fn an_animated_split_with_a_minimum_height_settles() {
    let mut harness = animated_tall_harness();
    harness.mock_state.update_window(0, |window| {
        window.minimum_size = Some(Size::new(0, 700));
    });
    stack_three(&mut harness);
    harness.advance(SETTLE);

    let world = harness.world();
    assert_settled(world);
    let frames = column(world, &[0, 1, 2]);
    assert_eq!(frames[0].height(), 700, "{frames:?}");
    assert_even(&heights(&frames[1..]), COLUMN - 700);
}

/// Stacks windows 1 to `count - 1` under window 0, one Stack command each.
fn stack_all(harness: &mut TestHarness, count: WinID) {
    harness.run(vec![
        Event::MenuOpened { window_id: 0 },
        command(Operation::Focus(Direction::First)),
    ]);
    for _ in 1..count {
        harness.run(vec![
            command(Operation::Focus(Direction::East)),
            command(Operation::Stack(Side::West)),
        ]);
        harness.advance(SETTLE);
    }
}

/// Each window's top and height.
fn rows(world: &mut World, ids: &[WinID]) -> Vec<(i32, i32)> {
    let frames = ids.iter().map(|id| frame(world, *id)).collect::<Vec<_>>();
    assert!(
        frames.windows(2).all(|pair| pair[0].min.x == pair[1].min.x),
        "one column: {frames:?}"
    );
    frames
        .iter()
        .map(|frame| (frame.min.y, frame.height()))
        .collect()
}

fn set_minimum_height(harness: &TestHarness, id: WinID, height: i32) {
    harness.mock_state.update_window(id, |window| {
        window.minimum_size = Some(Size::new(0, height));
    });
}

fn set_top_bar(harness: &TestHarness, id: WinID, height: i32) {
    harness.mock_state.update_window(id, |window| {
        window.top_bar_height = Some(height);
    });
}

/// More windows than fit at their minimum heights used to drop the whole
/// column from the layout, leaving every window where it was. They overlap
/// instead: the last window ends at the display bottom, and each window above
/// shows its top bar and an even share of the rest.
#[test]
fn a_stack_too_tall_for_its_minimum_heights_overlaps() {
    let mut harness = harness_with("", TALL, 5);
    for id in 0..5 {
        set_minimum_height(&harness, id, 200);
    }
    stack_all(&mut harness, 5);
    assert_eq!(layout(harness.world()), vec![vec![0, 1, 2, 3, 4]]);
    harness.mock_state.set_display_bounds(
        TEST_DISPLAY_ID,
        IRect::new(0, 0, TEST_DISPLAY_WIDTH, TEST_DISPLAY_HEIGHT),
    );
    harness.run(vec![Event::DisplayResized {
        display_id: TEST_DISPLAY_ID,
    }]);
    harness.advance(SETTLE);

    // A 748 point column: 548 above the last window, 208 of it the four
    // fallback top bars and 340 shared, 85 each.
    assert_eq!(
        rows(harness.world(), &[0, 1, 2, 3, 4]),
        vec![(20, 748), (157, 611), (294, 474), (431, 337), (568, 200)]
    );
}

/// Windows whose minimum heights exceed the column overlap, each covering
/// the window above only below that window's measured top bar. No window
/// extends past the display bottom while the top bars fit.
#[test]
fn an_overflowing_stack_overlaps_only_below_each_top_bar() {
    let mut harness = tall_harness();
    for (id, minimum) in [(0, 200), (1, 900), (2, 200)] {
        set_minimum_height(&harness, id, minimum);
    }
    for (id, top_bar) in [(0, 60), (1, 40), (2, 52)] {
        set_top_bar(&harness, id, top_bar);
    }
    stack_three(&mut harness);

    // Window 1 starts high enough to fit its 900 points above the bottom.
    assert_eq!(
        rows(harness.world(), &[0, 1, 2]),
        vec![(20, COLUMN), (390, 900), (1090, 200)]
    );
    for id in 0..3 {
        let mut reads = 0;
        harness
            .mock_state
            .update_window(id, |window| reads = window.top_bar_reads);
        assert_eq!(reads, 1, "window {id}'s top bar is measured once");
    }
}

#[test]
fn a_tall_lower_window_fits_when_the_top_bars_above_it_fit() {
    let mut harness = harness_with("", 1020, 4);
    set_minimum_height(&harness, 2, 850);
    stack_all(&mut harness, 4);

    assert_eq!(layout(harness.world()), vec![vec![0, 1, 2, 3]]);
    assert!(
        frame(harness.world(), 2).max.y <= 1020,
        "the tall window and the two 52-point top bars above it fit: {:?}",
        frame(harness.world(), 2)
    );
}

/// A top bar Accessibility cannot measure keeps 52 points visible. Here the
/// three 52 point top bars and the last window's minimum do not fit, so only
/// that window extends past the display bottom.
#[test]
fn an_unmeasured_top_bar_keeps_52_points() {
    let mut harness = tall_harness();
    for id in 0..3 {
        set_minimum_height(&harness, id, 1200);
    }
    stack_three(&mut harness);

    assert_eq!(
        rows(harness.world(), &[0, 1, 2]),
        vec![(20, COLUMN), (72, 1218), (124, 1200)]
    );
    assert_eq!(frame(harness.world(), 2).max.y, TALL + 34);
}

/// The same windows with 30 point top bars fit above the display bottom, so
/// the stack does not extend past it: every window ends at the bottom.
#[test]
fn a_stack_extends_past_the_bottom_only_when_its_top_bars_do_not_fit() {
    let mut harness = tall_harness();
    for id in 0..3 {
        set_minimum_height(&harness, id, 1200);
        set_top_bar(&harness, id, 30);
    }
    stack_three(&mut harness);

    // 10 points are left above the last window, 5 for each strip.
    assert_eq!(
        rows(harness.world(), &[0, 1, 2]),
        vec![(20, COLUMN), (55, 1235), (90, 1200)]
    );
}

/// In an overlapping stack each lower window is in front of the window above
/// it, so every top bar shows initially. Selecting a window brings it to the
/// front and keeps it there after focus leaves the stack, without moving
/// frames, until another stack member is selected.
#[test]
fn focus_keeps_selected_overlapped_window_in_front_when_focus_leaves() {
    let mut harness = TestHarness::new().with_windows(4);
    for (id, minimum) in [(0, 200), (1, 500), (2, 200)] {
        set_minimum_height(&harness, id, minimum);
    }
    stack_all(&mut harness, 3);
    let stack = [0, 1, 2];
    let frames = stack
        .iter()
        .map(|id| frame(harness.world(), *id))
        .collect::<Vec<_>>();
    assert!(frames[2].min.y < frames[1].max.y, "the stack overlaps");
    assert_eq!(harness.mock_state.window_order(&stack), vec![0, 1, 2]);

    harness.run(vec![command(Operation::Focus(Direction::North))]);
    assert_eq!(harness.mock_state.window_order(&stack), vec![0, 2, 1]);

    harness.run(vec![command(Operation::Focus(Direction::North))]);
    assert_eq!(harness.mock_state.window_order(&stack), vec![1, 2, 0]);

    harness.run(vec![command(Operation::Focus(Direction::East))]);
    crate::assert_focused!(harness.world(), 3);
    assert_eq!(harness.mock_state.window_order(&stack), vec![1, 2, 0]);
    assert_eq!(
        stack
            .iter()
            .map(|id| frame(harness.world(), *id))
            .collect::<Vec<_>>(),
        frames
    );

    // Selecting another member of the stack replaces the retained front window.
    harness.run(vec![command(Operation::Focus(Direction::West))]);
    harness.run(vec![command(Operation::Focus(Direction::South))]);
    assert_eq!(harness.mock_state.window_order(&stack), vec![0, 2, 1]);

    harness.run(vec![command(Operation::Focus(Direction::East))]);
    crate::assert_focused!(harness.world(), 3);
    assert_eq!(harness.mock_state.window_order(&stack), vec![0, 2, 1]);
}

/// `AXRaise` on a window of the frontmost app makes it the app's focused
/// window, so ordering a stack emits focus notifications. They end on the
/// window that already holds focus, so they must not order the stack again,
/// or the stack is raised forever.
#[test]
fn ordering_an_overlapping_stack_settles_when_raising_takes_focus() {
    let mut harness = TestHarness::new().with_windows(4);
    for (id, minimum) in [(0, 200), (1, 500), (2, 200)] {
        set_minimum_height(&harness, id, minimum);
    }
    stack_all(&mut harness, 3);
    let stack = [0, 1, 2];
    harness.mock_state.set_raise_takes_focus(true);

    let before = harness.mock_state.raise_count();
    harness.run(vec![command(Operation::Focus(Direction::North))]);
    let settled = harness.mock_state.raise_count();
    assert!(
        settled - before <= 2 * stack.len(),
        "focusing raises each window a bounded number of times, not {}",
        settled - before
    );
    assert_eq!(harness.mock_state.window_order(&stack), vec![0, 2, 1]);
    assert_eq!(
        harness.mock_state.focused_window_id(TEST_PROCESS_ID),
        Some(1)
    );

    harness.advance(SETTLE);
    assert_eq!(
        harness.mock_state.raise_count(),
        settled,
        "the ordered stack is not raised again"
    );

    // A layout pass that leaves the stack order alone does not raise it.
    let world = harness.world();
    let mut strips = world.query::<&mut crate::ecs::layout::LayoutStrip>();
    for mut strip in strips.iter_mut(world) {
        strip.set_changed();
    }
    harness.advance(SETTLE);
    assert_eq!(harness.mock_state.raise_count(), settled);
}

/// macOS shows a focused window in front a moment after the engine asks.
/// Raising a window of an app in the background puts it just below the
/// frontmost app's windows, and only once that app gets to it. A stack of
/// windows from different apps is ordered once the focused window shows in
/// front, one window at a time, so the window that had focus does not stay over
/// the rest and the raises do not land out of order.
#[test]
fn an_overlapping_stack_of_several_apps_waits_for_the_focused_window() {
    let mut harness = TestHarness::new()
        .with_app(2, "stack.b", "Stack-B", |_| {})
        .with_app(3, "stack.c", "Stack-C", |_| {})
        .with_app(4, "beside", "Beside", |_| {})
        .with_app(5, "windowless", "Windowless", |_| {});
    let state = harness.mock_state.clone();
    let windows = (0..4)
        .map(|id| {
            let frame = IRect::new(0, 0, TEST_WINDOW_WIDTH, TEST_WINDOW_HEIGHT);
            state.spawn_window(id + 1, TEST_WORKSPACE_ID, id, frame)
        })
        .collect();
    harness.existed_at_launch(0..4);
    harness
        .world()
        .trigger(crate::ecs::SpawnWindowTrigger(windows));
    for (id, minimum) in [(0, 200), (1, 500), (2, 200)] {
        set_minimum_height(&harness, id, minimum);
    }
    stack_all(&mut harness, 3);
    let stack = [0, 1, 2];
    assert_eq!(state.window_order(&stack), vec![0, 1, 2]);
    state.lag_like_macos(3);

    harness.run(vec![command(Operation::Focus(Direction::North))]);
    assert_eq!(state.window_order(&stack), vec![0, 2, 1]);

    harness.run(vec![command(Operation::Focus(Direction::North))]);
    assert_eq!(state.window_order(&stack), vec![1, 2, 0]);

    harness.run(vec![command(Operation::Focus(Direction::South))]);
    assert_eq!(state.window_order(&stack), vec![0, 2, 1]);

    harness.run(vec![command(Operation::Focus(Direction::East))]);
    assert_eq!(state.window_order(&stack), vec![0, 2, 1]);

    harness.run(vec![command(Operation::Focus(Direction::West))]);
    crate::assert_focused!(harness.world(), 0);
    assert_eq!(state.window_order(&stack), vec![1, 2, 0]);

    // While an app with no windows is frontmost, a raise goes below the
    // previous app's window, so the stack keeps its order.
    let raises = state.raise_count();
    state.activate_app(5);
    harness.advance(SETTLE);
    assert_eq!(state.window_order(&stack), vec![1, 2, 0]);
    assert_eq!(state.raise_count(), raises);
}

#[test]
fn an_overlapping_stack_interleaves_windows_of_the_frontmost_app() {
    for pids in [
        vec![TEST_PROCESS_ID, 2, TEST_PROCESS_ID],
        vec![TEST_PROCESS_ID, TEST_PROCESS_ID, 2, TEST_PROCESS_ID],
    ] {
        let mut harness = TestHarness::new().with_app(2, "stack.b", "Stack-B", |_| {});
        let state = harness.mock_state.clone();
        state.set_display_bounds(TEST_DISPLAY_ID, IRect::new(0, 0, TEST_DISPLAY_WIDTH, TALL));
        let count = WinID::try_from(pids.len()).unwrap();
        let windows = pids
            .iter()
            .enumerate()
            .map(|(id, pid)| {
                let frame = IRect::new(0, 0, TEST_WINDOW_WIDTH, TEST_WINDOW_HEIGHT);
                state.spawn_window(*pid, TEST_WORKSPACE_ID, WinID::try_from(id).unwrap(), frame)
            })
            .collect();
        harness.existed_at_launch(0..count);
        harness
            .world()
            .trigger(crate::ecs::SpawnWindowTrigger(windows));
        for id in 0..count {
            set_minimum_height(&harness, id, 500);
        }
        stack_all(&mut harness, count);
        let stack = (0..count).collect::<Vec<_>>();
        let frames = stack
            .iter()
            .map(|id| frame(harness.world(), *id))
            .collect::<Vec<_>>();
        assert!(frames.windows(2).all(|pair| {
            pair[0].min.x == pair[1].min.x
                && pair[0].min.y < pair[1].min.y
                && pair[1].min.y < pair[0].max.y
        }));
        state.lag_like_macos(TEST_PROCESS_ID);
        state.set_raise_takes_focus(true);

        for _ in 0..5 {
            let targets = (0..count - 1)
                .rev()
                .map(|id| (id, Direction::North))
                .chain((1..count).map(|id| (id, Direction::South)));
            for (target, direction) in targets {
                harness.run(vec![command(Operation::Focus(direction))]);
                crate::assert_focused!(harness.world(), target);
                let pid = pids[usize::try_from(target).unwrap()];
                assert_eq!(state.focused_window_id(pid), Some(target));
                for app in [TEST_PROCESS_ID, 2] {
                    state.update_app(app, |data| assert_eq!(data.is_frontmost, app == pid));
                }
                let expected = stack
                    .iter()
                    .copied()
                    .filter(|id| *id != target)
                    .chain(std::iter::once(target))
                    .collect::<Vec<_>>();
                assert_eq!(
                    state.window_order(&stack),
                    expected,
                    "top-to-bottom app IDs {pids:?}, focus {target}, order is back to front"
                );
                assert_eq!(
                    stack
                        .iter()
                        .map(|id| frame(harness.world(), *id))
                        .collect::<Vec<_>>(),
                    frames
                );
                let raises = state.raise_count();
                harness.advance(SETTLE);
                assert_eq!(state.raise_count(), raises, "ordering must settle");
            }
            for target in [0, count - 1] {
                state.focus_window(target);
                harness.advance(SETTLE);
            }
            crate::assert_focused!(harness.world(), count - 1);
            assert_eq!(state.focused_window_id(TEST_PROCESS_ID), Some(count - 1));
            assert_eq!(
                state.window_order(&stack),
                stack,
                "native focus jump, app IDs {pids:?}"
            );
        }
    }
}

/// Startup focus snapshot does not count as an explicit stack selection:
/// when focus leaves a stack member that was already focused at startup,
/// the stack shows normal order; explicitly selecting a member afterwards
/// retains it in front when focus leaves.
#[test]
fn startup_focus_snapshot_is_not_retained_in_overlapping_stack() {
    let mut harness = TestHarness::new().with_windows(4);
    for (id, minimum) in [(0, 200), (1, 500), (2, 200)] {
        set_minimum_height(&harness, id, minimum);
    }
    stack_all(&mut harness, 3);
    let stack = [0, 1, 2];

    // Simulate a fresh restart where window 0 held focus during Initializing.
    harness.world().insert_resource(crate::ecs::Initializing);
    let win0 = crate::tests::harness::find_window_entity(0, harness.world());
    harness
        .world()
        .entity_mut(win0)
        .insert(crate::ecs::FocusedMarker);
    harness
        .world()
        .remove_resource::<crate::ecs::Initializing>();
    harness.advance(SETTLE);
    assert_eq!(harness.mock_state.window_order(&stack), vec![1, 2, 0]);

    // Moving focus off the startup snapshot clears to normal stack order.
    harness.run(vec![command(Operation::Focus(Direction::East))]);
    crate::assert_focused!(harness.world(), 3);
    assert_eq!(harness.mock_state.window_order(&stack), vec![0, 1, 2]);

    // Explicitly selecting window 0 after startup retains it when focus leaves.
    harness.run(vec![command(Operation::Focus(Direction::West))]);
    crate::assert_focused!(harness.world(), 0);
    assert_eq!(harness.mock_state.window_order(&stack), vec![1, 2, 0]);

    harness.run(vec![command(Operation::Focus(Direction::East))]);
    crate::assert_focused!(harness.world(), 3);
    assert_eq!(harness.mock_state.window_order(&stack), vec![1, 2, 0]);
}

/// Moving a stacked column within its strip preserves its retained member.
#[test]
fn swapping_a_column_preserves_retained_stack_member() {
    let mut harness = TestHarness::new().with_windows(4);
    for (id, minimum) in [(0, 200), (1, 500), (2, 200)] {
        set_minimum_height(&harness, id, minimum);
    }
    stack_all(&mut harness, 3);
    let stack = [0, 1, 2];

    harness.run(vec![command(Operation::Focus(Direction::North))]);
    harness.run(vec![command(Operation::Focus(Direction::North))]);
    crate::assert_focused!(harness.world(), 0);
    assert_eq!(harness.mock_state.window_order(&stack), vec![1, 2, 0]);

    // Swap the stacked column east, then move focus to the neighbor column.
    harness.run(vec![command(Operation::Swap(Direction::East))]);
    harness.run(vec![command(Operation::Focus(Direction::West))]);
    crate::assert_focused!(harness.world(), 3);
    assert_eq!(harness.mock_state.window_order(&stack), vec![1, 2, 0]);
}

/// Closing, unstacking, floating, or maximizing the retained member of an
/// overlapping stack clears that selection without stealing keyboard focus,
/// and restoring a maximized window returns it to its stack.
#[test]
fn removing_retained_member_clears_selection_without_stealing_focus() {
    // 1. Closing the retained member while another column is focused.
    {
        let mut harness = TestHarness::new().with_windows(4);
        for (id, minimum) in [(0, 500), (1, 500), (2, 500)] {
            set_minimum_height(&harness, id, minimum);
        }
        stack_all(&mut harness, 3);
        harness.run(vec![command(Operation::Focus(Direction::North))]);
        harness.run(vec![command(Operation::Focus(Direction::North))]);
        harness.run(vec![command(Operation::Focus(Direction::East))]);
        crate::assert_focused!(harness.world(), 3);
        assert_eq!(harness.mock_state.window_order(&[0, 1, 2]), vec![1, 2, 0]);

        harness.run(vec![Event::WindowDestroyed {
            window_id: 0,
            source: crate::events::DestroySource::SpaceNotification,
        }]);
        crate::assert_focused!(harness.world(), 3);
        assert_eq!(harness.mock_state.window_order(&[1, 2]), vec![1, 2]);
    }

    // 2. Unstacking the retained member clears its retained selection.
    {
        let mut harness = TestHarness::new().with_windows(4);
        for (id, minimum) in [(0, 500), (1, 500), (2, 500)] {
            set_minimum_height(&harness, id, minimum);
        }
        stack_all(&mut harness, 3);
        harness.run(vec![command(Operation::Focus(Direction::North))]);
        harness.run(vec![command(Operation::Focus(Direction::North))]);
        crate::assert_focused!(harness.world(), 0);
        assert_eq!(harness.mock_state.window_order(&[0, 1, 2]), vec![1, 2, 0]);

        harness.run(vec![command(Operation::Unstack(Side::East))]);
        crate::assert_focused!(harness.world(), 0);
        assert_eq!(harness.mock_state.window_order(&[1, 2]), vec![1, 2]);
    }

    // 3. Floating the retained member clears its retained selection.
    {
        let mut harness = TestHarness::new().with_windows(4);
        for (id, minimum) in [(0, 500), (1, 500), (2, 500)] {
            set_minimum_height(&harness, id, minimum);
        }
        stack_all(&mut harness, 3);
        harness.run(vec![command(Operation::Focus(Direction::North))]);
        harness.run(vec![command(Operation::Focus(Direction::North))]);
        crate::assert_focused!(harness.world(), 0);
        assert_eq!(harness.mock_state.window_order(&[0, 1, 2]), vec![1, 2, 0]);

        harness.run(vec![command(Operation::Manage)]);
        crate::assert_focused!(harness.world(), 0);
        assert_eq!(harness.mock_state.window_order(&[1, 2]), vec![1, 2]);
    }

    // 4. Maximizing (#106) clears selection without stealing focus; restoring returns it.
    {
        let mut harness = TestHarness::new().with_windows(4);
        for (id, minimum) in [(0, 500), (1, 500), (2, 500)] {
            set_minimum_height(&harness, id, minimum);
        }
        stack_all(&mut harness, 3);
        harness.run(vec![command(Operation::Focus(Direction::North))]);
        harness.run(vec![command(Operation::Focus(Direction::North))]);
        crate::assert_focused!(harness.world(), 0);
        assert_eq!(harness.mock_state.window_order(&[0, 1, 2]), vec![1, 2, 0]);

        harness.run(vec![command(Operation::Maximize)]);
        crate::assert_focused!(harness.world(), 0);
        assert_eq!(harness.mock_state.window_order(&[1, 2]), vec![1, 2]);

        harness.run(vec![command(Operation::Maximize)]);
        crate::assert_focused!(harness.world(), 0);
        assert_eq!(harness.mock_state.window_order(&[0, 1, 2]), vec![1, 2, 0]);

        // Restoring without a new selection does not recreate retention when focus leaves.
        harness.run(vec![command(Operation::Focus(Direction::East))]);
        crate::assert_focused!(harness.world(), 3);
        assert_eq!(harness.mock_state.window_order(&[0, 1, 2]), vec![0, 1, 2]);
    }
}

/// A tall harness whose three windows need 1100 points each and show 60
/// point top bars. They overlap, and every window ends at the display bottom.
fn overflowing_harness() -> TestHarness {
    let harness = tall_harness();
    for id in 0..3 {
        set_minimum_height(&harness, id, 1100);
        set_top_bar(&harness, id, 60);
    }
    harness
}

/// [`overflowing_harness`]'s rows with 60 point top bars: 50 points are left
/// above the last window, 25 for each strip.
const SIXTY_POINT_ROWS: [(i32, i32); 3] = [(20, COLUMN), (105, 1185), (190, 1100)];

fn top_bar_reads(harness: &TestHarness, id: WinID) -> usize {
    let mut reads = 0;
    harness
        .mock_state
        .update_window(id, |window| reads = window.top_bar_reads);
    reads
}

/// A browser can show its bookmarks bar after its top bar was measured. The
/// top bar is measured again when the window loses focus, which is when the
/// window below starts to cover it, and when the window resizes.
#[test]
fn a_top_bar_that_grows_after_it_was_measured_moves_the_window_below() {
    let mut harness = overflowing_harness();
    stack_three(&mut harness);
    assert_eq!(rows(harness.world(), &[0, 1, 2]), SIXTY_POINT_ROWS);

    // The bookmarks bar appears while window 0 is focused.
    harness.run(vec![
        command(Operation::Focus(Direction::North)),
        command(Operation::Focus(Direction::North)),
    ]);
    set_top_bar(&harness, 0, 96);
    harness.run(vec![
        command(Operation::Focus(Direction::South)),
        command(Operation::Focus(Direction::South)),
    ]);
    // 14 points are left above the last window, 7 for each strip.
    assert_eq!(
        rows(harness.world(), &[0, 1, 2]),
        vec![(20, COLUMN), (123, 1167), (190, 1100)]
    );

    // It disappears while window 0 is in the background, and the window
    // resizes.
    set_top_bar(&harness, 0, 60);
    let size = frame(harness.world(), 0).size();
    harness.mock_state.os_resize_window(0, size);
    harness.advance(SETTLE);
    assert_eq!(rows(harness.world(), &[0, 1, 2]), SIXTY_POINT_ROWS);
}

/// Accessibility can fail while an app is busy. The layout keeps 52 points
/// for the top bar until a later try reads it, without waiting for anything
/// else to change, and does not try on every frame.
#[test]
fn a_top_bar_that_cannot_be_read_yet_is_measured_again_later() {
    let mut harness = overflowing_harness();
    harness.mock_state.update_window(0, |window| {
        window.quirks.top_bar_unreadable = true;
    });
    stack_three(&mut harness);
    // 58 points are left above the last window, 29 for each strip.
    let fallback_rows = vec![(20, COLUMN), (101, 1189), (190, 1100)];
    assert_eq!(rows(harness.world(), &[0, 1, 2]), fallback_rows);

    let reads = top_bar_reads(&harness, 0);
    harness.advance(Duration::from_secs(10));
    let retries = top_bar_reads(&harness, 0) - reads;
    assert!(
        (1..=6).contains(&retries),
        "an unreadable top bar is tried again, but not on every frame: {retries} tries"
    );
    assert_eq!(rows(harness.world(), &[0, 1, 2]), fallback_rows);

    harness.mock_state.update_window(0, |window| {
        window.quirks.top_bar_unreadable = false;
    });
    harness.advance(Duration::from_secs(30));
    assert_eq!(rows(harness.world(), &[0, 1, 2]), SIXTY_POINT_ROWS);
}

#[test]
fn resizing_a_busy_window_waits_for_its_top_bar_retry() {
    let mut harness = overflowing_harness();
    stack_three(&mut harness);
    harness.mock_state.update_window(0, |window| {
        window.quirks.top_bar_unreadable = true;
    });
    let size = frame(harness.world(), 0).size();
    let before = top_bar_reads(&harness, 0);

    for _ in 0..10 {
        harness.mock_state.os_resize_window(0, size);
        harness.advance(Duration::from_millis(40));
    }
    assert_eq!(
        top_bar_reads(&harness, 0) - before,
        1,
        "resizing waits for the retry after the first failed read"
    );

    harness.advance(Duration::from_secs(1));
    assert_eq!(
        top_bar_reads(&harness, 0) - before,
        2,
        "the scheduled retry still reads the top bar"
    );
}

/// A top bar that cannot be read when it is measured again keeps its last
/// measurement until a retry reads it, rather than falling back to 52 points.
#[test]
fn a_failed_refresh_keeps_the_last_top_bar_until_a_retry_reads_it() {
    let mut harness = overflowing_harness();
    set_top_bar(&harness, 0, 96);
    stack_three(&mut harness);
    let ninety_six_point_rows = vec![(20, COLUMN), (123, 1167), (190, 1100)];
    assert_eq!(rows(harness.world(), &[0, 1, 2]), ninety_six_point_rows);

    // Window 0 resizes while its app is busy.
    harness.mock_state.update_window(0, |window| {
        window.quirks.top_bar_unreadable = true;
        window.top_bar_height = Some(60);
    });
    let reads = top_bar_reads(&harness, 0);
    let size = frame(harness.world(), 0).size();
    harness.mock_state.os_resize_window(0, size);
    harness.advance(Duration::from_secs(5));
    assert!(
        top_bar_reads(&harness, 0) > reads + 1,
        "the read is retried"
    );
    // A layout pass while the retry waits still uses the last measurement.
    let world = harness.world();
    let mut strips = world.query::<&mut crate::ecs::layout::LayoutStrip>();
    for mut strip in strips.iter_mut(world) {
        strip.set_changed();
    }
    harness.advance(SETTLE);
    assert_eq!(rows(harness.world(), &[0, 1, 2]), ninety_six_point_rows);

    harness.mock_state.update_window(0, |window| {
        window.quirks.top_bar_unreadable = false;
    });
    harness.advance(Duration::from_secs(30));
    assert_eq!(rows(harness.world(), &[0, 1, 2]), SIXTY_POINT_ROWS);
}

fn harness_with(config: &str, display_height: i32, windows: i32) -> TestHarness {
    let config = crate::config::Config::try_from(config).expect("config parses");
    let harness = TestHarness::new().with_config(config);
    harness.mock_state.set_display_bounds(
        TEST_DISPLAY_ID,
        IRect::new(0, 0, TEST_DISPLAY_WIDTH, display_height),
    );
    harness.with_windows(windows)
}

/// The window IDs of each column of the active strip, left to right, each
/// column top to bottom.
fn layout(world: &mut World) -> Vec<Vec<WinID>> {
    use crate::ecs::ActiveWorkspaceMarker;
    use crate::ecs::layout::LayoutStrip;

    let ids = world
        .query::<(Entity, &Window)>()
        .iter(world)
        .map(|(entity, window)| (entity, window.id()))
        .collect::<std::collections::HashMap<_, _>>();
    world
        .query_filtered::<&LayoutStrip, With<ActiveWorkspaceMarker>>()
        .single(world)
        .expect("one active strip")
        .columns()
        .map(|column| column.window_iter().map(|entity| ids[&entity]).collect())
        .collect()
}

/// Moves the window right of the first column into it, `times` times.
fn stack_into_first_column(harness: &mut TestHarness, times: usize) {
    for _ in 0..times {
        harness.run(vec![
            command(Operation::Focus(Direction::First)),
            command(Operation::Focus(Direction::East)),
            command(Operation::Stack(Side::West)),
        ]);
        harness.advance(SETTLE);
    }
}

/// Stacks the last window onto the one left of it.
fn stack_last(harness: &mut TestHarness) {
    harness.run(vec![
        command(Operation::Focus(Direction::Last)),
        command(Operation::Stack(Side::West)),
    ]);
    harness.advance(SETTLE);
}

fn stack_focused(harness: &mut TestHarness, side: Side) {
    harness.run(vec![command(Operation::Stack(side))]);
    harness.advance(SETTLE);
}

/// The default limit of five stops a sixth window from joining, even on a
/// display that fits six.
#[test]
fn the_default_limit_holds_five_windows() {
    let mut harness = harness_with("", TALL, 7);
    stack_into_first_column(&mut harness, 5);

    assert_eq!(
        layout(harness.world()),
        vec![vec![0, 1, 2, 3, 4], vec![5], vec![6]]
    );
}

/// A stacked window that cannot join a full stack leaves its own stack for a
/// new column next to the full one.
#[test]
fn stacking_onto_a_full_stack_starts_a_new_column() {
    let mut harness = harness_with("[options]\nstack_limit = 2\n", TALL, 4);
    stack_into_first_column(&mut harness, 1);
    stack_last(&mut harness);
    assert_eq!(layout(harness.world()), vec![vec![0, 1], vec![2, 3]]);

    stack_focused(&mut harness, Side::West);

    assert_eq!(layout(harness.world()), vec![vec![0, 1], vec![3], vec![2]]);
}

/// The same applies stacking east, where the new column opens on the full
/// stack's west side. A column jump returns to window 1, which joined the
/// first column last.
#[test]
fn stacking_east_onto_a_full_stack_starts_a_new_column() {
    let mut harness = harness_with("[options]\nstack_limit = 2\n", TALL, 4);
    stack_into_first_column(&mut harness, 1);
    stack_last(&mut harness);
    harness.run(vec![command(Operation::Focus(Direction::First))]);

    stack_focused(&mut harness, Side::East);

    assert_eq!(layout(harness.world()), vec![vec![0], vec![1], vec![2, 3]]);
}

/// A window that is already its own column stays where it is when the stack
/// it would join is full.
#[test]
fn a_single_window_beside_a_full_stack_stays_its_own_column() {
    let mut harness = harness_with("[options]\nstack_limit = 2\n", TALL, 3);
    stack_into_first_column(&mut harness, 1);

    stack_last(&mut harness);

    assert_eq!(layout(harness.world()), vec![vec![0, 1], vec![2]]);
}

/// "fit" allows as many windows as fit at the minimum height: three on a
/// 748 point column at 200 points each.
#[test]
fn fit_allows_as_many_windows_as_fit_the_display() {
    let mut harness = harness_with("[options]\nstack_limit = \"fit\"\n", TEST_DISPLAY_HEIGHT, 5);
    stack_into_first_column(&mut harness, 2);
    stack_last(&mut harness);
    assert_eq!(layout(harness.world()), vec![vec![0, 1, 2], vec![3, 4]]);

    stack_focused(&mut harness, Side::West);

    assert_eq!(
        layout(harness.world()),
        vec![vec![0, 1, 2], vec![4], vec![3]]
    );
}

/// "fit" on a tall display allows more: six on a 1270 point column.
#[test]
fn fit_allows_six_windows_on_a_tall_display() {
    let mut harness = harness_with("[options]\nstack_limit = \"fit\"\n", TALL, 7);
    stack_into_first_column(&mut harness, 6);

    assert_eq!(
        layout(harness.world()),
        vec![vec![0, 1, 2, 3, 4, 5], vec![6]]
    );
}

/// A number above what fits is capped at what fits.
#[test]
fn a_limit_above_what_fits_is_capped() {
    let mut harness = harness_with("[options]\nstack_limit = 10\n", TEST_DISPLAY_HEIGHT, 5);
    stack_into_first_column(&mut harness, 2);
    stack_last(&mut harness);

    stack_focused(&mut harness, Side::West);

    assert_eq!(
        layout(harness.world()),
        vec![vec![0, 1, 2], vec![4], vec![3]]
    );
}

/// Lowering the limit on a running engine leaves a stack over the new limit
/// intact, and the next Stack command into it starts a new column.
#[test]
fn lowering_the_limit_keeps_existing_stacks() {
    let path = std::env::temp_dir().join(format!(
        "paneru-lowering-the-limit-{}.toml",
        std::process::id()
    ));
    std::fs::write(&path, "[options]\nstack_limit = 5\n").expect("write config");
    let mut config = crate::config::Config::new(&path).expect("config parses");
    let harness = TestHarness::new().with_config(config.clone());
    harness
        .mock_state
        .set_display_bounds(TEST_DISPLAY_ID, IRect::new(0, 0, TEST_DISPLAY_WIDTH, TALL));
    let mut harness = harness.with_windows(5);
    stack_into_first_column(&mut harness, 2);
    stack_last(&mut harness);
    assert_eq!(layout(harness.world()), vec![vec![0, 1, 2], vec![3, 4]]);

    std::fs::write(&path, "[options]\nstack_limit = 2\n").expect("write config");
    config.reload_config(&path).expect("reload parses");
    std::fs::remove_file(&path).expect("remove config");
    harness.advance(SETTLE);
    assert_eq!(layout(harness.world()), vec![vec![0, 1, 2], vec![3, 4]]);

    stack_focused(&mut harness, Side::West);

    assert_eq!(
        layout(harness.world()),
        vec![vec![0, 1, 2], vec![4], vec![3]]
    );
}

#[test]
fn stack_limit_parses_a_number_or_fit() {
    use crate::config::{Config, StackLimit};
    use std::num::NonZeroUsize;

    let limit = |input: &str| Config::try_from(input).map(|config| config.stack_limit());

    assert_eq!(
        limit("").unwrap(),
        StackLimit::Count(NonZeroUsize::new(5).unwrap())
    );
    assert_eq!(
        limit("[options]\nstack_limit = 5\n").unwrap(),
        StackLimit::Count(NonZeroUsize::new(5).unwrap())
    );
    assert_eq!(
        limit("[options]\nstack_limit = 1\n").unwrap(),
        StackLimit::Count(NonZeroUsize::new(1).unwrap())
    );
    assert_eq!(
        limit("[options]\nstack_limit = \"fit\"\n").unwrap(),
        StackLimit::Fit
    );
    for (bad, problem) in [
        ("0", "invalid value: integer `0`"),
        ("-2", "invalid value: integer `-2`"),
        ("\"bogus\"", "invalid value: string \"bogus\""),
        ("2.5", "invalid type: floating point `2.5`"),
        ("true", "invalid type: boolean `true`"),
    ] {
        let error = limit(&format!("[options]\nstack_limit = {bad}\n"))
            .expect_err(bad)
            .to_string();
        assert!(
            error.contains(&format!(
                "{problem}, expected a whole number from 1 or \"fit\""
            )),
            "{bad}: {error}"
        );
    }
}

#[test]
fn the_effective_limit_never_exceeds_what_fits() {
    use crate::config::Config;
    use crate::ecs::layout::effective_stack_limit;

    let effective = |input: &str, height: i32| {
        effective_stack_limit(&Config::try_from(input).expect("config parses"), height)
    };

    assert_eq!(effective("", 1270), 5);
    assert_eq!(effective("", 748), 3);
    assert_eq!(effective("[options]\nstack_limit = 2\n", 1270), 2);
    assert_eq!(effective("[options]\nstack_limit = 10\n", 748), 3);
    assert_eq!(effective("[options]\nstack_limit = \"fit\"\n", 1270), 6);
    assert_eq!(effective("[options]\nstack_limit = \"fit\"\n", 1399), 6);
    assert_eq!(effective("[options]\nstack_limit = \"fit\"\n", 1400), 7);
    assert_eq!(effective("[options]\nstack_limit = \"fit\"\n", 150), 1);
}

#[test]
fn test_width_settlement_unfocused_sibling_refusal_preserves_unequal_heights() {
    let mut harness = tall_harness();
    stack_three(&mut harness);
    harness.run(vec![
        command(Operation::Focus(Direction::North)),
        command(Operation::Focus(Direction::North)),
        command(Operation::ResizeVerticalStep(
            crate::commands::ResizeDirection::Grow,
        )),
        command(Operation::Center),
    ]);
    harness.advance(SETTLE);
    let before = column(harness.world(), &[0, 1, 2]);
    let before_heights = heights(&before);
    assert!(before_heights[0] > before_heights[1]);
    crate::assert_focused!(harness.world(), 0);
    harness
        .mock_state
        .update_window(2, |window| window.minimum_size = Some(Size::new(400, 0)));
    harness.run(vec![command(Operation::SetWidth(0.25))]);
    harness.advance(Duration::from_secs(3));
    let after = column(harness.world(), &[0, 1, 2]);
    assert_eq!(heights(&after), before_heights);
    for frame in after {
        assert_eq!(frame.width(), 400);
        assert_eq!(frame.min.x, 312);
    }
}

/// Stacks window 1 under window 0, leaving window 2 as the next column.
fn stack_two(harness: &mut TestHarness) {
    harness.run(vec![
        Event::MenuOpened { window_id: 0 },
        command(Operation::Focus(Direction::First)),
        command(Operation::Focus(Direction::East)),
        command(Operation::Stack(Side::West)),
    ]);
    harness.advance(SETTLE);
}

/// A narrow window that cannot grow, stacked above a wider window, keeps its
/// own width at the column's left edge. The wider window keeps its width, and
/// the next column starts after it instead of covering it (#93).
#[test]
fn a_window_that_cannot_grow_leaves_its_column_wide() {
    let mut harness = tall_harness();
    harness.mock_state.update_window(0, |window| {
        window.maximum_size = Some(Size::new(300, TALL));
    });
    harness.mock_state.update_window(1, |window| {
        window.minimum_size = Some(Size::new(350, 0));
    });
    stack_two(&mut harness);

    let frames = column(harness.world(), &[0, 1]);
    assert_eq!(frames[0].width(), 300, "{frames:?}");
    assert_eq!(frames[1].width(), TEST_WINDOW_WIDTH, "{frames:?}");
    let next = frame(harness.world(), 2);
    assert_eq!(next.min.x, frames[1].max.x, "{frames:?} then {next:?}");

    // Once the wider window leaves, the column is only as wide as the
    // narrow window, with no empty space beside it.
    harness.run(vec![command(Operation::Unstack(Side::East))]);
    harness.advance(SETTLE);
    let narrow = frame(harness.world(), 0);
    let wider = frame(harness.world(), 1);
    assert_eq!(narrow.width(), 300);
    assert_eq!(wider.min.x, narrow.max.x, "{narrow:?} then {wider:?}");
}

/// A fixed-width window stacked under a narrower fixed-width window keeps its
/// width, and the column reserves it, since neither window can match the other.
#[test]
fn a_column_of_fixed_widths_reserves_the_widest() {
    let mut harness = tall_harness();
    harness.mock_state.update_window(0, |window| {
        window.maximum_size = Some(Size::new(300, TALL));
    });
    harness.mock_state.update_window(1, |window| {
        window.minimum_size = Some(Size::new(350, 0));
        window.maximum_size = Some(Size::new(350, TALL));
    });
    stack_two(&mut harness);

    let frames = column(harness.world(), &[0, 1]);
    assert_eq!(frames[0].width(), 300, "{frames:?}");
    assert_eq!(frames[1].width(), 350, "{frames:?}");
    let next = frame(harness.world(), 2);
    assert_eq!(next.min.x, frames[1].max.x, "{frames:?} then {next:?}");
}

/// Makes window `id` refuse every size but `size` once it is tiled, as a
/// window the user tiled with the float toggle although it cannot be resized.
fn fix_size(harness: &mut TestHarness, id: WinID, size: Size) {
    harness.advance(SETTLE);
    harness.mock_state.update_window(id, |window| {
        window.traits.fixed_size = true;
        window.minimum_size = Some(size);
        window.maximum_size = Some(size);
    });
}

/// A window that cannot be resized keeps its own height in a stack, and the
/// rest of the column goes to the window that can, with no gap between them.
#[test]
fn a_fixed_size_window_gives_its_spare_height_to_the_stack() {
    let mut harness = tall_harness();
    fix_size(&mut harness, 0, Size::new(TEST_WINDOW_WIDTH, 300));
    stack_two(&mut harness);

    let frames = column(harness.world(), &[0, 1]);
    assert_eq!(heights(&frames), vec![300, COLUMN - 300], "{frames:?}");
}

/// In a stack of windows that cannot be resized, each keeps its own height
/// from the top of the column, and the rest stays empty below the last one.
#[test]
fn a_stack_of_fixed_sizes_leaves_the_rest_empty_below() {
    let mut harness = tall_harness();
    fix_size(&mut harness, 0, Size::new(TEST_WINDOW_WIDTH, 300));
    fix_size(&mut harness, 1, Size::new(TEST_WINDOW_WIDTH, 400));
    stack_two(&mut harness);

    let frames = column(harness.world(), &[0, 1]);
    assert_eq!(heights(&frames), vec![300, 400], "{frames:?}");
    assert_eq!(frames[0].min.y, TEST_MENUBAR_HEIGHT, "{frames:?}");
}

/// The same with the window that cannot be resized at the bottom.
#[test]
fn a_fixed_size_window_below_gives_its_spare_height_to_the_stack() {
    let mut harness = tall_harness();
    fix_size(&mut harness, 1, Size::new(TEST_WINDOW_WIDTH, 300));
    stack_two(&mut harness);

    let frames = column(harness.world(), &[0, 1]);
    assert_eq!(heights(&frames), vec![COLUMN - 300, 300], "{frames:?}");
}

/// The same when the engine still believes the fixed-size window has the
/// full height it was asked for, as after it was tiled from floating.
#[test]
fn a_stale_fixed_size_window_below_gives_its_spare_height_to_the_stack() {
    let mut harness = tall_harness();
    fix_size(&mut harness, 1, Size::new(TEST_WINDOW_WIDTH, 300));
    harness.mock_state.update_window(1, |window| {
        window.frame = IRect::from_corners(
            window.frame.min,
            window.frame.min + IVec2::new(TEST_WINDOW_WIDTH, 300),
        );
    });
    stack_two(&mut harness);

    let frames = column(harness.world(), &[0, 1]);
    assert_eq!(heights(&frames), vec![COLUMN - 300, 300], "{frames:?}");
    let native = harness.mock_state.create_window(0).frame();
    assert_eq!(native.height(), COLUMN - 300, "{native:?}");
}

/// Two windows that cannot be resized, the upper one taller than its even
/// share, keep their own heights whichever refusal the engine reads first.
#[test]
fn a_stack_of_fixed_sizes_taller_than_their_shares_keeps_them() {
    let mut harness = tall_harness();
    fix_size(&mut harness, 0, Size::new(TEST_WINDOW_WIDTH, 700));
    fix_size(&mut harness, 1, Size::new(TEST_WINDOW_WIDTH, 400));
    stack_two(&mut harness);

    let frames = column(harness.world(), &[0, 1]);
    assert_eq!(heights(&frames), vec![700, 400], "{frames:?}");
}

/// A window that cannot be resized and refuses a smaller height records its
/// one height as a maximum too, so a later pass cannot grow its row past it.
#[test]
fn a_fixed_size_window_refusing_less_height_records_its_maximum() {
    let mut harness = tall_harness();
    fix_size(&mut harness, 0, Size::new(TEST_WINDOW_WIDTH, 700));
    stack_two(&mut harness);

    let frames = column(harness.world(), &[0, 1]);
    assert_eq!(heights(&frames), vec![700, COLUMN - 700], "{frames:?}");
    let world = harness.world();
    let entity = find_window_entity(0, world);
    assert!(world.entity(entity).contains::<crate::ecs::MaximumHeight>());
}

/// A window whose bottom edge sits at the screen's bottom refuses a small
/// shrink, as macOS keeps the edge there. When the display gets a little
/// shorter, the engine still reaches the new height instead of taking the
/// old one as the window's minimum, so a window stacked under it fits (#101).
#[test]
fn a_small_shrink_at_the_screen_bottom_is_not_a_minimum() {
    const SHORTER: i32 = TALL - 16;
    let mut harness = tall_harness();
    harness.advance(SETTLE);
    harness.mock_state.update_window(0, |window| {
        window.sticky_bottom = Some(TALL);
    });
    harness.mock_state.set_display_bounds(
        TEST_DISPLAY_ID,
        IRect::new(0, 0, TEST_DISPLAY_WIDTH, SHORTER),
    );
    harness
        .world()
        .write_message::<Event>(Event::DisplayConfigured {
            display_id: TEST_DISPLAY_ID,
        });
    harness.advance(SETTLE);
    let shrunk = harness.mock_state.create_window(0).frame();
    assert_eq!(shrunk.height(), SHORTER - TEST_MENUBAR_HEIGHT, "{shrunk:?}");

    stack_two(&mut harness);
    let frames = column(harness.world(), &[0, 1]);
    assert_eq!(
        heights(&frames).iter().sum::<i32>(),
        SHORTER - TEST_MENUBAR_HEIGHT,
        "{frames:?}"
    );
}

/// The same when the app applies the growth back to the asked height late,
/// as Chromium-based apps do. The check waits for it instead of taking the
/// lowered height as the window's size.
#[test]
fn a_late_regrowth_after_a_release_keeps_the_asked_height() {
    const SHORTER: i32 = TALL - 16;
    const ASKED: i32 = SHORTER - TEST_MENUBAR_HEIGHT;
    let mut harness = tall_harness();
    harness.advance(SETTLE);
    harness.mock_state.update_window(0, |window| {
        window.sticky_bottom = Some(TALL);
    });
    harness.mock_state.set_display_bounds(
        TEST_DISPLAY_ID,
        IRect::new(0, 0, TEST_DISPLAY_WIDTH, SHORTER),
    );
    harness
        .world()
        .write_message::<Event>(Event::DisplayConfigured {
            display_id: TEST_DISPLAY_ID,
        });
    // Drops the growth back once the lowered height has landed.
    let mut lowered = false;
    for _ in 0..200 {
        harness.advance(Duration::from_millis(16));
        if harness.mock_state.create_window(0).frame().height() < ASKED {
            harness.mock_state.update_window(0, |window| {
                window.dropped_resizes = 1;
            });
            lowered = true;
            break;
        }
    }
    assert!(lowered, "the window is lowered first");
    for _ in 0..25 {
        harness.advance(Duration::from_millis(16));
        let world = harness.world();
        let entity = find_window_entity(0, world);
        let bounds = world.entity(entity).get::<crate::ecs::Bounds>().unwrap().0;
        assert_eq!(bounds.y, ASKED, "kept while the growth is late");
    }
    harness.mock_state.os_apply_late_resizes(0);
    harness.advance(SETTLE);

    let native = harness.mock_state.create_window(0).frame();
    assert_eq!(native.height(), ASKED, "{native:?}");
    let engine = frame(harness.world(), 0);
    assert_eq!(engine.height(), ASKED, "{engine:?}");
}

/// The same when the growth back also reaches a busy app late, so the grace
/// starts once the write has landed rather than when it was queued.
#[test]
fn a_slow_late_regrowth_after_a_release_keeps_the_asked_height() {
    const SHORTER: i32 = TALL - 16;
    const ASKED: i32 = SHORTER - TEST_MENUBAR_HEIGHT;
    fn assert_kept(harness: &mut TestHarness, steps: usize) {
        for _ in 0..steps {
            harness.advance(Duration::from_millis(16));
            let world = harness.world();
            let entity = find_window_entity(0, world);
            let bounds = world.entity(entity).get::<crate::ecs::Bounds>().unwrap().0;
            assert_eq!(bounds.y, ASKED, "kept while the growth is late");
        }
    }
    let harness = TestHarness::new();
    harness
        .mock_state
        .set_display_bounds(TEST_DISPLAY_ID, IRect::new(0, 0, TEST_DISPLAY_WIDTH, TALL));
    harness.mock_state.queue_writes(TEST_PROCESS_ID);
    let mut harness = harness.with_windows(3);
    harness.advance(SETTLE);
    harness.mock_state.flush_writes(Duration::from_secs(1));
    harness.mock_state.update_window(0, |window| {
        window.sticky_bottom = Some(TALL);
    });
    harness.mock_state.set_display_bounds(
        TEST_DISPLAY_ID,
        IRect::new(0, 0, TEST_DISPLAY_WIDTH, SHORTER),
    );
    harness
        .world()
        .write_message::<Event>(Event::DisplayConfigured {
            display_id: TEST_DISPLAY_ID,
        });
    let mut lowered = false;
    for _ in 0..200 {
        harness.advance(Duration::from_millis(16));
        harness.mock_state.flush_writes(Duration::from_millis(100));
        if harness.mock_state.create_window(0).frame().height() < ASKED {
            harness.mock_state.update_window(0, |window| {
                window.dropped_resizes = 1;
            });
            harness.mock_state.hold_writes(TEST_PROCESS_ID);
            lowered = true;
            break;
        }
    }
    assert!(lowered, "the window is lowered first");
    assert_kept(&mut harness, 40);
    harness.mock_state.release_writes(TEST_PROCESS_ID);
    harness.mock_state.flush_writes(Duration::from_secs(1));
    assert_kept(&mut harness, 6);
    harness.mock_state.os_apply_late_resizes(0);
    harness.advance(SETTLE);

    let native = harness.mock_state.create_window(0).frame();
    assert_eq!(native.height(), ASKED, "{native:?}");
}

/// The same when the app applies the lowering late: the window grows back
/// only once it shows the lower height.
#[test]
fn a_late_lowering_in_a_release_keeps_the_asked_height() {
    const SHORTER: i32 = TALL - 16;
    const ASKED: i32 = SHORTER - TEST_MENUBAR_HEIGHT;
    const LOWERED: i32 = ASKED - crate::ecs::maximize::EDGE_RELEASE;
    let mut harness = tall_harness();
    harness.advance(SETTLE);
    harness.mock_state.update_window(0, |window| {
        window.sticky_bottom = Some(TALL);
        window.late_height = Some(LOWERED);
    });
    harness.mock_state.set_display_bounds(
        TEST_DISPLAY_ID,
        IRect::new(0, 0, TEST_DISPLAY_WIDTH, SHORTER),
    );
    harness
        .world()
        .write_message::<Event>(Event::DisplayConfigured {
            display_id: TEST_DISPLAY_ID,
        });
    let mut delayed = false;
    for _ in 0..200 {
        harness.advance(Duration::from_millis(16));
        harness
            .mock_state
            .update_window(0, |window| delayed = !window.late_resizes.is_empty());
        if delayed {
            break;
        }
    }
    assert!(delayed, "the lowering is delayed");
    let assert_kept = |harness: &mut TestHarness, steps: usize| {
        for _ in 0..steps {
            harness.advance(Duration::from_millis(16));
            let world = harness.world();
            let entity = find_window_entity(0, world);
            let bounds = world.entity(entity).get::<crate::ecs::Bounds>().unwrap().0;
            assert_eq!(bounds.y, ASKED, "kept while the lowering is late");
        }
    };
    assert_kept(&mut harness, 12);
    harness.mock_state.os_apply_late_resizes(0);
    assert_kept(&mut harness, 60);

    let native = harness.mock_state.create_window(0).frame();
    assert_eq!(native.height(), ASKED, "{native:?}");
    let world = harness.world();
    let entity = find_window_entity(0, world);
    assert!(!world.entity(entity).contains::<crate::ecs::MinimumHeight>());
}
