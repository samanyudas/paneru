//! The overview on a window in full screen: only its card, but the whole bar,
//! and every way to go to another stop.

use std::time::Duration;

use bevy::math::IRect;
use objc2_core_foundation::CGPoint;

use crate::commands::{Direction, Operation};
use crate::ecs::overview::Input;
use crate::ecs::overview::bar::BarHit;
use crate::events::Event;
use crate::platform::{WinID, WorkspaceId};

use super::full_screen_desktops::{
    View::{self, Desktop as On, FullScreen as Video},
    assert_view, enter, row, three_desktops_and_a_display, three_videos,
};
use super::overview::{EXT_BOUNDS, Log, SETTLE, is_open, on_card, selected, shown};
use super::overview_bar::{NO_WINDOWS, bar, cards, click_on, close, next_frame, open};
use super::virtual_workspaces::{desktops, focus_window, focused, run};
use super::*;

/// The overview of `three_videos`, open on stop `start`.
fn open_on(start: &str) -> (TestHarness, Log) {
    let mut harness = three_videos();
    let steps = ["1", "f0", "f1", "2", "f10", "3"];
    for _ in steps.iter().take_while(|stop| **stop != start) {
        run(&mut harness, "virtual east");
    }
    open(harness)
}

fn space_on_screen(log: &Log) -> WorkspaceId {
    shown(log).rows[0].space
}

/// Mutant `full_screen_shows_no_bar`.
#[test]
fn a_full_screen_window_has_its_own_card_and_the_whole_bar() {
    let (mut harness, log) = open_on("f0");
    assert_view(&mut harness, Video(0));
    assert!(is_open(&mut harness));
    assert_eq!(cards(&log), [0]);
    assert_eq!(bar(&log), "1 [f0] f1 2 f10 3");
    let scene = shown(&log);
    let whole = IRect::new(0, 0, TEST_DISPLAY_WIDTH, TEST_DISPLAY_HEIGHT);
    assert_eq!(scene.rows[0].cards[0].real, whole);
    assert_eq!(scene.selected, Some(0));
    // Every other Space has its overview ready, each with its own stop in view.
    let beside = scene.beside.iter().map(|row| {
        let windows = row.cards.iter().map(|card| card.window);
        let in_view = row.bar.tabs.iter().filter(|tab| tab.in_view).count();
        (windows.collect::<Vec<_>>(), in_view)
    });
    let beside = beside.collect::<Vec<_>>();
    assert_eq!(beside, [(vec![2], 1), (vec![1], 1), (vec![10], 1)]);
}

