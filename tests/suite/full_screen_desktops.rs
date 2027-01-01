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

use super::virtual_workspaces::{all_parked, desktops, focus_window, focused, frames, run};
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

/// What the screen shows: the full-screen window `id`, or desktop `number`
/// with the windows that the user left there and the keyboard on `focus`.
#[derive(Clone, Copy, Debug)]
enum View {
    FullScreen(WinID),
    Desktop(usize, Option<WinID>),
}
use View::{Desktop as On, FullScreen as Video};

#[track_caller]
fn assert_view(harness: &mut TestHarness, view: View) {
    let space = harness.mock_state.shown_space(TEST_DISPLAY_ID);
    let front = harness.mock_state.front_window();
    match view {
        Video(id) => {
            assert_eq!(space, full_screen_space(id), "{view:?}: the Space");
            assert_eq!(front, Some(id), "{view:?}: the keyboard");
            assert_eq!(focused(harness), Some(id), "{view:?}: the focus");
        }
        On(number, focus) => {
            assert_eq!(space, TEST_WORKSPACE_ID, "{view:?}: the Space");
            assert_eq!(front, focus, "{view:?}: the keyboard");
            assert_eq!(focused(harness), focus, "{view:?}: the focus");
            for (index, (windows, shown)) in desktops(harness).into_iter().enumerate() {
                assert_eq!(shown, index + 1 == number, "{view:?}: desktop {index}");
                for id in windows {
                    assert_eq!(all_parked(harness, [id]), !shown, "{view:?}: window {id}");
                }
            }
        }
    }
}

/// Sends a command and runs the one frame that does it.
fn start(harness: &mut TestHarness, argv: &str) {
    let words = format!("window {argv}");
    let words = words.split(' ').collect::<Vec<_>>();
    let command = crate::types::argv::parse_command(&words).expect("a command");
    harness.world().write_message(Event::Command { command });
    harness.app.update();
}

/// Two videos of the first desktop and one of the second are in full screen:
/// `1 f0 f1 2 f10 3`. The first desktop is in view, scrolled to window 2.
fn three_videos() -> TestHarness {
    let mut harness = three_desktops();
    for id in [1, 0] {
        enter(&mut harness, id);
        swipe_to_the_desktops(&mut harness);
    }
    run(&mut harness, "virtualnum 2");
    enter(&mut harness, 10);
    swipe_to_the_desktops(&mut harness);
    run(&mut harness, "virtualnum 1");
    assert_eq!(row(&mut harness), "1 f0 f1 2 f10 3", "test setup");
    assert_view(&mut harness, On(1, Some(2)));
    harness
}

/// Next, previous, first, and last go through the whole row and stop at its
/// ends. A number is that of a desktop.
#[test]
fn the_commands_go_through_the_row() {
    let mut harness = three_videos();
    let before = frames(&harness, [2]);
    for (argv, view) in [
        ("virtual west", On(1, Some(2))),
        ("virtual east", Video(0)),
        ("virtual south", Video(1)),
        ("virtual east", On(2, Some(3))),
        ("virtual east", Video(10)),
        ("virtual east", On(3, None)),
        ("virtual east", On(3, None)),
        ("virtual west", Video(10)),
        ("virtual north", On(2, Some(3))),
        ("virtual west", Video(1)),
        ("virtualnum 2", On(2, Some(3))),
        ("virtual first", On(1, Some(2))),
        ("virtual east", Video(0)),
        ("virtual last", On(3, None)),
        ("virtual west", Video(10)),
        ("virtualnum 1", On(1, Some(2))),
        ("virtualnum 4", On(1, Some(2))),
        ("virtual east", Video(0)),
        ("virtualnum 3", On(3, None)),
        ("virtual west", Video(10)),
        ("virtual first", On(1, Some(2))),
    ] {
        run(&mut harness, argv);
        assert_view(&mut harness, view);
        assert_eq!(row(&mut harness), "1 f0 f1 2 f10 3", "`{argv}`");
        if matches!(view, On(1, _)) {
            assert_eq!(frames(&harness, [2]), before, "`{argv}`");
        }
    }
}

/// The app in front is the one that macOS is asked for, because macOS leaves a
/// full-screen Space for nothing less.
#[test]
fn going_to_a_full_screen_window_activates_its_app() {
    let mut harness = three_videos();
    run(&mut harness, "virtualnum 2");
    harness.mock_state.take_focus_ops();
    run(&mut harness, "virtual east");
    let asked = harness.mock_state.take_focus_ops();
    assert_eq!(
        asked[..2],
        [
            MockFocusOp::ActivateApp(OTHER_APP),
            MockFocusOp::FocusWithRaise(10)
        ]
    );
}

