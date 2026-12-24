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
        hidden.min.y >= TEST_DISPLAY_HEIGHT - TEST_BOTTOM_KEEP && !hidden.intersect(OWN).is_empty(),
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
        hidden.min.y >= TEST_DISPLAY_HEIGHT - TEST_BOTTOM_KEEP,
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
        hidden.min.y >= TEST_DISPLAY_HEIGHT - TEST_BOTTOM_KEEP,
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
        hidden.min.y >= TEST_DISPLAY_HEIGHT - TEST_BOTTOM_KEEP,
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

/// `AppKit`'s `NSWindow.screen` weighs display overlap by `backing_scale^2`
/// against each screen's full physical frame (including its menu bar row).
/// Verify the exact flip points measured against macOS on a 1x external
/// monitor beside a 2x Retina built-in display, that higher scale wins exact
/// ties, that the neighbor's menu bar row counts in physical overlap, and that
/// the point-area rule still applies for 2x -> 1x.
#[test]
fn mixed_scale_backing_pixel_threshold_matches_macos_screen_ownership() {
    use crate::ecs::layout::{DisplayFootprint, lies_mostly_elsewhere};

    let external_1x = DisplayFootprint {
        bounds: IRect::new(-1920, -412, 0, 668),
        visible: IRect::new(-1920, -382, 0, 668),
        scale: 1.0,
    };
    let builtin_2x = DisplayFootprint {
        bounds: IRect::new(0, 0, 1470, 956),
        visible: IRect::new(0, 33, 1470, 956),
        scale: 2.0,
    };

    // Music-sized 980x1036 window at y=-375 on 1x external beside 2x built-in:
    // flips at x=-704 (729,344 px^2 on 1x vs 729,744 px^2 on 2x). Note that
    // y=0..33 is built-in's menu bar row; omitting that row would leave 2x
    // overlap at 693,312 px^2 and falsely return false at x=-704.
    let at = |x: i32, y: i32, w: i32, h: i32| IRect::new(x, y, x + w, y + h);
    assert!(!lies_mostly_elsewhere(
        at(-705, -375, 980, 1036),
        external_1x,
        &[builtin_2x],
    ));
    assert!(lies_mostly_elsewhere(
        at(-704, -375, 980, 1036),
        external_1x,
        &[builtin_2x],
    ));

    // Exact 4:1 backing-pixel tie (240,000 == 240,000) goes to the higher-scale
    // neighbor so the engine stays on the safe side.
    assert!(!lies_mostly_elsewhere(
        at(-481, 100, 600, 500),
        external_1x,
        &[builtin_2x],
    ));
    assert!(lies_mostly_elsewhere(
        at(-480, 100, 600, 500),
        external_1x,
        &[builtin_2x],
    ));

    // On equal-scale displays, `DisplayFootprint::of` uses `physical_bounds()`
    // rather than menubar-trimmed `bounds()`, matching `screen.frame`.
    let equal_left = DisplayFootprint::of(
        &crate::manager::Display::new(EXT_DISPLAY_ID, IRect::new(-1920, -412, 0, 668), 30)
            .with_backing_scale(2.0),
        None,
    );
    let builtin_with_menubar = DisplayFootprint::of(
        &crate::manager::Display::new(TEST_DISPLAY_ID, IRect::new(0, 0, 1470, 956), 33)
            .with_backing_scale(2.0),
        None,
    );
    assert_eq!(builtin_with_menubar.bounds, IRect::new(0, 0, 1470, 956));
    assert!(lies_mostly_elsewhere(
        at(-100, -10, 400, 40),
        equal_left,
        &[builtin_with_menubar],
    ));

    // Reverse direction (2x -> 1x): still tucks once center/point area crosses
    // onto the 1x neighbor so WindowServer does not refile the window's Space.
    assert!(!lies_mostly_elsewhere(
        at(-299, 100, 600, 500),
        builtin_2x,
        &[external_1x],
    ));
    assert!(lies_mostly_elsewhere(
        at(-301, 100, 600, 500),
        builtin_2x,
        &[external_1x],
    ));
}

