//! Every desktop stays when a display goes away, and goes back with it.

use std::time::Duration;

use bevy::ecs::entity::Entity;
use bevy::math::IRect;

use crate::config::Config;
use crate::ecs::SpawnWindowTrigger;
use crate::ecs::layout::LayoutStrip;
use crate::ecs::state::SaveSession;
use crate::ecs::workspace::row::Row;
use crate::events::Event;
use crate::manager::{Display, Window, WindowManager};
use crate::platform::{WinID, WorkspaceId};

use super::desktops_after_restart::Session;
use super::reconnect::{
    B_SPACE, BUILTIN, BUILTIN_EMPTY_SPACE, BUILTIN_SPACE, EXT, EXT_SPACE, MONITOR_A_UUID,
    MONITOR_B, NEW_BUILTIN_SPACE, SETTLE, builtin_alone_bounds, builtin_below_b, builtin_bounds,
    carry, config, ext_bounds, identify_displays, monitor_b_bounds, plug_monitor_b, spawn_row,
    two_displays, two_displays_with,
};
use super::virtual_workspaces::{focus_window, focused, frames, query_state, run};
use super::*;

/// What macOS does with the Spaces when the external display goes away. See
/// `Merge` in the random test.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Merge {
    Keeps,
    DropsBuiltin,
    DropsExternal,
}

const MERGES: [Merge; 3] = [Merge::Keeps, Merge::DropsBuiltin, Merge::DropsExternal];
/// The first Space that macOS makes for a display that comes back.
const NEW_SPACE: WorkspaceId = 3000;
/// The Space of a window of the external display that is in full screen.
const VIDEO_SPACE: WorkspaceId = 4000;

/// The desktops of display `id` in the order of its row, and which one it shows.
#[track_caller]
fn row(harness: &mut TestHarness, id: u32) -> (Vec<Vec<WinID>>, usize) {
    let space = harness.mock_state.shown_space(id);
    let (desktops, in_view) = desktops_in_row(harness.world(), id, space);
    (desktops, in_view.expect("a desktop is in view"))
}

/// Every strip with a native Space that macOS still has is in a row once.
fn assert_no_strays(harness: &mut TestHarness) {
    let world = harness.world();
    let mut rows = world.query::<&Row>();
    let in_rows = rows
        .iter(world)
        .map(|row| row.strips().len())
        .sum::<usize>();
    let strips = world.query::<&LayoutStrip>().iter(world).count();
    assert_eq!(in_rows, strips, "each strip is in one row");
}

fn windows_in(harness: &TestHarness, space: WorkspaceId) -> Vec<WinID> {
    let manager = harness.app.world().resource::<WindowManager>();
    manager.windows_in_workspace(space).unwrap_or_default()
}

fn move_windows(harness: &TestHarness, from: WorkspaceId, to: WorkspaceId) {
    for id in windows_in(harness, from) {
        harness
            .mock_state
            .update_window(id, |window| window.workspace_id = to);
    }
}

/// What macOS does when the external display goes away. Returns the Space that it
/// destroys.
fn macos_unplugs(harness: &mut TestHarness, merge: Merge) -> Option<WorkspaceId> {
    let state = harness.mock_state.clone();
    let (ext, builtin) = (state.spaces_on(EXT), state.spaces_on(BUILTIN));
    for (spaces, bounds) in [(&ext, ext_bounds()), (&builtin, builtin_bounds())] {
        for &space in spaces {
            let windows = windows_in(harness, space);
            carry(harness, &windows, bounds, builtin_alone_bounds());
        }
    }
    state.remove_display(EXT);
    let mut ext_spaces = ext.iter().copied();
    let ext_desktop = ext_spaces.find(|&space| space != VIDEO_SPACE);
    let ext_desktop = ext_desktop.expect("a Space with desktops");
    let (shown, dropped) = match merge {
        Merge::Keeps => (ext[0], None),
        Merge::DropsBuiltin => (ext[0], Some((builtin[0], ext_desktop))),
        Merge::DropsExternal => (builtin[0], Some((ext_desktop, builtin[0]))),
    };
    let dropped = dropped.map(|(from, to)| {
        move_windows(harness, from, to);
        from
    });
    let mut spaces = vec![shown];
    let others = ext.into_iter().chain(builtin);
    spaces.extend(others.filter(|&space| space != shown && Some(space) != dropped));
    harness
        .mock_state
        .add_display(BUILTIN, builtin_alone_bounds(), spaces);
    harness.mock_state.activate_display(BUILTIN);
    dropped
}

fn unplug(harness: &mut TestHarness, merge: Merge) {
    harness
        .world()
        .write_message(Event::DisplayConfigured { display_id: EXT });
    harness.advance(Duration::from_millis(20));
    if let Some(space_id) = macos_unplugs(harness, merge) {
        harness
            .world()
            .write_message(Event::SpaceDestroyed { space_id });
    }
    harness
        .world()
        .write_message(Event::DisplayRemoved { display_id: EXT });
    harness.advance(SETTLE);
}

/// What macOS does when the external display comes back. It gets its full-screen
/// Space back either way.
fn macos_replugs(harness: &mut TestHarness, merge: Merge, new_space: WorkspaceId) {
    let all = harness.mock_state.spaces_on(BUILTIN);
    let (ext, builtin) = if merge == Merge::DropsExternal {
        let (video, rest) = all.into_iter().partition(|&space| space == VIDEO_SPACE);
        ([vec![new_space], video].concat(), rest)
    } else {
        (all, vec![new_space])
    };
    for (spaces, bounds) in [(&ext, ext_bounds()), (&builtin, builtin_bounds())] {
        for &space in spaces {
            let windows = windows_in(harness, space);
            carry(harness, &windows, builtin_alone_bounds(), bounds);
        }
    }
    harness.mock_state.add_display(EXT, ext_bounds(), ext);
    harness
        .mock_state
        .add_display(BUILTIN, builtin_bounds(), builtin);
}

fn replug(harness: &mut TestHarness, merge: Merge, new_space: WorkspaceId) {
    harness
        .world()
        .write_message(Event::DisplayConfigured { display_id: EXT });
    harness.advance(Duration::from_millis(20));
    macos_replugs(harness, merge, new_space);
    harness.world().write_message(Event::SpaceCreated {
        space_id: new_space,
    });
    harness
        .world()
        .write_message(Event::DisplayAdded { display_id: EXT });
    harness.advance(Duration::from_millis(100));
    harness.mock_state.os_activate_display(EXT);
    harness.advance(SETTLE);
}

/// The built-in display has desktops `[10]`, none, and `[11 12]`, and shows the
/// last. The external one has `[50]`, `[51 52]`, none, `[53]`, and none, and
/// shows desktop `shown`.
fn several_desktops(shown: usize) -> TestHarness {
    several_desktops_with(Config::default(), shown)
}

fn several_desktops_with(config: Config, shown: usize) -> TestHarness {
    let mut harness = two_displays_with(config);
    harness.mock_state.set_spaces_follow_focus(true);
    focus_window(&mut harness, 10);
    run(&mut harness, "virtualadd");
    run(&mut harness, "virtualadd");
    run(&mut harness, "virtual first");
    for id in [11, 12] {
        focus_window(&mut harness, id);
        run(&mut harness, "virtualsendnum 3");
    }
    run(&mut harness, "virtualnum 3");
    focus_window(&mut harness, 12);
    focus_window(&mut harness, 50);
    for _ in 0..4 {
        run(&mut harness, "virtualadd");
    }
    run(&mut harness, "virtual first");
    for (id, desktop) in [(51, 2), (52, 2), (53, 4)] {
        focus_window(&mut harness, id);
        run(&mut harness, &format!("virtualsendnum {desktop}"));
    }
    run(&mut harness, &format!("virtualnum {}", shown + 1));
    assert_eq!(row(&mut harness, BUILTIN), (builtin_row(), 2), "test setup");
    assert_eq!(row(&mut harness, EXT), (ext_row(), shown), "test setup");
    harness
}

fn builtin_row() -> Vec<Vec<WinID>> {
    vec![vec![10], vec![], vec![11, 12]]
}

fn ext_row() -> Vec<Vec<WinID>> {
    vec![vec![50], vec![51, 52], vec![], vec![53], vec![]]
}

