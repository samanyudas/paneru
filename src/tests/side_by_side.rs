use std::time::Duration;

use bevy::ecs::entity::Entity;
use bevy::math::IRect;
use bevy::prelude::{With, World};

use super::*;
use crate::commands::{Command, Direction, Operation};
use crate::ecs::SelectedVirtualMarker;
use crate::ecs::layout::LayoutStrip;
use crate::platform::WinID;

const SETTLE: Duration = Duration::from_secs(2);
const OWN: IRect = IRect {
    min: bevy::math::IVec2::new(0, 0),
    max: bevy::math::IVec2::new(TEST_DISPLAY_WIDTH, TEST_DISPLAY_HEIGHT),
};

fn layout_on(world: &mut World, workspace: WorkspaceId) -> Vec<Vec<WinID>> {
    let ids = world
        .query::<(Entity, &Window)>()
        .iter(world)
        .map(|(entity, window)| (entity, window.id()))
        .collect::<std::collections::HashMap<_, _>>();
    world
        .query_filtered::<&LayoutStrip, With<SelectedVirtualMarker>>()
        .iter(world)
        .find(|strip| strip.id() == workspace)
        .map(|strip| {
            strip
                .columns()
                .map(|column| column.window_iter().map(|entity| ids[&entity]).collect())
                .collect()
        })
        .unwrap_or_default()
}

use super::window_frame as frame;

fn area(rect: IRect) -> i64 {
    if rect.is_empty() {
        0
    } else {
        i64::from(rect.width()) * i64::from(rect.height())
    }
}

/// The test display's strip of windows 0 to 3 beside `ext`, which holds
/// window 100, and the empty displays `more`, scrolled to `focus`.
fn beside(ext: IRect, more: &[IRect], focus: Direction) -> TestHarness {
    let mut harness = TestHarness::new().with_display(EXT_DISPLAY_ID, ext, vec![EXT_WORKSPACE_ID]);
    for (offset, bounds) in (1..).zip(more) {
        harness = harness.with_display(
            EXT_DISPLAY_ID + offset,
            *bounds,
            vec![EXT_WORKSPACE_ID + u64::from(offset)],
        );
    }
    harness = harness
        .with_windows(4)
        .with_workspace_window(100, EXT_WORKSPACE_ID, |window| {
            window.frame = IRect::new(ext.min.x + 100, ext.min.y + 20, ext.min.x + 900, ext.max.y);
        });
    harness.run(vec![
        Event::MenuOpened { window_id: 0 },
        Event::Command {
            command: Command::Window(Operation::Focus(focus)),
        },
    ]);
    harness.advance(SETTLE);
    harness
}

#[test]
fn a_column_hidden_toward_a_display_beside_stays_off_it() {
    let ext = IRect::new(
        TEST_DISPLAY_WIDTH,
        0,
        TEST_DISPLAY_WIDTH + EXT_DISPLAY_WIDTH,
        EXT_DISPLAY_HEIGHT,
    );
    let mut harness = beside(ext, &[], Direction::First);
    for id in 0..4 {
        let shown = frame(harness.world(), id);
        assert!(
            area(shown.intersect(ext)) <= area(shown.intersect(OWN)),
            "window {id} lies mostly on the display beside: {shown:?}"
        );
    }
    let hidden = frame(harness.world(), 3);
    assert!(
        hidden.min.y >= TEST_DISPLAY_HEIGHT - 10 && !hidden.intersect(OWN).is_empty(),
        "window 3 shows its cue at the bottom of its display: {hidden:?}"
    );
    assert!(hidden.intersect(ext).is_empty(), "{hidden:?}");
}

#[test]
fn a_column_skips_the_corner_under_a_shorter_display_beside_it() {
    let ext = IRect::new(
        TEST_DISPLAY_WIDTH,
        0,
        TEST_DISPLAY_WIDTH + EXT_DISPLAY_WIDTH,
        TEST_DISPLAY_HEIGHT / 2,
    );
    let mut harness = beside(ext, &[], Direction::First);
    let hidden = frame(harness.world(), 3);
    let showing = hidden.intersect(OWN);
    assert_eq!(
        (showing.min.x, showing.width()),
        (0, 1),
        "window 3 tucks 1 point past the free bottom-left corner instead of under ext: {hidden:?}"
    );
    assert!(
        hidden.min.y >= TEST_DISPLAY_HEIGHT - 10,
        "window 3 hangs below its display: {hidden:?}"
    );
    let clamped_up = IRect::new(hidden.min.x, OWN.min.y, hidden.max.x, hidden.max.y);
    assert!(clamped_up.intersect(ext).is_empty(), "{hidden:?}");
}