/// On a 1x non-HiDPI external display to the left of a 2x Retina built-in
/// display, a partially visible column that hangs ~33% across the shared edge
/// has more backing pixels on the 2x display than on its own 1x display. The
/// engine must tuck it cleanly (and emit its `EdgeSlice`) instead of leaving
/// it straddling the edge where macOS flips its screen and bounces it onto
/// its neighbor. A column with only ~90 pt of overhang still stays visible.
#[test]
fn a_column_on_a_1x_display_tucks_when_a_2x_neighbor_has_more_backing_pixels() {
    let external = IRect::new(-1920, -412, 0, 668);
    let builtin = IRect::new(0, 0, 1470, 956);
    let mut harness = TestHarness::new()
        .with_display(EXT_DISPLAY_ID, external, vec![EXT_WORKSPACE_ID])
        .with_display_scale(EXT_DISPLAY_ID, 1.0)
        .with_display(TEST_DISPLAY_ID, builtin, vec![TEST_WORKSPACE_ID])
        .with_display_scale(TEST_DISPLAY_ID, 2.0)
        .with_workspace_window(10, EXT_WORKSPACE_ID, |window| {
            window.frame = IRect::new(-1920, -382, -1920 + 1263, 668);
        })
        .with_workspace_window(11, EXT_WORKSPACE_ID, |window| {
            window.frame = IRect::new(-657, -382, -657 + 988, 668);
        });
    harness.mock_state.os_activate_display(EXT_DISPLAY_ID);
    harness.run(vec![Event::MenuOpened { window_id: 10 }]);
    harness.advance(SETTLE);

    let music = frame(harness.world(), 11);
    assert!(
        music.intersect(builtin).is_empty(),
        "1x column overhanging 33% into 2x neighbor must tuck clear of 2x display: {music:?}"
    );
    assert_eq!(
        (
            music.intersect(external).min.x,
            music.intersect(external).width(),
        ),
        (external.min.x, 1),
        "tucked column should sit 1 pt inside the free bottom-left corner: {music:?}"
    );
    let entity = find_window_entity(11, harness.world());
    let slice = harness
        .world()
        .get::<crate::ecs::shared_edge::EdgeSlice>(entity)
        .expect("tucked column must expose an EdgeSlice for its visible portion on the 1x display");
    assert_eq!(slice.on_screen.max.x, external.max.x);
    assert!(slice.on_screen.width() > 600);

    // Now test a column whose overhang onto the 2x display is small enough
    // (~90 pt) that the 1x display still owns more backing pixels: it stays
    // visible on-screen without tucking.
    let mut narrow_overhang = TestHarness::new()
        .with_display(EXT_DISPLAY_ID, external, vec![EXT_WORKSPACE_ID])
        .with_display_scale(EXT_DISPLAY_ID, 1.0)
        .with_display(TEST_DISPLAY_ID, builtin, vec![TEST_WORKSPACE_ID])
        .with_display_scale(TEST_DISPLAY_ID, 2.0)
        .with_workspace_window(20, EXT_WORKSPACE_ID, |window| {
            window.frame = IRect::new(-1920, -382, -1920 + 748, 668);
        })
        .with_workspace_window(21, EXT_WORKSPACE_ID, |window| {
            window.frame = IRect::new(-1172, -382, -1172 + 1263, 668);
        });
    narrow_overhang
        .mock_state
        .os_activate_display(EXT_DISPLAY_ID);
    narrow_overhang.run(vec![Event::MenuOpened { window_id: 20 }]);
    narrow_overhang.advance(SETTLE);

    let beeper = frame(narrow_overhang.world(), 21);
    assert_eq!(beeper.min.x, -1172);
    let entity21 = find_window_entity(21, narrow_overhang.world());
    assert!(
        narrow_overhang
            .world()
            .get::<crate::ecs::shared_edge::EdgeSlice>(entity21)
            .is_none(),
        "small overhang that keeps more backing pixels on 1x display should stay visible"
    );
}

