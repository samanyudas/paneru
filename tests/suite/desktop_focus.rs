//! Each desktop keeps its own focus and place, and the keyboard is where the
//! user is, whatever macOS reports while the windows come and go.

use std::time::Duration;

use bevy::prelude::*;
use bevy::time::TimeUpdateStrategy;

use crate::commands::{Direction, MoveFocus, Operation};
use crate::ecs::{SpawnWindowTrigger, Unmanaged};
use crate::events::Event;
use crate::platform::{Pid, WinID, WorkspaceId};

use super::virtual_workspaces::{
    all_parked, desktops, desktops_of, focus_window, focused, frames, run, scrolled_desktop,
};
use super::*;

const OTHER_APP: Pid = 4242;
const OTHER_SPACE: WorkspaceId = 811;

/// Two desktops, each with two windows of one app and one of another: 0, 1, and
/// 10 on the first, and 2, 3, and 11 on the second. Each app answers a moment
/// late, and one is in front.
fn two_desktops() -> TestHarness {
    let mut harness = TestHarness::new()
        .with_windows(4)
        .with_app(OTHER_APP, "other", "OtherApp", |_| {})
        .with_finder();
    harness.settle();
    // A new window opens beside the one with the focus.
    run(&mut harness, "focus last");
    for id in [11, 10] {
        let frame = IRect::new(0, 0, TEST_WINDOW_WIDTH, TEST_WINDOW_HEIGHT);
        let window = harness
            .mock_state
            .spawn_window(OTHER_APP, TEST_WORKSPACE_ID, id, frame);
        harness.world().trigger(SpawnWindowTrigger(vec![window]));
        harness.settle();
    }
    harness.mock_state.lag_like_macos(TEST_PROCESS_ID);
    run(&mut harness, "virtualadd");
    run(&mut harness, "virtual first");
    for id in [2, 3, 11] {
        focus_window(&mut harness, id);
        run(&mut harness, "virtualsendnum 2");
    }
    assert_eq!(
        desktops(&mut harness),
        [(vec![0, 1, 10], true), (vec![2, 3, 11], false)],
        "test setup"
    );
    harness
}

/// Sends a command and runs the one frame that does it. The windows are on
/// their way, and macOS has not answered yet.
fn start(harness: &mut TestHarness, operation: Operation) {
    harness.world().write_message(window_command(operation));
    harness.app.update();
}

/// What macOS reports when window `id` gets the keyboard.
fn report_focus(harness: &mut TestHarness, id: WinID) {
    let pid = if id < 10 { TEST_PROCESS_ID } else { OTHER_APP };
    harness.mock_state.set_focused_window(id);
    harness.mock_state.activate_app(pid);
    for event in harness.mock_state.drain_events() {
        harness.world().write_message(event);
    }
    harness
        .world()
        .write_message(Event::WindowFocused { window_id: id });
}

/// Desktop `number`, from 0, is in view with the focus on `focus`, and only its
/// windows are. macOS has the keyboard there, too.
#[track_caller]
fn assert_in_view(harness: &mut TestHarness, number: usize, focus: Option<WinID>) {
    harness.advance(Duration::from_secs(3));
    for (index, (windows, shown)) in desktops(harness).into_iter().enumerate() {
        assert_eq!(shown, index == number, "desktop {index} is in view");
        for id in windows {
            assert_eq!(all_parked(harness, [id]), !shown, "window {id} is hidden");
        }
    }
    assert_eq!(focused(harness), focus);
    assert_eq!(harness.mock_state.front_window(), focus, "the keyboard");
}

/// macOS gives the focus to a window of the desktop that the user just left, or
/// to another one on the new desktop, before it does what Miri asked.
#[test]
fn a_report_during_a_switch_does_not_take_the_focus() {
    for (remembered, reported) in [(2, 1), (11, 10), (11, 1), (2, 3), (3, 11)] {
        let mut harness = two_desktops();
        run(&mut harness, "virtualnum 2");
        focus_window(&mut harness, remembered);
        run(&mut harness, "virtualnum 1");
        focus_window(&mut harness, 1);

        start(&mut harness, Operation::VirtualNumber(1));
        report_focus(&mut harness, reported);
        assert_in_view(&mut harness, 1, Some(remembered));
    }
}

