//! The desktop bar of the overview: every stop of the row, and going there.

use std::time::{Duration, Instant};

use bevy::ecs::hierarchy::ChildOf;
use bevy::ecs::query::With;
use bevy::math::{DVec2, IRect};
use objc2_core_foundation::CGPoint;

use crate::commands::{Direction, Operation};
use crate::config::Config;
use crate::ecs::layout::LayoutStrip;
use crate::ecs::overview::bar::{Bar, BarHit, Name, Tab};
use crate::ecs::overview::layout::DRect;
use crate::ecs::overview::{Input, Overview, RowScene, Scene};
use crate::ecs::{ActiveDisplayMarker, ActiveWorkspaceMarker};
use crate::events::Event;
use crate::manager::Display;
use crate::platform::WinID;

use super::full_screen_desktops::{
    View::{Desktop as On, FullScreen as Video},
    assert_view, enter, row, three_desktops, three_desktops_and_a_display, three_videos,
};
use super::overview::{Log, SETTLE, card, is_open, on_card, overview, record, shown, two_displays};
use super::virtual_workspaces::{all_parked, desktops, focus_window, focused, frames, run};
use super::*;

pub(super) const NO_WINDOWS: [WinID; 0] = [];

/// The name of a stop, as [`row`] writes it.
fn name(tab: &Tab) -> String {
    match (&tab.picture.name, tab.picture.stop.full_screen) {
        (Name::Desktop(number), None) => number.to_string(),
        (Name::FullScreen(app), Some(window)) => {
            assert_ne!(app, "", "the app of a full-screen window");
            format!("f{window}")
        }
        other => panic!("{other:?} is no stop"),
    }
}

/// The bar as [`row`] writes it, with the stop in view in brackets.
pub(super) fn bar_of(row: &RowScene) -> String {
    let stops = row.bar.tabs.iter().map(|tab| {
        let name = name(tab);
        if tab.in_view {
            format!("[{name}]")
        } else {
            name
        }
    });
    stops.collect::<Vec<_>>().join(" ")
}

pub(super) fn bar(log: &Log) -> String {
    let Scene { rows, .. } = shown(log);
    bar_of(&rows[0])
}

/// The overview of `harness`, open.
pub(super) fn open(mut harness: TestHarness) -> (TestHarness, Log) {
    let log = record(&mut harness);
    harness.run(vec![overview()]);
    (harness, log)
}

/// The windows with a card on the first display.
pub(super) fn cards(log: &Log) -> Vec<WinID> {
    let cards = shown(log).rows[0].cards.clone();
    cards.iter().map(|card| card.window).collect()
}

/// A click in the bar of the first display, at the middle of what `find` finds.
fn click_at(log: &Log, find: impl Fn(&Bar) -> Option<DRect>) -> Event {
    let row = &shown(log).rows[0];
    let place = find(&row.bar).expect("it is in the bar");
    let at = place.center() + row.bounds.min.as_dvec2();
    Event::Overview(Input::Click(CGPoint::new(at.x, at.y)))
}

fn tab(bar: &Bar, stop: &str) -> Tab {
    let tab = bar.tabs.iter().find(|tab| name(tab) == stop);
    tab.expect("the stop is in the bar").clone()
}

/// A click on `stop` of the first display, where the bar shows it now.
pub(super) fn click_on(log: &Log, stop: &str) -> Event {
    click_at(log, |bar| Some(tab(bar, stop).thumb))
}

/// A click on the `x` of `stop`.
pub(super) fn close(log: &Log, stop: &str) -> Event {
    click_at(log, |bar| tab(bar, stop).close)
}

/// A click on the `+`.
fn add(log: &Log) -> Event {
    click_at(log, |bar| Some(bar.add))
}

/// Runs one frame, with `event`.
pub(super) fn next_frame(harness: &mut TestHarness, event: Event) {
    harness.world().write_message(event);
    harness.app.update();
}

/// Mutant `full_screen_pill_is_not_drawn`.
#[test]
fn the_bar_has_every_stop_in_the_order_of_the_row() {
    let (mut harness, log) = open(three_videos());
    assert_eq!(row(&mut harness), "1 f0 f1 2 f10 3");
    assert_eq!(bar(&log), "[1] f0 f1 2 f10 3");
}

#[test]
fn a_user_with_one_desktop_has_it_in_the_bar() {
    let (mut harness, log) = two_displays();
    harness.run(vec![overview()]);
    let rows = shown(&log).rows;
    assert_eq!(rows.iter().map(bar_of).collect::<Vec<_>>(), ["[1]", "[1]"]);
}

/// The picture of a hidden desktop has its windows where they will be, and not
/// in the corner where they are parked.
#[test]
fn the_pictures_have_the_windows_in_their_places() {
    let mut harness = three_desktops();
    run(&mut harness, "virtualnum 2");
    let (mut harness, log) = open(harness);
    let places = |log: &Log| {
        let tabs = shown(log).rows[0].bar.tabs.clone();
        let pictures = tabs.into_iter().map(|tab| tab.picture.windows);
        pictures.collect::<Vec<_>>()
    };
    let before = places(&log);
    let windows = |index: usize| {
        let small = before[index].iter().map(|window| window.window);
        small.collect::<Vec<WinID>>()
    };
    assert_eq!(windows(1), [3, 10]);
    assert!(windows(0).contains(&1), "the window with the focus there");
    assert_eq!(windows(2), [] as [WinID; 0]);

    harness.run(vec![overview()]);
    run(&mut harness, "virtualnum 1");
    harness.run(vec![overview()]);
    assert_eq!(places(&log), before, "on another desktop");
}