/// Switching a side-by-side external display from 2x `HiDPI` to 1x `LoDPI` at the
/// same logical resolution updates its backing scale and tucks an overhanging
/// column that now has more backing pixels on the 2x built-in neighbor.
#[test]
fn switching_display_from_2x_to_1x_at_same_resolution_tucks_overhanging_column() {
    let external = IRect::new(-1920, -412, 0, 668);
    let builtin = IRect::new(0, 0, 1470, 956);
    let mut harness = TestHarness::new()
        .with_display(EXT_DISPLAY_ID, external, vec![EXT_WORKSPACE_ID])
        .with_display_scale(EXT_DISPLAY_ID, 2.0)
        .with_display(TEST_DISPLAY_ID, builtin, vec![TEST_WORKSPACE_ID])
        .with_display_scale(TEST_DISPLAY_ID, 2.0)
        .with_workspace_window(10, EXT_WORKSPACE_ID, |window| {
            window.frame = IRect::new(-1920, -382, -1920 + 1263, 668);
        })
        .with_workspace_window(11, EXT_WORKSPACE_ID, |window| {
            window.frame = IRect::new(-657, -382, -657 + 988, 668);
        });
    harness.mock_state.os_activate_display(EXT_DISPLAY_ID);
    harness.run(vec![Event::MenuOpened { window_id: 10 }]);
    harness.advance(SETTLE);

    // At 2x beside 2x, 657 pt on external beats 331 pt on built-in: stays visible.
    let before = frame(harness.world(), 11);
    assert_eq!(before.min.x, -657);

    // Switch external display from 2x to 1x without changing logical bounds.
    harness.mock_state.set_display_scale(EXT_DISPLAY_ID, 1.0);
    harness
        .world()
        .write_message::<Event>(Event::DisplayConfigured {
            display_id: EXT_DISPLAY_ID,
        });
    harness.advance(SETTLE);

    let after = frame(harness.world(), 11);
    assert!(
        after.intersect(builtin).is_empty(),
        "after switching to 1x, overhanging column must tuck clear of 2x neighbor: {after:?}"
    );
    assert_eq!(
        (
            after.intersect(external).min.x,
            after.intersect(external).width(),
        ),
        (external.min.x, 1)
    );

    // Switching back from 1x to 2x brings the tucked column back on screen.
    harness.mock_state.set_display_scale(EXT_DISPLAY_ID, 2.0);
    harness
        .world()
        .write_message::<Event>(Event::DisplayConfigured {
            display_id: EXT_DISPLAY_ID,
        });
    harness.advance(SETTLE);

    let restored = frame(harness.world(), 11);
    assert_eq!(restored.min.x, -657);
    let entity11 = find_window_entity(11, harness.world());
    assert!(
        harness
            .world()
            .get::<crate::ecs::shared_edge::EdgeSlice>(entity11)
            .is_none(),
        "returning external display to 2x should untuck the column"
    );
}

/// Before `reconcile_displays` reads a scale-only change (2x -> 1x at the same
/// logical bounds), `arrangement_read()` sees the backing-scale mismatch and
/// suppresses `answer_foreign_move` so the engine does not fight a macOS bounce
/// back and forth; once `DisplayConfigured` reconciles, the column tucks cleanly.
#[test]
fn stale_backing_scale_skips_foreign_move_answers_until_reconcile() {
    let external = IRect::new(-1920, -412, 0, 668);
    let builtin = IRect::new(0, 0, 1470, 956);
    let mut harness = TestHarness::new()
        .with_display(EXT_DISPLAY_ID, external, vec![EXT_WORKSPACE_ID])
        .with_display_scale(EXT_DISPLAY_ID, 2.0)
        .with_display(TEST_DISPLAY_ID, builtin, vec![TEST_WORKSPACE_ID])
        .with_display_scale(TEST_DISPLAY_ID, 2.0)
        .with_workspace_window(10, EXT_WORKSPACE_ID, |window| {
            window.frame = IRect::new(-1920, -382, -1920 + 1263, 668);
        })
        .with_workspace_window(11, EXT_WORKSPACE_ID, |window| {
            window.frame = IRect::new(-657, -382, -657 + 988, 668);
        });
    harness.mock_state.os_activate_display(EXT_DISPLAY_ID);
    harness.run(vec![Event::MenuOpened { window_id: 10 }]);
    harness.advance(SETTLE);
    assert_eq!(frame(harness.world(), 11).min.x, -657);

    // OS switches external display from 2x to 1x at the same bounds and bounces
    // window 11 leftward before `DisplayConfigured` reconciles.
    harness.mock_state.set_display_scale(EXT_DISPLAY_ID, 1.0);
    harness
        .mock_state
        .os_move_window(11, bevy::math::IVec2::new(-722, -382));
    harness.run(vec![Event::WindowMoved { window_id: 11 }]);
    harness.advance(Duration::from_millis(200));

    // Must NOT have answered the foreign move back to -657 while scale is stale.
    let mut os_after_move = None;
    harness
        .mock_state
        .update_window(11, |window| os_after_move = Some(window.frame));
    assert_eq!(
        os_after_move.unwrap().min.x,
        -722,
        "engine must not bounce window back to -657 while stored backing_scale is stale"
    );

    // Once DisplayConfigured settles, the engine reads 1x and tucks window 11.
    harness
        .world()
        .write_message::<Event>(Event::DisplayConfigured {
            display_id: EXT_DISPLAY_ID,
        });
    harness.advance(SETTLE);
    let tucked = frame(harness.world(), 11);
    assert!(
        tucked.intersect(builtin).is_empty(),
        "reconciling 1x scale must tuck window 11 clear of 2x display: {tucked:?}"
    );
}

