//! The desktop bar of the overview: every stop of the row, and going there.

use crate::ecs::overview::bar::Name;
use crate::ecs::overview::{RowScene, Scene};
use crate::platform::WinID;

use super::full_screen_desktops::{row, three_desktops, three_videos};
use super::overview::{Log, overview, record, shown, two_displays};
use super::virtual_workspaces::run;
use super::*;

/// The bar as [`row`] writes it, with the stop in view in brackets.
fn bar_of(row: &RowScene) -> String {
    let stops = row.bar.tabs.iter().map(|tab| {
        let name = match (&tab.picture.name, tab.picture.stop.full_screen) {
            (Name::Desktop(number), None) => number.to_string(),
            (Name::FullScreen(app), Some(window)) => {
                assert_ne!(app, "", "the app of a full-screen window");
                format!("f{window}")
            }
            other => panic!("{other:?} is no stop"),
        };
        if tab.in_view {
            format!("[{name}]")
        } else {
            name
        }
    });
    stops.collect::<Vec<_>>().join(" ")
}

fn bar(log: &Log) -> String {
    let Scene { rows, .. } = shown(log);
    bar_of(&rows[0])
}

/// The overview of `harness`, open.
fn open(mut harness: TestHarness) -> (TestHarness, Log) {
    let log = record(&mut harness);
    harness.run(vec![overview()]);
    (harness, log)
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
