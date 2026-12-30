use bevy::prelude::*;

use crate::assert_window_size;
use crate::commands::Command;
use crate::config::{Config, MainOptions};
use crate::ecs::layout::LayoutStrip;
use crate::ecs::{ActiveWorkspaceMarker, Bounds, SpawnWindowTrigger};
use crate::events::Event;
use crate::platform::WinID;

use super::*;

fn spawn_matching_native_tab(harness: &mut TestHarness, window_id: WinID) {
    let leader = harness.window_entity(window_id);
    let frame = harness
        .world()
        .get::<Window>(leader)
        .map(|window| window.frame())
        .expect("frame should exist");
    let window =
        harness
            .mock_state
            .spawn_window(TEST_PROCESS_ID, TEST_WORKSPACE_ID, window_id + 1, frame);

    // The previous window should now not be visible on screen.
    harness.mock_state.window_visible(window_id, false);

    harness.world().trigger(SpawnWindowTrigger(vec![window]));
}

#[test]
fn test_native_tab_detection() {
    let mut harness = TestHarness::new().with_windows(1);
    harness.settle();
    let _ = harness.mock_state.take_focus_ops();
    spawn_matching_native_tab(&mut harness, 0);
    harness.settle();

    let world = harness.world();
    let follower = find_window_entity(0, world);
    let leader = find_window_entity(1, world);
    let strip = world
        .query::<&LayoutStrip>()
        .single(world)
        .expect("getting layout strip");
    assert!(strip.tabbed(follower));
    assert!(strip.tabbed(leader));
    crate::assert_focused!(world, 1);
    assert_eq!(
        harness.mock_state.take_focus_ops(),
        vec![],
        "new native tab must mirror focus in ECS without sending SkyLight deactivate to the hidden sibling tab"
    );
}

#[test]
fn test_layout_op_place_keeps_native_tabs_together() {
    use crate::types::windowset::LayoutOp;
    use crate::{assert_not_on_workspace, assert_on_workspace};

    let mut harness = TestHarness::new().with_windows(1).with_display(
        EXT_DISPLAY_ID,
        IRect::new(
            TEST_DISPLAY_WIDTH,
            0,
            TEST_DISPLAY_WIDTH + EXT_DISPLAY_WIDTH,
            EXT_DISPLAY_HEIGHT,
        ),
        vec![EXT_WORKSPACE_ID],
    );
    harness.settle();
    spawn_matching_native_tab(&mut harness, 0);
    harness.settle();

    let tab = harness.window_entity(1);
    let world = harness.world();
    assert!(
        world
            .query::<&LayoutStrip>()
            .iter(world)
            .any(|strip| strip.tabbed(tab))
    );

    harness.run_event(Event::Command {
        command: Command::Layout(vec![LayoutOp::Place {
            window: 1,
            space: EXT_WORKSPACE_ID,
            workspace: 1,
            index: 0,
        }]),
    });

    let tab = harness.window_entity(1);
    let world = harness.world();
    assert!(
        world
            .query::<&LayoutStrip>()
            .iter(world)
            .any(|strip| strip.id() == EXT_WORKSPACE_ID && strip.tabbed(tab))
    );
    for window in [0, 1] {
        assert_on_workspace!(world, window, EXT_WORKSPACE_ID);
        assert_not_on_workspace!(world, window, TEST_WORKSPACE_ID);
    }
}

#[test]
fn test_native_tab_resize_syncs_sibling_size() {
    let mut harness = TestHarness::new().with_windows(1);
    harness.settle();
    spawn_matching_native_tab(&mut harness, 0);
    harness.settle();

    let tab_one = harness.window_entity(1);
    {
        let world = harness.world();
        let mut query = world.query::<&mut Bounds>();
        let mut bounds = query.get_mut(world, tab_one).expect("tab bounds missing");
        bounds.0.x = TEST_WINDOW_WIDTH + 160;
    }
    harness.settle();

    let world = harness.world();
    assert_window_size!(
        world,
        0,
        TEST_WINDOW_WIDTH + 160,
        TEST_DISPLAY_HEIGHT - TEST_MENUBAR_HEIGHT
    );
    assert_window_size!(
        world,
        1,
        TEST_WINDOW_WIDTH + 160,
        TEST_DISPLAY_HEIGHT - TEST_MENUBAR_HEIGHT
    );
}

