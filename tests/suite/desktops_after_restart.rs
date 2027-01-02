//! The desktops come back after a restart as the user left them.

use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use bevy::app::AppExit;
use bevy::ecs::message::MessageWriter;
use bevy::ecs::system::{ResMut, RunSystemOnce as _};
use bevy::math::IRect;

use crate::config::Config;
use crate::ecs::SpawnWindowTrigger;
use crate::ecs::conflict::WindowConflictGuard;
use crate::ecs::state::{PaneruState, SavedColumn, StateFile, periodic_state_save};
use crate::ecs::workspace::row::Row;
use crate::manager::WINDOW_CONFLICT_EXIT_CODE;
use crate::platform::{Pid, WinID};

use super::full_screen_desktops::{
    APPS, Steps, View, assert_view, enter, leave, row, swipe_to_the_desktops, three_desktops,
    three_videos,
};
use super::reconnect::two_displays;
use super::virtual_workspaces::{all_parked, desktops, focus_window, focused, frames, run};
use super::*;

/// The file that an engine saves its session to.
pub(super) struct Session(PathBuf);

impl Drop for Session {
    fn drop(&mut self) {
        _ = std::fs::remove_file(&self.0);
    }
}

impl Session {
    pub(super) fn new(name: &str) -> Self {
        // Tests run at the same time, and some share a name.
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let (pid, number) = (std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed));
        let file = format!("paneru-desktops-{name}-{pid}-{number}.json");
        Self(std::env::temp_dir().join(file))
    }

    /// What the engine saves now.
    pub(super) fn save(&self, harness: &mut TestHarness) -> PaneruState {
        let world = harness.world();
        world.insert_resource(self.file());
        world
            .run_system_once(periodic_state_save)
            .expect("saving the session");
        world.remove_resource::<StateFile>();
        self.load()
    }

    /// The file, for an engine that saves by itself.
    pub(super) fn file(&self) -> StateFile {
        StateFile(self.0.clone())
    }

    pub(super) fn text(&self) -> String {
        std::fs::read_to_string(&self.0).expect("a saved session")
    }

    pub(super) fn load(&self) -> PaneruState {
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
                    guard.stop_now(&mut exit);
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
    restart_with(&[TEST_PROCESS_ID], harness, session);
}