/// The same, when the window that macOS takes is the last that it reports.
#[test]
fn a_window_that_macos_takes_during_a_switch_gives_the_focus_back() {
    let mut harness = two_desktops();
    run(&mut harness, "virtualnum 2");
    focus_window(&mut harness, 2);
    run(&mut harness, "virtualnum 1");

    start(&mut harness, Operation::VirtualNumber(1));
    // macOS dropped what Miri asked.
    harness.mock_state.drain_events();
    report_focus(&mut harness, 1);
    assert_in_view(&mut harness, 1, Some(2));
}

/// A click while the windows are still on their way is the user's choice, and a
/// report from before it is not.
#[test]
fn a_click_during_a_switch_wins() {
    for clicked in [3, 11] {
        let mut harness = two_desktops();
        start(&mut harness, Operation::VirtualNumber(1));
        report_focus(&mut harness, 1);
        let point = harness.mock_state.ax_frame(clicked).center();
        harness.mock_state.simulate_click(point);
        report_focus(&mut harness, clicked);
        assert_in_view(&mut harness, 1, Some(clicked));
    }
}

/// A command while macOS has not answered yet goes from the focus that the
/// switch gave.
#[test]
fn a_focus_command_during_a_switch_wins() {
    let mut harness = two_desktops();
    run(&mut harness, "virtualnum 2");
    focus_window(&mut harness, 2);
    run(&mut harness, "virtualnum 1");

    start(&mut harness, Operation::VirtualNumber(1));
    start(&mut harness, Operation::Focus(Direction::East));
    report_focus(&mut harness, 1);
    assert_in_view(&mut harness, 1, Some(3));
}

/// The user picks a window of a hidden desktop with Cmd-Tab. That shows its
/// desktop, also right after a switch.
#[test]
fn a_switch_to_an_app_shows_the_desktop_of_its_window() {
    for (wait, picked) in [(100, 10), (100, 1), (3000, 10), (3000, 1)] {
        let mut harness = two_desktops();
        harness
            .world()
            .write_message(window_command(Operation::VirtualNumber(1)));
        harness.advance(Duration::from_millis(wait));
        report_focus(&mut harness, picked);
        assert_in_view(&mut harness, 0, Some(picked));
        let frame = harness.mock_state.ax_frame(picked);
        assert!(
            frame.min.x >= 0 && frame.max.x <= TEST_DISPLAY_WIDTH,
            "window {picked} is in view: {frame:?}"
        );
    }
}

/// No window has the keyboard on an empty desktop, and a late report does not
/// bring the old desktop back.
#[test]
fn no_window_has_the_focus_on_an_empty_desktop() {
    for reported in [None, Some(0), Some(1), Some(10)] {
        let mut harness = two_desktops();
        focus_window(&mut harness, 1);
        start(&mut harness, Operation::VirtualAdd);
        if let Some(reported) = reported {
            report_focus(&mut harness, reported);
        }
        assert_in_view(&mut harness, 2, None);
        assert!(harness.mock_state.focused_desktop().is_some());

        run(&mut harness, "virtual first");
        assert_in_view(&mut harness, 0, Some(1));
    }
}

/// The user picks a window of a hidden desktop with Command-Tab while Finder is
/// in front, on an empty desktop or after a click on the background. macOS has
/// opened an invisible window by then, which is no window that closed.
#[test]
fn a_switch_to_an_app_from_finder_shows_the_desktop_of_its_window() {
    for wait in [100, 600, 1200, 3000] {
        for (empty, picked) in [(true, 1), (true, 10), (false, 2), (false, 11)] {
            let mut harness = two_desktops();
            if empty {
                start(&mut harness, Operation::VirtualAdd);
            } else {
                harness.mock_state.os_click_desktop();
            }
            harness.advance(Duration::from_millis(wait));
            harness.mock_state.focus_window(picked);
            assert_in_view(&mut harness, usize::from(!empty), Some(picked));
        }
    }
}