/// The desktops of a display that goes away come after those of the other one,
/// which shows the desktop that it showed. Each row goes back with its display.
/// Mutants `unplug_forgets_empty_desktops`, `unplugged_desktops_go_first`, and
/// `unplugged_empty_desktop_is_hidden`.
#[test]
fn the_desktops_follow_their_display() {
    for merge in MERGES {
        for shown in 0..5 {
            println!("{merge:?}, desktop {shown} in view");
            let mut harness = several_desktops(shown);
            for round in 0..2 {
                println!("round {round}");
                unplug(&mut harness, merge);
                let both = [builtin_row(), ext_row()].concat();
                assert_eq!(row(&mut harness, BUILTIN), (both, 2));
                assert_eq!(focused(&mut harness), Some(12));
                assert_no_strays(&mut harness);

                replug(&mut harness, merge, NEW_SPACE + round);
                assert_eq!(row(&mut harness, BUILTIN), (builtin_row(), 2));
                assert_eq!(row(&mut harness, EXT), (ext_row(), shown));
                assert_no_strays(&mut harness);
            }
        }
    }
}

/// Goes to each desktop of the built-in display by its number and back with the
/// keys, and checks that it shows `all`.
fn walk(harness: &mut TestHarness, all: &[Vec<WinID>]) {
    for index in (0..all.len()).rev() {
        run(harness, &format!("virtualnum {}", index + 1));
        assert_eq!(row(harness, BUILTIN), (all.to_vec(), index), "by number");
        if let Some(window) = focused(harness) {
            assert!(all[index].contains(&window), "{window} on desktop {index}");
        }
    }
    for index in 1..all.len() {
        run(harness, "virtual south");
        assert_eq!(row(harness, BUILTIN), (all.to_vec(), index), "by key");
        for window in &all[index] {
            let frame = harness.mock_state.ax_frame(*window);
            let on_screen = frame.intersect(builtin_alone_bounds());
            assert!(on_screen.width() > 1 && on_screen.height() > 1, "{window}");
        }
    }
}

/// The keys go through the desktops of both displays, also where macOS keeps
/// them in two Spaces. A new one comes last, and belongs to the display that
/// stayed.
#[test]
fn the_keys_reach_the_desktops_of_a_display_that_is_away() {
    for merge in MERGES {
        println!("{merge:?}");
        let mut harness = several_desktops(1);
        unplug(&mut harness, merge);
        let mut both = [builtin_row(), ext_row()].concat();
        walk(&mut harness, &both);

        run(&mut harness, "virtualadd");
        both.push(vec![]);
        assert_eq!(row(&mut harness, BUILTIN), (both, 8));
        assert_no_strays(&mut harness);

        replug(&mut harness, merge, NEW_SPACE);
        let builtin = [builtin_row(), vec![vec![]]].concat();
        assert_eq!(row(&mut harness, BUILTIN), (builtin, 3));
        assert_eq!(row(&mut harness, EXT), (ext_row(), 1));
        assert_no_strays(&mut harness);
    }
}

/// Starts a new engine with what the old one saved, after `meanwhile`.
fn restart_after(harness: &mut TestHarness, meanwhile: impl FnOnce(&mut TestHarness)) {
    let session = Session::new("displays").save(harness);
    meanwhile(harness);
    harness.restart_engine(&[TEST_PROCESS_ID], Config::default(), Some(session));
    harness.advance(Duration::from_secs(4));
}

/// A display can go and come back while no engine runs, and the engine can stop
/// while the display is away.
#[test]
fn the_desktops_follow_a_display_that_changes_while_no_engine_runs() {
    for merge in MERGES {
        for goes_offline in [false, true] {
            for restarts_away in [false, true] {
                for comes_offline in [false, true] {
                    println!("{merge:?}: {goes_offline} {restarts_away} {comes_offline}");
                    let mut harness = several_desktops(3);
                    if goes_offline {
                        restart_after(&mut harness, |harness| {
                            macos_unplugs(harness, merge);
                        });
                    } else {
                        unplug(&mut harness, merge);
                    }
                    if restarts_away {
                        restart_after(&mut harness, |_| {});
                    }
                    let both = [builtin_row(), ext_row()].concat();
                    assert_eq!(row(&mut harness, BUILTIN), (both, 2));
                    assert_no_strays(&mut harness);

                    if comes_offline {
                        restart_after(&mut harness, |harness| {
                            macos_replugs(harness, merge, NEW_SPACE);
                        });
                    } else {
                        replug(&mut harness, merge, NEW_SPACE);
                    }
                    assert_eq!(row(&mut harness, BUILTIN), (builtin_row(), 2));
                    assert_eq!(row(&mut harness, EXT), (ext_row(), 3));
                    assert_no_strays(&mut harness);
                }
            }
        }
    }
}

/// The user sees each of `windows` on the display with `bounds`.
#[track_caller]
fn assert_in_sight(harness: &TestHarness, windows: &[WinID], bounds: IRect) {
    for &id in windows {
        let frame = harness.mock_state.ax_frame(id);
        let shown = frame.intersect(bounds).size();
        assert!(
            shown.min_element() > 100,
            "window {id} is at {frame:?}, not on {bounds:?}"
        );
    }
}

/// The user goes to desktop `number` of the display with window `from`.
fn go_from(harness: &mut TestHarness, from: WinID, number: usize) {
    focus_window(harness, from);
    run(harness, &format!("virtualnum {number}"));
}

/// The display goes away and comes back while no engine runs. Each window is on
/// its display then, also those of a desktop that the user goes to.
#[test]
fn the_windows_are_on_their_display_when_macos_mixed_the_spaces_while_no_engine_ran() {
    for merge in MERGES {
        println!("{merge:?}");
        let mut harness = several_desktops(1);
        restart_after(&mut harness, |harness| {
            macos_unplugs(harness, merge);
            macos_replugs(harness, merge, NEW_SPACE);
        });
        assert_eq!(row(&mut harness, BUILTIN), (builtin_row(), 2));
        assert_eq!(row(&mut harness, EXT), (ext_row(), 1));
        assert_no_strays(&mut harness);
        assert_in_sight(&harness, &[11, 12], builtin_bounds());
        assert_in_sight(&harness, &[51, 52], ext_bounds());

        go_from(&mut harness, 51, 1);
        assert_in_sight(&harness, &[50], ext_bounds());
        go_from(&mut harness, 11, 1);
        assert_in_sight(&harness, &[10], builtin_bounds());
    }
}

/// After a restart of the Mac, each Space and a display can have a new ID. The
/// UUID of the display says whose desktops are whose, also without any window.
#[test]
fn empty_desktops_find_their_display_after_a_restart_of_the_mac() {
    let mut harness = several_desktops(1);
    restart_after(&mut harness, |harness| {
        move_windows(harness, BUILTIN_SPACE, NEW_BUILTIN_SPACE);
        harness.mock_state.focus_window(12);
        for id in [50, 51, 52, 53] {
            harness.mock_state.os_close_window(id);
        }
        let state = &mut harness.mock_state;
        state.remove_display(EXT);
        state.add_display(MONITOR_B, ext_bounds(), vec![NEW_SPACE]);
        state.add_display(BUILTIN, builtin_bounds(), vec![NEW_BUILTIN_SPACE]);
        identify_displays(harness);
        let state = &harness.mock_state;
        state.set_display_metadata(MONITOR_B, Some(MONITOR_A_UUID), None, false);
        harness.mock_state.activate_display(BUILTIN);
    });
    assert_eq!(row(&mut harness, BUILTIN), (builtin_row(), 2));
    assert_eq!(row(&mut harness, MONITOR_B), (vec![vec![]; 5], 1));
    assert_no_strays(&mut harness);
}

/// The engine can crash at any moment of a display change, also with a change of
/// the user that it has not saved yet. What it saved then has every desktop.
#[test]
fn a_crash_during_a_display_change_keeps_every_desktop() {
    for merge in MERGES {
        for wait in [0, 200, 500, 1500, 3000] {
            println!("{merge:?}: after {wait} ms");
            let mut harness = several_desktops(3);
            let session = Session::new("burst");
            session.save(&mut harness);
            harness.world().insert_resource(session.file());
            harness.advance(Duration::from_secs(2));
            run(&mut harness, "virtualnum 2");
            harness.advance(Duration::from_millis(900));

            harness
                .world()
                .write_message(Event::DisplayConfigured { display_id: EXT });
            harness.advance(Duration::from_millis(20));
            macos_unplugs(&mut harness, merge);
            harness
                .world()
                .write_message(Event::DisplayRemoved { display_id: EXT });
            harness.advance(Duration::from_millis(wait));

            let saved = session.load();
            macos_replugs(&mut harness, merge, NEW_SPACE);
            harness.restart_engine(&[TEST_PROCESS_ID], Config::default(), Some(saved));
            harness.advance(Duration::from_secs(4));
            assert_eq!(row(&mut harness, BUILTIN), (builtin_row(), 2));
            assert_eq!(row(&mut harness, EXT).0, ext_row());
            assert_no_strays(&mut harness);
        }
    }
}