/// Mirrored displays share the same physical bounds under distinct display IDs.
/// They must be excluded from `other_footprints` so tiled columns on the display
/// stay visible instead of tucking against their own mirror.
#[test]
fn mirrored_displays_with_same_bounds_do_not_tuck_columns() {
    let shared = IRect::new(0, 0, 1440, 900);
    let mut harness = TestHarness::new()
        .with_display(TEST_DISPLAY_ID, shared, vec![TEST_WORKSPACE_ID])
        .with_display_scale(TEST_DISPLAY_ID, 2.0)
        .with_display(EXT_DISPLAY_ID, shared, vec![EXT_WORKSPACE_ID])
        .with_display_scale(EXT_DISPLAY_ID, 2.0)
        .with_window(0, |window| {
            window.frame = IRect::new(0, TEST_MENUBAR_HEIGHT, 720, 900);
        })
        .with_window(1, |window| {
            window.frame = IRect::new(720, TEST_MENUBAR_HEIGHT, 1440, 900);
        });
    harness.run(vec![Event::MenuOpened { window_id: 0 }]);
    harness.advance(SETTLE);

    let first = frame(harness.world(), 0);
    let second = frame(harness.world(), 1);
    assert_eq!(first.min, bevy::math::IVec2::new(0, TEST_MENUBAR_HEIGHT));
    assert_eq!(second.min, bevy::math::IVec2::new(720, TEST_MENUBAR_HEIGHT));
    for id in [0, 1] {
        let entity = find_window_entity(id, harness.world());
        assert!(
            harness
                .world()
                .get::<crate::ecs::shared_edge::EdgeSlice>(entity)
                .is_none(),
            "mirrored display must not tuck column {id}"
        );
    }
}

/// On a taller display (`2048x1332`) beside a shorter, vertically offset
/// neighbor (`(-1920, -408)..(0, 672)`), a tall column whose titlebar crosses
/// halfway onto the shorter neighbor is lifted and shrunk into the neighbor's
/// Space by `AppKit` even though total point area still favors the home
/// display. The engine must tuck that column before its titlebar crosses
/// halfway onto the shorter neighbor (both on swipe and on animated focus
/// slide-out), and untuck it once less than half overhangs.
#[test]
fn tall_column_tucks_before_shorter_side_by_side_neighbor_claims_titlebar() {
    let external = IRect::new(-1920, -434, 0, 646);
    let laptop = IRect::new(0, 0, 2048, 1332);
    let mut harness = TestHarness::new()
        .with_display(EXT_DISPLAY_ID, external, vec![EXT_WORKSPACE_ID])
        .with_display_scale(EXT_DISPLAY_ID, 1.0)
        .with_display(TEST_DISPLAY_ID, laptop, vec![TEST_WORKSPACE_ID])
        .with_display_scale(TEST_DISPLAY_ID, 1.0)
        .with_workspace_window(10, TEST_WORKSPACE_ID, |window| {
            window.frame = IRect::new(0, TEST_MENUBAR_HEIGHT, 1347, 1332);
        })
        .with_workspace_window(11, TEST_WORKSPACE_ID, |window| {
            window.frame = IRect::new(1347, TEST_MENUBAR_HEIGHT, 1347 + 1933, 1332);
        });
    harness.mock_state.os_activate_display(TEST_DISPLAY_ID);
    harness.run(vec![Event::MenuOpened { window_id: 11 }]);
    harness.advance(SETTLE);

    // Move strip so column 10 (width 1347, height 1312) sits at x = -800
    // (800 pt on Display 3, 547 pt on Display 1): center.y = 676 > 646 and
    // total point area still favors Display 1 (717,664 vs 500,800), yet more
    // than half of column 10's titlebar is on Display 3 and 1312 > 1060.
    let (strip, strip_y) = harness
        .world()
        .query_filtered::<(Entity, &LayoutStrip, &crate::ecs::Position), With<SelectedVirtualMarker>>()
        .iter(harness.world())
        .find(|(_, s, _)| s.id() == TEST_WORKSPACE_ID)
        .map(|(e, _, p)| (e, p.0.y))
        .unwrap();
    harness
        .world()
        .entity_mut(strip)
        .insert(crate::ecs::Position(bevy::math::IVec2::new(-800, strip_y)));
    harness.advance(SETTLE);

    let in_dead_zone = frame(harness.world(), 10);
    assert_eq!(in_dead_zone.width(), 1347);
    assert!(
        in_dead_zone.intersect(external).is_empty(),
        "tall column at x=-800 must tuck clear of shorter neighbor before AppKit lifts it onto Display 3: {in_dead_zone:?}"
    );
    let entity10 = find_window_entity(10, harness.world());
    assert!(
        harness
            .world()
            .get::<crate::ecs::shared_edge::EdgeSlice>(entity10)
            .is_some(),
        "tucked tall column at x=-800 must expose an EdgeSlice"
    );

    // Moving the strip slightly right to x = -600 (600 pt on Display 3 vs 747 pt
    // on Display 1) keeps the titlebar mostly on Display 1: column 10 stays visible.
    harness
        .world()
        .entity_mut(strip)
        .insert(crate::ecs::Position(bevy::math::IVec2::new(-600, strip_y)));
    harness.advance(SETTLE);
    let visible = frame(harness.world(), 10);
    assert_eq!(visible.min.x, -600);
    assert!(
        harness
            .world()
            .get::<crate::ecs::shared_edge::EdgeSlice>(entity10)
            .is_none(),
        "column with <50% overhang onto shorter neighbor must stay visible"
    );
}