/// The same for a window of Finder itself. It does not take the user back to its
/// desktop when Finder comes to the front for an empty one.
#[test]
fn a_hidden_finder_window_shows_its_desktop_only_when_the_user_picks_it() {
    for wait in [100, 600, 3000] {
        let mut harness = two_desktops();
        let frame = IRect::new(0, 0, TEST_WINDOW_WIDTH, TEST_WINDOW_HEIGHT);
        let window = harness
            .mock_state
            .spawn_window(FINDER, TEST_WORKSPACE_ID, 20, frame);
        harness.world().trigger(SpawnWindowTrigger(vec![window]));
        harness.settle();
        focus_window(&mut harness, 20);
        start(&mut harness, Operation::VirtualAdd);
        harness.advance(Duration::from_millis(wait));
        assert_eq!(desktops(&mut harness)[2], (vec![], true));
        assert_eq!(focused(&mut harness), None);
        harness.mock_state.focus_window(20);
        assert_in_view(&mut harness, 0, Some(20));
    }
}

/// With one desktop, the invisible window of macOS has the focus of the engine,
/// as ever. With several, the window that had it keeps it.
#[test]
fn an_invisible_window_gets_no_focus_with_several_desktops() {
    for several in [false, true] {
        let mut harness = TestHarness::new().with_windows(2).with_finder();
        harness.settle();
        harness.mock_state.lag_like_macos(TEST_PROCESS_ID);
        if several {
            run(&mut harness, "virtualadd");
            run(&mut harness, "virtual first");
        }
        focus_window(&mut harness, 1);
        harness.mock_state.os_click_desktop();
        harness.advance(Duration::from_secs(2));
        let invisible = harness.mock_state.input_helper_window();
        assert!(invisible.is_some());
        let expected = if several { Some(1) } else { invisible };
        assert_eq!(focused(&mut harness), expected, "several: {several}");
    }
}

/// A new window takes the focus, also while a switch is under way.
#[test]
fn a_new_window_takes_the_focus_on_an_empty_desktop() {
    let mut harness = two_desktops();
    start(&mut harness, Operation::VirtualAdd);
    let frame = IRect::new(0, 0, TEST_WINDOW_WIDTH, TEST_WINDOW_HEIGHT);
    let window = harness
        .mock_state
        .spawn_window(TEST_PROCESS_ID, TEST_WORKSPACE_ID, 5, frame);
    harness.world().trigger(SpawnWindowTrigger(vec![window]));
    report_focus(&mut harness, 5);
    assert_in_view(&mut harness, 2, Some(5));
    assert_eq!(desktops(&mut harness)[2].0, [5]);
}

/// Each desktop comes back with the same window in the same place, whichever it
/// was, and also when the user had scrolled it out of sight.
#[test]
fn a_desktop_comes_back_as_the_user_left_it() {
    for id in 0..5 {
        for swiped in [0.0, 0.4, -0.4] {
            let mut harness = scrolled_desktop();
            focus_window(&mut harness, id);
            if swiped != 0.0 {
                for event in [
                    Event::TouchpadDown,
                    Event::Swipe {
                        delta: swiped,
                        fingers: 3,
                        distance_cm: 0.0,
                    },
                    Event::TouchpadUp,
                ] {
                    harness.world().write_message(event);
                    harness.app.update();
                }
                harness.advance(Duration::from_secs(3));
            }
            let before = (focused(&mut harness), frames(&harness, 0..5));
            for there in ["virtualnum 2", "virtual south"] {
                run(&mut harness, there);
                run(&mut harness, "virtualnum 1");
                harness.advance(Duration::from_secs(3));
                assert_eq!(
                    (focused(&mut harness), frames(&harness, 0..5)),
                    before,
                    "window {id}, swiped {swiped}"
                );
            }
        }
    }
}

/// When the window with the focus closes while its desktop is hidden, the one
/// on its left has it on the way back, or else the one on its right.
#[test]
fn a_window_that_closes_out_of_sight_leaves_the_focus_to_its_neighbour() {
    for (closed, heir) in [(1, 0), (0, 1)] {
        let mut harness = two_desktops();
        focus_window(&mut harness, closed);
        run(&mut harness, "virtualnum 2");
        harness.mock_state.os_close_window(closed);
        harness.advance(Duration::from_secs(3));
        run(&mut harness, "virtualnum 1");
        assert_in_view(&mut harness, 0, Some(heir));
    }
}