#[test]
fn a_column_goes_past_the_other_bottom_corner_when_a_display_sits_past_the_first() {
    let ext = IRect::new(
        TEST_DISPLAY_WIDTH,
        0,
        TEST_DISPLAY_WIDTH + EXT_DISPLAY_WIDTH,
        TEST_DISPLAY_HEIGHT / 2,
    );
    let diagonal = IRect::new(
        TEST_DISPLAY_WIDTH,
        TEST_DISPLAY_HEIGHT,
        TEST_DISPLAY_WIDTH + EXT_DISPLAY_WIDTH,
        TEST_DISPLAY_HEIGHT + EXT_DISPLAY_HEIGHT,
    );
    let mut harness = beside(ext, &[diagonal], Direction::First);
    let hidden = frame(harness.world(), 3);
    let showing = hidden.intersect(OWN);
    assert_eq!(
        (showing.min.x, showing.width()),
        (0, 1),
        "window 3 shows 1 point past the bottom-left corner: {hidden:?}"
    );
    assert!(
        hidden.min.y >= TEST_DISPLAY_HEIGHT - 10,
        "window 3 hangs below its display: {hidden:?}"
    );
    assert!(
        hidden.intersect(ext).is_empty() && hidden.intersect(diagonal).is_empty(),
        "{hidden:?}"
    );
}

#[test]
fn a_column_tucks_flush_when_displays_fill_both_bottom_corners() {
    let ext = IRect::new(
        TEST_DISPLAY_WIDTH,
        0,
        TEST_DISPLAY_WIDTH + EXT_DISPLAY_WIDTH,
        EXT_DISPLAY_HEIGHT,
    );
    let left = IRect::new(-EXT_DISPLAY_WIDTH, 0, 0, EXT_DISPLAY_HEIGHT);
    let mut harness = beside(ext, &[left], Direction::First);
    let hidden = frame(harness.world(), 3);
    let showing = hidden.intersect(OWN);
    assert_eq!(
        (showing.max.x, showing.width()),
        (TEST_DISPLAY_WIDTH, hidden.width()),
        "window 3 shows flush inside the right edge: {hidden:?}"
    );
    assert!(
        hidden.min.y >= TEST_DISPLAY_HEIGHT - 10,
        "window 3 hangs below its display: {hidden:?}"
    );
    assert!(
        hidden.intersect(ext).is_empty() && hidden.intersect(left).is_empty(),
        "{hidden:?}"
    );
}

#[test]
fn a_column_hidden_toward_a_free_side_keeps_its_sliver() {
    let ext = IRect::new(
        TEST_DISPLAY_WIDTH,
        0,
        TEST_DISPLAY_WIDTH + EXT_DISPLAY_WIDTH,
        EXT_DISPLAY_HEIGHT,
    );
    let mut harness = beside(ext, &[], Direction::Last);
    let hidden = frame(harness.world(), 0);
    assert!(
        hidden.max.x <= 10 && hidden.min.y < TEST_DISPLAY_HEIGHT / 2,
        "window 0 keeps its sliver at the free left edge: {hidden:?}"
    );
}

#[test]
fn moving_a_display_beside_a_parked_column_keeps_the_column_in_its_strip() {
    let below = IRect::new(
        0,
        TEST_DISPLAY_HEIGHT,
        EXT_DISPLAY_WIDTH,
        TEST_DISPLAY_HEIGHT + EXT_DISPLAY_HEIGHT,
    );
    let mut harness = beside(below, &[], Direction::Last);
    let source = layout_on(harness.world(), TEST_WORKSPACE_ID);
    let parked = frame(harness.world(), 0);
    assert!(
        parked.max.x <= 10,
        "window 0 parks past the left edge: {parked:?}"
    );

    let left = IRect::new(-EXT_DISPLAY_WIDTH, 0, 0, EXT_DISPLAY_HEIGHT);
    harness.mock_state.set_display_bounds(EXT_DISPLAY_ID, left);
    harness.mock_state.update_window(100, |window| {
        window.frame = IRect::new(left.min.x + 100, 20, left.min.x + 900, left.max.y);
    });
    harness
        .mock_state
        .update_window(0, |window| window.workspace_id = EXT_WORKSPACE_ID);
    harness
        .world()
        .write_message::<Event>(Event::DisplayConfigured {
            display_id: EXT_DISPLAY_ID,
        });
    harness.advance(SETTLE);

    let reparked = frame(harness.world(), 0);
    assert!(
        area(reparked.intersect(left)) <= area(reparked.intersect(OWN)),
        "window 0 lies mostly on the display moved beside it: {reparked:?}"
    );
    assert_eq!(layout_on(harness.world(), TEST_WORKSPACE_ID), source);
    assert_eq!(
        layout_on(harness.world(), EXT_WORKSPACE_ID),
        vec![vec![100]]
    );
}