/// Every way to a stop works from and to a window in full screen. The new cards
/// are there in the same frame, although macOS takes its time, and the
/// overview stays open. Mutants `full_screen_ignores_clicks`,
/// `full_screen_ignores_swipes`, `panel_stays_behind`, `close_on_space_change`,
/// and `close_keeps_old_focus`.
#[test]
fn the_overview_goes_from_stop_to_stop() {
    let swipe = |way| Event::Overview(Input::Swipe(way));
    let press = |operation| Event::Overview(Input::Desktop(operation));
    let cases: [(&str, &str, Event, &[WinID], View); 8] = [
        ("f0", "f1", swipe(0.1), &[1], Video(1)),
        ("f0", "1", swipe(-0.1), &[2], On(1, Some(2))),
        ("2", "f10", swipe(0.1), &[10], Video(10)),
        ("f10", "3", swipe(0.1), &NO_WINDOWS, On(3, None)),
        (
            "f0",
            "2",
            press(Operation::VirtualNumber(1)),
            &[3],
            On(2, Some(3)),
        ),
        ("f0", "3", Event::SpaceChanged, &NO_WINDOWS, On(3, None)),
        ("3", "f10", Event::SpaceChanged, &[10], Video(10)),
        ("f10", "1", Event::SpaceChanged, &[2], On(1, Some(2))),
    ];
    for (from, to, event, windows, view) in cases {
        let what = format!("from {from} to {to}");
        let (mut harness, log) = open_on(from);
        let event = match event {
            Event::SpaceChanged => click_on(&log, to),
            event => event,
        };
        let (space, now) = (space_on_screen(&log), bar(&log));
        let now = now.replace(['[', ']'], "");
        let wanted = now.split(' ').map(|stop| {
            let in_view = stop == to;
            if in_view {
                format!("[{stop}]")
            } else {
                stop.to_string()
            }
        });
        let wanted = wanted.collect::<Vec<_>>().join(" ");

        harness.mock_state.hold_space_switches(true);
        next_frame(&mut harness, event);
        harness.advance(Duration::from_millis(300));
        assert_eq!(
            (cards(&log).as_slice(), bar(&log)),
            (windows, wanted.clone()),
            "{what}"
        );
        assert_eq!(space_on_screen(&log), space, "{what}: macOS still shows it");

        while harness.mock_state.os_show_asked_space() {
            harness.advance(Duration::from_millis(100));
        }
        harness.mock_state.hold_space_switches(false);
        harness.advance(SETTLE);
        assert!(is_open(&mut harness), "{what}");
        assert_eq!(
            (cards(&log).as_slice(), bar(&log)),
            (windows, wanted),
            "{what}"
        );
        assert_ne!(space_on_screen(&log), space, "{what}: it came along");

        harness.run(vec![Event::Overview(Input::Close)]);
        harness.advance(SETTLE);
        println!("{what}");
        assert_view(&mut harness, view);
    }
}

/// macOS loses the request for the other Space. The engine asks again, with the
/// overview open or closed. Mutant `never_asks_again`.
#[test]
fn a_lost_request_for_a_space_is_made_again() {
    for (from, operation, view) in [
        ("1", Operation::Virtual(Direction::East), Video(0)),
        ("f0", Operation::VirtualNumber(1), On(2, Some(3))),
        ("f0", Operation::VirtualNumber(2), On(3, None)),
        ("f0", Operation::Virtual(Direction::East), Video(1)),
    ] {
        for in_the_overview in [true, false] {
            let (mut harness, _log) = open_on(from);
            if !in_the_overview {
                harness.run(vec![Event::Overview(Input::Close)]);
                harness.advance(SETTLE);
            }
            harness.mock_state.hold_space_switches(true);
            harness.run_cmd(operation.clone());
            harness.mock_state.hold_space_switches(false);
            harness.advance(SETTLE);
            assert_eq!(is_open(&mut harness), in_the_overview);
            harness.run(vec![Event::Overview(Input::Close)]);
            harness.advance(SETTLE);
            println!("from {from} to {view:?}, {in_the_overview}");
            assert_view(&mut harness, view);
        }
    }
}

/// A click on a card closes the overview and that window has the keyboard, also
/// while macOS is still on its way to the desktop of the card.
#[test]
fn a_click_on_a_card_goes_to_its_space() {
    for (from, to, window, view) in [
        ("f0", "f0", 0, Video(0)),
        ("f0", "f1", 1, Video(1)),
        ("f0", "2", 3, On(2, Some(3))),
        ("1", "f10", 10, Video(10)),
    ] {
        for wait in [0, 100] {
            let (mut harness, log) = open_on(from);
            if from != to {
                harness.mock_state.hold_space_switches(true);
                next_frame(&mut harness, click_on(&log, to));
                harness.advance(Duration::from_millis(wait));
            }
            let click = Input::Click(on_card(&shown(&log), window));
            harness.run(vec![Event::Overview(click)]);
            while harness.mock_state.os_show_asked_space() {
                harness.advance(Duration::from_millis(100));
            }
            harness.mock_state.hold_space_switches(false);
            harness.advance(SETTLE);
            println!("from {from} to {to}, after {wait} ms");
            assert!(!is_open(&mut harness));
            assert_view(&mut harness, view);
        }
    }
}