/// The engine saves every five minutes, and when it quits. While displays change,
/// the file from before stays.
#[test]
fn nothing_is_saved_while_displays_change() {
    for quits in [false, true] {
        println!("quits: {quits}");
        let mut harness = several_desktops(1);
        let session = Session::new("change");
        session.save(&mut harness);
        let before = session.text();
        harness
            .world()
            .write_message(Event::DisplayConfigured { display_id: EXT });
        harness.advance(Duration::from_millis(20));
        macos_unplugs(&mut harness, Merge::DropsExternal);
        harness
            .world()
            .write_message(Event::DisplayRemoved { display_id: EXT });
        harness.advance(Duration::from_millis(20));
        harness.world().insert_resource(session.file());
        if quits {
            harness.world().write_message(bevy::app::AppExit::Success);
        } else {
            harness.world().write_message(SaveSession);
        }
        harness.app.update();
        assert!(session.text() == before, "the file is another one");
    }
}

/// The strip left of full-screen window `id` in its row, and its display.
fn left_of_video(harness: &mut TestHarness, id: WinID) -> (u32, Vec<WinID>) {
    let world = harness.world();
    let mut rows = world.query::<(&Display, &Row)>();
    let windows = |strip: &Entity| {
        let strip = world.get::<LayoutStrip>(*strip).expect("a strip");
        let windows = strip.all_windows().into_iter();
        windows
            .map(|window| world.get::<Window>(window).expect("a window").id())
            .collect::<Vec<_>>()
    };
    rows.iter(world)
        .find_map(|(display, row)| {
            let strips = row.strips();
            let video = strips.iter().position(|strip| windows(strip) == [id])?;
            Some((display.id(), windows(&strips[video - 1])))
        })
        .expect("the window is in a row")
}

/// Window 52 of the external display enters full screen.
fn watch_video(harness: &mut TestHarness) {
    harness.mock_state.update_window(52, |window| {
        window.workspace_id = VIDEO_SPACE;
        window.is_full_screen = true;
        window.frame = ext_bounds();
    });
    harness
        .mock_state
        .activate_workspace(EXT, VIDEO_SPACE, true);
    harness.mock_state.focus_window(52);
    harness.run_event(Event::SpaceChanged);
    harness.advance(SETTLE);
}

/// Display `id` shows its desktops again, and window 52 stays in full screen.
fn swipe_from_video(harness: &mut TestHarness, id: u32) {
    let mut spaces = harness.mock_state.spaces_on(id).into_iter();
    let desktops = spaces.find(|&space| space != VIDEO_SPACE);
    let desktops = desktops.expect("a Space with desktops");
    harness.mock_state.show_space(id, desktops);
    harness.run_event(Event::SpaceChanged);
    harness.advance(SETTLE);
}

/// A window in full screen goes along with its display, right of its desktop, and
/// comes back with it. Once it leaves full screen, it is on that desktop.
#[test]
fn a_full_screen_window_follows_its_display() {
    for merge in MERGES {
        println!("{merge:?}");
        let mut harness = several_desktops(1);
        watch_video(&mut harness);
        swipe_from_video(&mut harness, EXT);
        assert_eq!(left_of_video(&mut harness, 52), (EXT, vec![51]), "setup");

        let mut ext = ext_row();
        ext[1] = vec![51];
        unplug(&mut harness, merge);
        let both = [builtin_row(), ext.clone()].concat();
        assert_eq!(row(&mut harness, BUILTIN), (both, 2));
        assert_eq!(left_of_video(&mut harness, 52), (BUILTIN, vec![51]));
        assert_no_strays(&mut harness);

        replug(&mut harness, merge, NEW_SPACE);
        assert_eq!(row(&mut harness, BUILTIN), (builtin_row(), 2));
        assert_eq!(row(&mut harness, EXT), (ext, 1));
        assert_eq!(left_of_video(&mut harness, 52), (EXT, vec![51]));
        assert_no_strays(&mut harness);

        let space = harness.mock_state.shown_space(EXT);
        harness.mock_state.update_window(52, |window| {
            window.workspace_id = space;
            window.is_full_screen = false;
        });
        harness.world().write_message(Event::SpaceDestroyed {
            space_id: VIDEO_SPACE,
        });
        harness.advance(SETTLE);
        assert_eq!(row(&mut harness, EXT), (ext_row(), 1));
    }
}

/// The display comes back with its full-screen window in view, whether or not it
/// gets the keyboard. Its desktops come once the user leaves that window.
#[test]
fn the_desktops_come_back_behind_a_full_screen_window() {
    for gets_keyboard in [false, true] {
        println!("the display gets the keyboard: {gets_keyboard}");
        let mut harness = several_desktops(1);
        watch_video(&mut harness);
        swipe_from_video(&mut harness, EXT);
        unplug(&mut harness, Merge::DropsExternal);

        harness
            .world()
            .write_message(Event::DisplayConfigured { display_id: EXT });
        harness.advance(Duration::from_millis(20));
        macos_replugs(&mut harness, Merge::DropsExternal, NEW_SPACE);
        harness.mock_state.show_space(EXT, VIDEO_SPACE);
        harness.world().write_message(Event::SpaceCreated {
            space_id: NEW_SPACE,
        });
        harness
            .world()
            .write_message(Event::DisplayAdded { display_id: EXT });
        if gets_keyboard {
            harness.mock_state.os_activate_display(EXT);
        }
        harness.advance(SETTLE);

        swipe_from_video(&mut harness, EXT);
        let mut ext = ext_row();
        ext[1] = vec![51];
        assert_eq!(row(&mut harness, BUILTIN), (builtin_row(), 2));
        assert_eq!(row(&mut harness, EXT), (ext, 1));
        assert_in_sight(&harness, &[51], ext_bounds());
        go_from(&mut harness, 51, 1);
        assert_in_sight(&harness, &[50], ext_bounds());
    }
}

/// The lid closes. macOS keeps the Space of the built-in display on the other
/// one, or destroys it.
fn close_lid(harness: &mut TestHarness, keeps_space: bool) {
    let builtin = harness.mock_state.shown_space(BUILTIN);
    harness.world().write_message(Event::DisplayConfigured {
        display_id: BUILTIN,
    });
    harness.advance(Duration::from_millis(20));
    let moved = windows_in(harness, builtin);
    harness.mock_state.remove_display(BUILTIN);
    let mut spaces = vec![EXT_SPACE];
    if keeps_space {
        spaces.push(builtin);
    } else {
        move_windows(harness, builtin, EXT_SPACE);
        harness
            .world()
            .write_message(Event::SpaceDestroyed { space_id: builtin });
    }
    harness.mock_state.add_display(EXT, ext_bounds(), spaces);
    carry(harness, &moved, builtin_bounds(), ext_bounds());
    harness.world().write_message(Event::SpaceDestroyed {
        space_id: BUILTIN_EMPTY_SPACE,
    });
    harness.world().write_message(Event::DisplayRemoved {
        display_id: BUILTIN,
    });
    harness.advance(SETTLE);
}