#[test]
fn a_column_centered_past_a_shared_edge_tucks() {
    // Window 1 spans 724 to 1354: its center is on the shorter display beside,
    // while the area on each display is the same.
    let ext = IRect::new(
        TEST_DISPLAY_WIDTH,
        0,
        TEST_DISPLAY_WIDTH + EXT_DISPLAY_WIDTH,
        700,
    );
    let mut harness = TestHarness::new()
        .with_display(EXT_DISPLAY_ID, ext, vec![EXT_WORKSPACE_ID])
        .with_window(0, |window| {
            window.frame = IRect::new(0, 0, 724, TEST_WINDOW_HEIGHT);
        })
        .with_window(1, |window| {
            window.frame = IRect::new(0, 0, 630, TEST_WINDOW_HEIGHT);
        });
    harness.settle();
    harness.advance(SETTLE);
    assert_eq!(
        frame(harness.world(), 0).min.x,
        0,
        "window 0 starts the strip"
    );
    let past = frame(harness.world(), 1);
    assert!(
        !ext.contains(past.center()) && area(past.intersect(ext)) <= area(past.intersect(OWN)),
        "window 1 lies on the display beside: {past:?}"
    );
}

#[test]
fn shrinking_a_side_by_side_display_keeps_tucked_columns_out_from_under_it() {
    let ext_tall = IRect::new(
        TEST_DISPLAY_WIDTH,
        0,
        TEST_DISPLAY_WIDTH + EXT_DISPLAY_WIDTH,
        TEST_DISPLAY_HEIGHT + 200,
    );
    let mut harness = beside(ext_tall, &[], Direction::First);

    // Shrink the neighboring display so its bottom edge ends above `OWN`'s
    // bottom tuck row, as happens when switching resolution or scaling.
    let ext_short = IRect::new(
        TEST_DISPLAY_WIDTH,
        0,
        TEST_DISPLAY_WIDTH + 1280,
        TEST_DISPLAY_HEIGHT - 32,
    );
    harness
        .mock_state
        .set_display_bounds(EXT_DISPLAY_ID, ext_short);
    harness
        .world()
        .write_message::<Event>(Event::DisplayConfigured {
            display_id: EXT_DISPLAY_ID,
        });
    harness
        .world()
        .write_message::<Event>(Event::DisplayResized {
            display_id: EXT_DISPLAY_ID,
        });
    harness.advance(SETTLE);

    let hidden = frame(harness.world(), 3);
    let clamped_up = IRect::new(hidden.min.x, OWN.min.y, hidden.max.x, hidden.max.y);
    assert!(
        clamped_up.intersect(ext_short).is_empty(),
        "window 3 hangs horizontally under the shorter side-by-side display: {hidden:?}"
    );
    let showing = hidden.intersect(OWN);
    assert_eq!(
        (showing.min.x, showing.width()),
        (0, 1),
        "window 3 should tuck past the free bottom-left corner instead of under ext: {hidden:?}"
    );
}

#[test]
fn shorter_displays_on_both_sides_tuck_flush_inside_own_display() {
    let right_short = IRect::new(
        TEST_DISPLAY_WIDTH,
        0,
        TEST_DISPLAY_WIDTH + EXT_DISPLAY_WIDTH,
        TEST_DISPLAY_HEIGHT - 100,
    );
    let left_short = IRect::new(-EXT_DISPLAY_WIDTH, 0, 0, TEST_DISPLAY_HEIGHT - 100);
    let mut harness = beside(right_short, &[left_short], Direction::First);

    let hidden = frame(harness.world(), 3);
    let clamped_up = IRect::new(hidden.min.x, OWN.min.y, hidden.max.x, hidden.max.y);
    assert!(
        clamped_up.intersect(right_short).is_empty() && clamped_up.intersect(left_short).is_empty(),
        "window 3 hangs horizontally under a shorter neighbor display: {hidden:?}"
    );
    let showing = hidden.intersect(OWN);
    assert_eq!(
        (showing.max.x, showing.width()),
        (TEST_DISPLAY_WIDTH, hidden.width()),
        "window 3 should tuck flush inside own display when both sides have displays: {hidden:?}"
    );
}