/// The user chose another window of the desktop than the one it remembers,
/// before macOS showed it.
#[test]
fn a_card_chosen_on_the_way_gets_the_keyboard() {
    let mut harness = three_videos();
    for id in [0, 1] {
        harness.mock_state.update_window(id, |window| {
            window.workspace_id = TEST_WORKSPACE_ID;
            window.is_full_screen = false;
        });
    }
    harness.advance(SETTLE);
    run(&mut harness, "virtualnum 2");
    run(&mut harness, "virtual east");
    let (mut harness, log) = open(harness);
    harness.mock_state.hold_space_switches(true);
    next_frame(&mut harness, click_on(&log, "1"));
    let there = cards(&log);
    for step in [Direction::First, Direction::Last] {
        harness.run(vec![Event::Overview(Input::Step(step))]);
    }
    let chosen = selected(&mut harness).unwrap();
    assert_eq!(there.last(), Some(&chosen));
    harness.run(vec![Event::Overview(Input::Pick)]);
    while harness.mock_state.os_show_asked_space() {
        harness.advance(Duration::from_millis(100));
    }
    harness.mock_state.hold_space_switches(false);
    harness.advance(SETTLE);
    assert_view(&mut harness, On(1, Some(chosen)));
}

/// It was opened on a full-screen window, and another display goes to one.
#[test]
fn it_stays_open_when_another_display_goes_to_full_screen() {
    let bounds = EXT_BOUNDS;
    let mut harness = three_videos();
    harness
        .mock_state
        .add_display(EXT_DISPLAY_ID, bounds, vec![EXT_WORKSPACE_ID]);
    harness.run(vec![Event::DisplayAdded {
        display_id: EXT_DISPLAY_ID,
    }]);
    harness.advance(SETTLE);
    run(&mut harness, "virtual east");
    let (mut harness, log) = open(harness);
    assert_eq!(shown(&log).rows.len(), 2);
    let state = &harness.mock_state;
    state.activate_workspace(EXT_DISPLAY_ID, 901, true);
    harness.advance(SETTLE);
    assert!(is_open(&mut harness));
    assert_eq!(cards(&log), [0]);
}

/// The keyboard is on another display when the user goes to a full-screen window
/// in the bar, or from one to a desktop. It comes along, and stays there when the
/// overview closes.
#[test]
fn the_keyboard_comes_along_from_another_display() {
    // The row is `1 f1 2 3`.
    for (starts_on_the_video, stop, view) in [
        (false, 1, Video(1)),
        (true, 0, On(1, Some(0))),
        (true, 3, On(3, None)),
    ] {
        let mut harness = three_desktops_and_a_display(true);
        focus_window(&mut harness, 1);
        enter(&mut harness, 1);
        if !starts_on_the_video {
            run(&mut harness, "virtual west");
        }
        run(&mut harness, "focusdisplay west");
        assert_eq!(focused(&mut harness), Some(11), "test setup");

        let (mut harness, log) = open(harness);
        let mut rows = shown(&log).rows.into_iter();
        let row = rows.find(|row| row.display == TEST_DISPLAY_ID);
        let stop = row.expect("a row").bar.tabs[stop].picture.stop;
        let press = Input::Bar(TEST_DISPLAY_ID, BarHit::Stop(stop));
        harness.run(vec![Event::Overview(press)]);
        harness.advance(SETTLE);
        harness.run(vec![Event::Overview(Input::Close)]);
        harness.advance(SETTLE);
        assert_view(&mut harness, view);
    }
}