/// A click goes to a desktop, and its cards are there in the next frame. The
/// overview stays open, also on a desktop without windows. Mutants
/// `empty_desktop_keeps_old_cards`, `close_on_empty_desktop`.
#[test]
fn a_click_on_a_desktop_shows_its_windows_at_once() {
    let (mut harness, log) = open(three_desktops());
    assert_eq!(cards(&log), [0, 1, 2]);
    for (stop, windows, bar_now, focus) in [
        ("2", &[3, 10][..], "1 [2] 3", Some(3)),
        ("3", &NO_WINDOWS, "1 2 [3]", None),
        ("1", &[0, 1, 2], "[1] 2 3", Some(1)),
        ("3", &NO_WINDOWS, "1 2 [3]", None),
    ] {
        next_frame(&mut harness, click_on(&log, stop));
        assert_eq!(cards(&log), windows, "on {stop}, at once");
        assert_eq!(bar(&log), bar_now, "on {stop}, at once");
        harness.advance(SETTLE);
        assert!(is_open(&mut harness), "on {stop}");
        assert_eq!(cards(&log), windows, "on {stop}");
        assert_eq!(shown(&log).selected, focus, "on {stop}");
        let number: usize = stop.parse().unwrap();
        for (index, (desktop_windows, _)) in desktops(&mut harness).into_iter().enumerate() {
            for id in desktop_windows {
                assert_eq!(
                    all_parked(&harness, [id]),
                    index + 1 != number,
                    "on {stop}: {id}"
                );
            }
        }
        assert_eq!(focused(&mut harness), Some(1), "overview keeps keyboard");
    }
    harness.run(vec![Event::Overview(Input::Close)]);
    harness.advance(SETTLE);
    assert!(!is_open(&mut harness));
    assert_view(&mut harness, On(3, None));
}

/// A click on the desktop in view, or between two, does nothing.
#[test]
fn a_click_beside_the_stops_does_nothing() {
    let (mut harness, log) = open(three_desktops());
    let bar_frame = shown(&log).rows[0].bar.clone();
    let between = bar_frame.tabs[0].frame.max.x + 2.0;
    let gap = CGPoint::new(between, bar_frame.frame.center().y);
    let clicks = [click_on(&log, "1"), Event::Overview(Input::Click(gap))];
    for click in clicks {
        next_frame(&mut harness, click);
        harness.advance(SETTLE);
        assert!(is_open(&mut harness));
        assert_eq!(bar(&log), "[1] 2 3");
    }
}

/// The user points at what they see. When the row changes in the same moment,
/// the click is still for that desktop. Mutant `pill_click_by_position`.
#[test]
fn a_click_names_the_desktop_and_not_its_place() {
    let mut harness = three_desktops();
    run(&mut harness, "virtualadd");
    run(&mut harness, "virtualnum 2");
    let (mut harness, log) = open(harness);
    assert_eq!(bar(&log), "1 [2] 3 4");
    let click = click_on(&log, "3");
    let close = Event::Overview(Input::Desktop(Operation::VirtualClose));
    harness.world().write_message(close);
    next_frame(&mut harness, click);
    assert_eq!(bar(&log), "1 [2] 3", "the third one is the second now");
    assert_eq!(cards(&log), NO_WINDOWS);
}

/// The shortcuts for desktops work in the overview, on the display with the
/// selection, and the overview stays open.
#[test]
fn the_shortcuts_go_to_desktops_in_the_overview() {
    let (mut harness, log) = open(three_desktops());
    for (argv, now) in [
        ("virtual east", "1 [2] 3"),
        ("virtual east", "1 2 [3]"),
        ("virtual east", "1 2 [3]"),
        ("virtual first", "[1] 2 3"),
        ("virtualnum 3", "1 2 [3]"),
        ("virtual west", "1 [2] 3"),
        ("virtualadd", "1 2 3 [4]"),
        ("virtualclose", "1 2 [3]"),
    ] {
        run(&mut harness, argv);
        assert!(is_open(&mut harness), "`{argv}`");
        assert_eq!(bar(&log), now, "`{argv}`");
    }
}

/// The swipe goes one desktop along on the display with the pointer.
#[test]
fn a_swipe_goes_one_desktop_along() {
    let (mut harness, log) = open(three_desktops());
    for (way, now) in [
        (0.06, "1 [2] 3"),
        (0.2, "1 2 [3]"),
        (0.06, "1 2 [3]"),
        (-0.06, "1 [2] 3"),
    ] {
        harness.run(vec![Event::Overview(Input::Swipe(way))]);
        harness.advance(SETTLE);
        assert!(is_open(&mut harness));
        assert_eq!(bar(&log), now, "{way}");
    }
}

/// Only a click on a card picks the window. It is in front with the keyboard,
/// and not the one that had it on that desktop. Mutant
/// `click_focuses_the_remembered_window`.
#[test]
fn a_click_on_a_card_closes_the_overview_on_that_window() {
    for window in [3, 10] {
        let (mut harness, log) = open(three_desktops());
        next_frame(&mut harness, click_on(&log, "2"));
        let click = Input::Click(on_card(&shown(&log), window));
        harness.run(vec![Event::Overview(click)]);
        harness.advance(SETTLE);
        assert!(!is_open(&mut harness));
        assert_view(&mut harness, On(2, Some(window)));

        harness.run(vec![overview()]);
        run(&mut harness, "virtualnum 1");
        run(&mut harness, "virtualnum 2");
        assert_eq!(
            shown(&log).selected,
            Some(window),
            "the desktop remembers it"
        );
    }
}