#[test]
fn display_shrink_with_os_resize_updates_height_and_does_not_restore_stale_size() {
    let initial = IRect::new(0, 0, 2560, 1440);
    let shrunk = IRect::new(0, 0, 1920, 1080);
    let mut harness = TestHarness::new()
        .with_display(TEST_DISPLAY_ID, initial, vec![TEST_WORKSPACE_ID])
        .with_window(0, |window| {
            window.frame = IRect::new(0, TEST_MENUBAR_HEIGHT, 2240, 1440);
        });
    harness.settle();
    harness.advance(SETTLE);

    let before = frame(harness.world(), 0);
    assert_eq!(before.width(), 2240);
    assert_eq!(before.height(), 1440 - TEST_MENUBAR_HEIGHT);

    // Simulate macOS changing resolution and immediately clamping the window
    // before DisplayConfigured / reconcile_displays settles.
    harness
        .mock_state
        .set_display_bounds(TEST_DISPLAY_ID, shrunk);
    harness
        .mock_state
        .os_resize_window(0, bevy::math::IVec2::new(1738, 1080 - TEST_MENUBAR_HEIGHT));
    harness.advance(Duration::from_millis(40));
    harness
        .world()
        .write_message::<Event>(Event::DisplayConfigured {
            display_id: TEST_DISPLAY_ID,
        });
    harness
        .world()
        .write_message::<Event>(Event::DisplayResized {
            display_id: TEST_DISPLAY_ID,
        });
    harness.advance(SETTLE);

    let after = frame(harness.world(), 0);
    let expected_width = 1680; // 2240 * 1920 / 2560
    assert!(
        (after.width() - expected_width).abs() <= 2,
        "window 0 width should rescale to ~{expected_width}, not revert to stale 2240: {after:?}"
    );
    assert_eq!(
        after.height(),
        1080 - TEST_MENUBAR_HEIGHT,
        "window 0 height should match the shrunk display viewport: {after:?}"
    );
    let entity = find_window_entity(0, harness.world());
    assert!(
        harness
            .world()
            .get::<crate::ecs::drag::NativeResizeStart>(entity)
            .is_none(),
        "stale NativeResizeStart must not survive display reconciliation"
    );
}

#[test]
fn display_shrink_queues_new_viewport_height_in_resize_marker() {
    let initial = IRect::new(0, 0, 2560, 1440);
    let shrunk = IRect::new(0, 0, 1920, 1080);
    let config: crate::config::Config = (
        crate::config::MainOptions {
            animation_speed: Some(10.0),
            ..Default::default()
        },
        vec![],
    )
        .into();
    let mut harness = TestHarness::new()
        .with_config(config)
        .with_display(TEST_DISPLAY_ID, initial, vec![TEST_WORKSPACE_ID])
        .with_window(0, |window| {
            window.frame = IRect::new(0, TEST_MENUBAR_HEIGHT, 2240, 1440);
        });
    harness.settle();
    harness.advance(SETTLE);

    harness
        .mock_state
        .set_display_bounds(TEST_DISPLAY_ID, shrunk);
    harness
        .world()
        .write_message::<Event>(Event::DisplayConfigured {
            display_id: TEST_DISPLAY_ID,
        });
    harness
        .world()
        .write_message::<Event>(Event::DisplayResized {
            display_id: TEST_DISPLAY_ID,
        });

    let entity = find_window_entity(0, harness.world());
    let mut saw_resize = false;
    for _ in 0..80 {
        harness.advance(Duration::from_millis(16));
        if let Some(marker) = harness.world().get::<crate::ecs::ResizeMarker>(entity) {
            saw_resize = true;
            assert_eq!(
                marker.0.y,
                1080 - TEST_MENUBAR_HEIGHT,
                "ResizeMarker from display rescale must target the new viewport height, not stale 1420: {marker:?}"
            );
            break;
        }
    }
    assert!(saw_resize, "expected display rescale to queue ResizeMarker");
    harness.advance(SETTLE);
    let after = frame(harness.world(), 0);
    assert_eq!(after.height(), 1080 - TEST_MENUBAR_HEIGHT);
}