#[test]
fn test_native_tab_removal_keeps_remaining_window_column() {
    let mut harness = TestHarness::new().with_windows(1);
    harness.settle();
    spawn_matching_native_tab(&mut harness, 0);
    harness.settle();

    let tab_one = harness.window_entity(1);
    harness.world().entity_mut(tab_one).despawn();
    harness.settle();

    let world = harness.world();
    let tab_zero = find_window_entity(0, world);
    let mut query = world.query::<(&LayoutStrip, Has<ActiveWorkspaceMarker>)>();
    let strip = query
        .iter(world)
        .find_map(|(strip, active)| active.then_some(strip))
        .expect("active strip not found");

    assert_eq!(strip.len(), 1, "removing a tab should not empty the column");
    assert_eq!(strip.tab_group(tab_zero), None);
    assert_eq!(strip.index_of(tab_zero).unwrap(), 0);
}

#[test]
fn test_offscreen_same_app_same_width_different_frame_not_tabbed() {
    // Regression: a same-app sibling that happens to be off-screen (scrolled out of
    // the strip, on another space, etc.) with merely the same width as the new
    // window must not be misidentified as a native tab. Real native tabs share the
    // leader's full frame; partial matches must not trigger conversion.
    let mut harness = TestHarness::new().with_windows(1);
    harness.settle();

    let leader = harness.window_entity(0);
    let leader_frame = harness
        .world()
        .get::<Window>(leader)
        .map(|window| window.frame())
        .expect("frame should exist");

    // Same width as the leader, but a different origin and a different
    // height - what a freshly-spawned same-app window typically looks like.
    let mut frame = leader_frame;
    frame.min.y += 50;
    frame.max.y = frame.min.y + leader_frame.height() / 2;

    let window = harness
        .mock_state
        .spawn_window(TEST_PROCESS_ID, TEST_WORKSPACE_ID, 1, frame);
    // Pretend the existing window is off-screen so the only thing preventing
    // a false positive is the frame check.
    harness.mock_state.window_visible(0, false);
    harness.world().trigger(SpawnWindowTrigger(vec![window]));
    harness.settle();

    let world = harness.world();
    let leader = find_window_entity(0, world);
    let new_window = find_window_entity(1, world);
    let strip = world
        .query::<&LayoutStrip>()
        .single(world)
        .expect("getting layout strip");
    assert!(!strip.tabbed(leader));
    assert!(!strip.tabbed(new_window));
    assert_eq!(
        strip.len(),
        2,
        "non-matching frames must get their own column"
    );
}

#[test]
fn test_disable_native_tabs_skips_detection() {
    // Setting `disable_native_tabs = true` must short-circuit the detector even
    // when the new window's frame matches the leader exactly.
    let options = MainOptions {
        disable_native_tabs: Some(true),
        ..MainOptions::default()
    };
    let config: Config = (options, vec![]).into();

    let mut harness = TestHarness::new().with_config(config).with_windows(1);
    harness.settle();
    spawn_matching_native_tab(&mut harness, 0);
    harness.settle();

    let world = harness.world();
    let leader = find_window_entity(0, world);
    let new_window = find_window_entity(1, world);
    let strip = world
        .query::<&LayoutStrip>()
        .single(world)
        .expect("getting layout strip");
    assert!(!strip.tabbed(leader));
    assert!(!strip.tabbed(new_window));
    assert_eq!(
        strip.len(),
        2,
        "detector must be disabled - windows stay in separate columns"
    );
}

#[test]
fn test_same_app_same_frame_native_tab_reuses_existing_column() {
    let mut harness = TestHarness::new().with_windows(1);
    harness.settle();
    spawn_matching_native_tab(&mut harness, 0);
    harness.settle();

    let world = harness.world();
    let tab_zero = find_window_entity(0, world);
    let tab_one = find_window_entity(1, world);
    let mut query = world.query::<(&LayoutStrip, Has<ActiveWorkspaceMarker>)>();
    let strip = query
        .iter(world)
        .find_map(|(strip, active)| active.then_some(strip))
        .expect("active strip not found");

    assert_eq!(strip.len(), 1, "native tab should not add a column");
    assert_eq!(strip.tab_group(tab_zero), Some(vec![tab_one, tab_zero]));
    assert_eq!(strip.tab_group(tab_one), Some(vec![tab_one, tab_zero]));
    assert_window_size!(
        world,
        0,
        TEST_WINDOW_WIDTH,
        TEST_DISPLAY_HEIGHT - TEST_MENUBAR_HEIGHT
    );
    assert_window_size!(
        world,
        1,
        TEST_WINDOW_WIDTH,
        TEST_DISPLAY_HEIGHT - TEST_MENUBAR_HEIGHT
    );
}