/// Exact thresholds measured against `AppKit` (`NSWindow.setFrameOrigin:` and
/// `SLSCopySpacesForWindows`) on a `2048x1332` display beside a vertically
/// offset `1920x1080` (`visible` height `1050`) neighbor:
/// - a tall window (`h > 1050`) flips once its top edge crosses halfway onto
///   the shorter neighbor (`-669` stays, `-670` flips for width `1339`;
///   `-505` stays, `-506` flips for even width `1012`),
/// - a window that fits within the neighbor's visible height (`h == 1050`) or
///   whose titlebar sits below the neighbor's bottom edge is not claimed early,
/// - `os_visible_bounds` ignores `menubar_height_override` and accounts for a
///   visible Dock on the neighbor.
#[test]
fn titlebar_constraint_threshold_matches_macos_for_taller_beside_shorter() {
    use crate::ecs::DockPosition;
    use crate::ecs::layout::{DisplayFootprint, lies_mostly_elsewhere};

    let laptop = DisplayFootprint::of(
        &crate::manager::Display::new(TEST_DISPLAY_ID, IRect::new(0, 0, 2048, 1332), 46),
        None,
    );
    let mut external_display =
        crate::manager::Display::new(EXT_DISPLAY_ID, IRect::new(-1920, -408, 0, 672), 30);
    // Even if the user overrides Paneru's menubar height to 0, macOS still
    // constrains windows to the real 1050 pt visible work area.
    external_display.set_menubar_height_override(Some(0));
    let external = DisplayFootprint::of(&external_display, None);
    assert_eq!(external.visible, IRect::new(-1920, -378, 0, 672));

    let at = |x: i32, y: i32, w: i32, h: i32| IRect::new(x, y, x + w, y + h);

    // Cape (1339x1272 at y=53): flips at x=-670 (-ceil(1339/2)).
    assert!(!lies_mostly_elsewhere(
        at(-669, 53, 1339, 1272),
        laptop,
        &[external],
    ));
    assert!(lies_mostly_elsewhere(
        at(-670, 53, 1339, 1272),
        laptop,
        &[external],
    ));
    assert!(lies_mostly_elsewhere(
        at(-800, 53, 1339, 1272),
        laptop,
        &[external],
    ));

    // Notes (1012x1272 at y=53): exact 50/50 tie at x=-506 breaks safely toward
    // tucking so it holds even if the neighbor is primary.
    assert!(!lies_mostly_elsewhere(
        at(-505, 53, 1012, 1272),
        laptop,
        &[external],
    ));
    assert!(lies_mostly_elsewhere(
        at(-506, 53, 1012, 1272),
        laptop,
        &[external],
    ));

    // Isolate the height > neighbor.visible.height() threshold in the dead zone
    // (y=200 so center.y >= 690 > 672 and full-window area still favors laptop):
    // height == 1050 stays false, height == 1051 flips to true.
    assert!(!lies_mostly_elsewhere(
        at(-600, 200, 1100, 1050),
        laptop,
        &[external],
    ));
    assert!(lies_mostly_elsewhere(
        at(-600, 200, 1100, 1051),
        laptop,
        &[external],
    ));

    // A bottom Dock on the neighbor reduces its visible height further
    // (1050 - 70 = 980): height == 980 stays false, height == 981 flips to true.
    let external_with_dock =
        DisplayFootprint::of(&external_display, Some(&DockPosition::Bottom(70)));
    assert_eq!(external_with_dock.visible.height(), 980);
    assert!(!lies_mostly_elsewhere(
        at(-600, 200, 1100, 980),
        laptop,
        &[external_with_dock],
    ));
    assert!(lies_mostly_elsewhere(
        at(-600, 200, 1100, 981),
        laptop,
        &[external_with_dock],
    ));

    // Titlebar below the neighbor's bottom edge (y=675 >= 672): unaffected.
    assert!(!lies_mostly_elsewhere(
        at(-600, 675, 1100, 1100),
        laptop,
        &[external],
    ));
}