/// macOS gives the keyboard to a window of a hidden desktop while the overview
/// is open. The user stays where they are, and has the keyboard there again
/// once it closes. Mutants `follow_focus_while_open`, `close_keeps_old_focus`.
#[test]
fn a_focus_that_the_user_did_not_choose_changes_nothing() {
    for (on, view) in [("1", On(1, Some(1))), ("3", On(3, None))] {
        let (mut harness, log) = open(three_desktops());
        next_frame(&mut harness, click_on(&log, on));
        harness.advance(SETTLE);
        let now = bar(&log);
        for window in [3, 10] {
            harness.mock_state.focus_window(window);
            harness.advance(Duration::from_millis(200));
            assert_eq!(bar(&log), now, "window {window}");
        }
        harness.advance(SETTLE);
        assert!(is_open(&mut harness));
        assert_eq!(bar(&log), now);
        harness.run(vec![Event::Overview(Input::Close)]);
        harness.advance(SETTLE);
        assert_view(&mut harness, view);
    }
}

/// Opens the overview of `harness`, and clicks on display `display`: on the stop
/// in view there, or on the middle of what it shows.
fn click_on_display(harness: TestHarness, display: u32, on_the_stop: bool) -> TestHarness {
    let (mut harness, log) = open(harness);
    let mut rows = shown(&log).rows.into_iter();
    let row = rows.find(|row| row.display == display).expect("a row");
    let mut tabs = row.bar.tabs.iter();
    let at = if on_the_stop {
        tabs.find(|tab| tab.in_view).expect("one in view").thumb
    } else {
        row.screen
    };
    let at = at.center() + row.bounds.min.as_dvec2();
    let click = Input::Click(CGPoint::new(at.x, at.y));
    harness.run(vec![Event::Overview(click)]);
    harness.advance(SETTLE);
    assert_eq!(is_open(&mut harness), on_the_stop);
    harness
}

/// The keyboard is on another display when the user clicks the stop that a
/// display shows. It goes there, and the overview stays open.
#[test]
fn a_click_on_the_stop_in_view_takes_the_keyboard_to_its_display() {
    for (stop, view) in [
        ("virtualnum 1", On(1, Some(1))),
        ("virtualnum 3", On(3, None)),
        ("a video", Video(1)),
    ] {
        let mut harness = three_desktops_and_a_display(true);
        if stop == "a video" {
            focus_window(&mut harness, 1);
            enter(&mut harness, 1);
        } else {
            run(&mut harness, stop);
        }
        run(&mut harness, "focusdisplay west");
        assert_eq!(focused(&mut harness), Some(11), "test setup");

        let mut harness = click_on_display(harness, TEST_DISPLAY_ID, true);
        harness.run(vec![Event::Overview(Input::Close)]);
        harness.advance(SETTLE);
        println!("{stop}");
        assert_view(&mut harness, view);
    }
}

/// The user clicks the box of an empty desktop, which says that they can use it,
/// while another display has the keyboard.
#[test]
fn a_click_on_an_empty_desktop_takes_the_keyboard_to_its_display() {
    let mut harness = three_desktops_and_a_display(true);
    run(&mut harness, "virtualnum 3");
    run(&mut harness, "focusdisplay west");
    assert_eq!(focused(&mut harness), Some(11), "test setup");
    let mut harness = click_on_display(harness, TEST_DISPLAY_ID, false);
    assert_view(&mut harness, On(3, None));

    // Each display has one desktop, and the other one is empty.
    let mut harness = three_desktops_and_a_display(false);
    for _ in 0..2 {
        run(&mut harness, "virtualclose");
    }
    let mut harness = click_on_display(harness, EXT_DISPLAY_ID, false);
    assert_eq!(harness.mock_state.front_window(), None);
    assert_eq!(active_display(&mut harness), EXT_DISPLAY_ID);
}

/// An app brings its window to the front on a display where the user is not, or
/// on a hidden desktop there, while the overview is open. The user closes it and
/// has the keyboard where they left it. When they go to that app, as with
/// Cmd-Tab, the keyboard is there.
#[test]
fn an_app_on_another_display_takes_the_keyboard_only_when_the_user_goes_there() {
    for (on, stray) in [(11, 10), (11, 1), (1, 11)] {
        for goes_there in [false, true] {
            let mut harness = three_desktops_and_a_display(true);
            focus_window(&mut harness, on);
            let (mut harness, _log) = open(harness);
            harness.advance(SETTLE);
            harness.mock_state.focus_window(stray);
            harness.advance(Duration::from_millis(200));
            assert!(is_open(&mut harness));
            assert_eq!(focused(&mut harness), Some(on));

            let input = if goes_there {
                Input::LostKeyboard
            } else {
                Input::Close
            };
            harness.run(vec![Event::Overview(input)]);
            harness.advance(SETTLE);
            assert!(!is_open(&mut harness));
            let now = if goes_there { stray } else { on };
            let what = format!("from {on}, {stray} in front, {goes_there}");
            assert_eq!(
                (focused(&mut harness), harness.mock_state.front_window()),
                (Some(now), Some(now)),
                "{what}"
            );
            let display = if now == 11 {
                EXT_DISPLAY_ID
            } else {
                TEST_DISPLAY_ID
            };
            assert_eq!(active_display(&mut harness), display, "{what}");
        }
    }
}

/// The display that the engine has as the active one.
pub(super) fn active_display(harness: &mut TestHarness) -> u32 {
    let world = harness.world();
    let mut displays = world.query_filtered::<&Display, With<ActiveDisplayMarker>>();
    displays.single(world).expect("one display").id()
}

/// The display that owns the strip with `ActiveWorkspaceMarker`.
pub(super) fn active_workspace_display(harness: &mut TestHarness) -> u32 {
    let world = harness.world();
    let mut strips =
        world.query_filtered::<&ChildOf, (With<LayoutStrip>, With<ActiveWorkspaceMarker>)>();
    let display = strips.single(world).expect("one active strip").parent();
    world.get::<Display>(display).expect("a display").id()
}