/// The user closes the lid, takes the Mac away from the external display, and
/// opens it. Back at the desk, each display has its own desktops.
#[test]
fn each_display_has_its_desktops_after_a_way_with_the_lid_closed() {
    for keeps_space in [true, false] {
        println!("macOS keeps the Space: {keeps_space}");
        let mut harness = several_desktops(1);
        close_lid(&mut harness, keeps_space);
        let both = [ext_row(), builtin_row()].concat();
        assert_eq!(row(&mut harness, EXT), (both, 1));

        harness
            .world()
            .write_message(Event::DisplayConfigured { display_id: EXT });
        harness.advance(Duration::from_millis(20));
        let mut spaces = harness.mock_state.spaces_on(EXT);
        for &space in &spaces {
            let windows = windows_in(&harness, space);
            carry(&harness, &windows, ext_bounds(), builtin_alone_bounds());
        }
        harness.mock_state.remove_display(EXT);
        if !keeps_space {
            move_windows(&harness, EXT_SPACE, NEW_BUILTIN_SPACE);
            spaces = vec![NEW_BUILTIN_SPACE];
            for event in [
                Event::SpaceDestroyed {
                    space_id: EXT_SPACE,
                },
                Event::SpaceCreated {
                    space_id: NEW_BUILTIN_SPACE,
                },
            ] {
                harness.world().write_message(event);
            }
        }
        let bounds = builtin_alone_bounds();
        harness.mock_state.add_display(BUILTIN, bounds, spaces);
        harness.mock_state.activate_display(BUILTIN);
        for event in [
            Event::DisplayRemoved { display_id: EXT },
            Event::DisplayAdded {
                display_id: BUILTIN,
            },
        ] {
            harness.world().write_message(event);
        }
        harness.advance(SETTLE);
        let both = [builtin_row(), ext_row()].concat();
        assert_eq!(row(&mut harness, BUILTIN), (both, 2));

        replug(&mut harness, Merge::DropsExternal, NEW_SPACE);
        assert_eq!(row(&mut harness, BUILTIN), (builtin_row(), 2));
        assert_eq!(row(&mut harness, EXT), (ext_row(), 1));
        assert_no_strays(&mut harness);
    }
}

/// With the lid closed, the built-in display is the one that is away.
#[test]
fn the_desktops_follow_the_lid() {
    for keeps_space in [true, false] {
        println!("macOS keeps the Space: {keeps_space}");
        let mut harness = several_desktops(3);
        for round in 0..2 {
            close_lid(&mut harness, keeps_space);
            let both = [ext_row(), builtin_row()].concat();
            assert_eq!(row(&mut harness, EXT), (both, 3), "round {round}");
            assert_no_strays(&mut harness);

            let space_id = NEW_BUILTIN_SPACE + round;
            harness.world().write_message(Event::DisplayConfigured {
                display_id: BUILTIN,
            });
            harness.advance(Duration::from_millis(20));
            let spaces = vec![space_id];
            harness
                .mock_state
                .add_display(BUILTIN, builtin_bounds(), spaces);
            harness
                .world()
                .write_message(Event::SpaceCreated { space_id });
            harness.world().write_message(Event::DisplayAdded {
                display_id: BUILTIN,
            });
            harness.advance(SETTLE);
            assert_eq!(row(&mut harness, EXT), (ext_row(), 3), "round {round}");
            assert_eq!(row(&mut harness, BUILTIN), (builtin_row(), 2));
            assert_no_strays(&mut harness);
        }
    }
}

/// After sleep, the same displays are there.
#[test]
fn the_desktops_stay_over_sleep() {
    let mut harness = several_desktops(2);
    for event in [
        Event::DisplayConfigured { display_id: EXT },
        Event::SystemWoke { msg: String::new() },
    ] {
        harness.run_event(event);
        harness.advance(SETTLE);
        assert_eq!(row(&mut harness, BUILTIN), (builtin_row(), 2));
        assert_eq!(row(&mut harness, EXT), (ext_row(), 2));
        assert_eq!(focused(&mut harness), None, "no window of a hidden desktop");
        assert_no_strays(&mut harness);
    }
}

/// With `portable_display_transfer`, another display gets the desktops of the one
/// that is away, and keeps them. Without it, the remaining display does.
#[test]
fn the_desktops_go_to_the_display_that_takes_the_place() {
    for transfers in [true, false] {
        println!("transfers: {transfers}");
        let toml = format!("[options]\nportable_display_transfer = {transfers}\n[bindings]\n");
        let mut harness = several_desktops_with(config(&toml), 1);
        identify_displays(&harness);
        unplug(&mut harness, Merge::Keeps);
        let all = [10, 11, 12, 50, 51, 52, 53];
        plug_monitor_b(&mut harness, vec![EXT_SPACE, BUILTIN_SPACE], &all);
        if transfers {
            assert_eq!(row(&mut harness, MONITOR_B), (ext_row(), 1));
            assert_eq!(row(&mut harness, BUILTIN), (builtin_row(), 2));
            for id in [50, 51, 52, 53] {
                assert_eq!(harness.mock_state.space_of(id), B_SPACE, "window {id}");
            }
        } else {
            let both = [builtin_row(), ext_row()].concat();
            assert_eq!(row(&mut harness, MONITOR_B), (vec![vec![]], 0));
            assert_eq!(row(&mut harness, BUILTIN), (both, 2));
        }
        assert_no_strays(&mut harness);
    }
}

/// The policies `keep` and `rules` leave the windows where macOS puts them, but
/// no desktop is lost.
#[test]
fn every_policy_keeps_every_desktop() {
    for policy in ["keep", "rules"] {
        for merge in MERGES {
            println!("{policy}, {merge:?}");
            let toml = format!("[options]\ndisplay_layout_policy = \"{policy}\"\n[bindings]\n");
            let mut harness = several_desktops_with(config(&toml), 1);
            unplug(&mut harness, merge);
            let (mut all, _) = row(&mut harness, BUILTIN);
            assert_no_strays(&mut harness);
            let mut both = [builtin_row(), ext_row()].concat();
            all.sort();
            both.sort();
            assert_eq!(all, both);

            replug(&mut harness, merge, NEW_SPACE);
            let (here, _) = row(&mut harness, BUILTIN);
            let (there, _) = row(&mut harness, EXT);
            let mut all = [here, there].concat();
            all.sort();
            all.retain(|windows| !windows.is_empty());
            both.retain(|windows| !windows.is_empty());
            assert_eq!(all, both);
            assert_no_strays(&mut harness);
        }
    }
}

/// Only the policy `rules` sends windows to the desktops of their rules after a
/// display change. The window beside one that had the keyboard gets it then, and
/// the desktop in view stays. Mutants `rule_skips_display_change`,
/// `rule_ignores_display_setting`, and `rule_keeps_keyboard`.
#[test]
fn a_display_change_sends_windows_to_their_desktops_under_the_rules_policy() {
    for policy in ["restore", "keep", "rules"] {
        println!("{policy}");
        let toml = format!(
            "[options]\ndisplay_layout_policy = \"{policy}\"\n[bindings]\n\
             [windows.rule]\ntitle = \"^Window 5[13]$\"\nvirtual_workspace = 2\n"
        );
        let mut harness = two_displays_with(config(&toml));
        harness.mock_state.set_spaces_follow_focus(true);
        focus_window(&mut harness, 53);
        assert_eq!(row(&mut harness, EXT).0.len(), 1, "no rule at the start");

        unplug(&mut harness, Merge::DropsBuiltin);
        let (desktops, shown) = row(&mut harness, BUILTIN);
        assert_eq!(shown, 0);
        let sent = policy == "rules";
        let mut all = desktops.concat();
        all.sort_unstable();
        assert_eq!(all, [10, 11, 12, 50, 51, 52, 53]);
        assert_eq!(desktops.len(), if sent { 2 } else { 1 });
        if sent {
            assert_eq!(desktops[1], [51, 53]);
            let next = focused(&mut harness).expect("a window has the keyboard");
            assert!(desktops[0].contains(&next), "{next}");
            assert_eq!(harness.mock_state.front_window(), Some(next));
        } else {
            assert_eq!(focused(&mut harness), Some(53));
        }
        assert_no_strays(&mut harness);
    }
}