#[test]
fn a_column_leaving_the_left_edge_of_a_taller_display_tucks_past_its_free_right_corner() {
    let laptop = IRect::new(0, 0, 1470, 956);
    let monitor = IRect::new(1470, 0, 1470 + 2560, 1440);
    let mut harness = TestHarness::new()
        .with_display(TEST_DISPLAY_ID, laptop, vec![TEST_WORKSPACE_ID])
        .with_display(EXT_DISPLAY_ID, monitor, vec![EXT_WORKSPACE_ID])
        .with_window(0, |window| {
            window.frame = IRect::new(0, TEST_MENUBAR_HEIGHT, 800, 956);
        })
        .with_workspace_window(100, EXT_WORKSPACE_ID, |window| {
            window.frame = IRect::new(1470, TEST_MENUBAR_HEIGHT, 1470 + 1280, 1440);
        })
        .with_workspace_window(101, EXT_WORKSPACE_ID, |window| {
            window.frame = IRect::new(1470 + 1280, TEST_MENUBAR_HEIGHT, 1470 + 2560, 1440);
        })
        .with_workspace_window(102, EXT_WORKSPACE_ID, |window| {
            window.frame = IRect::new(1470 + 2560, TEST_MENUBAR_HEIGHT, 1470 + 3840, 1440);
        });
    harness.mock_state.os_activate_display(EXT_DISPLAY_ID);
    harness.run(vec![
        Event::MenuOpened { window_id: 100 },
        Event::Command {
            command: Command::Window(Operation::Focus(Direction::Last)),
        },
    ]);
    harness.advance(SETTLE);

    let hidden = frame(harness.world(), 100);
    let clamped_up = IRect::new(hidden.min.x, monitor.min.y, hidden.max.x, hidden.max.y);
    assert!(
        clamped_up.intersect(laptop).is_empty(),
        "window 100 must not hang horizontally under the shorter laptop display: {hidden:?}"
    );
    let showing = hidden.intersect(monitor);
    assert_eq!(
        (showing.min.x, showing.width()),
        (monitor.max.x - 1, 1),
        "window 100 should tuck 1 point past the monitor's free bottom-right corner: {hidden:?}"
    );
}

#[test]
fn pre_existing_native_resize_is_superseded_when_display_bounds_change() {
    let initial = IRect::new(0, 0, 2560, 1440);
    let shrunk = IRect::new(0, 0, 1920, 1080);
    let mut harness = TestHarness::new()
        .with_display(TEST_DISPLAY_ID, initial, vec![TEST_WORKSPACE_ID])
        .with_window(0, |window| {
            window.frame = IRect::new(0, TEST_MENUBAR_HEIGHT, 2240, 1440);
        });
    harness.settle();
    harness.advance(SETTLE);

    // Trigger a macOS tile restore (`Holding` with slot 2240x1420) right before
    // the display shrinks. Without superseding `NativeResizeStart` on bounds
    // change, the active tile restore would revert the rescaled window back to
    // 2240x1420 after reconciliation.
    harness
        .mock_state
        .os_resize_window(0, bevy::math::IVec2::new(2560, 1440 - TEST_MENUBAR_HEIGHT));
    harness.advance(Duration::from_millis(40));
    let entity = find_window_entity(0, harness.world());
    assert!(
        harness
            .world()
            .get::<crate::ecs::drag::NativeResizeStart>(entity)
            .is_some(),
        "precondition: NativeResizeStart is active before the display shrinks"
    );

    harness
        .mock_state
        .set_display_bounds(TEST_DISPLAY_ID, shrunk);
    harness
        .world()
        .write_message::<Event>(Event::DisplayConfigured {
            display_id: TEST_DISPLAY_ID,
        });
    harness
        .world()
        .write_message::<Event>(Event::DisplayResized {
            display_id: TEST_DISPLAY_ID,
        });
    harness.advance(SETTLE);

    let after = frame(harness.world(), 0);
    assert!(
        (after.width() - 1680).abs() <= 2,
        "window 0 should rescale to ~1680 instead of reverting to 2240: {after:?}"
    );
    assert_eq!(after.height(), 1080 - TEST_MENUBAR_HEIGHT);
    assert!(
        harness
            .world()
            .get::<crate::ecs::drag::NativeResizeStart>(entity)
            .is_none(),
        "NativeResizeStart must be cleared when display bounds change"
    );
}