/// Where any card (tiled, floating, or full-screen) is on its display.
pub(super) fn on_any_card(scene: &Scene, window: WinID) -> CGPoint {
    let row = scene
        .rows
        .iter()
        .find(|row| row.cards.iter().any(|card| card.window == window))
        .expect("a row with the card");
    let target = card(scene, window);
    let pan = if target.floating { 0.0 } else { row.pan };
    let at = target.frame.center() - DVec2::new(pan, 0.0) + row.bounds.min.as_dvec2();
    CGPoint::new(at.x, at.y)
}

/// Spawns a floating Finder window on the external display.
pub(super) fn spawn_floating_on_ext(harness: &mut TestHarness, id: WinID) {
    let frame = IRect::new(-EXT_DISPLAY_WIDTH + 100, 100, -EXT_DISPLAY_WIDTH + 400, 300);
    let win = harness
        .mock_state
        .spawn_window(FINDER, EXT_WORKSPACE_ID, id, frame);
    harness
        .mock_state
        .update_window(id, |window| window.traits.fixed_size = true);
    harness
        .world()
        .trigger(crate::ecs::SpawnWindowTrigger(vec![win]));
    harness.settle();
    harness.advance(SETTLE);
}

/// The user goes to an app with a window on a hidden desktop, as with Cmd-Tab.
/// The overview gives way, and the user is at that window.
#[test]
fn another_app_takes_the_user_to_its_desktop() {
    let (mut harness, _log) = open(three_desktops());
    harness.advance(SETTLE);
    harness.mock_state.focus_window(10);
    harness
        .world()
        .write_message(Event::Overview(Input::LostKeyboard));
    harness.advance(SETTLE);
    assert!(!is_open(&mut harness));
    assert_view(&mut harness, On(2, Some(10)));
}

/// An app that is busy takes its time to give a title, and the click must not wait
/// for it. So no click asks for one again.
#[test]
fn a_click_asks_no_app_for_a_title() {
    let (mut harness, log) = open(three_desktops());
    let title = |log: &Log| card(&shown(log), 1).title;
    let before = title(&log);
    harness
        .mock_state
        .update_window(1, |window| window.title = "New".into());
    for stop in ["2", "1"] {
        next_frame(&mut harness, click_on(&log, stop));
        harness.advance(SETTLE);
    }
    assert_eq!(title(&log), before, "the app was asked again");
    harness.run(vec![Event::WindowTitleChanged { window_id: 1 }]);
    assert_eq!(title(&log), "New");
}

/// The click and the frame after it, with ten desktops and sixty windows, in a
/// build that is not optimized.
#[test]
fn a_click_is_quick_with_many_windows() {
    const WINDOWS: WinID = 60;
    let mut harness = TestHarness::new().with_windows(WINDOWS);
    harness.settle();
    for _ in 1..10 {
        run(&mut harness, "virtualadd");
    }
    run(&mut harness, "virtualnum 1");
    for id in 6..WINDOWS {
        let argv = format!("virtualsendid {id} {}", id / 6 + 1);
        run(&mut harness, &argv);
    }
    let (mut harness, log) = open(harness);
    harness.advance(SETTLE);
    let mut slowest = Duration::ZERO;
    for stop in ["2", "10", "5", "1"] {
        let click = click_on(&log, stop);
        let start = Instant::now();
        next_frame(&mut harness, click);
        slowest = slowest.max(start.elapsed());
        assert_eq!(cards(&log).len(), 6, "the cards of desktop {stop}");
        harness.advance(SETTLE);
    }
    println!("two frames with a click take {slowest:?} at most");
    assert!(slowest < Duration::from_millis(250), "{slowest:?}");
}

/// The `+` adds a desktop at the end of the row, and the user stays where they
/// are. Mutant `add_goes_after_the_current_desktop`.
#[test]
fn the_plus_adds_a_desktop_at_the_end() {
    for (start, before, after) in [
        (three_desktops(), "[1] 2 3", "[1] 2 3 4"),
        (three_videos(), "[1] f0 f1 2 f10 3", "[1] f0 f1 2 f10 3 4"),
    ] {
        let (mut harness, log) = open(start);
        let (windows, focus) = (cards(&log), shown(&log).selected);
        assert_eq!(bar(&log), before);
        next_frame(&mut harness, add(&log));
        assert_eq!(bar(&log), after, "at once");
        harness.advance(SETTLE);
        assert_eq!((cards(&log), shown(&log).selected), (windows, focus));
        assert_eq!(bar(&log), after);

        next_frame(&mut harness, click_on(&log, "4"));
        assert_eq!(cards(&log), NO_WINDOWS);
        harness.run(vec![Event::Overview(Input::Close)]);
        harness.advance(SETTLE);
        assert_view(&mut harness, On(4, None));
    }
}

/// With `reap_empty_workspaces`, a desktop that the user just added stays for as
/// long as the overview is open.
#[test]
fn an_added_desktop_stays_while_the_overview_is_open() {
    let config = Config::try_from("[options]\nreap_empty_workspaces = true\n").unwrap();
    for goes_there in [false, true] {
        let (mut harness, log) = open(three_desktops());
        harness.world().insert_resource(config.clone());
        harness.run(vec![add(&log)]);
        harness.advance(SETTLE);
        assert_eq!(bar(&log), "[1] 2 3 4");
        if goes_there {
            harness.run(vec![click_on(&log, "4")]);
        }
        harness.run(vec![Event::Overview(Input::Close)]);
        harness.advance(SETTLE);
        // The empty desktops out of view go as the overview closes.
        assert_eq!(row(&mut harness), if goes_there { "1 2 3" } else { "1 2" });
    }
}

