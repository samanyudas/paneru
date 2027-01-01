//! The desktops come back after a restart as the user left them.

use std::path::PathBuf;
use std::time::Duration;

use bevy::app::AppExit;
use bevy::ecs::message::MessageWriter;
use bevy::ecs::system::{ResMut, RunSystemOnce as _};
use bevy::math::IRect;

use crate::config::Config;
use crate::ecs::SpawnWindowTrigger;
use crate::ecs::conflict::WindowConflictGuard;
use crate::ecs::state::{PaneruState, SavedColumn, StateFile, periodic_state_save};
use crate::manager::WINDOW_CONFLICT_EXIT_CODE;
use crate::platform::{Pid, WinID};

use super::virtual_workspaces::{all_parked, desktops, focus_window, focused, frames, run};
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

/// The ways in which the engine can stop.
#[derive(Clone, Copy, Debug)]
enum Stop {
    Crash,
    Quit,
    Clash,
    Yield,
}

impl Stop {
    const ALL: [Self; 4] = [Self::Crash, Self::Quit, Self::Clash, Self::Yield];

    /// Runs the engine to its end.
    fn run(self, harness: &mut TestHarness) {
        let code = match self {
            Self::Crash => return,
            Self::Quit => AppExit::Success,
            Self::Clash => AppExit::from_code(WINDOW_CONFLICT_EXIT_CODE),
            Self::Yield => {
                let stop = |mut guard: ResMut<WindowConflictGuard>,
                            mut exit: MessageWriter<AppExit>| {
                    guard.stop_now(&mut exit)
                };
                harness
                    .world()
                    .run_system_once(stop)
                    .expect("asking the engine to yield");
                harness.app.update();
                return;
            }
        };
        harness.world().write_message(code);
        harness.app.update();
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

/// Each change reaches the file while the engine runs. However the engine
/// stops, the next start has the desktops from before that, and not the places
/// where the hidden windows came back into view.
#[test]
fn the_desktops_come_back_however_the_engine_stops() {
    for stop in Stop::ALL {
        let mut harness = four_desktops();
        let session = Session::new(&format!("stop-{stop:?}"));
        harness
            .world()
            .insert_resource(StateFile(session.0.clone()));
        let steps = [
            "virtualnum 3",
            "virtualsendnum 2",
            "virtualadd",
            "virtualnum 3",
        ];
        for step in steps {
            run(&mut harness, step);
            harness.advance(Duration::from_secs(2));
            let saved = PaneruState::load_from_file(&session.0).expect("a saved session");
            assert_eq!(
                saved_desktops(&saved),
                desktops(&mut harness),
                "{stop:?} after {step}"
            );
        }
        let before = desktops(&mut harness);

        stop.run(&mut harness);
        let saved = PaneruState::load_from_file(&session.0).expect("a saved session");
        restart(&mut harness, saved);

        assert_eq!(desktops(&mut harness), before, "{stop:?}");
    }
}

/// The desktops that a file holds, as [`desktops`] gives those of an engine.
fn saved_desktops(session: &PaneruState) -> Vec<(Vec<WinID>, bool)> {
    let [space] = &session.workspaces[..] else {
        panic!("one Space: {session:?}");
    };
    let windows = |column: &SavedColumn| column.windows().map(|window| window.window_id).collect();
    space
        .strips
        .iter()
        .map(|strip| {
            let windows = strip
                .columns
                .iter()
                .flat_map(|column| -> Vec<_> { windows(column) });
            let shown = space.active_virtual_index == Some(strip.virtual_index);
            (windows.collect(), shown)
        })
        .collect()
}

/// Saving soon after a change asks no app for the names of its windows, as that
/// can take long. They stay as the last full save had them.
#[test]
fn a_change_is_saved_without_asking_the_apps() {
    let titles = |session: &Session| {
        let saved = PaneruState::load_from_file(&session.0).expect("a saved session");
        let columns = saved.workspaces[0].strips[0].columns.iter();
        columns
            .flat_map(SavedColumn::windows)
            .map(|window| (window.window_id, window.title.clone()))
            .collect::<Vec<_>>()
    };
    let mut harness = TestHarness::new().with_windows(2);
    harness.settle();
    let session = Session::new("names");
    session.save(&mut harness);
    harness
        .world()
        .insert_resource(StateFile(session.0.clone()));
    let before = titles(&session);
    assert!(before.iter().all(|(_, title)| !title.is_empty()));

    for id in 0..2 {
        let renamed = |window: &mut MockWindowData| window.title = "renamed".into();
        harness.mock_state.update_window(id, renamed);
    }
    run(&mut harness, "focus first");
    run(&mut harness, "swap last");
    harness.advance(Duration::from_secs(2));

    let after = titles(&session);
    assert_ne!(after, before, "the change is saved");
    assert_eq!(after, before.into_iter().rev().collect::<Vec<_>>());
}

/// Window `id` of an app that opens it only now, as macOS opens the apps one
/// after the other when the Mac starts. Its window IDs are new then.
fn open_late(harness: &mut TestHarness, pid: Pid, id: WinID, title: &str) {
    harness.add_app(pid, "late.app", "Late", |app| app.is_frontmost = false);
    let frame = IRect::new(0, 0, TEST_WINDOW_WIDTH, TEST_WINDOW_HEIGHT);
    let window = harness
        .mock_state
        .spawn_window(pid, TEST_WORKSPACE_ID, id, frame);
    harness
        .mock_state
        .update_window(id, |window| window.title = title.into());
    harness.world().trigger(SpawnWindowTrigger(vec![window]));
    harness.advance(Duration::from_secs(2));
}

/// The windows of an app that starts after the engine go to their desktops, also
/// to hidden ones, and the user stays where they are. That ends after a while,
/// and a window that the user opens goes to the desktop in view.
#[test]
fn the_windows_of_a_late_app_find_their_desktops() {
    const LATE: Pid = 77;
    let mut harness = TestHarness::new().with_windows(1);
    harness.settle();
    for id in [20, 21] {
        open_late(&mut harness, LATE, id, &format!("Late {id}"));
    }
    run(&mut harness, "virtualadd");
    run(&mut harness, "virtualadd");
    focus_window(&mut harness, 21);
    run(&mut harness, "virtualsendnum 3");
    focus_window(&mut harness, 20);
    run(&mut harness, "virtualsendnum 2");
    let before = [(vec![0], true), (vec![20], false), (vec![21], false)];
    assert_eq!(desktops(&mut harness), before);
    let session = Session::new("late").save(&mut harness);
    for id in [20, 21] {
        harness.mock_state.os_close_window(id);
    }

    for (wait, finds) in [(1, true), (60, true), (200, false)] {
        restart(&mut harness, session.clone());
        harness.advance(Duration::from_secs(wait));
        open_late(&mut harness, LATE + 1, 31, "Late 21");
        let found = desktops(&mut harness);
        if finds {
            let late = [(vec![0], true), (vec![], false), (vec![31], false)];
            assert_eq!(found, late, "after {wait} s");
            assert!(all_parked(&harness, [31]), "after {wait} s");
            assert_eq!(focused(&mut harness), Some(0));

            // A new window of an app that has one is not a saved one.
            let frame = IRect::new(0, 0, TEST_WINDOW_WIDTH, TEST_WINDOW_HEIGHT);
            let window =
                harness
                    .mock_state
                    .spawn_window(TEST_PROCESS_ID, TEST_WORKSPACE_ID, 32, frame);
            harness
                .mock_state
                .update_window(32, |window| window.title = "Late 20".into());
            harness.world().trigger(SpawnWindowTrigger(vec![window]));
            harness.advance(Duration::from_secs(2));
            assert!(desktops(&mut harness)[0].0.contains(&32));
            harness.mock_state.os_close_window(32);
        } else {
            assert!(found[0].0.contains(&31), "after {wait} s: {found:?}");
        }
        harness.mock_state.os_close_window(31);
    }
}