#[test]
fn wake_burst_with_unchanged_bounds_replays_deferred_resize_and_keeps_native_state() {
    let mut harness = TestHarness::new().with_window(0, |window| {
        window.frame = IRect::new(0, TEST_MENUBAR_HEIGHT, 600, TEST_DISPLAY_HEIGHT);
    });
    harness.settle();
    harness.advance(SETTLE);

    // Start a display reconcile burst where bounds do NOT change (as on wake).
    harness
        .world()
        .write_message::<Event>(Event::SystemWoke { msg: "wake".into() });
    harness.advance(Duration::from_millis(20));

    // A genuine native resize arrives during the settle window and must wait
    // in `DeferredFrameRead` rather than being dropped (proven by the
    // `DeferredFrameRead.is_some()` check during settle and `.is_none()`
    // after). Set `minimum_size` so the wake frame replay does not overwrite
    // the 720 pt width back to 600 before the deferred read runs.
    harness.mock_state.update_window(0, |window| {
        window.minimum_size = Some(crate::manager::Size::new(720, 0));
    });
    harness.mock_state.os_resize_window(
        0,
        bevy::math::IVec2::new(720, TEST_DISPLAY_HEIGHT - TEST_MENUBAR_HEIGHT),
    );
    harness.advance(Duration::from_millis(40));
    let entity = find_window_entity(0, harness.world());
    assert!(
        harness
            .world()
            .get::<crate::ecs::systems::DeferredFrameRead>(entity)
            .is_some(),
        "frame notification during settle must wait in DeferredFrameRead"
    );

    harness.advance(SETTLE);
    assert!(
        harness
            .world()
            .get::<crate::ecs::systems::DeferredFrameRead>(entity)
            .is_none(),
        "DeferredFrameRead must be consumed after settle"
    );
    assert_eq!(
        frame(harness.world(), 0).width(),
        720,
        "deferred resize on an unchanged display must be applied after settle"
    );
}

#[test]
fn unchanged_display_keeps_active_native_resize_across_wake_burst() {
    let mut harness = TestHarness::new().with_window(0, |window| {
        window.frame = IRect::new(0, TEST_MENUBAR_HEIGHT, 600, TEST_DISPLAY_HEIGHT);
    });
    harness.settle();
    harness.advance(SETTLE);

    // Trigger a macOS tile restore (`NativeResizeStart::Holding`), then fire
    // a wake burst whose display bounds do not change.
    harness.mock_state.os_resize_window(
        0,
        bevy::math::IVec2::new(
            TEST_DISPLAY_WIDTH,
            TEST_DISPLAY_HEIGHT - TEST_MENUBAR_HEIGHT,
        ),
    );
    harness.advance(Duration::from_millis(40));
    let entity = find_window_entity(0, harness.world());
    assert!(
        harness
            .world()
            .get::<crate::ecs::drag::NativeResizeStart>(entity)
            .is_some(),
        "precondition: NativeResizeStart is active before wake"
    );

    harness
        .world()
        .write_message::<Event>(Event::SystemWoke { msg: "wake".into() });
    // Advance just past Pass::First (~250ms) while still within Holding (~1s).
    harness.advance(Duration::from_millis(400));
    assert!(
        harness
            .world()
            .get::<crate::ecs::drag::NativeResizeStart>(entity)
            .is_some(),
        "unchanged display must not clear active NativeResizeStart on wake"
    );
    harness.advance(SETTLE);
    assert_eq!(
        frame(harness.world(), 0).width(),
        600,
        "tile restore must still return window 0 to its 600 pt slot"
    );
}