/// `VoiceOver` presses what it reads: a stop, a video and the `+`. A press on a
/// desktop that went in the same moment does nothing, and neither does one that
/// comes after the overview.
#[test]
fn voiceover_goes_to_a_stop_and_adds_a_desktop() {
    let press = |log: &Log, hit| Event::Overview(Input::Bar(shown(log).rows[0].display, hit));
    let stop = |log: &Log, name| BarHit::Stop(tab(&shown(log).rows[0].bar, name).picture.stop);
    let (mut harness, log) = open(three_videos());
    for (name, after) in [
        ("2", "1 f0 f1 [2] f10 3"),
        ("f10", "1 f0 f1 2 [f10] 3"),
        ("3", "1 f0 f1 2 f10 [3]"),
    ] {
        let event = press(&log, stop(&log, name));
        next_frame(&mut harness, event);
        harness.advance(SETTLE);
        assert_eq!(bar(&log), after);
        assert!(is_open(&mut harness));
    }
    let event = press(&log, BarHit::Add);
    next_frame(&mut harness, event);
    assert_eq!(bar(&log), "1 f0 f1 2 f10 [3] 4");

    let (fourth, second) = (stop(&log, "4"), stop(&log, "2"));
    let closed = close(&log, "4");
    harness.world().write_message(closed);
    let event = press(&log, fourth);
    next_frame(&mut harness, event);
    harness.advance(SETTLE);
    assert_eq!(bar(&log), "1 f0 f1 2 f10 [3]");

    let late = press(&log, second);
    harness.run(vec![Event::Overview(Input::Close)]);
    harness.run(vec![late]);
    harness.advance(SETTLE);
    assert_view(&mut harness, On(3, None));
}

/// The `x` closes a desktop, in view or not, and its windows go to the one on
/// its left, or on its right when it was the first.
#[test]
fn the_cross_closes_a_desktop() {
    for (from, closed, bar_now, windows, focus) in [
        // Out of view: the user stays, and the windows come to them.
        ("1", "2", "[1] 2", &[0, 1, 2, 3, 10][..], Some(1)),
        ("2", "1", "[1] 2", &[3, 10, 0, 1, 2], Some(3)),
        ("1", "3", "[1] 2", &[0, 1, 2], Some(1)),
        ("3", "2", "1 [2]", &NO_WINDOWS, None),
        // In view: the user goes along.
        ("2", "2", "[1] 2", &[0, 1, 2, 3, 10], Some(1)),
        ("1", "1", "[1] 2", &[3, 10, 0, 1, 2], Some(3)),
        ("3", "3", "1 [2]", &[3, 10], Some(3)),
    ] {
        let what = format!("closes {closed} on {from}");
        let (mut harness, log) = open(three_desktops());
        if from != "1" {
            harness.run(vec![click_on(&log, from)]);
            harness.advance(SETTLE);
        }
        next_frame(&mut harness, close(&log, closed));
        assert_eq!(bar(&log), bar_now, "{what}, at once");
        harness.advance(SETTLE);
        assert!(is_open(&mut harness), "{what}");
        assert_eq!(
            (bar(&log).as_str(), &cards(&log)[..]),
            (bar_now, windows),
            "{what}"
        );
        assert_eq!(shown(&log).selected, focus, "{what}");

        harness.run(vec![Event::Overview(Input::Close)]);
        harness.advance(SETTLE);
        let number = bar_now.find('[').map_or(0, |at| at / 2 + 1);
        assert_view(&mut harness, On(number, focus));
    }
}

/// The windows of a closed desktop bring its focus along to an empty one.
#[test]
fn a_closed_desktop_brings_its_focus_to_an_empty_one() {
    let (mut harness, log) = open(three_desktops());
    harness.run(vec![click_on(&log, "2")]);
    harness.run(vec![Event::Overview(Input::Step(Direction::East))]);
    let chosen = shown(&log).selected;
    harness.run(vec![Event::Overview(Input::Pick)]);
    harness.advance(SETTLE);
    assert_view(&mut harness, On(2, chosen));
    harness.run(vec![overview()]);
    harness.run(vec![click_on(&log, "3")]);
    harness.run(vec![close(&log, "1")]);
    assert_eq!(bar(&log), "1 [2]");
    harness.run(vec![close(&log, "1")]);
    harness.advance(SETTLE);
    assert_eq!(bar(&log), "[1]");
    assert_eq!(cards(&log), [3, 10, 0, 1, 2]);
    assert_eq!(shown(&log).selected, chosen);
    harness.run(vec![Event::Overview(Input::Close)]);
    harness.advance(SETTLE);
    assert_view(&mut harness, On(1, chosen));
}

/// The windows that come to an empty desktop in view show with their focus in
/// sight, also on a display without the keyboard.
#[test]
fn a_closed_desktop_shows_its_focus_on_an_empty_one() {
    let (mut harness, log) = two_displays();
    for id in [0, 1, 2] {
        focus_window(&mut harness, id);
        run(&mut harness, "maximize");
    }
    run(&mut harness, "focus last");
    let last = focused(&mut harness).expect("a focus");
    let before = frames(&harness, [last]);
    run(&mut harness, "virtualadd");
    focus_window(&mut harness, 10);
    harness.run(vec![overview()]);
    assert_eq!(bar(&log), "1 [2]");
    harness.run(vec![close(&log, "1")]);
    harness.run(vec![Event::Overview(Input::Close)]);
    harness.advance(SETTLE);
    assert_eq!(focused(&mut harness), Some(10));
    assert_eq!(frames(&harness, [last]), before);
}

/// The user is on an empty desktop and closes another empty one. They stay, and
/// macOS is not asked for the focus again. It would open the window of the input
/// helper once more, which got the focus now that one desktop is left.
#[test]
fn a_closed_empty_desktop_changes_no_focus() {
    let mut harness = TestHarness::new().with_finder();
    harness.settle();
    harness.mock_state.lag_like_macos(TEST_PROCESS_ID);
    run(&mut harness, "virtualadd");
    let (mut harness, log) = open(harness);
    assert_eq!(bar(&log), "1 [2]");
    let helper = harness.mock_state.input_helper_window();
    harness.run(vec![close(&log, "1")]);
    harness.advance(SETTLE);
    assert_eq!(bar(&log), "[1]");
    assert_eq!(harness.mock_state.input_helper_window(), helper);
    assert_eq!(focused(&mut harness), None);
}