/// macOS moves the keyboard to a window on a hidden desktop while the overview
/// is open. The user stays where they are. Mutant `follow_focus_while_open`.
#[test]
fn a_focus_from_macos_takes_the_user_nowhere() {
    let (mut harness, log) = open_on("1");
    harness.mock_state.focus_window(3);
    harness.advance(SETTLE);
    assert!(is_open(&mut harness));
    assert_eq!(
        (bar(&log).as_str(), cards(&log)),
        ("[1] f0 f1 2 f10 3", vec![2])
    );
    harness.run(vec![Event::Overview(Input::Close)]);
    harness.advance(SETTLE);
    assert_view(&mut harness, On(1, Some(2)));
}

/// `VoiceOver` presses a card in the frame in which its display goes to another
/// Space. The card is gone, so the press does nothing.
#[test]
fn a_press_on_a_card_that_is_gone_does_nothing() {
    let (mut harness, log) = open_on("1");
    let gone = cards(&log)[0];
    harness.mock_state.show_space(TEST_DISPLAY_ID, 100);
    next_frame(&mut harness, Event::Overview(Input::Press(gone)));
    harness.advance(SETTLE);
    assert!(is_open(&mut harness));
    assert_eq!(cards(&log), [0]);
}

/// The `x` closes the desktop behind a full-screen window, and the next one is
/// there when the user comes back.
#[test]
fn a_desktop_closes_from_a_full_screen_window() {
    let (mut harness, log) = open_on("f0");
    harness.run(vec![close(&log, "1")]);
    harness.advance(SETTLE);
    assert_eq!(
        (bar(&log).as_str(), cards(&log)),
        ("[f0] f1 1 f10 2", vec![0])
    );
    assert_eq!(row(&mut harness), "f0 f1 1 f10 2");
    assert_eq!(
        desktops(&mut harness),
        [(vec![3, 2], false), (vec![], false)]
    );
    harness.run(vec![click_on(&log, "1")]);
    harness.run(vec![Event::Overview(Input::Close)]);
    harness.advance(SETTLE);
    assert_view(&mut harness, On(1, Some(3)));
}

/// The only window is in full screen, and the user goes to the only desktop. No
/// window has the focus there, also not the one of macOS's input helper.
#[test]
fn the_only_desktop_is_empty_beside_a_video() {
    let mut harness = TestHarness::new().with_windows(1).with_finder();
    harness.settle();
    harness.mock_state.lag_like_macos(TEST_PROCESS_ID);
    harness.mock_state.set_spaces_follow_focus(true);
    enter(&mut harness, 0);
    let (mut harness, log) = open(harness);
    assert_eq!(bar(&log), "1 [f0]");
    harness.run(vec![click_on(&log, "1")]);
    harness.advance(SETTLE);
    harness.run(vec![Event::Overview(Input::Close)]);
    harness.advance(SETTLE);
    assert_view(&mut harness, On(1, None));
}

/// The window of macOS's input helper, which nobody sees, has no card.
#[test]
fn the_input_helper_has_no_card() {
    let mut harness = three_videos();
    for (id, app) in [(20, INPUT_HELPER), (21, FINDER)] {
        let frame = IRect::new(100, 100, 300, 200);
        let state = &harness.mock_state;
        let window = state.spawn_window(app, TEST_WORKSPACE_ID, id, frame);
        // So it floats, as the one of the input helper does.
        state.update_window(id, |window| window.traits.fixed_size = true);
        let spawn = crate::ecs::SpawnWindowTrigger(vec![window]);
        harness.world().trigger(spawn);
        harness.settle();
    }
    harness.advance(SETTLE);
    let (_harness, log) = open(harness);
    let cards = cards(&log);
    assert!(cards.contains(&21) && !cards.contains(&20), "{cards:?}");
}

/// A click beside the card closes the overview, and the video stays.
#[test]
fn a_click_beside_the_card_stays_on_the_video() {
    let (mut harness, _log) = open_on("f0");
    let click = Input::Click(CGPoint::new(20.0, 400.0));
    harness.run(vec![Event::Overview(click)]);
    harness.advance(SETTLE);
    assert!(!is_open(&mut harness));
    assert_view(&mut harness, Video(0));
}