fn restart_with(apps: &[Pid], harness: &mut TestHarness, session: PaneruState) {
    harness.restart_engine(apps, Config::default(), Some(session));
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

/// A file without the row of a display, whose desktops have names, loads. No
/// window is lost.
#[test]
fn a_file_with_named_desktops_loads() {
    let mut harness = four_desktops();
    let file = Session::new("named");
    let session = file.save(&mut harness);
    let mut json = serde_json::to_value(session).expect("a document");
    for display in json["displays"].as_array_mut().expect("displays") {
        display.as_object_mut().expect("a display").remove("row");
    }
    for space in json["workspaces"].as_array_mut().expect("Spaces") {
        for strip in space["strips"].as_array_mut().expect("strips") {
            strip["name"] = "Mail".into();
        }
    }
    std::fs::write(&file.0, json.to_string()).expect("writing the file");
    let session = PaneruState::load_from_file(&file.0).expect("the file loads");

    restart(&mut harness, session);

    let all = desktops(&mut harness).into_iter();
    let mut windows = all.flat_map(|(windows, _)| windows).collect::<Vec<_>>();
    windows.sort_unstable();
    assert_eq!(windows, [0, 1, 2, 3, 4]);
}

/// Each change reaches the file while the engine runs. However the engine
/// stops, the next start has the desktops from before that, and not the places
/// where the hidden windows came back into view.
#[test]
fn the_desktops_come_back_however_the_engine_stops() {
    for stop in Stop::ALL {
        let mut harness = four_desktops();
        let session = Session::new(&format!("stop-{stop:?}"));
        harness.world().insert_resource(session.file());
        let steps = [
            "virtualnum 3",
            "virtualsendnum 2",
            "virtualadd",
            "virtualnum 3",
        ];
        for step in steps {
            run(&mut harness, step);
            harness.advance(Duration::from_secs(2));
            let saved = session.load();
            assert_eq!(
                saved_desktops(&saved),
                desktops(&mut harness),
                "{stop:?} after {step}"
            );
        }
        let before = desktops(&mut harness);

        stop.run(&mut harness);
        let saved = session.load();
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
        let saved = session.load();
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
    harness.world().insert_resource(session.file());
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

/// The engine quits while it waits for the windows of the session. The file keeps
/// them all, as after a quit before that.
#[test]
fn a_quit_right_after_a_start_keeps_the_saved_desktops() {
    let mut harness = four_desktops();
    let session = Session::new("early-quit");
    let saved = session.save(&mut harness);
    let before = session.text();
    for id in [2, 3] {
        harness.mock_state.os_close_window(id);
    }
    harness.restart_engine(&[TEST_PROCESS_ID], Config::default(), Some(saved));
    harness.advance(Duration::from_secs(1));
    harness.world().insert_resource(session.file());
    Stop::Quit.run(&mut harness);
    assert!(session.text() == before, "the file is another one");
}

/// Window `id` of an app that opens it only now, as macOS opens the apps one
/// after the other when the Mac starts. Its window IDs are new then.
fn open_late(harness: &mut TestHarness, pid: Pid, id: WinID, title: &str) {
    harness.add_app(pid, "late.app", "Late", |app| app.is_frontmost = false);
    spawn_late(harness, pid, id, title);
}

fn spawn_late(harness: &mut TestHarness, pid: Pid, id: WinID, title: &str) {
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

/// An app can get the keyboard before the engine has its windows. Then the
/// desktop that they go to comes into view.
#[test]
fn a_late_app_with_the_keyboard_shows_its_desktop() {
    const LATE: Pid = 77;
    let mut harness = TestHarness::new().with_windows(1);
    harness.settle();
    open_late(&mut harness, LATE, 20, "Late 20");
    run(&mut harness, "virtualadd");
    focus_window(&mut harness, 20);
    run(&mut harness, "virtualsendnum 2");
    let session = Session::new("late-keyboard").save(&mut harness);
    harness.mock_state.os_close_window(20);

    restart(&mut harness, session);
    let state = harness.mock_state.clone();
    harness.add_app(LATE + 1, "late.app", "Late", |app| {
        app.focused_window_id = Some(30);
    });
    state.update_app(TEST_PROCESS_ID, |app| app.is_frontmost = false);
    spawn_late(&mut harness, LATE + 1, 30, "Late 20");
    assert_eq!(desktops(&mut harness), [(vec![0], false), (vec![30], true)]);
    assert_eq!(focused(&mut harness), Some(30));
}

/// Each full-screen window keeps its place in the row, also one that is no
/// longer beside its desktop, and stays in view if it was. When it leaves full
/// screen, it goes back to its column.
#[test]
fn full_screen_windows_keep_their_places() {
    for shown in [Some(10), None] {
        let mut harness = three_videos();
        let world = harness.world();
        let mut rows = world.query::<&mut Row>();
        let mut order = rows.single_mut(world).expect("one display");
        let mut strips = order.strips().to_vec();
        let video = strips.remove(1);
        strips.push(video);
        *order = Row::of(strips);
        assert_eq!(row(&mut harness), "1 f1 2 f10 3 f0", "test setup");
        if shown.is_some() {
            run(&mut harness, "virtualnum 3");
            run(&mut harness, "virtual west");
            assert_view(&mut harness, View::FullScreen(10));
        }
        let session = Session::new(&format!("videos-{shown:?}")).save(&mut harness);

        restart_with(&APPS, &mut harness, session);

        assert_eq!(row(&mut harness), "1 f1 2 f10 3 f0", "{shown:?} in view");
        if shown.is_some() {
            assert_view(&mut harness, View::FullScreen(10));
            leave(&mut harness, 10, false, Steps::Together);
            assert_view(&mut harness, View::Desktop(2, Some(10)));
            assert_eq!(desktops(&mut harness)[1].0, [3, 10]);
        } else {
            assert_view(&mut harness, View::Desktop(1, Some(2)));
            run(&mut harness, "virtual last");
            leave(&mut harness, 0, false, Steps::Together);
            assert_eq!(desktops(&mut harness)[0], (vec![0, 2], true));
        }
    }
}

/// The user can change what is in full screen while no engine runs. A window
/// that enters it then goes right of its desktop, and one that the session does
/// not have goes right of the first one. One that has left it is on its desktop,
/// and its place is gone.
#[test]
fn full_screen_windows_that_changed_while_no_engine_ran() {
    let mut harness = three_desktops();
    run(&mut harness, "virtualnum 2");
    enter(&mut harness, 10);
    swipe_to_the_desktops(&mut harness);
    assert_eq!(row(&mut harness), "1 2 f10 3", "test setup");
    let session = Session::new("changed").save(&mut harness);

    let frame = IRect::new(0, 0, TEST_WINDOW_WIDTH, TEST_WINDOW_HEIGHT);
    harness.mock_state.update_window(10, |window| {
        window.workspace_id = TEST_WORKSPACE_ID;
        window.is_full_screen = false;
        window.frame = frame;
    });
    harness
        .mock_state
        .spawn_window(TEST_PROCESS_ID, TEST_WORKSPACE_ID, 5, frame);
    for id in [3, 5] {
        enter(&mut harness, id);
    }
    swipe_to_the_desktops(&mut harness);
    harness.mock_state.focus_window(10);
    restart_with(&APPS, &mut harness, session);

    assert_eq!(row(&mut harness), "1 f5 2 f3 3");
    assert_eq!(
        desktops(&mut harness),
        [(vec![0, 1, 2], false), (vec![10], true), (vec![], false)]
    );
}

/// The engine starts again while a window is in full screen that the row behind it
/// is still scrolled to. The user has not been back there, so the window that has
/// the focus now is in sight when they come, also on a way over another desktop.
/// Mutant `a_restart_takes_the_focus_as_seen`.
#[test]
fn the_focus_behind_a_full_screen_window_is_in_sight_after_a_restart() {
    for way in [&["virtualnum 1"][..], &["virtualnum 2", "virtualnum 1"]] {
        println!("{way:?}");
        let mut harness = TestHarness::new().with_windows(3).with_finder();
        harness.settle();
        harness.mock_state.lag_like_macos(TEST_PROCESS_ID);
        harness.mock_state.set_spaces_follow_focus(true);
        for id in [0, 1, 2] {
            focus_window(&mut harness, id);
            run(&mut harness, "maximize");
        }
        run(&mut harness, "virtualadd");
        run(&mut harness, "virtual first");
        focus_window(&mut harness, 2);
        enter(&mut harness, 2);
        let session = Session::new("behind-full-screen").save(&mut harness);
        restart(&mut harness, session);
        for argv in way {
            run(&mut harness, argv);
        }
        harness.advance(Duration::from_secs(1));
        assert_view(&mut harness, View::Desktop(1, Some(1)));
        let frame = frames(&harness, [1])[0];
        assert_eq!((frame.min.x, frame.max.x), (0, TEST_DISPLAY_WIDTH));
    }
}

/// Each display knows the window that the user had there last, also after a
/// restart. With one desktop on each, too. Mutant `a_restart_forgets_the_other_display`.
#[test]
fn the_other_display_has_its_last_window_after_a_restart() {
    let mut harness = two_displays();
    harness.mock_state.set_spaces_follow_focus(true);
    focus_window(&mut harness, 10);
    for last in [53, 51, 50] {
        focus_window(&mut harness, last);
        focus_window(&mut harness, 10);
        let session = Session::new("other-display").save(&mut harness);
        restart(&mut harness, session);
        assert_eq!(focused(&mut harness), Some(10));
        run(&mut harness, "focusdisplay north");
        assert_eq!(focused(&mut harness), Some(last));
    }
}
