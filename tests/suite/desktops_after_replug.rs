//! Every desktop stays when a display goes away, and goes back with it.

use std::time::Duration;

use crate::config::Config;
use crate::ecs::layout::LayoutStrip;
use crate::ecs::workspace::row::Row;
use crate::events::Event;
use crate::platform::{WinID, WorkspaceId};

use super::desktops_after_restart::Session;
use super::reconnect::{
    BUILTIN, EXT, SETTLE, builtin_alone_bounds, builtin_bounds, carry, ext_bounds, two_displays,
};
use super::virtual_workspaces::{focus_window, focused, query_state, run};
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

/// The desktops of display `id` in the order of its row, and which one it shows.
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
    let all = [10, 11, 12, 50, 51, 52, 53];
    let state = &harness.mock_state;
    all.into_iter()
        .filter(|&id| state.space_of(id) == space)
        .collect()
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
    let (shown, dropped) = match merge {
        Merge::Keeps => (ext[0], None),
        Merge::DropsBuiltin => (ext[0], Some(builtin[0])),
        Merge::DropsExternal => (builtin[0], Some(ext[0])),
    };
    if let Some(dropped) = dropped {
        move_windows(harness, dropped, shown);
    }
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

/// What macOS does when the external display comes back.
fn macos_replugs(harness: &mut TestHarness, merge: Merge, new_space: WorkspaceId) {
    let all = harness.mock_state.spaces_on(BUILTIN);
    let (ext, builtin) = if merge == Merge::DropsExternal {
        (vec![new_space], all)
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
    let mut harness = two_displays();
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

/// The display goes away and comes back while no engine runs.
#[test]
fn the_desktops_come_back_when_macos_mixed_the_spaces_while_no_engine_ran() {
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
    }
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
