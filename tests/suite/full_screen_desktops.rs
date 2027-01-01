//! A window in native full screen is one more stop in the row of desktops.

use std::time::Duration;

use bevy::prelude::*;

use crate::config::Config;
use crate::ecs::NativeFullscreenMarker;
use crate::ecs::layout::LayoutStrip;
use crate::ecs::workspace::row::Row;
use crate::events::Event;
use crate::manager::{Display, Window};
use crate::platform::{Pid, WinID, WorkspaceId};

use super::virtual_workspaces::{desktops, focus_window, run};
use super::*;

const OTHER_APP: Pid = 4242;
const APPS: [Pid; 4] = [TEST_PROCESS_ID, OTHER_APP, FINDER, INPUT_HELPER];
/// Window `id` in full screen is in Space `FULL_SCREEN + id`.
const FULL_SCREEN: WorkspaceId = 100;

fn full_screen_space(id: WinID) -> WorkspaceId {
    FULL_SCREEN + WorkspaceId::try_from(id).expect("a window")
}

/// Three desktops in one Space: windows 0, 1, and 2 on the first, 3 and 10 on
/// the second, and the third is empty. Window 10 is of another app. The first is
/// in view, with the keyboard on window 1.
fn three_desktops() -> TestHarness {
    let mut harness = TestHarness::new()
        .with_windows(4)
        .with_app(OTHER_APP, "other", "OtherApp", |_| {})
        .with_finder();
    harness.settle();
    run(&mut harness, "focus last");
    let frame = IRect::new(0, 0, TEST_WINDOW_WIDTH, TEST_WINDOW_HEIGHT);
    let window = harness
        .mock_state
        .spawn_window(OTHER_APP, TEST_WORKSPACE_ID, 10, frame);
    harness
        .world()
        .trigger(crate::ecs::SpawnWindowTrigger(vec![window]));
    harness.settle();
    harness.mock_state.lag_like_macos(TEST_PROCESS_ID);
    harness.mock_state.set_spaces_follow_focus(true);
    run(&mut harness, "virtualadd");
    run(&mut harness, "virtualadd");
    run(&mut harness, "virtual first");
    for id in [3, 10] {
        focus_window(&mut harness, id);
        run(&mut harness, "virtualsendnum 2");
    }
    focus_window(&mut harness, 1);
    assert_eq!(
        desktops(&mut harness),
        [(vec![0, 1, 2], true), (vec![3, 10], false), (vec![], false)],
        "test setup"
    );
    harness
}

/// Window `id` enters full screen, as with its green button.
fn enter(harness: &mut TestHarness, id: WinID) {
    let space = full_screen_space(id);
    harness.mock_state.update_window(id, |window| {
        window.workspace_id = space;
        window.is_full_screen = true;
        window.frame = IRect::new(0, 0, TEST_DISPLAY_WIDTH, TEST_DISPLAY_HEIGHT);
    });
    harness
        .mock_state
        .activate_workspace(TEST_DISPLAY_ID, space, true);
    harness.mock_state.focus_window(id);
    harness.run_event(Event::SpaceChanged);
    harness.advance(Duration::from_secs(1));
}

/// macOS shows the Space of the desktops again, as after a swipe.
fn swipe_to_the_desktops(harness: &mut TestHarness) {
    harness
        .mock_state
        .show_space(TEST_DISPLAY_ID, TEST_WORKSPACE_ID);
    harness.run_event(Event::SpaceChanged);
    harness.advance(Duration::from_secs(1));
}

/// The row of display `id`: desktops by their number, and full-screen windows
/// by their ID, as in `f10`.
fn row_of(harness: &mut TestHarness, id: u32) -> String {
    let world = harness.world();
    let row = world
        .query::<(&Display, &Row)>()
        .iter(world)
        .find(|(display, _)| display.id() == id)
        .map(|(_, row)| row.strips().to_vec())
        .expect("the display has a row");
    let names = row.into_iter().map(|entity| {
        let strip = world.get::<LayoutStrip>(entity).expect("a strip");
        if world.get::<NativeFullscreenMarker>(entity).is_none() {
            return (strip.virtual_index + 1).to_string();
        }
        let window = strip.all_windows()[0];
        format!("f{}", world.get::<Window>(window).expect("a window").id())
    });
    names.collect::<Vec<_>>().join(" ")
}

fn row(harness: &mut TestHarness) -> String {
    row_of(harness, TEST_DISPLAY_ID)
}

/// A window that enters full screen opens directly right of its desktop, the
/// newest one first. Mutant `full_screen_goes_to_the_end`.
#[test]
fn a_full_screen_window_opens_right_of_its_desktop() {
    let mut harness = three_desktops();
    assert_eq!(row(&mut harness), "1 2 3");
    enter(&mut harness, 1);
    assert_eq!(row(&mut harness), "1 f1 2 3");
    swipe_to_the_desktops(&mut harness);
    enter(&mut harness, 0);
    assert_eq!(row(&mut harness), "1 f0 f1 2 3");
    swipe_to_the_desktops(&mut harness);
    run(&mut harness, "virtualnum 2");
    enter(&mut harness, 10);
    assert_eq!(row(&mut harness), "1 f0 f1 2 f10 3");
    swipe_to_the_desktops(&mut harness);
    run(&mut harness, "virtualadd");
    assert_eq!(row(&mut harness), "1 f0 f1 2 f10 3 4");
}

/// A window that was in full screen before the engine started opens right of
/// the first desktop, wherever macOS has its Space. Mutant
/// `unknown_full_screen_goes_to_the_end`.
#[test]
fn a_full_screen_window_of_before_the_start_opens_right_of_the_first_desktop() {
    for shown in [true, false] {
        let mut harness = three_desktops();
        run(&mut harness, "virtualnum 2");
        enter(&mut harness, 10);
        if !shown {
            swipe_to_the_desktops(&mut harness);
        }
        harness.restart_engine(&APPS, Config::default(), None);
        harness.advance(Duration::from_secs(3));
        assert_eq!(row(&mut harness), "1 f10", "in view: {shown}");
        if shown {
            swipe_to_the_desktops(&mut harness);
        }
        run(&mut harness, "virtualadd");
        run(&mut harness, "virtualadd");
        assert_eq!(row(&mut harness), "1 f10 2 3", "in view: {shown}");
    }
}

/// When a desktop closes, the other entries of the row stay where they are.
#[test]
fn a_closed_desktop_leaves_the_places_of_the_others() {
    let mut harness = three_desktops();
    enter(&mut harness, 1);
    swipe_to_the_desktops(&mut harness);
    run(&mut harness, "virtualnum 2");
    enter(&mut harness, 10);
    swipe_to_the_desktops(&mut harness);
    assert_eq!(row(&mut harness), "1 f1 2 f10 3");
    run(&mut harness, "virtualclose");
    assert_eq!(row(&mut harness), "1 f1 f10 2");
    run(&mut harness, "virtualnum 1");
    run(&mut harness, "virtualclose");
    assert_eq!(row(&mut harness), "f1 f10 1");

    // A desktop that takes over from an empty one on its left takes its place.
    let mut harness = three_desktops();
    run(&mut harness, "virtualadd");
    run(&mut harness, "virtualnum 2");
    enter(&mut harness, 10);
    swipe_to_the_desktops(&mut harness);
    focus_window(&mut harness, 3);
    run(&mut harness, "virtualmovenum 4");
    assert_eq!(row(&mut harness), "1 2 f10 3 4");
    run(&mut harness, "virtualnum 3");
    run(&mut harness, "virtualclose");
    assert_eq!(row(&mut harness), "1 2 f10 3");
}
