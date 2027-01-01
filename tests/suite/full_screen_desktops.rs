//! A window in native full screen is one more stop in the row of desktops.

use std::time::Duration;

use bevy::app::AppExit;
use bevy::ecs::system::RunSystemOnce as _;
use bevy::prelude::*;
use objc2_core_foundation::CGPoint;

use crate::commands::Operation;
use crate::config::Config;
use crate::ecs::NativeFullscreenMarker;
use crate::ecs::layout::LayoutStrip;
use crate::ecs::workspace::row::Row;
use crate::events::{Event, MouseButton};
use crate::manager::{Display, WINDOW_CONFLICT_EXIT_CODE, Window};
use crate::platform::{Modifiers, Pid, WinID, WorkspaceId};

use super::virtual_workspaces::{all_parked, desktops, focus_window, focused, frames, run};
use super::*;

const OTHER_APP: Pid = 4242;
pub(super) const APPS: [Pid; 4] = [TEST_PROCESS_ID, OTHER_APP, FINDER, INPUT_HELPER];
/// Window `id` in full screen is in Space `FULL_SCREEN + id`.
const FULL_SCREEN: WorkspaceId = 100;

fn full_screen_space(id: WinID) -> WorkspaceId {
    FULL_SCREEN + WorkspaceId::try_from(id).expect("a window")
}

/// Three desktops in one Space: windows 0, 1, and 2 on the first, 3 and 10 on
/// the second, and the third is empty. Window 10 is of another app. The first is
/// in view, with the keyboard on window 1.
pub(super) fn three_desktops() -> TestHarness {
    three_desktops_with(TestHarness::new())
}

