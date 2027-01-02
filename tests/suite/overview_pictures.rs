//! The pictures in the desktop bar: small windows, and the wallpaper of the
//! display behind them.

use std::time::Duration;

use objc2_core_graphics::CGDirectDisplayID;

use crate::config::Config;
use crate::ecs::slice_photos::{Photo, PhotoError};
use crate::events::Event;
use crate::platform::WinID;

use super::full_screen_desktops::{three_desktops, three_videos};
use super::overview::{Log, ONE_FRAME, SETTLE, record, two_displays};
use super::overview_bar::{click_on, open};
use super::virtual_workspaces::run;
use super::*;

const NO_DISPLAYS: [CGDirectDisplayID; 0] = [];

fn asked(log: &Log) -> Vec<WinID> {
    let mut asked = log.borrow().asked.clone();
    asked.sort_unstable();
    asked.iter().map(|(window, _)| *window).collect()
}

fn wallpapers(log: &Log) -> Vec<CGDirectDisplayID> {
    let asked = &log.borrow().asked_wallpapers;
    asked.iter().map(|(display, _)| *display).collect()
}

fn wallpaper(log: &Log, result: Result<Photo, PhotoError>) -> Event {
    let (display_id, generation) = log.borrow().asked_wallpapers[0];
    Event::OverviewWallpaper {
        display_id,
        generation,
        result,
    }
}

/// Each window in the bar gets one picture, also those of the other desktops.
/// One that has a small picture gets a large one once it has a card.
#[test]
fn the_windows_of_every_desktop_get_a_picture() {
    let (mut harness, log) = open(three_desktops());
    assert_eq!(asked(&log), [0, 1, 2, 3, 10]);
    let first = log.borrow().asked[..3].iter().map(|(id, _)| *id).max();
    assert_eq!(first, Some(2), "the cards come first");

    harness.advance(SETTLE);
    assert_eq!(asked(&log), [0, 1, 2, 3, 10]);
    harness.run(vec![click_on(&log, "2")]);
    assert_eq!(asked(&log), [0, 1, 2, 3, 3, 10, 10]);
    harness.run(vec![click_on(&log, "1")]);
    harness.advance(SETTLE);
    assert_eq!(wallpapers(&log), [TEST_DISPLAY_ID], "one for all desktops");
}

#[test]
fn each_display_shows_its_own_wallpaper() {
    let (mut harness, _) = two_displays();
    let log = record(&mut harness);
    harness.run(vec![super::overview::overview()]);
    let mut displays = wallpapers(&log);
    displays.sort_unstable();
    let mut both = [TEST_DISPLAY_ID, EXT_DISPLAY_ID];
    both.sort_unstable();
    assert_eq!(displays, both);

    harness.run(vec![wallpaper(&log, Ok(test_photo(1)))]);
    assert_eq!(log.borrow().wallpapers, wallpapers(&log)[..1]);
}

/// Without the permission, or when the user turned the pictures off, nothing is
/// photographed. macOS can also take the permission away later.
#[test]
fn nothing_is_photographed_without_the_permission() {
    let mut harness = three_desktops();
    let log = record(&mut harness);
    log.borrow_mut().denied = true;
    harness.run(vec![super::overview::overview()]);
    harness.advance(SETTLE);
    assert_eq!((asked(&log), wallpapers(&log)), (vec![], vec![]));

    let off = "[overview]\npreviews = false\n";
    let off = Config::try_from(off).expect("a valid config");
    let harness = TestHarness::new().with_config(off).with_windows(2);
    let (mut harness, log) = open(harness);
    harness.advance(SETTLE);
    assert_eq!((asked(&log), wallpapers(&log)), (vec![], vec![]));
    assert_eq!(log.borrow().cleared, 1, "also those of the last time");

    let (mut harness, log) = open(three_desktops());
    harness.run(vec![wallpaper(&log, Err(PhotoError::Refused))]);
    assert_eq!(log.borrow().cleared, 1);
}

/// Behind a window in full screen macOS shows black, and on the way from there
/// parts of both, so the picture waits until the desktop rests.
#[test]
fn the_wallpaper_waits_for_a_desktop() {
    let mut harness = three_videos();
    run(&mut harness, "virtual east");
    let (mut harness, log) = open(harness);
    harness.advance(SETTLE);
    assert_eq!(wallpapers(&log), NO_DISPLAYS);

    harness.mock_state.hold_space_switches(true);
    harness.run(vec![click_on(&log, "1")]);
    harness.advance(Duration::from_millis(300));
    while harness.mock_state.os_show_asked_space() {
        harness.advance(ONE_FRAME);
    }
    harness.run(vec![Event::SpaceChanged]);
    assert_eq!(wallpapers(&log), NO_DISPLAYS, "the desktop still slides in");
    harness.advance(SETTLE);
    assert_eq!(wallpapers(&log), [TEST_DISPLAY_ID]);
}