/// During an animated focus scroll (`Slide::Leaving` with `shared_edge_slices`
/// off), `step_in_view` must stop stepping a tall column before its titlebar
/// crosses halfway onto a shorter neighbor and tuck it cleanly instead of
/// stepping into the `AppKit` lift dead zone.
#[test]
fn leaving_slide_tucks_tall_column_before_titlebar_dead_zone() {
    let external = IRect::new(-1920, -434, 0, 646);
    let laptop = IRect::new(0, 0, 2048, 1332);
    let mut harness = TestHarness::new()
        .with_display(EXT_DISPLAY_ID, external, vec![EXT_WORKSPACE_ID])
        .with_display_scale(EXT_DISPLAY_ID, 1.0)
        .with_display(TEST_DISPLAY_ID, laptop, vec![TEST_WORKSPACE_ID])
        .with_display_scale(TEST_DISPLAY_ID, 1.0)
        .with_workspace_window(10, TEST_WORKSPACE_ID, |window| {
            window.frame = IRect::new(0, TEST_MENUBAR_HEIGHT, 1347, 1332);
        })
        .with_workspace_window(11, TEST_WORKSPACE_ID, |window| {
            window.frame = IRect::new(1347, TEST_MENUBAR_HEIGHT, 1347 + 1933, 1332);
        });
    harness.mock_state.os_activate_display(TEST_DISPLAY_ID);
    harness.run(vec![Event::MenuOpened { window_id: 10 }]);
    harness.advance(SETTLE);
    assert_eq!(frame(harness.world(), 10).min.x, 0);

    // Focus east to window 11 so window 10 slides left off Display 1.
    harness.world().write_message(Event::Command {
        command: Command::Window(Operation::Focus(Direction::East)),
    });
    for _ in 0..80 {
        harness.advance(Duration::from_millis(16));
        let rect = frame(harness.world(), 10);
        assert!(
            !(rect.min.x <= -674 && rect.min.y < external.max.y),
            "window 10 must never step untucked into the AppKit titlebar-lift zone: {rect:?}"
        );
    }
    let settled = frame(harness.world(), 10);
    assert!(
        settled.intersect(external).is_empty(),
        "window 10 must settle tucked clear of shorter neighbor: {settled:?}"
    );
}