fn three_desktops_with(harness: TestHarness) -> TestHarness {
    let mut harness = harness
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
pub(super) fn enter(harness: &mut TestHarness, id: WinID) {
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
pub(super) fn swipe_to_the_desktops(harness: &mut TestHarness) {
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

pub(super) fn row(harness: &mut TestHarness) -> String {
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
/// the first desktop, wherever macOS has its Space.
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

/// The same when there are several desktops already, and nothing says where the
/// window came from. Mutant `unknown_full_screen_goes_to_the_end`.
#[test]
fn a_full_screen_window_of_an_unknown_desktop_opens_right_of_the_first_one() {
    let mut harness = three_desktops();
    run(&mut harness, "virtualnum 2");
    enter(&mut harness, 10);
    assert_eq!(row(&mut harness), "1 2 f10 3");
    let world = harness.world();
    for mut marker in world.query::<&mut NativeFullscreenMarker>().iter_mut(world) {
        marker.origin = None;
    }
    for mut row in world.query::<&mut Row>().iter_mut(world) {
        *row = Row::default();
    }
    harness.advance(Duration::from_secs(1));
    assert_eq!(row(&mut harness), "1 f10 2 3");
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
pub(super) enum View {
    FullScreen(WinID),
    Desktop(usize, Option<WinID>),
}
use View::{Desktop as On, FullScreen as Video};

#[track_caller]
pub(super) fn assert_view(harness: &mut TestHarness, view: View) {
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
pub(super) fn start(harness: &mut TestHarness, argv: &str) {
    let words = format!("window {argv}");
    let words = words.split(' ').collect::<Vec<_>>();
    let command = crate::types::argv::parse_command(&words).expect("a command");
    harness.world().write_message(Event::Command { command });
    harness.app.update();
}

/// Two videos of the first desktop and one of the second are in full screen:
/// `1 f0 f1 2 f10 3`. The first desktop is in view, scrolled to window 2.
pub(super) fn three_videos() -> TestHarness {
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

/// In which order macOS tells that a window left full screen.
#[derive(Clone, Copy, Debug)]
pub(super) enum Steps {
    /// The full-screen Space is gone, and then the desktops come into view.
    SpaceFirst,
    /// The desktops come into view, with the window.
    DesktopsFirst,
    /// The desktops come into view, and the window follows a moment later.
    WindowLast,
    Together,
}
const ORDERS: [Steps; 4] = [
    Steps::SpaceFirst,
    Steps::DesktopsFirst,
    Steps::WindowLast,
    Steps::Together,
];

/// Window `id` leaves full screen, or closes there. macOS shows the desktops if
/// the window was in view.
pub(super) fn leave(harness: &mut TestHarness, id: WinID, closes: bool, steps: Steps) {
    const MOMENT: Duration = Duration::from_millis(300);
    let space = full_screen_space(id);
    let was_in_view = harness.mock_state.shown_space(TEST_DISPLAY_ID) == space;
    let put_back = |harness: &mut TestHarness| {
        harness.mock_state.update_window(id, |window| {
            window.workspace_id = TEST_WORKSPACE_ID;
            window.is_full_screen = false;
            window.frame = IRect::new(300, 100, 300 + TEST_WINDOW_WIDTH, 700);
        });
        harness
            .world()
            .write_message(Event::WindowMoved { window_id: id });
        harness
            .world()
            .write_message(Event::WindowResized { window_id: id });
    };
    let show_desktops = |harness: &mut TestHarness| {
        if was_in_view {
            harness
                .mock_state
                .show_space(TEST_DISPLAY_ID, TEST_WORKSPACE_ID);
            harness.world().write_message(Event::SpaceChanged);
        }
    };
    let destroy = |harness: &mut TestHarness| {
        harness
            .world()
            .write_message(Event::SpaceDestroyed { space_id: space });
    };
    if closes {
        harness.mock_state.os_close_window(id);
        harness.mock_state.os_settle_window_list();
    } else if was_in_view {
        harness.mock_state.focus_window_unreported(id);
    }
    match steps {
        Steps::SpaceFirst => {
            destroy(harness);
            harness.advance(MOMENT);
            if !closes {
                put_back(harness);
            }
            show_desktops(harness);
        }
        Steps::DesktopsFirst | Steps::Together => {
            if !closes {
                put_back(harness);
            }
            show_desktops(harness);
            if matches!(steps, Steps::DesktopsFirst) {
                harness.advance(MOMENT);
            }
            destroy(harness);
        }
        Steps::WindowLast => {
            show_desktops(harness);
            harness.advance(MOMENT);
            if !closes {
                put_back(harness);
            }
            destroy(harness);
        }
    }
    harness.advance(Duration::from_secs(3));
}

/// A video ends while the user watches it. Its desktop comes into view with the
/// window at its old place and the keyboard on it, also when another desktop was
/// the last in view. Mutant `exit_stays_on_last_desktop`.
#[test]
fn a_window_that_leaves_full_screen_shows_its_desktop() {
    for steps in ORDERS {
        for last in ["virtualnum 1", "virtualnum 2", "virtualnum 3"] {
            println!("{steps:?}, from `{last}`");
            let mut harness = three_desktops();
            enter(&mut harness, 1);
            run(&mut harness, last);
            run(&mut harness, "virtual first");
            run(&mut harness, last);
            while harness.mock_state.shown_space(TEST_DISPLAY_ID) != full_screen_space(1) {
                let on_the_first = desktops(&mut harness)[0].1;
                let argv = ["virtual west", "virtual east"][usize::from(on_the_first)];
                run(&mut harness, argv);
            }
            assert_view(&mut harness, Video(1));
            leave(&mut harness, 1, false, steps);
            assert_view(&mut harness, On(1, Some(1)));
            assert_eq!(desktops(&mut harness)[0].0, [0, 1, 2]);
            assert_eq!(row(&mut harness), "1 2 3");
        }
    }
}

/// The user closes a window in full screen and sees the desktop that it came
/// from, as they left it.
#[test]
fn a_window_that_closes_in_full_screen_shows_its_desktop() {
    for steps in ORDERS {
        println!("{steps:?}");
        let mut harness = three_videos();
        run(&mut harness, "virtualnum 3");
        run(&mut harness, "virtual west");
        assert_view(&mut harness, Video(10));
        leave(&mut harness, 10, true, steps);
        assert_view(&mut harness, On(2, Some(3)));
        assert_eq!(row(&mut harness), "1 f0 f1 2 3");

        // A desktop whose only window closes is empty.
        focus_window(&mut harness, 3);
        enter(&mut harness, 3);
        run(&mut harness, "virtual last");
        run(&mut harness, "virtual west");
        assert_view(&mut harness, Video(3));
        leave(&mut harness, 3, true, steps);
        assert_view(&mut harness, On(2, None));
    }
}

/// The engine can hear that the window closed only after the desktop shows. The
/// neighbour has the focus then too, and not the first window.
#[test]
fn a_window_that_closes_in_full_screen_gives_its_focus_to_its_neighbour() {
    for space_gone_after in [0, 10, 20, 300] {
        println!("the full-screen Space is gone after {space_gone_after} ms");
        let mut harness = three_desktops();
        focus_window(&mut harness, 2);
        run(&mut harness, "virtualsendnum 2");
        run(&mut harness, "virtualnum 2");
        focus_window(&mut harness, 2);
        enter(&mut harness, 2);
        harness.mock_state.os_close_window(2);
        harness
            .mock_state
            .show_space(TEST_DISPLAY_ID, TEST_WORKSPACE_ID);
        harness.world().write_message(Event::SpaceChanged);
        harness.advance(Duration::from_millis(space_gone_after));
        harness.world().write_message(Event::SpaceDestroyed {
            space_id: full_screen_space(2),
        });
        harness.advance(Duration::from_secs(2));
        assert_eq!(desktops(&mut harness)[1], (vec![3, 10], true));
        assert_view(&mut harness, On(2, Some(10)));
    }
}

/// The user was on the desktop after the window went to full screen, and used
/// another one than its neighbour. That one has the keyboard when the full-screen
/// window closes, also if the engine hears only later that it closed. Mutant
/// `a_closed_video_gives_its_focus_to_its_neighbour`.
#[test]
fn a_window_that_closes_in_full_screen_leaves_the_keyboard_where_it_was() {
    for space_gone_after in [0, 10, 20, 300] {
        println!("the full-screen Space is gone after {space_gone_after} ms");
        let mut harness = three_desktops();
        enter(&mut harness, 1);
        run(&mut harness, "virtualnum 1");
        focus_window(&mut harness, 2);
        run(&mut harness, "virtualnum 2");
        run(&mut harness, "virtual west");
        assert_view(&mut harness, Video(1));
        harness.mock_state.os_close_window(1);
        harness
            .mock_state
            .show_space(TEST_DISPLAY_ID, TEST_WORKSPACE_ID);
        harness.world().write_message(Event::SpaceChanged);
        harness.advance(Duration::from_millis(space_gone_after));
        harness.world().write_message(Event::SpaceDestroyed {
            space_id: full_screen_space(1),
        });
        harness.advance(Duration::from_secs(2));
        assert_eq!(desktops(&mut harness)[0], (vec![0, 2], true));
        assert_view(&mut harness, On(1, Some(2)));
    }
}

/// A video ends where nobody looks. The user stays, and the window hides with
/// its desktop. Mutant `background_exit_not_parked`.
#[test]
fn a_window_that_leaves_full_screen_out_of_view_changes_nothing() {
    for (at, view) in [
        ("virtualnum 1", On(1, Some(2))),
        ("virtualnum 2", On(2, Some(3))),
        ("virtualnum 3", On(3, None)),
    ] {
        for steps in ORDERS {
            println!("{steps:?}, at `{at}`");
            let mut harness = three_videos();
            run(&mut harness, at);
            leave(&mut harness, 1, false, steps);
            assert_view(&mut harness, view);
            assert_eq!(row(&mut harness), "1 f0 2 f10 3");
            leave(&mut harness, 10, false, steps);
            assert_view(&mut harness, view);
            leave(&mut harness, 0, true, steps);
            assert_view(&mut harness, view);
            let windows = desktops(&mut harness)
                .into_iter()
                .map(|(windows, _)| windows)
                .collect::<Vec<_>>();
            assert_eq!(windows, [vec![1, 2], vec![3, 10], vec![]]);
        }
        // Another video is in view.
        let mut harness = three_videos();
        run(&mut harness, at);
        run(&mut harness, "virtual first");
        run(&mut harness, "virtual east");
        leave(&mut harness, 1, false, Steps::Together);
        assert_view(&mut harness, Video(0));
        run(&mut harness, "virtual west");
        assert_view(&mut harness, On(1, Some(2)));
    }
}

/// A window that closes in full screen leaves no gap for the next one that
/// returns, with one desktop, too. Mutant `closed_full_screen_window_keeps_its_place`.
#[test]
fn a_window_that_closed_in_full_screen_does_not_count_for_the_others() {
    for steps in ORDERS {
        println!("{steps:?}");
        let mut harness = TestHarness::new().with_windows(4).with_finder();
        harness.settle();
        harness.mock_state.lag_like_macos(TEST_PROCESS_ID);
        harness.mock_state.set_spaces_follow_focus(true);
        for id in [1, 0, 2] {
            focus_window(&mut harness, id);
            enter(&mut harness, id);
            swipe_to_the_desktops(&mut harness);
        }
        assert_eq!(desktops(&mut harness), [(vec![3], true)], "test setup");
        for (id, closes, left) in [
            (0, true, &[3][..]),
            (2, false, &[2, 3]),
            (1, false, &[1, 2, 3]),
        ] {
            harness.mock_state.focus_window(id);
            harness.advance(Duration::from_secs(2));
            assert_view(&mut harness, Video(id));
            leave(&mut harness, id, closes, steps);
            assert_eq!(desktops(&mut harness), [(left.to_vec(), true)]);
        }
    }
}

/// The same when the window on the left of one in full screen closes on the
/// desktop.
#[test]
fn a_window_that_closed_on_the_desktop_does_not_count_for_one_in_full_screen() {
    for steps in ORDERS {
        println!("{steps:?}");
        let mut harness = TestHarness::new().with_windows(3).with_finder();
        harness.settle();
        harness.mock_state.lag_like_macos(TEST_PROCESS_ID);
        harness.mock_state.set_spaces_follow_focus(true);
        focus_window(&mut harness, 1);
        enter(&mut harness, 1);
        swipe_to_the_desktops(&mut harness);
        harness.mock_state.os_close_window(0);
        harness.mock_state.os_settle_window_list();
        harness.advance(Duration::from_secs(2));
        assert_eq!(desktops(&mut harness), [(vec![2], true)], "test setup");

        harness.mock_state.focus_window(1);
        harness.advance(Duration::from_secs(2));
        assert_view(&mut harness, Video(1));
        leave(&mut harness, 1, false, steps);
        assert_eq!(desktops(&mut harness), [(vec![1, 2], true)]);
    }
}

/// The user picks another window with Command-Tab, and the video ends right
/// after. They stay there, and the window goes to its desktop. Mutant
/// `late_exit_beats_the_user`.
#[test]
fn a_video_that_ends_after_command_tab_changes_nothing() {
    for (id, view) in [(10, On(2, Some(10))), (2, On(1, Some(2)))] {
        for after in [0, 50, 200, 500, 900, 1500] {
            for steps in ORDERS {
                println!("window {id}, {steps:?} after {after} ms");
                let mut harness = three_desktops();
                enter(&mut harness, 1);
                harness.mock_state.focus_window(id);
                harness.advance(Duration::from_millis(50));
                assert_eq!(focused(&mut harness), Some(id));
                harness.advance(Duration::from_millis(after));
                leave(&mut harness, 1, false, steps);
                assert_view(&mut harness, view);
                assert_eq!(desktops(&mut harness)[0].0, [0, 1, 2]);
            }
        }
    }
}

/// The window that the user went to stays in view when the video returns beside
/// it. Windows as wide as the display make each move of the strip show.
#[test]
fn a_video_that_returns_beside_the_window_in_view_does_not_scroll() {
    for after in [60, 300, 600] {
        for steps in ORDERS {
            for (video, other) in [(1, 2), (1, 0), (0, 2), (2, 0)] {
                println!("video {video}, window {other}, {steps:?} after {after} ms");
                let mut harness = three_desktops();
                for id in 0..3 {
                    focus_window(&mut harness, id);
                    run(&mut harness, "maximize");
                }
                focus_window(&mut harness, other);
                let before = frames(&harness, [other]);
                focus_window(&mut harness, video);
                enter(&mut harness, video);
                harness.mock_state.focus_window(other);
                harness.advance(Duration::from_millis(after));
                leave(&mut harness, video, false, steps);
                assert_view(&mut harness, On(1, Some(other)));
                assert_eq!(frames(&harness, [other]), before);
            }
        }
    }
}

/// The user clicks window `id`.
fn click(harness: &mut TestHarness, id: WinID) {
    let center = harness.mock_state.ax_frame(id).center();
    let screen = IRect::new(0, 0, TEST_DISPLAY_WIDTH, TEST_DISPLAY_HEIGHT);
    assert!(screen.contains(center), "test setup: {center} is in view");
    let point = CGPoint::new(f64::from(center.x), f64::from(center.y));
    let (modifiers, button) = (Modifiers::empty(), MouseButton::Left);
    harness.world().write_message(Event::MouseDown {
        point,
        modifiers,
        button,
        window_id: Some(id),
        clicks: 1,
        hold: None,
    });
    harness.mock_state.focus_window(id);
    harness.advance(Duration::from_millis(20));
    harness.world().write_message(Event::MouseUp {
        point,
        modifiers,
        button,
    });
}

/// After Escape the desktop comes into view before the window does. The user
/// clicks another window by then and keeps it, also when macOS then says that
/// the returning window has the focus.
#[test]
fn a_click_while_a_window_leaves_full_screen_counts() {
    for (closes, macos_focuses_it) in [(false, false), (false, true), (true, false)] {
        for wait in [0, 100, 250] {
            println!("closes: {closes}, macOS focuses it: {macos_focuses_it}, {wait} ms");
            let mut harness = three_desktops();
            focus_window(&mut harness, 0);
            focus_window(&mut harness, 1);
            enter(&mut harness, 1);
            harness
                .mock_state
                .show_space(TEST_DISPLAY_ID, TEST_WORKSPACE_ID);
            harness.world().write_message(Event::SpaceChanged);
            harness.advance(Duration::from_millis(150));
            click(&mut harness, 2);
            harness.advance(Duration::from_millis(wait));
            if wait > 0 {
                assert_view(&mut harness, On(1, Some(2)));
            }
            if macos_focuses_it {
                harness.mock_state.focus_window_unreported(1);
                harness
                    .world()
                    .write_message(Event::WindowFocused { window_id: 1 });
            }
            leave(&mut harness, 1, closes, Steps::Together);
            assert_view(&mut harness, On(1, Some(2)));
            let left: &[WinID] = if closes { &[0, 2] } else { &[0, 1, 2] };
            assert_eq!(desktops(&mut harness)[0].0, left);
        }
    }
}

/// While a window leaves full screen, macOS can name another window of its app
/// for a moment. That is no choice of the user, also when macOS does not report
/// that the first one has the keyboard again.
#[test]
fn a_moment_of_another_window_while_one_leaves_full_screen_does_not_count() {
    for after in [50, 150, 300] {
        for reports_return in [true, false] {
            println!("after {after} ms, macOS reports the return: {reports_return}");
            let mut harness = three_desktops();
            enter(&mut harness, 1);
            harness
                .mock_state
                .show_space(TEST_DISPLAY_ID, TEST_WORKSPACE_ID);
            harness.world().write_message(Event::SpaceChanged);
            harness.mock_state.focus_window(2);
            harness.advance(Duration::from_millis(after));
            harness.mock_state.focus_window_unreported(1);
            if reports_return {
                harness
                    .world()
                    .write_message(Event::WindowFocused { window_id: 1 });
            }
            leave(&mut harness, 1, false, Steps::Together);
            assert_view(&mut harness, On(1, Some(1)));
            assert_eq!(desktops(&mut harness)[0].0, [0, 1, 2]);
        }
    }
}

/// The user is on the way to a video and clicks a window instead. Then the video
/// ends. They stay at that window.
#[test]
fn a_click_on_the_way_to_a_video_that_ends_counts() {
    for (steps, closes) in ORDERS
        .into_iter()
        .flat_map(|steps| [(steps, false), (steps, true)])
    {
        println!("{steps:?}, closes: {closes}");
        let mut harness = three_videos();
        run(&mut harness, "virtualnum 2");
        harness.mock_state.hold_space_switches(true);
        run(&mut harness, "virtual west");
        click(&mut harness, 3);
        harness.advance(Duration::from_millis(100));
        leave(&mut harness, 1, closes, steps);
        harness.mock_state.hold_space_switches(false);
        assert_view(&mut harness, On(2, Some(3)));
        let left: &[WinID] = if closes { &[2] } else { &[1, 2] };
        assert_eq!(desktops(&mut harness)[0].0, left);
    }
}

/// The first window that returns to an empty desktop has the focus there, also
/// once others are on its left.
#[test]
fn the_first_window_that_returns_to_an_empty_desktop_has_its_focus() {
    let mut harness = three_desktops();
    run(&mut harness, "virtualnum 2");
    for id in [3, 10] {
        focus_window(&mut harness, id);
        enter(&mut harness, id);
        run(&mut harness, "virtualnum 2");
    }
    assert_view(&mut harness, On(2, None));
    run(&mut harness, "virtualnum 1");
    for id in [10, 3] {
        leave(&mut harness, id, false, Steps::Together);
    }
    run(&mut harness, "virtualnum 2");
    assert_eq!(desktops(&mut harness)[1], (vec![3, 10], true), "test setup");
    assert_view(&mut harness, On(2, Some(10)));
}

/// The window goes to the desktop that it came from, and not to the one on the
/// left of its entry, which the user can move elsewhere. Mutant
/// `exit_goes_to_the_desktop_beside_its_slot`.
#[test]
fn a_window_returns_to_its_desktop_wherever_its_entry_is() {
    for steps in ORDERS {
        let mut harness = three_videos();
        let [video, other] = [10, 1].map(|id| strip_of(&mut harness, id));
        let world = harness.world();
        world
            .query::<&mut Row>()
            .single_mut(world)
            .expect("one display")
            .swap(video, other);
        assert_eq!(row(&mut harness), "1 f0 f10 2 f1 3", "test setup");
        run(&mut harness, "virtual last");
        run(&mut harness, "virtual west");
        assert_view(&mut harness, Video(1));
        leave(&mut harness, 1, false, steps);
        assert_view(&mut harness, On(1, Some(1)));
        assert_eq!(row(&mut harness), "1 f0 f10 2 3");
    }
}

/// The strip that has window `id`.
fn strip_of(harness: &mut TestHarness, id: WinID) -> Entity {
    let window = harness.window_entity(id);
    let world = harness.world();
    world
        .query::<(Entity, &LayoutStrip)>()
        .iter(world)
        .find(|(_, strip)| strip.contains(window))
        .map(|(entity, _)| entity)
        .expect("the window is in a strip")
}

/// The desktop of a full-screen window closes. The window belongs to the desktop
/// that took the others, and returns there.
#[test]
fn a_window_returns_to_the_desktop_that_took_over_from_its_own() {
    for steps in ORDERS {
        let mut harness = three_videos();
        run(&mut harness, "virtualnum 2");
        run(&mut harness, "virtualclose");
        assert_eq!(row(&mut harness), "1 f0 f1 f10 2");
        run(&mut harness, "virtual last");
        run(&mut harness, "virtual west");
        assert_view(&mut harness, Video(10));
        leave(&mut harness, 10, false, steps);
        assert_view(&mut harness, On(1, Some(10)));
        assert_eq!(desktops(&mut harness)[0].0, [2, 3, 10]);
    }
}

/// A window that was in full screen before the engine started belongs to the
/// first desktop, whichever is in view. Mutant
/// `unknown_full_screen_goes_to_desktop_1`.
#[test]
fn a_full_screen_window_of_before_the_start_belongs_to_the_first_desktop() {
    for steps in ORDERS {
        for closes_first in [false, true] {
            println!("{steps:?}, the first desktop closes: {closes_first}");
            let mut harness = three_desktops();
            enter(&mut harness, 10);
            harness.restart_engine(&APPS, Config::default(), None);
            harness.advance(Duration::from_secs(3));
            run(&mut harness, "virtual west");
            run(&mut harness, "virtualadd");
            run(&mut harness, "virtualadd");
            let mut left = vec![0, 1, 2, 3];
            if closes_first {
                run(&mut harness, "virtualnum 1");
                for id in [1, 2, 3] {
                    focus_window(&mut harness, id);
                    run(&mut harness, "virtualsendnum 2");
                }
                run(&mut harness, "virtualclose");
                assert_eq!(row(&mut harness), "f10 1 2");
                left = vec![1, 2, 3, 0];
            }
            run(&mut harness, "virtual last");
            let back = ["virtual west", "virtual first"][usize::from(closes_first)];
            run(&mut harness, back);
            if !closes_first {
                run(&mut harness, back);
            }
            assert_view(&mut harness, Video(10));
            leave(&mut harness, 10, false, steps);
            assert_view(&mut harness, On(1, Some(10)));
            left.push(10);
            assert_eq!(desktops(&mut harness)[0].0, left);
        }
    }
}

/// The desktop that a window leaves for full screen gives its focus to the
/// neighbour on the left, or else on the right.
#[test]
fn a_desktop_gives_its_focus_to_the_neighbour_of_a_full_screen_window() {
    for (id, neighbour) in [(1, 0), (2, 1), (0, 1)] {
        let mut harness = three_desktops();
        focus_window(&mut harness, id);
        enter(&mut harness, id);
        run(&mut harness, "virtual west");
        assert_view(&mut harness, On(1, Some(neighbour)));
    }
}

/// The user goes to a video, and it ends, or its window closes, before macOS
/// shows it. They see its desktop instead.
#[test]
fn a_window_that_leaves_full_screen_during_the_switch_to_it_shows_its_desktop() {
    for (closes, focus) in [(false, 10), (true, 3)] {
        for steps in ORDERS {
            println!("{steps:?}, closes: {closes}");
            let mut harness = three_videos();
            run(&mut harness, "virtual last");
            harness.mock_state.hold_space_switches(true);
            start(&mut harness, "virtual west");
            harness.advance(Duration::from_millis(50));
            leave(&mut harness, 10, closes, steps);
            harness.mock_state.hold_space_switches(false);
            harness.advance(Duration::from_secs(4));
            assert_view(&mut harness, On(2, Some(focus)));
            run(&mut harness, "virtual west");
            assert_view(&mut harness, Video(1));

            // Its desktop is the one in view.
            run(&mut harness, "virtual first");
            harness.mock_state.hold_space_switches(true);
            start(&mut harness, "virtual east");
            harness.advance(Duration::from_millis(50));
            leave(&mut harness, 0, closes, steps);
            harness.mock_state.hold_space_switches(false);
            harness.advance(Duration::from_secs(4));
            assert_view(&mut harness, On(1, Some(if closes { 2 } else { 0 })));
        }
    }
}

/// The user leaves a full-screen window for another desktop, and it ends before
/// macOS shows that. The user still gets where they wanted to go.
#[test]
fn a_window_that_leaves_full_screen_during_the_switch_from_it_does_not_change_that() {
    for (to, view) in [
        ("virtual east", On(3, None)),
        ("virtualnum 1", On(1, Some(2))),
    ] {
        for closes in [false, true] {
            for steps in ORDERS {
                println!("{steps:?}, closes: {closes}, to `{to}`");
                let mut harness = three_videos();
                run(&mut harness, "virtual last");
                run(&mut harness, "virtual west");
                assert_view(&mut harness, Video(10));
                harness.mock_state.hold_space_switches(true);
                start(&mut harness, to);
                harness.advance(Duration::from_millis(50));
                leave(&mut harness, 10, closes, steps);
                harness.mock_state.hold_space_switches(false);
                harness.advance(Duration::from_secs(4));
                assert_view(&mut harness, view);
            }
        }
    }
}

/// A video ends on a display while the keyboard is on another one. Its desktop
/// comes into view there, and the keyboard stays where it is.
#[test]
fn a_window_that_leaves_full_screen_beside_the_keyboard_shows_its_desktop() {
    const RIGHT: i32 = TEST_DISPLAY_WIDTH;
    let bounds = IRect::new(RIGHT, 0, RIGHT + EXT_DISPLAY_WIDTH, EXT_DISPLAY_HEIGHT);
    for closes in [false, true] {
        for steps in ORDERS {
            println!("{steps:?}, closes: {closes}");
            let mut harness = TestHarness::new()
                .with_display(EXT_DISPLAY_ID, bounds, vec![EXT_WORKSPACE_ID])
                .with_windows(2)
                .with_app(OTHER_APP, "other", "OtherApp", |_| {})
                .with_finder();
            harness.settle();
            let frame = IRect::new(RIGHT, 20, RIGHT + TEST_WINDOW_WIDTH, 768);
            let window = harness
                .mock_state
                .spawn_window(OTHER_APP, EXT_WORKSPACE_ID, 10, frame);
            harness
                .world()
                .trigger(crate::ecs::SpawnWindowTrigger(vec![window]));
            harness.settle();
            harness.mock_state.lag_like_macos(TEST_PROCESS_ID);
            harness.mock_state.set_spaces_follow_focus(true);
            focus_window(&mut harness, 1);
            enter(&mut harness, 1);
            run(&mut harness, "virtualadd");
            run(&mut harness, "virtual west");
            assert_view(&mut harness, Video(1));
            focus_window(&mut harness, 10);
            assert!(frames(&harness, [0])[0].min.y >= TEST_DISPLAY_HEIGHT - 40);

            leave(&mut harness, 1, closes, steps);
            assert_eq!(harness.mock_state.front_window(), Some(10));
            assert_eq!(focused(&mut harness), Some(10));
            let left = if closes { vec![0] } else { vec![0, 1] };
            assert!(
                frames(&harness, left.clone())
                    .iter()
                    .all(|frame| frame.min.y == 20 && frame.min.x < TEST_DISPLAY_WIDTH - 40),
                "{:?}",
                frames(&harness, left)
            );
            assert_eq!(row(&mut harness), "1 2");

            // The next command goes on from that desktop.
            focus_window(&mut harness, 0);
            run(&mut harness, "virtual east");
            assert!(
                frames(&harness, left)
                    .iter()
                    .all(|frame| frame.min.y >= TEST_DISPLAY_HEIGHT - 40)
            );
            assert_eq!(harness.mock_state.front_window(), None);
        }
    }
}

/// Apps such as Chromium put their hidden windows back in view when a display
/// leaves a full-screen window. Miri looks once, a moment after the desktops
/// came into view, because the app is later than macOS. Mutant `check_at_once`.
#[test]
fn hidden_windows_that_apps_put_back_hide_again_after_a_full_screen_window() {
    for (argv, strays, view) in [
        (Some("virtual last"), &[2, 3][..], On(3, None)),
        (Some("virtual east"), &[2], On(2, Some(3))),
        (None, &[2], On(2, Some(3))),
    ] {
        // The look that runs each second must not be the one that helps.
        for phase in (0..1000).step_by(125) {
            let mut harness = three_videos();
            run(&mut harness, "virtualnum 2");
            run(&mut harness, "virtual west");
            assert_view(&mut harness, Video(1));
            harness.advance(Duration::from_millis(phase));
            if let Some(argv) = argv {
                start(&mut harness, argv);
            } else {
                harness
                    .mock_state
                    .show_space(TEST_DISPLAY_ID, TEST_WORKSPACE_ID);
                harness.mock_state.focus_window(3);
                harness.world().write_message(Event::SpaceChanged);
            }
            harness.advance(Duration::from_millis(50));
            for &id in strays {
                harness.mock_state.update_window(id, |window| {
                    window.frame = IRect::new(300, 100, 300 + TEST_WINDOW_WIDTH, 700);
                });
            }
            harness.advance(Duration::from_millis(100));
            println!("{argv:?}, {phase} ms");
            assert_view(&mut harness, view);
        }
    }
}

/// An app ignores the move that brings its window back in view, and the user is
/// at a full-screen window before the engine sees that. The window is in its
/// place once its desktop shows again.
#[test]
fn a_window_that_refused_its_move_is_in_its_place_after_a_full_screen_window() {
    let mut harness = three_videos();
    run(&mut harness, "virtualnum 2");
    run(&mut harness, "virtualnum 1");
    let before = frames(&harness, [2]);
    run(&mut harness, "virtualnum 2");
    harness
        .mock_state
        .update_window(2, |window| window.dropped_positions = u16::MAX);
    start(&mut harness, "virtualnum 1");
    harness.advance(Duration::from_millis(40));
    run(&mut harness, "virtual east");
    assert_ne!(frames(&harness, [2]), before, "test setup");
    harness
        .mock_state
        .update_window(2, |window| window.dropped_positions = 0);
    run(&mut harness, "virtual west");
    assert_eq!(frames(&harness, [2]), before);
    assert_view(&mut harness, On(1, Some(2)));
}

/// Each of these windows is inside the display.
#[track_caller]
fn assert_all_in_sight(harness: &TestHarness, ids: &[WinID]) {
    let display = IRect::new(0, 0, TEST_DISPLAY_WIDTH, TEST_DISPLAY_HEIGHT);
    for &id in ids {
        let frame = harness.mock_state.ax_frame(id);
        assert!(
            display.contains(frame.min) && display.contains(frame.max),
            "window {id} is at {frame:?}"
        );
    }
}

/// The user watches a video while the engine stops, quits, or ends a clash. The
/// windows of the desktops, which macOS does not show then, come back.
#[test]
fn every_way_out_during_a_full_screen_window_brings_the_hidden_windows_back() {
    for code in [
        AppExit::Success,
        AppExit::from_code(WINDOW_CONFLICT_EXIT_CODE),
    ] {
        for during_a_switch in [false, true] {
            let mut harness = three_videos();
            run(&mut harness, "virtual last");
            run(&mut harness, "virtual west");
            assert_view(&mut harness, Video(10));
            assert!(all_parked(&harness, [2, 3]), "test setup");
            if during_a_switch {
                harness.mock_state.hold_space_switches(true);
                start(&mut harness, "virtual first");
            }
            let world = harness.world();
            world.write_message(code.clone());
            world
                .run_system_once(crate::ecs::systems::cleanup_on_exit)
                .expect("running cleanup_on_exit");
            assert_all_in_sight(&harness, &[2, 3]);
        }
    }
}

/// The engine dies while the user watches a video, and starts again. The
/// windows come back from the corner, and the video goes on.
#[test]
fn a_crash_during_a_full_screen_window_brings_the_hidden_windows_back() {
    for closes in [false, true] {
        let mut harness = three_videos();
        run(&mut harness, "virtual last");
        run(&mut harness, "virtual west");
        assert_view(&mut harness, Video(10));
        assert!(all_parked(&harness, [2, 3]), "test setup");
        harness.restart_engine(&APPS, Config::default(), None);
        harness.advance(Duration::from_secs(3));
        assert_view(&mut harness, Video(10));
        if closes {
            leave(&mut harness, 10, true, Steps::Together);
        } else {
            run(&mut harness, "virtual first");
        }
        assert_eq!(
            harness.mock_state.shown_space(TEST_DISPLAY_ID),
            TEST_WORKSPACE_ID
        );
        let mut windows = desktops(&mut harness).remove(0).0;
        windows.sort_unstable();
        assert_eq!(windows, [2, 3]);
        for id in [2, 3] {
            focus_window(&mut harness, id);
            assert_all_in_sight(&harness, &[id]);
        }
    }
}

/// [`three_desktops`] with a display on the left, which shows window 11 if
/// `beside`.
pub(super) fn three_desktops_and_a_display(beside: bool) -> TestHarness {
    const LEFT: i32 = -EXT_DISPLAY_WIDTH;
    let bounds = IRect::new(LEFT, 0, 0, EXT_DISPLAY_HEIGHT);
    let harness = TestHarness::new().with_display(EXT_DISPLAY_ID, bounds, vec![EXT_WORKSPACE_ID]);
    let mut harness = three_desktops_with(harness);
    if beside {
        let frame = IRect::new(LEFT, 20, LEFT + TEST_WINDOW_WIDTH, 768);
        let window = harness
            .mock_state
            .spawn_window(TEST_PROCESS_ID, EXT_WORKSPACE_ID, 11, frame);
        harness
            .world()
            .trigger(crate::ecs::SpawnWindowTrigger(vec![window]));
        harness.settle();
    }
    harness
}

/// macOS makes another display active for a moment on the way from one
/// full-screen window to another, and the app reports its focus only then.
/// Nothing of that display counts, also not for a command that comes meanwhile.
#[test]
fn another_display_that_is_active_on_the_way_takes_nothing() {
    for (from, first, meanwhile, view) in [
        (10, "virtual east", None, Video(1)),
        (1, "virtual west", None, Video(10)),
        (10, "virtual west", None, On(1, Some(2))),
        (1, "virtual east", None, On(2, Some(3))),
        (10, "virtual east", Some("virtual east"), On(2, Some(3))),
        (1, "virtual west", Some("virtual west"), On(1, Some(2))),
    ] {
        for beside in [false, true] {
            println!("{from}: {first}, {meanwhile:?}, a window beside it: {beside}");
            let mut harness = three_desktops_and_a_display(beside);
            focus_window(&mut harness, 1);
            enter(&mut harness, 1);
            run(&mut harness, "virtual east");
            focus_window(&mut harness, 10);
            run(&mut harness, "virtualsendnum 1");
            run(&mut harness, "virtual first");
            focus_window(&mut harness, 10);
            enter(&mut harness, 10);
            assert_eq!(row(&mut harness), "1 f10 f1 2 3");
            if from == 1 {
                run(&mut harness, "virtual east");
            }
            assert_view(&mut harness, Video(from));

            let state = harness.mock_state.clone();
            state.hold_space_switches(true);
            start(&mut harness, first);
            harness.advance(Duration::from_millis(50));
            state.activate_display(EXT_DISPLAY_ID);
            harness.advance(Duration::from_millis(200));
            if let Some(command) = meanwhile {
                start(&mut harness, command);
            }
            harness.advance(Duration::from_millis(200));
            while state.os_show_asked_space() {}
            harness.advance(Duration::from_millis(50));
            state.activate_display(TEST_DISPLAY_ID);
            state.hold_space_switches(false);
            harness.advance(Duration::from_secs(3));
            assert_view(&mut harness, view);
        }
    }
}

/// On the way to another full-screen window, the user goes to the other
/// display. The focus stays there.
#[test]
fn the_user_can_go_to_another_display_during_a_switch() {
    for clicks in [false, true] {
        for passes in [false, true] {
            println!("clicks: {clicks}, active on the way: {passes}");
            let mut harness = three_desktops_and_a_display(true);
            focus_window(&mut harness, 1);
            enter(&mut harness, 1);
            run(&mut harness, "virtual west");
            assert_view(&mut harness, On(1, Some(0)));

            let state = harness.mock_state.clone();
            state.hold_space_switches(true);
            start(&mut harness, "virtual east");
            harness.advance(Duration::from_millis(50));
            if passes {
                state.activate_display(EXT_DISPLAY_ID);
                harness.advance(Duration::from_millis(50));
            }
            if clicks {
                let point = CGPoint::new(-300.0, 300.0);
                let modifiers = crate::platform::Modifiers::empty();
                let button = crate::events::MouseButton::Left;
                let down = Event::MouseDown {
                    point,
                    modifiers,
                    button,
                    window_id: Some(11),
                    clicks: 1,
                    hold: None,
                };
                harness.world().write_message(down);
                harness.world().write_message(Event::MouseUp {
                    point,
                    modifiers,
                    button,
                });
                state.focus_window(11);
            } else {
                start(&mut harness, "focusdisplay west");
            }
            harness.advance(Duration::from_millis(200));
            while state.os_show_asked_space() {}
            state.hold_space_switches(false);
            harness.advance(Duration::from_secs(3));
            assert_eq!(state.shown_space(TEST_DISPLAY_ID), full_screen_space(1));
            assert_eq!(state.front_window(), Some(11));
            assert_eq!(focused(&mut harness), Some(11));
        }
    }
}

/// A window comes back from full screen as wide as it was, also after a key that
/// does nothing there, and after a visit to the other display.
#[test]
fn a_window_is_as_wide_as_before_when_it_leaves_full_screen() {
    for maximizes in [false, true] {
        for steps in ORDERS {
            println!("{steps:?}, maximizes: {maximizes}");
            let mut harness = three_desktops_and_a_display(true);
            focus_window(&mut harness, 1);
            let before = frames(&harness, [1])[0].size();
            enter(&mut harness, 1);
            if maximizes {
                run(&mut harness, "maximize");
                harness.advance(Duration::from_secs(1));
            } else {
                focus_window(&mut harness, 11);
                focus_window(&mut harness, 1);
            }
            assert_view(&mut harness, Video(1));

            leave(&mut harness, 1, false, steps);
            harness.advance(Duration::from_secs(4));
            assert_view(&mut harness, On(1, Some(1)));
            assert_eq!(frames(&harness, [1])[0].size(), before);
        }
    }
}

/// A full-screen window has no number to show, and neither has the desktop that
/// comes back after it. Another desktop shows its own. Mutants
/// `full_screen_shows_a_number` and `full_screen_is_the_last_desktop`.
#[test]
fn a_full_screen_window_shows_no_desktop_number() {
    let numbers = |harness: &mut TestHarness| {
        let world = harness.world();
        let mut messages = world.query::<&crate::ecs::FlashMessage>();
        let shown = messages.iter(world).map(|message| message.0.clone());
        shown.collect::<Vec<_>>()
    };
    let mut harness = three_desktops_with(TestHarness::new().with_workspace_popup());
    run(&mut harness, "virtualnum 2");
    harness.advance(Duration::from_secs(2));
    assert_eq!(numbers(&mut harness), [""; 0], "test setup");

    let space = full_screen_space(3);
    harness.mock_state.update_window(3, |window| {
        window.workspace_id = space;
        window.is_full_screen = true;
        window.frame = IRect::new(0, 0, TEST_DISPLAY_WIDTH, TEST_DISPLAY_HEIGHT);
    });
    harness
        .mock_state
        .activate_workspace(TEST_DISPLAY_ID, space, true);
    harness.mock_state.focus_window(3);
    harness.run_event(Event::SpaceChanged);
    harness.advance(Duration::from_millis(100));
    assert_eq!(numbers(&mut harness), [""; 0], "entering full screen");
    harness.advance(Duration::from_secs(2));

    harness
        .mock_state
        .show_space(TEST_DISPLAY_ID, TEST_WORKSPACE_ID);
    harness.run_event(Event::SpaceChanged);
    harness.advance(Duration::from_millis(100));
    assert_eq!(
        harness.mock_state.shown_space(TEST_DISPLAY_ID),
        TEST_WORKSPACE_ID
    );
    assert_eq!(
        numbers(&mut harness),
        [""; 0],
        "the same desktop comes back"
    );
    harness.advance(Duration::from_secs(2));

    harness.mock_state.show_space(TEST_DISPLAY_ID, space);
    harness.run_event(Event::SpaceChanged);
    harness.advance(Duration::from_secs(2));
    harness.run_cmd(Operation::VirtualNumber(0));
    harness.advance(Duration::from_millis(500));
    assert_eq!(numbers(&mut harness), ["1"], "another desktop comes");
}