/// When a window closes, macOS gives the focus to the next one of its app, which
/// can be on a hidden desktop. The user stays, whichever of the two Miri hears
/// of first.
#[test]
fn closing_a_window_does_not_show_another_desktop() {
    for report_first in [true, false] {
        for (closed, heir) in [(1, 0), (0, 1)] {
            let mut harness = two_desktops();
            focus_window(&mut harness, closed);
            harness.mock_state.os_close_window(closed);
            let destroyed = harness.mock_state.drain_events();
            let destroy = |harness: &mut TestHarness| {
                for event in destroyed {
                    harness.world().write_message(event);
                }
                harness.app.update();
            };
            if report_first {
                report_focus(&mut harness, 2);
                harness.app.update();
                destroy(&mut harness);
            } else {
                destroy(&mut harness);
                report_focus(&mut harness, 2);
            }
            assert_in_view(&mut harness, 0, Some(heir));
        }
    }
}

/// Closing the last window of a desktop leaves it empty and in view, also when
/// that window floats.
#[test]
fn closing_the_last_window_leaves_an_empty_desktop_in_view() {
    for (report_first, floats) in [(true, false), (false, false), (true, true), (false, true)] {
        let mut harness = two_desktops();
        focus_window(&mut harness, 1);
        run(&mut harness, "virtualadd");
        run(&mut harness, "virtual first");
        run(&mut harness, "virtualsendnum 3");
        run(&mut harness, "virtual last");
        assert_in_view(&mut harness, 2, Some(1));
        if floats {
            run(&mut harness, "manage");
            assert_eq!(desktops(&mut harness)[2], (vec![], true));
        }

        harness.mock_state.os_close_window(1);
        let destroyed = harness.mock_state.drain_events();
        if report_first {
            report_focus(&mut harness, 0);
            harness.app.update();
        }
        for event in destroyed {
            harness.world().write_message(event);
        }
        harness.app.update();
        if !report_first {
            report_focus(&mut harness, 0);
        }
        assert_in_view(&mut harness, 2, None);
    }
}

/// What the user sees: each desktop with its windows, where each window is, and
/// where the keyboard goes.
#[derive(Debug, PartialEq)]
struct View {
    desktops: Vec<(Vec<WinID>, bool)>,
    focused: Option<WinID>,
    front: Option<WinID>,
    frames: Vec<(WinID, IRect)>,
}

fn view(harness: &mut TestHarness) -> View {
    let desktops = desktops(harness);
    let ids = desktops.iter().flat_map(|(windows, _)| windows.clone());
    let frames = ids
        .map(|id| (id, harness.mock_state.ax_frame(id)))
        .collect();
    View {
        focused: focused(harness),
        front: harness.mock_state.front_window(),
        desktops,
        frames,
    }
}

/// Random commands end the same with and without a disturbance while the
/// windows are on their way: a focus that macOS gives to any other window, and a
/// slow frame.
#[test]
fn a_disturbance_during_a_switch_changes_nothing() {
    for seed in prop_seeds(16) {
        let mut rng = SplitMix64::new(seed);
        let mut calm = two_desktops();
        let mut disturbed = two_desktops();
        let mut trace = Vec::new();
        for _ in 0..12 {
            let count = desktops(&mut calm).len();
            let number = u32::try_from(rng.usize(count)).expect("a small number");
            let follow = *rng.pick(&[MoveFocus::Stay, MoveFocus::Follow]);
            let operation = match rng.usize(9) {
                0 if count < 4 => Operation::VirtualAdd,
                1 => Operation::VirtualClose,
                2 | 3 => Operation::VirtualMoveNumber(number, follow),
                4 => Operation::Focus(Direction::East),
                5 => Operation::Focus(Direction::West),
                _ => Operation::VirtualNumber(number),
            };
            let before = focused(&mut calm);
            start(&mut calm, operation.clone());
            calm.advance(Duration::from_secs(1));
            start(&mut disturbed, operation.clone());

            // Without a change of focus, a report is what the user picked.
            let is_switch = !matches!(operation, Operation::Focus(_));
            let reported = *rng.pick(&[0, 1, 2, 3, 10, 11]);
            let slow = rng.bool();
            let disturb = is_switch && focused(&mut calm) != before;
            trace.push((operation, disturb.then_some((reported, slow))));
            if disturb {
                report_focus(&mut disturbed, reported);
                if slow {
                    let strategy = disturbed
                        .world()
                        .resource_mut::<TimeUpdateStrategy>()
                        .into_inner();
                    let frame = std::mem::replace(
                        strategy,
                        TimeUpdateStrategy::ManualDuration(Duration::from_millis(240)),
                    );
                    disturbed.app.update();
                    disturbed.world().insert_resource(frame);
                }
            }
            disturbed.advance(Duration::from_secs(1));
            assert_eq!(
                view(&mut disturbed),
                view(&mut calm),
                "seed {seed}: {trace:#?}"
            );
        }
    }
}