/// Nothing is parked, brought back, or focused before macOS shows the Space.
/// Until then, also a window that macOS focuses by itself does not count.
/// Mutants `adopt_focus_during_switch` and `leaving_full_screen_needs_a_window`.
#[test]
fn nothing_changes_before_macos_shows_the_space() {
    for (argv, view) in [
        ("virtual last", On(3, None)),
        ("virtualnum 2", On(2, Some(3))),
        ("virtualnum 1", On(1, Some(2))),
        ("virtual east", Video(1)),
    ] {
        let mut harness = three_videos();
        run(&mut harness, "virtual east");
        assert_view(&mut harness, Video(0));
        harness.mock_state.hold_space_switches(true);
        let before = (desktops(&mut harness), frames(&harness, 0..4));
        start(&mut harness, argv);
        for id in [2, 3, 10] {
            harness.mock_state.focus_window_unreported(id);
            harness.run(vec![Event::WindowFocused { window_id: id }]);
        }
        let now = (desktops(&mut harness), frames(&harness, 0..4));
        assert_eq!(now, before, "`{argv}`");
        assert_eq!(focused(&mut harness), Some(0), "`{argv}`");

        assert!(harness.mock_state.os_show_asked_space(), "`{argv}`");
        harness.mock_state.hold_space_switches(false);
        harness.advance(Duration::from_secs(2));
        assert_view(&mut harness, view);
    }
}

/// macOS never shows the Space. The user stays where they are, with the
/// keyboard there, and the next command goes from there.
#[test]
fn a_space_that_never_comes_leaves_the_user_where_they_are() {
    for (from, to, view) in [
        ("virtualnum 1", "virtual east", On(1, Some(2))),
        ("virtualnum 3", "virtual west", On(3, None)),
        ("virtual east", "virtual last", Video(0)),
        ("virtual east", "virtualnum 2", Video(0)),
        ("virtual east", "virtual east", Video(0)),
    ] {
        let mut harness = three_videos();
        run(&mut harness, from);
        assert_view(&mut harness, view);
        harness.mock_state.hold_space_switches(true);
        run(&mut harness, to);
        harness.advance(Duration::from_secs(4));
        harness.mock_state.hold_space_switches(false);
        harness.advance(Duration::from_secs(1));
        assert_view(&mut harness, view);
        run(&mut harness, to);
        let stopped = harness.mock_state.shown_space(TEST_DISPLAY_ID);
        assert!(
            !matches!(view, Video(0)) || stopped != full_screen_space(0),
            "`{from}`, `{to}`: the next command works"
        );
    }
}

/// The user presses on while macOS is still on its way. Each command goes on
/// from where the last one goes, and the display ends there.
#[test]
fn commands_during_a_switch_go_on_from_its_end() {
    for (pressed, view) in [
        (&["virtual east", "virtual east"][..], Video(1)),
        (&["virtual east", "virtual west"], On(1, Some(2))),
        (
            &["virtual east", "virtual east", "virtual east"],
            On(2, Some(3)),
        ),
        (&["virtual east", "virtual last"], On(3, None)),
        (&["virtual east", "virtual west", "virtual east"], Video(0)),
        (
            &["virtual last", "virtual west", "virtual west"],
            On(2, Some(3)),
        ),
        (&["virtual east", "virtualadd"], On(4, None)),
    ] {
        for frames_between in [0, 3, 30] {
            let mut harness = three_videos();
            harness.mock_state.hold_space_switches(true);
            for argv in pressed {
                start(&mut harness, argv);
                harness.advance(Duration::from_millis(8 * frames_between));
            }
            while harness.mock_state.os_show_asked_space() {
                harness.advance(Duration::from_millis(100));
            }
            harness.mock_state.hold_space_switches(false);
            harness.advance(Duration::from_secs(2));
            println!("{pressed:?}, {frames_between} frames between");
            assert_view(&mut harness, view);
        }
    }
}

/// During a switch to one full-screen window the user goes to another one from
/// the Dock or with Command-Tab. What macOS shows decides.
#[test]
fn another_space_that_the_user_goes_to_ends_the_switch() {
    let mut harness = three_videos();
    run(&mut harness, "virtualnum 3");
    harness.mock_state.hold_space_switches(true);
    run(&mut harness, "virtual west");
    harness.mock_state.hold_space_switches(false);
    harness.mock_state.focus_window(1);
    harness.advance(Duration::from_secs(5));
    assert_view(&mut harness, Video(1));
    run(&mut harness, "virtual west");
    assert_view(&mut harness, Video(0));
}