#[test]
fn the_only_desktop_and_a_video_have_no_cross() {
    let crosses = |log: &Log| {
        let tabs = shown(log).rows[0].bar.tabs.clone();
        let with = tabs.iter().filter(|tab| tab.close.is_some());
        with.map(name).collect::<Vec<_>>().join(" ")
    };
    let (_harness, log) = open(three_videos());
    assert_eq!(crosses(&log), "1 2 3");

    let (mut harness, log) = two_displays();
    harness.run(vec![overview()]);
    assert_eq!(crosses(&log), "");
    harness.run(vec![add(&log)]);
    assert_eq!(crosses(&log), "1 2");
}

/// On a display that does not have the keyboard, the next desktop shows, and
/// the keyboard stays where it is.
#[test]
fn a_closed_desktop_of_another_display_takes_no_keyboard() {
    let (mut harness, log) = two_displays();
    run(&mut harness, "virtualadd");
    run(&mut harness, "virtualnum 1");
    run(&mut harness, "virtualmovenum 2");
    focus_window(&mut harness, 10);
    harness.run(vec![overview()]);
    assert_eq!((bar(&log).as_str(), &cards(&log)[..]), ("1 [2]", &[0][..]));

    harness.run(vec![close(&log, "2")]);
    harness.advance(SETTLE);
    assert_eq!(
        (bar(&log).as_str(), &cards(&log)[..]),
        ("[1]", &[1, 2, 0][..])
    );
    assert!(is_open(&mut harness));
    assert_eq!(focused(&mut harness), Some(10));
    harness.run(vec![Event::Overview(Input::Close)]);
    harness.advance(SETTLE);
    assert_eq!(focused(&mut harness), Some(10));
}

/// Clicking the stop already in view on another display moves the selection
/// there, so a desktop shortcut switches that display and not the old one.
#[test]
fn a_desktop_shortcut_acts_on_the_display_whose_stop_was_clicked() {
    let mut harness = three_desktops_and_a_display(true);
    focus_window(&mut harness, 11);
    run(&mut harness, "virtualadd");
    run(&mut harness, "virtualnum 1");
    focus_window(&mut harness, 1);
    assert_eq!(active_display(&mut harness), TEST_DISPLAY_ID);

    let (mut harness, log) = open(harness);
    let other = shown(&log)
        .rows
        .into_iter()
        .find(|row| row.display == EXT_DISPLAY_ID)
        .expect("other display");
    let at = other.bar.tabs[0].thumb.center() + other.bounds.min.as_dvec2();
    harness.run(vec![Event::Overview(Input::Click(CGPoint::new(
        at.x, at.y,
    )))]);
    harness.advance(SETTLE);
    assert!(is_open(&mut harness));
    assert_eq!(
        harness
            .world()
            .resource::<Overview>()
            .at()
            .map(|at| at.display),
        Some(EXT_DISPLAY_ID)
    );

    run(&mut harness, "virtual east");
    let scene = shown(&log);
    let main_bar = bar_of(
        scene
            .rows
            .iter()
            .find(|row| row.display == TEST_DISPLAY_ID)
            .unwrap(),
    );
    let other_bar = bar_of(
        scene
            .rows
            .iter()
            .find(|row| row.display == EXT_DISPLAY_ID)
            .unwrap(),
    );
    assert_eq!(main_bar, "[1] 2 3");
    assert_eq!(other_bar, "1 [2]");
    harness.run(vec![Event::Overview(Input::Close)]);
    harness.advance(SETTLE);
    assert_eq!(active_display(&mut harness), EXT_DISPLAY_ID);
}

/// Clicking the stop already in view on another display and pressing Return
/// focuses that display's window instead of the old display's.
#[test]
fn return_focuses_the_display_whose_stop_was_clicked() {
    let mut harness = three_desktops_and_a_display(true);
    focus_window(&mut harness, 1);

    let (mut harness, log) = open(harness);
    let other = shown(&log)
        .rows
        .into_iter()
        .find(|row| row.display == EXT_DISPLAY_ID)
        .expect("other display");
    let at = other.bar.tabs[0].thumb.center() + other.bounds.min.as_dvec2();
    harness.run(vec![Event::Overview(Input::Click(CGPoint::new(
        at.x, at.y,
    )))]);
    harness.advance(SETTLE);
    assert!(is_open(&mut harness));

    harness.run(vec![Event::Overview(Input::Pick)]);
    harness.advance(SETTLE);
    assert!(!is_open(&mut harness));
    assert_eq!(
        (focused(&mut harness), harness.mock_state.front_window()),
        (Some(11), Some(11))
    );
    assert_eq!(active_display(&mut harness), EXT_DISPLAY_ID);
}

/// Clicking a floating card on another display after a stray focus report there
/// moves both active display and active workspace markers to that display.
#[test]
fn a_click_on_a_floating_card_on_another_display_moves_the_active_display() {
    let mut harness = three_desktops_and_a_display(true);
    spawn_floating_on_ext(&mut harness, 25);
    focus_window(&mut harness, 1);
    assert_eq!(active_display(&mut harness), TEST_DISPLAY_ID);

    let (mut harness, log) = open(harness);
    harness.advance(SETTLE);
    harness.mock_state.focus_window(11);
    harness.advance(Duration::from_millis(200));
    assert!(is_open(&mut harness));

    let click = Input::Click(on_any_card(&shown(&log), 25));
    harness.run(vec![Event::Overview(click)]);
    harness.advance(SETTLE);

    assert!(!is_open(&mut harness));
    assert_eq!(
        (focused(&mut harness), harness.mock_state.front_window()),
        (Some(25), Some(25))
    );
    assert_eq!(active_display(&mut harness), EXT_DISPLAY_ID);
    assert_eq!(active_workspace_display(&mut harness), EXT_DISPLAY_ID);
}