/// Three windows of one app, with the focus on window 0, and a second desktop.
fn one_app() -> TestHarness {
    let mut harness = TestHarness::new().with_windows(3).with_finder();
    harness.settle();
    harness.mock_state.lag_like_macos(TEST_PROCESS_ID);
    run(&mut harness, "virtualadd");
    run(&mut harness, "virtual first");
    focus_window(&mut harness, 0);
    harness
}

/// Command-Tab, or a click in the Dock, goes to a window of the same app on
/// another desktop. On the way back the window that the user left has the focus
/// again, as after a switch by command.
#[test]
fn a_desktop_left_through_an_app_switch_keeps_its_focus() {
    for app_switch in [false, true] {
        let mut harness = one_app();
        focus_window(&mut harness, 2);
        run(&mut harness, "virtualsendnum 2");
        focus_window(&mut harness, 0);
        let before = frames(&harness, 0..2);
        if app_switch {
            harness.mock_state.focus_window(2);
        } else {
            run(&mut harness, "virtual last");
        }
        assert_in_view(&mut harness, 1, Some(2));
        run(&mut harness, "virtual first");
        assert_in_view(&mut harness, 0, Some(0));
        assert_eq!(frames(&harness, 0..2), before, "app switch {app_switch}");
    }
}

/// The user takes the window with the focus along to another desktop. Its
/// neighbour has the focus on the way back, and is in view.
#[test]
fn a_window_taken_along_leaves_the_focus_to_its_neighbour() {
    let mut harness = one_app();
    focus_window(&mut harness, 2);
    run(&mut harness, "maximize");
    run(&mut harness, "virtualmovenum 2");
    assert_in_view(&mut harness, 1, Some(2));
    run(&mut harness, "virtual first");
    assert_eq!(harness.mock_state.front_window(), Some(1));
    assert_in_sight(&harness, 1);
}

/// The same when the window with the focus closes out of sight.
#[test]
fn the_neighbour_of_a_window_that_closed_out_of_sight_comes_into_view() {
    let mut harness = one_app();
    for id in [1, 2] {
        focus_window(&mut harness, id);
        run(&mut harness, "maximize");
    }
    run(&mut harness, "virtual last");
    harness.mock_state.os_close_window(2);
    harness.advance(Duration::from_secs(2));
    run(&mut harness, "virtual first");
    assert_eq!(harness.mock_state.front_window(), Some(1));
    assert_in_sight(&harness, 1);
}

#[track_caller]
fn assert_in_sight(harness: &TestHarness, id: WinID) {
    let frame = harness.mock_state.ax_frame(id);
    assert!(
        frame.max.x > 50 && frame.min.x < TEST_DISPLAY_WIDTH - 50,
        "window {id} has the keyboard at {frame:?}"
    );
}

/// The user comes back from another display to an empty desktop. Commands then
/// do nothing, as after a switch to it, instead of changing the window on the
/// other display.
#[test]
fn an_empty_desktop_reached_from_another_display_has_no_focus() {
    let right = TEST_DISPLAY_WIDTH;
    let bounds = IRect::new(right, 0, right + EXT_DISPLAY_WIDTH, EXT_DISPLAY_HEIGHT);
    let mut harness = TestHarness::new()
        .with_windows(2)
        .with_display(EXT_DISPLAY_ID, bounds, vec![EXT_WORKSPACE_ID])
        .with_workspace_window(10, EXT_WORKSPACE_ID, |window| {
            window.frame = IRect::new(right, 20, right + 400, 600);
        });
    harness.mock_state.lag_like_macos(TEST_PROCESS_ID);
    harness.mock_state.set_spaces_follow_focus(true);
    harness.settle();
    focus_window(&mut harness, 0);
    run(&mut harness, "virtualadd");
    harness.run_cmd(Operation::FocusDisplay(Direction::East));
    harness.advance(Duration::from_secs(2));
    assert_eq!(harness.mock_state.front_window(), Some(10));

    harness.run_cmd(Operation::FocusDisplay(Direction::West));
    harness.advance(Duration::from_secs(2));
    assert_eq!(desktops(&mut harness)[1], (vec![], true));
    assert_eq!(harness.mock_state.front_window(), None);
    assert_eq!(harness.mock_state.active_display(), TEST_DISPLAY_ID);
    let before = harness.mock_state.ax_frame(10);
    run(&mut harness, "maximize");
    assert_eq!(harness.mock_state.ax_frame(10), before);
    assert_eq!(focused(&mut harness), None);
}