/// Under `display_layout_policy = "rules"`, when a display change sends the
/// focused window to a hidden desktop, focus goes to the nearest neighbour on
/// the left, else on the right, else none; a full-screen window keeps its place;
/// and a rule naming both display and desktop lands on that desktop of that
/// display. Mutants `rule_keeps_keyboard` and `rule_moves_video`.
#[test]
fn a_display_change_hands_focus_left_then_right_then_none_and_leaves_full_screen() {
    // 1. Left neighbour gets focus when a middle/right window is sent away;
    //    right neighbour gets focus when the leftmost window is sent away.
    for (sent_id, expected_next) in [(1, 0), (0, 1)] {
        let toml = format!(
            "[options]\ndisplay_layout_policy = \"rules\"\n[bindings]\n\
             [windows.rule]\ntitle = \"^Window {sent_id}$\"\nvirtual_workspace = 2\n"
        );
        let mut harness = TestHarness::new()
            .with_config(config(&toml))
            .with_windows(3)
            .with_finder();
        harness.settle();
        harness.mock_state.set_spaces_follow_focus(true);
        focus_window(&mut harness, sent_id);
        harness.run_event(Event::DisplayConfigured {
            display_id: TEST_DISPLAY_ID,
        });
        harness.advance(Duration::from_secs(2));
        let space = harness.mock_state.shown_space(TEST_DISPLAY_ID);
        let (desktops, shown) = desktops_in_row(harness.world(), TEST_DISPLAY_ID, space);
        assert_eq!(shown, Some(0), "sent={sent_id}");
        assert_eq!(desktops[1], [sent_id], "sent={sent_id}");
        assert_eq!(focused(&mut harness), Some(expected_next), "sent={sent_id}");
        assert_eq!(
            harness.mock_state.front_window(),
            Some(expected_next),
            "sent={sent_id}"
        );
    }

    // 2. Full-screen window keeps its place under `rules` during a display change.
    let toml = "[options]\ndisplay_layout_policy = \"rules\"\n[bindings]\n\
                [windows.rule]\ntitle = \"^Window 51$\"\nvirtual_workspace = 3\n";
    let mut harness = two_displays_with(config(toml));
    harness.mock_state.set_spaces_follow_focus(true);
    let state = harness.mock_state.clone();
    let ext_space = state.shown_space(EXT);
    const FS_SPACE: WorkspaceId = 951;
    state.update_window(51, |window| {
        window.workspace_id = FS_SPACE;
        window.is_full_screen = true;
        window.frame = ext_bounds();
    });
    state.activate_workspace(EXT, FS_SPACE, true);
    harness.run_event(Event::SpaceChanged);
    harness.advance(Duration::from_secs(1));
    harness.run_event(Event::DisplayConfigured { display_id: EXT });
    harness.advance(Duration::from_secs(2));
    assert_eq!(state.ax_frame(51), ext_bounds());
    assert_eq!(state.shown_space(EXT), FS_SPACE);
    assert_eq!(desktops_in_row(harness.world(), EXT, ext_space).0.len(), 1);

    // 3. Replug with a rule naming both `display = "external"` and
    //    `virtual_workspace = 2` puts the window on Desktop 2 of `external`.
    let toml = "[options]\ndisplay_layout_policy = \"rules\"\n[bindings]\n\
                [windows.rule]\ntitle = \"^Window 51$\"\n\
                display = \"external\"\nvirtual_workspace = 2\n";
    let mut harness = two_displays_with(config(toml));
    harness.mock_state.set_spaces_follow_focus(true);
    focus_window(&mut harness, 10);
    unplug(&mut harness, Merge::DropsBuiltin);
    replug(&mut harness, Merge::DropsBuiltin, NEW_SPACE);
    let (ext_desktops, ext_shown) = row(&mut harness, EXT);
    assert_eq!(ext_shown, 0);
    assert_eq!(ext_desktops.len(), 2);
    assert_eq!(ext_desktops[1], [51]);
    assert_no_strays(&mut harness);
}

/// Under `display_layout_policy = "rules"`, a display change leaves floating
/// windows floating and creates no desktop for their `virtual_workspace` rule,
/// including when `floating` and `virtual_workspace` come from two rules.
/// Mutant `rule_moves_float` on display changes.
#[test]
fn a_display_change_under_rules_leaves_floating_windows_alone() {
    for rules in [
        "[windows.rule]\ntitle = \"^Window 0$\"\nfloating = true\nvirtual_workspace = 3\n",
        "[windows.desk]\ntitle = \"^Window 0$\"\nvirtual_workspace = 3\n\
         [windows.flt]\ntitle = \".*\"\nbundle_id = \"test\"\nfloating = true\n",
    ] {
        let toml = format!("[options]\ndisplay_layout_policy = \"rules\"\n[bindings]\n{rules}");
        let mut harness = TestHarness::new()
            .with_config(config(&toml))
            .with_windows(2)
            .with_finder();
        harness.settle();
        harness.mock_state.set_spaces_follow_focus(true);
        let before = harness.mock_state.ax_frame(0);
        harness.run_event(Event::DisplayConfigured {
            display_id: TEST_DISPLAY_ID,
        });
        harness.advance(Duration::from_secs(2));
        let entity = find_window_entity(0, harness.world());
        assert!(
            matches!(
                harness.world().get::<crate::ecs::Unmanaged>(entity),
                Some(crate::ecs::Unmanaged::Floating)
            ),
            "{rules}"
        );
        let space = harness.mock_state.shown_space(TEST_DISPLAY_ID);
        let (desktops, _) = desktops_in_row(harness.world(), TEST_DISPLAY_ID, space);
        assert_eq!(desktops.len(), 1, "{rules}: float must add no desktop");
        assert_eq!(harness.mock_state.ax_frame(0), before, "{rules}");
    }
}

/// Under `display_layout_policy = "rules"`, if the desktop in view is empty
/// and a display change moves a ruled window onto it from a hidden desktop,
/// that arriving window receives the keyboard instead of leaving focus on none.
#[test]
fn a_display_change_moving_a_window_onto_an_empty_in_view_desktop_focuses_it() {
    let toml = "[options]\ndisplay_layout_policy = \"rules\"\n[bindings]\n\
                [windows.rule]\ntitle = \"^Window 0$\"\nvirtual_workspace = 2\n";
    let mut harness = TestHarness::new()
        .with_config(config(toml))
        .with_windows(2)
        .with_finder();
    harness.settle();
    harness.mock_state.lag_like_macos(TEST_PROCESS_ID);
    harness.mock_state.set_spaces_follow_focus(true);
    run(&mut harness, "virtualadd");
    assert_eq!(
        super::virtual_workspaces::desktops(&mut harness),
        [(vec![0, 1], false), (vec![], true)]
    );
    assert_eq!(focused(&mut harness), None);
    assert_eq!(harness.mock_state.front_window(), None);

    harness.run_event(Event::DisplayConfigured {
        display_id: TEST_DISPLAY_ID,
    });
    harness.advance(Duration::from_secs(2));
    assert_eq!(
        super::virtual_workspaces::desktops(&mut harness),
        [(vec![1], false), (vec![0], true)]
    );
    assert_eq!(
        (focused(&mut harness), harness.mock_state.front_window()),
        (Some(0), Some(0))
    );
}

/// Under `display_layout_policy = "rules"`, when a display change moves a
/// window off an inactive display whose remaining windows were scrolled past
/// the left edge, the remaining window comes back into view instead of leaving
/// the display blank.
#[test]
fn a_display_change_moving_a_window_off_an_inactive_display_keeps_remaining_windows_in_view() {
    let toml = "[options]\ndisplay_layout_policy = \"rules\"\n[bindings]\n\
                [windows.rule]\ntitle = \"^Window 10$\"\nvirtual_workspace = 2\n";
    let mut harness = two_displays_with(config(toml));
    harness.mock_state.set_spaces_follow_focus(true);
    for id in [10, 12] {
        focus_window(&mut harness, id);
        harness.run_cmd(crate::commands::Operation::Maximize);
        harness.advance(Duration::from_secs(1));
    }
    // Built-in now shows column [11 12] in view with column [10] tucked left.
    assert!(
        builtin_bounds().contains(harness.mock_state.ax_frame(12).center()),
        "setup: Window 12 is in view on built-in"
    );
    // Focus External so Built-in is the inactive display when the rule runs.
    focus_window(&mut harness, 50);
    harness.run_event(Event::DisplayConfigured {
        display_id: BUILTIN,
    });
    harness.advance(Duration::from_secs(2));

    let (builtin_desktops, shown) = row(&mut harness, BUILTIN);
    assert_eq!(shown, 0);
    assert_eq!(builtin_desktops, [vec![11, 12], vec![10]]);
    let frame12 = harness.mock_state.ax_frame(12);
    assert!(
        builtin_bounds().contains(frame12.center()),
        "Window 12 must stay in view on built-in after Window 10 leaves: {frame12:?}"
    );
}

/// The state document has the display of every row, also of an empty one.
#[test]
fn a_query_has_the_display_of_every_desktop() {
    let mut harness = several_desktops(1);
    let state = query_state(&mut harness);
    let rows = |id| {
        let rows = state.virtual_workspaces.iter();
        rows.filter(|row| row.display_id == Some(id)).count()
    };
    // The built-in display also has an empty native Space.
    assert_eq!((rows(BUILTIN), rows(EXT)), (4, 5));
    assert_eq!(state.virtual_workspaces.len(), 9);
}