/// Rescaling an unfocused display (for example shrinking the laptop from
/// `2048x1332` to `1280x800`, or growing it to `2560x1664`, while System
/// Settings stays focused on the neighboring display) must scale that
/// display's strip scroll offset along with its column widths. Without scaling
/// the scroll offset, shrinking leaves the rightmost column clipped on the
/// left with empty desktop on the right, and growing shifts the columns away
/// from the right edge.
#[test]
fn rescaling_unfocused_display_scales_strip_scroll_offset() {
    let external = IRect::new(-1920, -408, 0, 672);
    let laptop_2048 = IRect::new(0, 0, 2048, 1332);
    let laptop_1280 = IRect::new(0, 0, 1280, 800);
    let laptop_2560 = IRect::new(0, 0, 2560, 1664);

    let mut harness = TestHarness::new()
        .with_display(EXT_DISPLAY_ID, external, vec![EXT_WORKSPACE_ID])
        .with_display(TEST_DISPLAY_ID, laptop_2048, vec![TEST_WORKSPACE_ID])
        .with_workspace_window(10, TEST_WORKSPACE_ID, |window| {
            window.frame = IRect::new(0, TEST_MENUBAR_HEIGHT, 1087, 1332);
        })
        .with_workspace_window(11, TEST_WORKSPACE_ID, |window| {
            window.frame = IRect::new(1087, TEST_MENUBAR_HEIGHT, 1087 + 1558, 1332);
        })
        .with_workspace_window(12, TEST_WORKSPACE_ID, |window| {
            window.frame = IRect::new(1087 + 1558, TEST_MENUBAR_HEIGHT, 1087 + 1558 + 1085, 1332);
        })
        .with_workspace_window(100, EXT_WORKSPACE_ID, |window| {
            window.frame = IRect::new(-1920, -388, -1172, 672);
        });

    // Focus the rightmost column (window 12, Finder) on Display 1 so the strip
    // is scrolled to its right end (Cape + Finder visible, Notes tucked), then
    // focus System Settings (window 100) on Display 3 so Display 1 is unfocused.
    harness.mock_state.os_activate_display(TEST_DISPLAY_ID);
    harness.run(vec![
        Event::MenuOpened { window_id: 10 },
        Event::Command {
            command: Command::Window(Operation::Focus(Direction::Last)),
        },
    ]);
    harness.advance(SETTLE);
    assert_eq!(frame(harness.world(), 12).max.x, 2048);

    harness.mock_state.os_activate_display(EXT_DISPLAY_ID);
    harness
        .world()
        .write_message(Event::MenuOpened { window_id: 100 });
    harness.advance(SETTLE);

    // Shrink unfocused Display 1 from 2048x1332 -> 1280x800.
    harness
        .mock_state
        .add_display(TEST_DISPLAY_ID, laptop_1280, vec![TEST_WORKSPACE_ID]);
    harness.world().write_message(Event::DisplayResized {
        display_id: TEST_DISPLAY_ID,
    });
    harness.advance(SETTLE);

    let finder_1280 = frame(harness.world(), 12);
    let cape_1280 = frame(harness.world(), 11);
    assert!(
        finder_1280.min.x >= 0,
        "rightmost column must not clip past left edge after shrink: {finder_1280:?}"
    );
    assert!(
        (finder_1280.max.x - 1280).abs() <= 2,
        "rightmost column must stay flush with right edge (no empty desktop gap): {finder_1280:?}"
    );
    assert!(
        !cape_1280.intersect(laptop_1280).is_empty() && cape_1280.max.x == finder_1280.min.x,
        "neighboring column Cape must stay visible beside Finder at 1280x800: cape={cape_1280:?} finder={finder_1280:?}"
    );

    // Now grow unfocused Display 1 from 1280x800 -> 2560x1664.
    harness
        .mock_state
        .add_display(TEST_DISPLAY_ID, laptop_2560, vec![TEST_WORKSPACE_ID]);
    harness.world().write_message(Event::DisplayResized {
        display_id: TEST_DISPLAY_ID,
    });
    harness.advance(SETTLE);

    let finder_2560 = frame(harness.world(), 12);
    let cape_2560 = frame(harness.world(), 11);
    assert!(
        (finder_2560.max.x - 2560).abs() <= 4,
        "rightmost column must stay flush with right edge after growing to 2560x1664: {finder_2560:?}"
    );
    assert_eq!(
        cape_2560.max.x, finder_2560.min.x,
        "Cape and Finder must remain adjacent after growing to 2560x1664"
    );
}

/// Hiding a side Dock during a display reconcile pass on an unchanged-width
/// display settles the leftmost column cleanly at `x = 0` without clipping.
#[test]
fn side_dock_change_during_display_reconcile_does_not_double_shift_strip() {
    use crate::manager::DockFrame;

    let display = IRect::new(0, 0, 1920, 1080);
    let left_dock = DockFrame::Shown(IRect::new(10, 200, 74, 880));
    let mut harness = TestHarness::new()
        .with_display(TEST_DISPLAY_ID, display, vec![TEST_WORKSPACE_ID])
        .with_workspace_window(10, TEST_WORKSPACE_ID, |window| {
            window.frame = IRect::new(70, TEST_MENUBAR_HEIGHT, 970, 1080);
        })
        .with_workspace_window(11, TEST_WORKSPACE_ID, |window| {
            window.frame = IRect::new(970, TEST_MENUBAR_HEIGHT, 1920, 1080);
        });
    harness.mock_state.os_set_dock_frame(Some(left_dock));
    harness.run(vec![Event::MenuOpened { window_id: 10 }]);
    harness.advance(SETTLE);
    assert_eq!(frame(harness.world(), 10).min.x, 70);

    // Hide the left Dock and trigger a display reconcile on the unchanged 1920x1080 display.
    harness
        .mock_state
        .os_set_dock_frame(Some(DockFrame::AutoHidden));
    harness.world().write_message(Event::DisplayConfigured {
        display_id: TEST_DISPLAY_ID,
    });
    harness.advance(SETTLE);

    let left_after = frame(harness.world(), 10);
    assert_eq!(
        left_after.min.x, 0,
        "hiding a left Dock during display reconcile must shift strip once to x=0, not double-shift: {left_after:?}"
    );
}