/// A window that opens on the stop in view while the overview is open becomes
/// the selected one and keeps the keyboard after Escape.
#[test]
fn escape_keeps_the_new_window_that_opened_on_the_same_desktop() {
    let mut harness = TestHarness::new().with_app(2, "quit.b", "Quit-B", |_| {});
    let windows = [(0, TEST_PROCESS_ID), (1, 2), (2, TEST_PROCESS_ID)]
        .into_iter()
        .map(|(id, pid)| {
            harness.mock_state.spawn_window(
                pid,
                TEST_WORKSPACE_ID,
                id,
                IRect::new(id * 300, 24, id * 300 + 300, 764),
            )
        })
        .collect();
    harness.existed_at_launch(0..3);
    harness.mock_state.lag_like_macos(TEST_PROCESS_ID);
    harness.mock_state.set_spaces_follow_focus(true);
    harness
        .world()
        .trigger(crate::ecs::SpawnWindowTrigger(windows));
    harness.mock_state.focus_window(0);
    harness.advance(Duration::from_secs(4));
    assert_eq!(focused(&mut harness), Some(0));

    let (mut harness, _) = open(harness);
    harness.advance(SETTLE);
    let win = harness.mock_state.spawn_window(
        TEST_PROCESS_ID,
        TEST_WORKSPACE_ID,
        10,
        IRect::new(0, 24, 300, 764),
    );
    harness
        .world()
        .trigger(crate::ecs::SpawnWindowTrigger(vec![win]));
    harness.mock_state.focus_window(10);
    harness.advance(Duration::from_millis(500));
    assert!(is_open(&mut harness));
    assert_eq!(harness.mock_state.front_window(), Some(10));
    harness.run_event(Event::Overview(Input::Close));
    harness.advance(SETTLE);
    assert_eq!(
        (focused(&mut harness), harness.mock_state.front_window()),
        (Some(10), Some(10))
    );
}

/// Closing the overview with Escape while switching to another display whose
/// Space switch lands in a third Space updates `ActiveDisplayMarker` along with
/// `ActiveWorkspaceMarker`.
#[test]
fn closing_overview_while_switching_to_other_display_that_lands_in_third_space_updates_active_display()
 {
    let mut harness = three_desktops_and_a_display(true);
    let state = harness.mock_state.clone();
    // Put two windows on the built-in display into native full screen.
    for (id, fs_space) in [(0, 910), (1, 911)] {
        focus_window(&mut harness, id);
        let bounds = state.display_bounds_of(TEST_WORKSPACE_ID).expect("builtin");
        state.update_window(id, |window| {
            window.workspace_id = fs_space;
            window.is_full_screen = true;
            window.frame = bounds;
        });
        state.activate_workspace(TEST_DISPLAY_ID, fs_space, true);
        harness.run_event(Event::SpaceChanged);
        harness.advance(Duration::from_secs(1));
    }
    // Return Built-in to its desktop Space and focus External so ActiveDisplayMarker
    // starts on External.
    state.activate_workspace(TEST_DISPLAY_ID, TEST_WORKSPACE_ID, false);
    harness.run_event(Event::SpaceChanged);
    harness.advance(Duration::from_secs(1));
    focus_window(&mut harness, 11);
    assert_eq!(active_display(&mut harness), EXT_DISPLAY_ID);

    let (mut harness, log) = open(harness);
    harness.advance(SETTLE);
    state.hold_space_switches(true);

    // Click the second full-screen stop on Built-in (window 1).
    let main_row = shown(&log)
        .rows
        .into_iter()
        .find(|row| row.display == TEST_DISPLAY_ID)
        .expect("builtin row");
    let fs_tab = main_row
        .bar
        .tabs
        .iter()
        .find(|tab| tab.picture.stop.full_screen == Some(1))
        .expect("fs tab for 1");
    let at = fs_tab.thumb.center() + main_row.bounds.min.as_dvec2();
    harness.run(vec![Event::Overview(Input::Click(CGPoint::new(
        at.x, at.y,
    )))]);
    harness.advance(Duration::from_millis(60));

    // Close overview with Escape while Built-in is still waiting for Space 911.
    harness.run_event(Event::Overview(Input::Close));
    harness.advance(Duration::from_millis(60));

    // macOS lands Built-in in the third full-screen Space (window 0, Space 910).
    state.hold_space_switches(false);
    state.focus_window(0);
    harness.advance(Duration::from_secs(2));

    assert_eq!(active_display(&mut harness), TEST_DISPLAY_ID);
    assert_eq!(active_workspace_display(&mut harness), TEST_DISPLAY_ID);
    assert_eq!(
        (focused(&mut harness), state.front_window()),
        (Some(0), Some(0))
    );
}