/// What macOS does when it makes one Space of those of two displays. When it
/// keeps both, the engine leaves the windows of a single desktop in theirs.
const JOINS: [Merge; 2] = [Merge::DropsBuiltin, Merge::DropsExternal];

/// The windows of the only desktop of display `id`, sorted. That one is in view.
#[track_caller]
fn only_desktop(harness: &mut TestHarness, id: u32) -> Vec<WinID> {
    let (mut desktops, shown) = row(harness, id);
    assert_eq!((desktops.len(), shown), (1, 0), "{desktops:?}");
    desktops[0].sort_unstable();
    desktops.remove(0)
}

/// With one desktop on each display, the windows join the one in view, also
/// while no engine runs.
#[test]
fn the_windows_of_a_single_desktop_join_while_no_engine_runs() {
    for merge in JOINS {
        println!("{merge:?}");
        let mut harness = two_displays();
        focus_window(&mut harness, 51);
        restart_after(&mut harness, |harness| {
            macos_unplugs(harness, merge);
        });
        let all = only_desktop(&mut harness, BUILTIN);
        assert_eq!(all, [10, 11, 12, 50, 51, 52, 53]);
        assert_eq!(focused(&mut harness), Some(51));
        assert_no_strays(&mut harness);
    }
}

/// With two desktops on one of the displays, nothing joins, whichever display
/// goes away with them. Mutant `several_desktops_join`.
#[test]
fn nothing_joins_when_one_display_has_two_desktops() {
    for merge in MERGES {
        for (several, first) in [(BUILTIN, 10), (EXT, 50)] {
            for offline in [false, true] {
                println!("{merge:?}, two on {several}, offline: {offline}");
                let mut harness = two_displays();
                harness.mock_state.set_spaces_follow_focus(true);
                focus_window(&mut harness, first);
                run(&mut harness, "virtualadd");
                run(&mut harness, "virtual first");
                focus_window(&mut harness, first);
                let (builtin, _) = row(&mut harness, BUILTIN);
                let (ext, _) = row(&mut harness, EXT);
                let two_and_one = if several == BUILTIN { (2, 1) } else { (1, 2) };
                assert_eq!((builtin.len(), ext.len()), two_and_one, "test setup");

                if offline {
                    restart_after(&mut harness, |harness| {
                        macos_unplugs(harness, merge);
                    });
                } else {
                    unplug(&mut harness, merge);
                }
                let both = [builtin.clone(), ext.clone()].concat();
                assert_eq!(row(&mut harness, BUILTIN), (both, 0));
                assert!(focused(&mut harness).is_some_and(|id| builtin[0].contains(&id)));
                assert_no_strays(&mut harness);

                replug(&mut harness, merge, NEW_SPACE);
                assert_eq!(row(&mut harness, BUILTIN), (builtin, 0));
                assert_eq!(row(&mut harness, EXT), (ext, 0));
                assert_no_strays(&mut harness);
            }
        }
    }
}

/// The ID that window `id` has after a restart of the Mac.
fn reopened(id: WinID) -> WinID {
    id + 100
}

fn title_of(id: WinID) -> String {
    format!("Window {id}")
}

/// Shuts the Mac down, and starts it again without the displays `gone`. No app
/// has a window yet, and macOS gave each Space a new ID.
fn restart_the_mac_without(harness: &mut TestHarness, gone: &[u32], ids: &[WinID]) {
    for &id in ids {
        harness
            .mock_state
            .update_window(id, |window| window.title = title_of(id));
    }
    harness.advance(Duration::from_secs(1));
    restart_after(harness, |harness| {
        for &id in ids {
            harness.mock_state.os_close_window(id);
        }
        for &display in gone {
            harness.mock_state.remove_display(display);
        }
        let bounds = builtin_alone_bounds();
        let state = &mut harness.mock_state;
        state.add_display(BUILTIN, bounds, vec![NEW_BUILTIN_SPACE]);
        identify_displays(harness);
        harness.mock_state.activate_display(BUILTIN);
    });
}

/// The app opens its windows `ids` again, one after the other.
fn open_again(harness: &mut TestHarness, ids: &[WinID]) {
    for &id in ids {
        let space = harness.mock_state.shown_space(BUILTIN);
        let frame = IRect::new(0, 24, 600, 924);
        let state = harness.mock_state.clone();
        let window = state.spawn_window(TEST_PROCESS_ID, space, reopened(id), frame);
        state.update_window(reopened(id), |window| window.title = title_of(id));
        harness.world().trigger(SpawnWindowTrigger(vec![window]));
        harness.advance(Duration::from_secs(1));
    }
}

fn all_reopened(row: &[Vec<WinID>]) -> Vec<Vec<WinID>> {
    let desktops = row.iter();
    desktops
        .map(|windows| windows.iter().copied().map(reopened).collect())
        .collect()
}

/// The Mac starts away from the desk, with two desktops on its own display and
/// one on the other. Each app opens its windows late. The single desktop is a
/// separate one at the end of the row, and goes back to its display.
#[test]
fn a_single_desktop_waits_for_its_display_after_a_start_of_the_mac() {
    const ALL: [WinID; 7] = [10, 11, 12, 50, 51, 52, 53];
    for first in [&ALL[..], &[50, 51, 52, 53, 10, 11, 12], &[]] {
        println!("{first:?} open first");
        let mut harness = two_displays();
        harness.mock_state.set_spaces_follow_focus(true);
        focus_window(&mut harness, 10);
        run(&mut harness, "virtualadd");
        run(&mut harness, "virtual first");
        for id in [11, 12] {
            focus_window(&mut harness, id);
            run(&mut harness, "virtualsendnum 2");
        }
        let (builtin, _) = row(&mut harness, BUILTIN);
        let (ext, _) = row(&mut harness, EXT);
        assert_eq!((builtin.len(), ext.len()), (2, 1), "test setup");
        // An empty native Space beside that of its desktop does not count.
        let state = &mut harness.mock_state;
        state.add_display(EXT, ext_bounds(), vec![EXT_SPACE, NEW_SPACE + 1]);
        harness.run_event(Event::SpaceCreated {
            space_id: NEW_SPACE + 1,
        });

        restart_the_mac_without(&mut harness, &[EXT], &ALL);
        assert_eq!(row(&mut harness, BUILTIN), (vec![vec![]; 3], 0));

        open_again(&mut harness, first);
        let windows = if first.is_empty() {
            [vec![vec![]; 2], vec![vec![]; 1]]
        } else {
            [all_reopened(&builtin), all_reopened(&ext)]
        };
        let sorted = |(mut desktops, shown): (Vec<Vec<WinID>>, usize)| {
            for windows in &mut desktops {
                windows.sort_unstable();
            }
            (desktops, shown)
        };
        let both = windows.concat();
        assert_eq!(sorted(row(&mut harness, BUILTIN)), sorted((both, 0)));
        assert_no_strays(&mut harness);

        replug(&mut harness, Merge::DropsExternal, NEW_SPACE);
        let [builtin, ext] = windows;
        assert_eq!(sorted(row(&mut harness, BUILTIN)), sorted((builtin, 0)));
        assert_eq!(sorted(row(&mut harness, EXT)), sorted((ext, 0)));
        assert_no_strays(&mut harness);
    }
}