/// macOS shows native Space `space` on the only display, as after a swipe.
fn show_native_space(harness: &mut TestHarness, space: WorkspaceId) {
    harness
        .mock_state
        .activate_workspace(TEST_DISPLAY_ID, space, false);
    harness.world().write_message(Event::SpaceChanged);
    harness.advance(Duration::from_secs(1));
}

/// Two native Spaces on one display. The first has windows 0 and 1, and a second
/// desktop, which is empty and in view. The other one has windows 10 and 11.
fn empty_desktop_beside_another_space() -> TestHarness {
    let bounds = IRect::new(0, 0, TEST_DISPLAY_WIDTH, TEST_DISPLAY_HEIGHT);
    let mut harness = TestHarness::new()
        .with_display(
            TEST_DISPLAY_ID,
            bounds,
            vec![TEST_WORKSPACE_ID, OTHER_SPACE],
        )
        .with_windows(2)
        .with_workspace_window(10, OTHER_SPACE, |_| {})
        .with_workspace_window(11, OTHER_SPACE, |_| {})
        .with_finder();
    harness.mock_state.lag_like_macos(TEST_PROCESS_ID);
    harness.mock_state.set_spaces_follow_focus(true);
    harness.settle();
    focus_window(&mut harness, 0);
    run(&mut harness, "virtualadd");
    harness
}

/// The user uses window 10 in another native Space, and comes back to an empty
/// desktop. The window has its frame on the same display, but it is not in view,
/// so no command changes it, whether it is tiled or floats.
#[test]
fn commands_on_an_empty_desktop_leave_a_window_of_another_native_space_alone() {
    let look = |harness: &mut TestHarness| {
        let window = harness.window_entity(10);
        (
            frames(harness, [10, 11]),
            desktops_of(harness, TEST_WORKSPACE_ID),
            desktops_of(harness, OTHER_SPACE),
            harness.world().get::<Unmanaged>(window).is_some(),
        )
    };
    for floats in [false, true] {
        for command in [
            "maximize",
            "center",
            "resize grow",
            "swap east",
            "swap west",
            "stack east",
            "stack west",
            "virtualsendnum 1",
            "virtualmovenum 1",
            "manage",
        ] {
            println!("window 10 floats: {floats}, `{command}`");
            let mut harness = empty_desktop_beside_another_space();
            show_native_space(&mut harness, OTHER_SPACE);
            harness.mock_state.focus_window(10);
            harness.advance(Duration::from_secs(2));
            assert_eq!(focused(&mut harness), Some(10), "test setup");
            if floats {
                run(&mut harness, "manage");
            }

            show_native_space(&mut harness, TEST_WORKSPACE_ID);
            harness.mock_state.os_click_desktop();
            harness.advance(Duration::from_secs(3));
            assert_eq!(desktops(&mut harness)[1], (vec![], true));
            assert_eq!(harness.mock_state.front_window(), None);
            let before = look(&mut harness);
            run(&mut harness, command);
            assert_eq!(look(&mut harness), before);
            assert_eq!(focused(&mut harness), None);
        }
    }
}

/// A floating window of the Space that comes into view is on every desktop of
/// it, so it keeps the focus.
#[test]
fn a_floating_window_keeps_the_focus_on_an_empty_desktop_that_comes_into_view() {
    let mut harness = empty_desktop_beside_another_space();
    run(&mut harness, "virtual first");
    focus_window(&mut harness, 1);
    run(&mut harness, "manage");
    run(&mut harness, "virtual last");
    show_native_space(&mut harness, OTHER_SPACE);
    harness.mock_state.focus_window(1);
    harness.advance(Duration::from_secs(1));
    show_native_space(&mut harness, TEST_WORKSPACE_ID);
    assert_eq!(desktops(&mut harness)[1], (vec![], true));
    assert_eq!(focused(&mut harness), Some(1));
}