/// Covers the sibling-display half of #656: when the left display shrinks in
/// width and height, the right display's origin shifts cleanly, its visible
/// columns stay stationary relative to its origin, and its left-tucked column
/// moves off the shorter left display instead of hanging under it. (The real
/// macOS `WindowServer` lift-and-snap loop is verified live via `verify-miri`.)
#[test]
fn rescaling_left_display_shifts_right_sibling_and_keeps_tucked_column_clear() {
    let left_before = IRect::new(0, 0, 2048, 1440);
    let right_before = IRect::new(2048, 0, 2048 + 2560, 1440);
    let mut harness = TestHarness::new()
        .with_display(TEST_DISPLAY_ID, left_before, vec![TEST_WORKSPACE_ID])
        .with_display(EXT_DISPLAY_ID, right_before, vec![EXT_WORKSPACE_ID])
        .with_window(0, |window| {
            window.frame = IRect::new(0, TEST_MENUBAR_HEIGHT, 1024, 1440);
        })
        .with_workspace_window(100, EXT_WORKSPACE_ID, |window| {
            window.frame = IRect::new(2048, TEST_MENUBAR_HEIGHT, 2048 + 1280, 1440);
        })
        .with_workspace_window(101, EXT_WORKSPACE_ID, |window| {
            window.frame = IRect::new(2048 + 1280, TEST_MENUBAR_HEIGHT, 2048 + 2560, 1440);
        })
        .with_workspace_window(102, EXT_WORKSPACE_ID, |window| {
            window.frame = IRect::new(2048 + 2560, TEST_MENUBAR_HEIGHT, 2048 + 3840, 1440);
        });
    harness.mock_state.os_activate_display(EXT_DISPLAY_ID);
    harness.run(vec![
        Event::MenuOpened { window_id: 100 },
        Event::Command {
            command: Command::Window(Operation::Focus(Direction::Last)),
        },
    ]);
    harness.advance(SETTLE);

    let before_101 = frame(harness.world(), 101);
    let before_102 = frame(harness.world(), 102);
    let rel_101 = before_101.min.x - right_before.min.x;
    let rel_102 = before_102.min.x - right_before.min.x;

    // Rescale the left display from 2048x1440 to 1470x956; macOS shifts the
    // right display's origin from 2048 to 1470 and carries its windows along.
    let left_after = IRect::new(0, 0, 1470, 956);
    let right_after = IRect::new(1470, 0, 1470 + 2560, 1440);
    let shift = right_after.min.x - right_before.min.x;
    harness
        .mock_state
        .set_display_bounds(TEST_DISPLAY_ID, left_after);
    harness
        .mock_state
        .set_display_bounds(EXT_DISPLAY_ID, right_after);
    harness
        .mock_state
        .os_move_window(101, before_101.min + bevy::math::IVec2::new(shift, 0));
    harness
        .mock_state
        .os_move_window(102, before_102.min + bevy::math::IVec2::new(shift, 0));
    harness.advance(Duration::from_millis(20));
    harness
        .world()
        .write_message::<Event>(Event::DisplayConfigured {
            display_id: TEST_DISPLAY_ID,
        });
    harness
        .world()
        .write_message::<Event>(Event::DisplayResized {
            display_id: TEST_DISPLAY_ID,
        });
    harness.advance(SETTLE);

    let settled_100 = frame(harness.world(), 100);
    let settled_101 = frame(harness.world(), 101);
    let settled_102 = frame(harness.world(), 102);
    assert_eq!(settled_101.min.x - right_after.min.x, rel_101);
    assert_eq!(settled_102.min.x - right_after.min.x, rel_102);
    assert_eq!(settled_101.size(), before_101.size());
    assert_eq!(settled_102.size(), before_102.size());
    let clamped_up_100 = IRect::new(
        settled_100.min.x,
        right_after.min.y,
        settled_100.max.x,
        settled_100.max.y,
    );
    assert!(
        clamped_up_100.intersect(left_after).is_empty(),
        "tucked window 100 on the unchanged right display must not hang under shrunk left display: {settled_100:?}"
    );
    assert_eq!(
        (
            settled_100.intersect(right_after).min.x,
            settled_100.intersect(right_after).width()
        ),
        (right_after.max.x - 1, 1)
    );

    // Continue advancing to ensure zero post-settle jumping or oscillation.
    for _ in 0..20 {
        harness.advance(Duration::from_millis(100));
        assert_eq!(frame(harness.world(), 100), settled_100);
        assert_eq!(frame(harness.world(), 101), settled_101);
        assert_eq!(frame(harness.world(), 102), settled_102);
    }
    for id in [100, 101, 102] {
        let entity = find_window_entity(id, harness.world());
        assert!(
            harness
                .world()
                .get::<crate::ecs::drag::NativeResizeStart>(entity)
                .is_none(),
            "window {id} on unchanged sibling display must not hold stale NativeResizeStart"
        );
    }
}