/// A kept Space of an away display returns to its display when the Mac starts
/// with both displays back and apps open late, leaving the first display's own
/// single desktop in view.
#[test]
fn a_kept_space_of_an_away_display_returns_after_a_start_of_the_mac() {
    const ALL: [WinID; 7] = [10, 11, 12, 50, 51, 52, 53];
    let mut harness = two_displays();
    harness.mock_state.set_spaces_follow_focus(true);
    focus_window(&mut harness, 50);
    run(&mut harness, "virtualadd");
    run(&mut harness, "virtual first");
    focus_window(&mut harness, 53);
    run(&mut harness, "virtualsendnum 2");
    let (builtin, _) = row(&mut harness, BUILTIN);
    let (ext, _) = row(&mut harness, EXT);
    assert_eq!((builtin.len(), ext.len()), (1, 2), "test setup");

    unplug(&mut harness, Merge::Keeps);
    for id in ALL {
        harness
            .mock_state
            .update_window(id, |window| window.title = title_of(id));
    }
    harness.advance(Duration::from_secs(1));
    restart_after(&mut harness, |harness| {
        for id in ALL {
            harness.mock_state.os_close_window(id);
        }
        let state = &mut harness.mock_state;
        state.add_display(BUILTIN, builtin_bounds(), vec![NEW_BUILTIN_SPACE]);
        state.add_display(EXT, ext_bounds(), vec![NEW_SPACE]);
        identify_displays(harness);
        harness.mock_state.activate_display(BUILTIN);
    });
    assert_eq!(row(&mut harness, BUILTIN), (vec![vec![]], 0));
    assert_eq!(row(&mut harness, EXT), (vec![vec![]; 2], 0));

    for (display, ids) in [(BUILTIN, &[10, 11, 12][..]), (EXT, &[50, 51, 52, 53][..])] {
        let space = harness.mock_state.shown_space(display);
        let bounds = if display == BUILTIN {
            builtin_bounds()
        } else {
            ext_bounds()
        };
        for &id in ids {
            let min = bounds.min + bevy::math::IVec2::new(60, 24);
            let frame = IRect::from_corners(min, min + bevy::math::IVec2::new(500, 500));
            let state = harness.mock_state.clone();
            let window = state.spawn_window(TEST_PROCESS_ID, space, reopened(id), frame);
            state.update_window(reopened(id), |window| window.title = title_of(id));
            harness.world().trigger(SpawnWindowTrigger(vec![window]));
            harness.advance(Duration::from_secs(1));
        }
    }

    let sorted = |(mut desktops, shown): (Vec<Vec<WinID>>, usize)| {
        for windows in &mut desktops {
            windows.sort_unstable();
        }
        (desktops, shown)
    };
    assert_eq!(
        sorted(row(&mut harness, BUILTIN)),
        sorted((all_reopened(&builtin), 0))
    );
    assert_eq!(
        sorted(row(&mut harness, EXT)),
        sorted((all_reopened(&ext), 0))
    );
    assert_no_strays(&mut harness);
}

/// A start after a display goes away with its Space kept does not jump from
/// the staying display's empty desktop to a focused window in the kept Space.
#[test]
fn a_start_on_an_empty_desktop_does_not_jump_to_a_kept_space() {
    let mut harness = two_displays();
    harness.mock_state.set_spaces_follow_focus(true);
    focus_window(&mut harness, 50);
    run(&mut harness, "virtualadd");
    for id in [50, 51, 52, 53] {
        harness.mock_state.os_close_window(id);
    }
    harness.advance(SETTLE);
    focus_window(&mut harness, 10);
    assert_eq!(row(&mut harness, EXT), (vec![vec![], vec![]], 1));

    restart_after(&mut harness, |harness| {
        harness.mock_state.remove_display(BUILTIN);
        let state = &mut harness.mock_state;
        state.add_display(EXT, ext_bounds(), vec![EXT_SPACE, BUILTIN_SPACE]);
        identify_displays(harness);
        harness.mock_state.activate_display(EXT);
    });
    assert_eq!(harness.mock_state.shown_space(EXT), EXT_SPACE);
    assert_eq!(
        row(&mut harness, EXT),
        (vec![vec![], vec![], vec![10, 11, 12]], 1)
    );
    assert_no_strays(&mut harness);
}

/// A hidden desktop that comes to a narrower display at a start shows the window
/// with its focus there, which was at the right edge of the other display.
#[test]
fn a_desktop_shows_its_focus_on_a_narrower_display_after_a_start() {
    let mut harness = two_displays();
    harness.mock_state.set_spaces_follow_focus(true);
    focus_window(&mut harness, 53);
    run(&mut harness, "virtualadd");
    run(&mut harness, "virtual first");
    for id in [50, 51, 52] {
        focus_window(&mut harness, id);
        run(&mut harness, "center");
    }
    focus_window(&mut harness, 53);
    run(&mut harness, "virtual last");
    restart_after(&mut harness, |harness| {
        macos_unplugs(harness, Merge::DropsExternal);
    });
    let (desktops, _) = row(&mut harness, BUILTIN);
    let with_53 = desktops.iter().position(|windows| windows.contains(&53));
    let number = with_53.expect("window 53 is on a desktop") + 1;
    run(&mut harness, "virtual first");
    run(&mut harness, &format!("virtualnum {number}"));
    assert_eq!(focused(&mut harness), Some(53));
    let frame = harness.mock_state.ax_frame(53);
    let display = builtin_alone_bounds();
    assert!(
        frame.min.x >= display.min.x && frame.max.x <= display.max.x,
        "{frame:?}"
    );
}

/// With one desktop on two displays and two on a third, the windows of the
/// display that is away at the start join neither of the others.
#[test]
fn a_single_desktop_joins_no_other_single_one() {
    for offline in [false, true] {
        println!("offline: {offline}");
        let mut harness = two_displays();
        harness.mock_state.set_spaces_follow_focus(true);
        let state = &mut harness.mock_state;
        let bounds = IRect::new(2560, 0, 6400, 2160);
        state.add_display(MONITOR_B, bounds, vec![B_SPACE]);
        identify_displays(&harness);
        spawn_row(&harness, B_SPACE, &[60, 61], bounds);
        harness.world().write_message(Event::DisplayAdded {
            display_id: MONITOR_B,
        });
        harness.advance(SETTLE);
        focus_window(&mut harness, 60);
        run(&mut harness, "virtualadd");
        run(&mut harness, "virtual first");
        focus_window(&mut harness, 61);
        run(&mut harness, "virtualsendnum 2");
        focus_window(&mut harness, 10);
        let builtin = row(&mut harness, BUILTIN);
        let ext = row(&mut harness, EXT);
        let b = row(&mut harness, MONITOR_B);
        assert_eq!((builtin.0.len(), ext.0.len()), (1, 1), "test setup");
        assert_eq!(b, (vec![vec![60], vec![61]], 0), "test setup");

        if offline {
            restart_after(&mut harness, |harness| {
                macos_unplugs(harness, Merge::DropsExternal);
            });
        } else {
            unplug(&mut harness, Merge::DropsExternal);
        }
        let both = [builtin.0.clone(), ext.0.clone()].concat();
        assert_eq!(row(&mut harness, BUILTIN), (both, 0));
        assert_eq!(row(&mut harness, MONITOR_B), b);

        replug(&mut harness, Merge::DropsExternal, NEW_SPACE);
        assert_eq!(row(&mut harness, BUILTIN), builtin);
        assert_eq!(row(&mut harness, EXT), ext);
        assert_eq!(row(&mut harness, MONITOR_B), b);
        assert_no_strays(&mut harness);
    }
}

/// The user finds the window that they had last on a display that was away, also
/// when macOS made a new Space for it.
#[test]
fn a_display_that_comes_back_has_its_last_window() {
    for several in [true, false] {
        for merge in MERGES {
            for last in [51, 53, 50] {
                println!("{merge:?}, {last} last, several: {several}");
                let mut harness = two_displays();
                harness.mock_state.set_spaces_follow_focus(true);
                if several {
                    focus_window(&mut harness, 50);
                    run(&mut harness, "virtualadd");
                    run(&mut harness, "virtual first");
                }
                focus_window(&mut harness, last);
                focus_window(&mut harness, 10);
                for round in 0..2 {
                    unplug(&mut harness, merge);
                    assert_eq!(focused(&mut harness), Some(10));
                    replug(&mut harness, merge, NEW_SPACE + round);
                }
                focus_window(&mut harness, 10);
                run(&mut harness, "focusdisplay north");
                assert_eq!(focused(&mut harness), Some(last));
            }
        }
    }
}

/// A window in full screen is no second desktop, so the others still join. It
/// stays in full screen, right of them, and goes back with its display. Mutant
/// `one_desktop_never_joins`.
#[test]
fn a_full_screen_window_keeps_no_windows_from_joining() {
    for merge in JOINS {
        for watches in [false, true] {
            println!("{merge:?}, in view: {watches}");
            let mut harness = two_displays();
            watch_video(&mut harness);
            if !watches {
                swipe_from_video(&mut harness, EXT);
            }
            unplug(&mut harness, merge);
            if harness.mock_state.shown_space(BUILTIN) == VIDEO_SPACE {
                swipe_from_video(&mut harness, BUILTIN);
            }
            let all = only_desktop(&mut harness, BUILTIN);
            assert_eq!(all, [10, 11, 12, 50, 51, 53]);
            let (display, mut left) = left_of_video(&mut harness, 52);
            left.sort_unstable();
            assert_eq!((display, left), (BUILTIN, all));
            assert_eq!(harness.mock_state.space_of(52), VIDEO_SPACE);
            assert_no_strays(&mut harness);

            replug(&mut harness, merge, NEW_SPACE);
            assert_eq!(only_desktop(&mut harness, BUILTIN), [10, 11, 12]);
            let (display, left) = left_of_video(&mut harness, 52);
            assert_eq!((display, left), (EXT, vec![50, 51, 53]));
            assert_no_strays(&mut harness);
        }
    }
}

