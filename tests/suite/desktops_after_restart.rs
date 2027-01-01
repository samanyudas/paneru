//! The desktops come back after a restart as the user left them.

use std::path::PathBuf;
use std::time::Duration;

use bevy::ecs::system::RunSystemOnce as _;
use bevy::math::IRect;

use crate::config::Config;
use crate::ecs::state::{PaneruState, StateFile, periodic_state_save};
use crate::platform::Pid;

use super::virtual_workspaces::{desktops, focus_window, focused, frames, run};
use super::*;

const APPS: [Pid; 1] = [TEST_PROCESS_ID];

/// The file that an engine saves its session to.
struct Session(PathBuf);

impl Drop for Session {
    fn drop(&mut self) {
        _ = std::fs::remove_file(&self.0);
    }
}

impl Session {
    fn new(name: &str) -> Self {
        let file = format!("paneru-desktops-{name}-{}.json", std::process::id());
        Self(std::env::temp_dir().join(file))
    }

    /// What the engine saves now.
    fn save(&self, harness: &mut TestHarness) -> PaneruState {
        let world = harness.world();
        world.insert_resource(StateFile(self.0.clone()));
        world
            .run_system_once(periodic_state_save)
            .expect("saving the session");
        world.remove_resource::<StateFile>();
        PaneruState::load_from_file(&self.0).expect("a saved session")
    }
}

/// Starts a new engine with `session`, and lets it settle.
fn restart(harness: &mut TestHarness, session: PaneruState) {
    harness.restart_engine(&APPS, Config::default(), Some(session));
    harness.advance(Duration::from_secs(4));
}

/// Windows 1, 4, and 0 on the first desktop, nothing on the second, windows 3
/// and 2 on the third, nothing on the last, with the focus on window 4 and 2.
/// The first one is scrolled to its last columns.
fn four_desktops() -> TestHarness {
    let mut harness = TestHarness::new().with_windows(5);
    harness.settle();
    for _ in 0..3 {
        run(&mut harness, "virtualadd");
    }
    run(&mut harness, "virtual first");
    for id in [3, 2] {
        focus_window(&mut harness, id);
        run(&mut harness, "virtualsendnum 3");
    }
    run(&mut harness, "virtualnum 3");
    focus_window(&mut harness, 2);
    run(&mut harness, "virtual first");
    focus_window(&mut harness, 0);
    run(&mut harness, "swap last");
    focus_window(&mut harness, 4);
    assert_eq!(
        desktops(&mut harness),
        [
            (vec![1, 4, 0], true),
            (vec![], false),
            (vec![3, 2], false),
            (vec![], false)
        ]
    );
    harness
}

/// Each desktop comes back at its place with its windows, its focus, and its
/// scroll place, whichever one is in view.
#[test]
fn a_restart_brings_every_desktop_back() {
    for shown in 1..=4 {
        let mut harness = four_desktops();
        let scrolled = frames(&harness, [1, 4, 0]);
        run(&mut harness, &format!("virtualnum {shown}"));
        let before = desktops(&mut harness);
        let in_view = focused(&mut harness);
        let session = Session::new(&format!("every-{shown}")).save(&mut harness);

        restart(&mut harness, session);

        assert_eq!(desktops(&mut harness), before, "desktop {shown} in view");
        assert_eq!(focused(&mut harness), in_view, "desktop {shown} in view");
        run(&mut harness, "virtualnum 1");
        assert_eq!(frames(&harness, [1, 4, 0]), scrolled);
        assert_eq!(focused(&mut harness), Some(4));
        run(&mut harness, "virtualnum 3");
        assert_eq!(focused(&mut harness), Some(2));
    }
}

/// The windows come back into view when the engine stops, and the user can go
/// to one of a hidden desktop before the next start.
#[test]
fn a_restart_shows_the_desktop_that_was_in_view() {
    for (shown, chosen, focus) in [(1, 2, Some(4)), (3, 1, Some(2)), (2, 1, None)] {
        let mut harness = four_desktops();
        run(&mut harness, &format!("virtualnum {shown}"));
        let before = desktops(&mut harness);
        let session = Session::new(&format!("shown-{shown}")).save(&mut harness);

        harness.mock_state.focus_window_unreported(chosen);
        restart(&mut harness, session);

        assert_eq!(desktops(&mut harness), before, "desktop {shown} in view");
        assert_eq!(focused(&mut harness), focus, "desktop {shown} in view");
    }
}

/// A window that the session does not have goes to the first desktop.
#[test]
fn an_unknown_window_goes_to_the_first_desktop() {
    let mut harness = four_desktops();
    run(&mut harness, "virtualnum 3");
    let session = Session::new("unknown").save(&mut harness);
    harness.mock_state.spawn_window(
        TEST_PROCESS_ID,
        TEST_WORKSPACE_ID,
        7,
        IRect::new(0, 0, TEST_WINDOW_WIDTH, TEST_WINDOW_HEIGHT),
    );

    restart(&mut harness, session);

    assert_eq!(
        desktops(&mut harness),
        [
            (vec![1, 4, 0, 7], false),
            (vec![], false),
            (vec![3, 2], true),
            (vec![], false)
        ]
    );
}

/// The windows that closed while no engine ran leave their desktops in place.
#[test]
fn a_desktop_whose_windows_are_gone_stays() {
    let mut harness = four_desktops();
    let session = Session::new("gone").save(&mut harness);
    for id in [2, 3] {
        harness.mock_state.os_close_window(id);
    }

    restart(&mut harness, session);

    assert_eq!(
        desktops(&mut harness),
        [
            (vec![1, 4, 0], true),
            (vec![], false),
            (vec![], false),
            (vec![], false)
        ]
    );
}

/// The user of one desktop gets what they always got, also from a file without
/// the row of a display.
#[test]
fn one_desktop_stays_one() {
    let mut harness = TestHarness::new().with_windows(3);
    harness.settle();
    focus_window(&mut harness, 1);
    let before = frames(&harness, 0..3);
    let mut session = Session::new("one").save(&mut harness);
    for display in &mut session.displays {
        display.row.clear();
    }
    for saved in [session.clone(), session] {
        restart(&mut harness, saved);
        assert_eq!(desktops(&mut harness), [(vec![0, 1, 2], true)]);
        assert_eq!(frames(&harness, 0..3), before);
    }
}