/// When both the display width and a side Dock change in the same reconcile
/// pass (e.g. `2048 -> 1280` while `Left(70)` hides) on an unfocused display
/// whose rightmost column has a `WidthLimits` minimum wider than its scaled
/// share, the strip scales cleanly and settles flush with the right edge.
#[test]
fn simultaneous_display_shrink_and_side_dock_hide_lands_without_double_shift_or_overflow() {
    use crate::ecs::WidthLimits;
    use crate::manager::DockFrame;

    let external = IRect::new(-1920, -408, 0, 672);
    let laptop_2048 = IRect::new(0, 0, 2048, 1332);
    let laptop_1280 = IRect::new(0, 0, 1280, 800);
    let left_dock = DockFrame::Shown(IRect::new(10, 200, 74, 880));

    let mut harness = TestHarness::new()
        .with_display(EXT_DISPLAY_ID, external, vec![EXT_WORKSPACE_ID])
        .with_display(TEST_DISPLAY_ID, laptop_2048, vec![TEST_WORKSPACE_ID])
        .with_workspace_window(10, TEST_WORKSPACE_ID, |window| {
            window.frame = IRect::new(70, TEST_MENUBAR_HEIGHT, 70 + 1000, 1332);
        })
        .with_workspace_window(11, TEST_WORKSPACE_ID, |window| {
            window.frame = IRect::new(70 + 1000, TEST_MENUBAR_HEIGHT, 70 + 1000 + 1000, 1332);
        })
        .with_workspace_window(12, TEST_WORKSPACE_ID, |window| {
            window.frame = IRect::new(70 + 2000, TEST_MENUBAR_HEIGHT, 70 + 2000 + 978, 1332);
        })
        .with_workspace_window(100, EXT_WORKSPACE_ID, |window| {
            window.frame = IRect::new(-1920, -388, -1172, 672);
        });
    harness.mock_state.os_set_dock_frame(Some(left_dock));
    harness.mock_state.os_activate_display(TEST_DISPLAY_ID);
    harness.run(vec![
        Event::MenuOpened { window_id: 10 },
        Event::Command {
            command: Command::Window(Operation::Focus(Direction::Last)),
        },
    ]);
    harness.advance(SETTLE);
    assert_eq!(frame(harness.world(), 12).max.x, 2048);

    // Give column 12 a minimum width of 800 (wider than its ~630 pt scaled share at 1280).
    let entity12 = find_window_entity(12, harness.world());
    harness.world().entity_mut(entity12).insert(WidthLimits {
        min: Some(800),
        max: None,
    });
    harness.mock_state.update_window(12, |window| {
        window.minimum_size = Some(bevy::math::IVec2::new(800, 200));
    });

    // Focus external display so Display 1 is unfocused.
    harness.mock_state.os_activate_display(EXT_DISPLAY_ID);
    harness
        .world()
        .write_message(Event::MenuOpened { window_id: 100 });
    harness.advance(SETTLE);

    // Shrink Display 1 to 1280x800 AND hide the left Dock in the same reconcile pass.
    harness
        .mock_state
        .os_set_dock_frame(Some(DockFrame::AutoHidden));
    harness
        .mock_state
        .add_display(TEST_DISPLAY_ID, laptop_1280, vec![TEST_WORKSPACE_ID]);
    harness.world().write_message(Event::DisplayResized {
        display_id: TEST_DISPLAY_ID,
    });
    harness.advance(SETTLE);

    let right_col = frame(harness.world(), 12);
    assert_eq!(right_col.width(), 800);
    assert!(
        (right_col.max.x - 1280).abs() <= 2,
        "rightmost column with MinimumWidth must land flush with right edge without double shift or overflow: {right_col:?}"
    );
    assert!(
        right_col.min.x >= 0,
        "rightmost column must not clip past x=0: {right_col:?}"
    );
}