/// The lid closes beside a new display that has no window yet. All windows are
/// in view there, and the keyboard stays. They go back when the lid opens,
/// whichever of the two Spaces macOS keeps. Mutants `one_desktop_never_joins` and
/// `a_moved_strip_keeps_its_row`.
#[test]
fn a_new_display_takes_the_windows_when_the_lid_closes() {
    const WINDOWS: [WinID; 3] = [10, 11, 12];
    for keeps_builtin_space in [false, true] {
        println!("macOS keeps the Space of the laptop: {keeps_builtin_space}");
        let mut harness = TestHarness::new();
        let (alone, below) = (builtin_alone_bounds(), builtin_below_b());
        let mut state = harness.mock_state.clone();
        state.add_display(BUILTIN, alone, vec![BUILTIN_SPACE]);
        identify_displays(&harness);
        state.activate_display(BUILTIN);
        state.set_spaces_follow_frames(true);
        spawn_row(&harness, BUILTIN_SPACE, &WINDOWS, alone);
        harness.advance(SETTLE);
        focus_window(&mut harness, 11);
        plug_monitor_b(&mut harness, vec![BUILTIN_SPACE], &WINDOWS);
        let before = frames(&harness, WINDOWS);
        assert_eq!(only_desktop(&mut harness, BUILTIN), WINDOWS, "test setup");
        let other = only_desktop(&mut harness, MONITOR_B);
        assert_eq!(other, [0; 0], "the new display has its own row");

        harness.world().write_message(Event::DisplayConfigured {
            display_id: BUILTIN,
        });
        harness.advance(Duration::from_millis(20));
        state.remove_display(BUILTIN);
        let (kept, space_id) = if keeps_builtin_space {
            (BUILTIN_SPACE, B_SPACE)
        } else {
            (B_SPACE, BUILTIN_SPACE)
        };
        for id in WINDOWS {
            state.update_window(id, |window| window.workspace_id = kept);
        }
        state.add_display(MONITOR_B, monitor_b_bounds(), vec![kept]);
        carry(&harness, &WINDOWS, below, monitor_b_bounds());
        for event in [
            Event::SpaceDestroyed { space_id },
            Event::DisplayRemoved {
                display_id: BUILTIN,
            },
        ] {
            harness.world().write_message(event);
        }
        harness.advance(SETTLE);
        assert_eq!(only_desktop(&mut harness, MONITOR_B), WINDOWS);
        assert_eq!(focused(&mut harness), Some(11));
        for id in WINDOWS {
            let frame = state.ax_frame(id);
            assert_eq!(frame.intersect(monitor_b_bounds()), frame, "window {id}");
        }
        assert_no_strays(&mut harness);

        harness.world().write_message(Event::DisplayConfigured {
            display_id: BUILTIN,
        });
        harness.advance(Duration::from_millis(20));
        state.add_display(BUILTIN, below, vec![NEW_BUILTIN_SPACE]);
        for event in [
            Event::SpaceCreated {
                space_id: NEW_BUILTIN_SPACE,
            },
            Event::DisplayAdded {
                display_id: BUILTIN,
            },
        ] {
            harness.world().write_message(event);
        }
        harness.advance(SETTLE);
        assert_eq!(only_desktop(&mut harness, BUILTIN), WINDOWS);
        assert_eq!(only_desktop(&mut harness, MONITOR_B), [0; 0]);
        assert_eq!(frames(&harness, WINDOWS), before);
        assert_eq!(focused(&mut harness), Some(11));
        assert_no_strays(&mut harness);
    }
}

/// The display with the windows `[10 11 12]` and one without any. macOS keeps both
/// Spaces when `gone` goes away, and shows the empty one.
fn left_with_an_empty_space(gone: u32) -> TestHarness {
    const WINDOWS: [WinID; 3] = [10, 11, 12];
    let mut harness = TestHarness::new();
    let alone = builtin_alone_bounds();
    let mut state = harness.mock_state.clone();
    state.add_display(BUILTIN, alone, vec![BUILTIN_SPACE]);
    identify_displays(&harness);
    state.activate_display(BUILTIN);
    state.set_spaces_follow_frames(true);
    spawn_row(&harness, BUILTIN_SPACE, &WINDOWS, alone);
    harness.advance(SETTLE);
    state.set_spaces_follow_focus(true);
    focus_window(&mut harness, 11);
    plug_monitor_b(&mut harness, vec![BUILTIN_SPACE], &WINDOWS);
    assert_eq!(only_desktop(&mut harness, BUILTIN), WINDOWS, "test setup");

    harness
        .world()
        .write_message(Event::DisplayConfigured { display_id: gone });
    harness.advance(Duration::from_millis(20));
    state.remove_display(gone);
    let (stays, bounds) = if gone == BUILTIN {
        (MONITOR_B, monitor_b_bounds())
    } else {
        (BUILTIN, alone)
    };
    state.add_display(stays, bounds, vec![B_SPACE, BUILTIN_SPACE]);
    carry(&harness, &WINDOWS, builtin_below_b(), bounds);
    harness
        .world()
        .write_message(Event::DisplayRemoved { display_id: gone });
    harness
}

/// No display looks empty while all windows are in a Space out of view, whichever
/// of the two displays goes away. Mutant `an_empty_space_stays_in_view`.
#[test]
fn the_display_that_stays_shows_the_windows() {
    for (gone, stays) in [(BUILTIN, MONITOR_B), (MONITOR_B, BUILTIN)] {
        println!("{gone} goes away");
        let mut harness = left_with_an_empty_space(gone);
        harness.advance(SETTLE);
        assert_eq!(harness.mock_state.shown_space(stays), BUILTIN_SPACE);
        assert_eq!(focused(&mut harness), Some(11));
        let (desktops, shown) = row(&mut harness, stays);
        assert_eq!(desktops[shown], [10, 11, 12]);
        assert_no_strays(&mut harness);
    }
}

/// A user who goes to another window meanwhile decides what is in view. Mutant
/// `the_check_ignores_the_user`.
#[test]
fn the_user_decides_what_the_display_that_stays_shows() {
    let mut harness = left_with_an_empty_space(BUILTIN);
    harness.advance(Duration::from_millis(1500));
    harness.mock_state.set_spaces_follow_focus(false);
    focus_window(&mut harness, 12);
    harness.mock_state.set_spaces_follow_focus(true);
    harness.advance(SETTLE);
    assert_eq!(harness.mock_state.shown_space(MONITOR_B), B_SPACE);
    assert_eq!(focused(&mut harness), Some(12));
}

/// Windows in both Spaces stay where macOS has them, and the display keeps the
/// Space that it shows.
#[test]
fn two_spaces_with_windows_stay_as_they_are() {
    let mut harness = two_displays();
    harness.mock_state.set_spaces_follow_focus(true);
    focus_window(&mut harness, 51);
    unplug(&mut harness, Merge::Keeps);
    assert_eq!(harness.mock_state.shown_space(BUILTIN), EXT_SPACE);
    assert_eq!(focused(&mut harness), Some(51));
    assert_eq!(windows_in(&harness, BUILTIN_SPACE), [10, 11, 12]);
    assert_eq!(windows_in(&harness, EXT_SPACE), [50, 51, 52, 53]);
}

/// A window in full screen stays in view when its display goes away, also when the
/// other windows are together out of view. Mutant `a_video_counts_as_empty`.
#[test]
fn a_full_screen_window_stays_in_view_when_its_display_goes_away() {
    for merge in JOINS {
        println!("{merge:?}");
        let mut harness = two_displays();
        harness.mock_state.set_spaces_follow_focus(true);
        watch_video(&mut harness);
        unplug(&mut harness, merge);
        harness.advance(SETTLE);
        let expected = match merge {
            Merge::DropsBuiltin => VIDEO_SPACE,
            _ => BUILTIN_SPACE,
        };
        assert_eq!(harness.mock_state.shown_space(BUILTIN), expected);
    }
}