/// Closing a hidden desktop in the overview bar that still held the
/// pre-overview `ActiveWorkspaceMarker` must not steal `SelectedVirtualMarker` or
/// `Overview::at` away from the desktop currently shown in the overview.
#[test]
fn closing_a_hidden_desktop_that_was_active_before_overview_keeps_current_stop_selected() {
    let mut harness = TestHarness::new().with_windows(2).with_finder();
    harness.settle();
    harness.mock_state.lag_like_macos(TEST_PROCESS_ID);
    harness.mock_state.set_spaces_follow_focus(true);
    run(&mut harness, "virtualadd");
    run(&mut harness, "virtualadd");
    run(&mut harness, "virtual first");
    focus_window(&mut harness, 0);
    assert_eq!(
        desktops(&mut harness),
        [(vec![0, 1], true), (vec![], false), (vec![], false)]
    );

    let (mut harness, log) = open(harness);
    harness.advance(SETTLE);
    let scene = shown(&log);
    let row = &scene.rows[0];
    // Move to Desktop 3 (empty) while ActiveWorkspaceMarker stays on Desktop 1.
    let d3 = row.bar.tabs[2].thumb.center() + row.bounds.min.as_dvec2();
    let d3_stop = row.bar.tabs[2].picture.stop.strip;
    harness.run(vec![Event::Overview(Input::Click(CGPoint::new(
        d3.x, d3.y,
    )))]);
    harness.advance(SETTLE);
    assert_eq!(
        harness
            .world()
            .resource::<Overview>()
            .at()
            .map(|at| at.stop),
        Some(d3_stop)
    );

    // Click `x` on Desktop 1 (now hidden, still carrying pre-overview ActiveWorkspaceMarker).
    let scene = shown(&log);
    let row = &scene.rows[0];
    let close_d1 = row.bar.tabs[0]
        .close
        .expect("close button on Desktop 1")
        .center()
        + row.bounds.min.as_dvec2();
    harness.run(vec![Event::Overview(Input::Click(CGPoint::new(
        close_d1.x, close_d1.y,
    )))]);
    harness.advance(SETTLE);

    assert_eq!(
        harness
            .world()
            .resource::<Overview>()
            .at()
            .map(|at| at.stop),
        Some(d3_stop),
        "closing hidden Desktop 1 must keep Desktop 3 (now Desktop 2) selected"
    );
    harness.run_event(Event::Overview(Input::Close));
    harness.advance(SETTLE);
    assert_eq!(
        desktops(&mut harness),
        [(vec![0, 1], false), (vec![], true)]
    );
    assert_eq!(
        (focused(&mut harness), harness.mock_state.front_window()),
        (None, None)
    );
}

/// Returning to the originally active desktop in the overview after visiting
/// another desktop (which parked it) and starting a full-screen Space slide
/// must unpark it and restore `SelectedVirtualMarker` even though it still held
/// `ActiveWorkspaceMarker` from before the overview opened.
#[test]
fn return_to_originally_active_desktop_after_cancelled_fullscreen_slide_unparks_it() {
    let mut harness = TestHarness::new().with_windows(3).with_finder();
    harness.settle();
    harness.mock_state.lag_like_macos(TEST_PROCESS_ID);
    harness.mock_state.set_spaces_follow_focus(true);
    let state = harness.mock_state.clone();
    // Put window 2 in native full screen so the bar has a full-screen stop.
    let bounds = state.display_bounds_of(TEST_WORKSPACE_ID).expect("display");
    super::full_screen_desktops::enter(&mut harness, 2);
    super::full_screen_desktops::swipe_to_the_desktops(&mut harness);
    run(&mut harness, "virtualadd");
    run(&mut harness, "virtual first");
    focus_window(&mut harness, 0);
    assert_eq!(
        desktops(&mut harness),
        [(vec![0, 1], true), (vec![], false)]
    );

    // Open overview on Desktop 1 (ActiveWorkspaceMarker is on Desktop 1).
    let (mut harness, log) = open(harness);
    harness.advance(SETTLE);

    // Click Desktop 2 -> parks Desktop 1 and moves SelectedVirtualMarker to Desktop 2.
    let row = &shown(&log).rows[0];
    let d2 = row
        .bar
        .tabs
        .iter()
        .find(|tab| matches!(tab.picture.name, Name::Desktop(2)))
        .expect("Desktop 2 tab");
    let at_d2 = d2.thumb.center() + row.bounds.min.as_dvec2();
    harness.run(vec![Event::Overview(Input::Click(CGPoint::new(
        at_d2.x, at_d2.y,
    )))]);
    harness.advance(SETTLE);
    assert!(
        !bounds.contains(state.ax_frame(0).center()),
        "setup: Desktop 1 must be parked after switching to Desktop 2"
    );

    // Hold Space switches, click full-screen window 2, then turn back to Desktop 1.
    state.hold_space_switches(true);
    let row = &shown(&log).rows[0];
    let fs = row
        .bar
        .tabs
        .iter()
        .find(|tab| tab.picture.stop.full_screen == Some(2))
        .expect("full-screen tab");
    let at_fs = fs.thumb.center() + row.bounds.min.as_dvec2();
    harness
        .world()
        .write_message(Event::Overview(Input::Click(CGPoint::new(
            at_fs.x, at_fs.y,
        ))));
    harness.advance(Duration::from_millis(60));

    let row = &shown(&log).rows[0];
    let d1 = row
        .bar
        .tabs
        .iter()
        .find(|tab| matches!(tab.picture.name, Name::Desktop(1)))
        .expect("Desktop 1 tab");
    let at_d1 = d1.thumb.center() + row.bounds.min.as_dvec2();
    harness
        .world()
        .write_message(Event::Overview(Input::Click(CGPoint::new(
            at_d1.x, at_d1.y,
        ))));
    harness.advance(Duration::from_millis(60));

    // Close overview with Return while the turn-back SpaceSwitch is pending.
    harness.world().write_message(Event::Overview(Input::Pick));
    harness.advance(Duration::from_millis(600));
    state.hold_space_switches(false);
    harness.advance(SETTLE);

    let (by_row, shown_idx) = desktops_in_row(harness.world(), TEST_DISPLAY_ID, TEST_WORKSPACE_ID);
    assert_eq!(
        shown_idx,
        Some(0),
        "Desktop 1 must hold SelectedVirtualMarker"
    );
    assert_eq!(by_row, [vec![0, 1], vec![]]);
    assert_eq!(
        (focused(&mut harness), state.front_window()),
        (Some(0), Some(0))
    );
    let frame0 = state.ax_frame(0);
    assert!(
        bounds.contains(frame0.center()),
        "window 0 must be unparked and in view, got {frame0:?}"
    );
}
