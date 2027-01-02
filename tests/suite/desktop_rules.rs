//! `virtual_workspace` in a `[windows]` rule puts new windows on a desktop.

use std::time::Duration;

use bevy::ecs::entity::Entity;
use bevy::math::IRect;

use crate::commands::Operation;
use crate::config::Config;
use crate::ecs::layout::LayoutStrip;
use crate::ecs::overview::{Input, Overview};
use crate::ecs::workspace::row::Row;
use crate::ecs::{SpawnWindowTrigger, Unmanaged};
use crate::events::Event;
use crate::manager::Window;
use crate::platform::{Pid, WinID, WorkspaceId};

use super::desktops_after_restart::Session;
use super::full_screen_desktops::{enter, row, swipe_to_the_desktops};
use super::overview::{SETTLE, is_open, selected};
use super::overview_bar::{bar, open as open_overview};
use super::reconnect::{BUILTIN, EXT, builtin_bounds, ext_bounds, two_displays_with};
use super::virtual_workspaces::{all_parked, desktops, focus_window, focused, frames, run};
use super::*;

/// A rule for the windows 20 to 29.
fn rule(lines: &str) -> Config {
    rule_with("", lines)
}

fn rule_with(options: &str, lines: &str) -> Config {
    let toml = format!(
        "[options]\n{options}\n[bindings]\n\
         [windows.rule]\ntitle = \"^Window 2[0-9]$\"\n{lines}\n"
    );
    Config::try_from(toml.as_str()).expect("a valid config")
}

/// Windows 0, 1, and 2 on the first desktop, in view with the focus on window 1,
/// and window 3 on the second.
fn two_desktops(config: Config) -> TestHarness {
    let mut harness = TestHarness::new().with_windows(4).with_finder();
    harness.settle();
    harness.mock_state.lag_like_macos(TEST_PROCESS_ID);
    harness.mock_state.set_spaces_follow_focus(true);
    run(&mut harness, "virtualadd");
    run(&mut harness, "virtual first");
    focus_window(&mut harness, 3);
    run(&mut harness, "virtualsendnum 2");
    focus_window(&mut harness, 1);
    harness.world().insert_resource(config);
    assert_eq!(
        desktops(&mut harness),
        [(vec![0, 1, 2], true), (vec![3], false)],
        "test setup"
    );
    harness
}

/// The app opens window `id` on the display in view. macOS gives it no focus yet.
fn open_behind(harness: &mut TestHarness, id: WinID) {
    let state = harness.mock_state.clone();
    let space = state.shown_space(state.active_display());
    let bounds = state.display_bounds_of(space).expect("a display");
    let min = bounds.min + bevy::math::IVec2::new(0, TEST_MENUBAR_HEIGHT);
    let frame = IRect::from_corners(min, min + bevy::math::IVec2::new(400, 600));
    let window = state.spawn_window(TEST_PROCESS_ID, space, id, frame);
    harness.world().trigger(SpawnWindowTrigger(vec![window]));
}

fn open(harness: &mut TestHarness, id: WinID) {
    open_behind(harness, id);
    harness.mock_state.focus_window(id);
    harness.advance(Duration::from_secs(1));
}

fn has_entity(harness: &mut TestHarness, id: WinID) -> bool {
    let world = harness.world();
    let mut windows = world.query::<&Window>();
    windows.iter(world).any(|window| window.id() == id)
}

/// A new window goes to the right end of its desktop. What the user sees stays,
/// and so does the keyboard. Mutants `rule_skips_open`, `rule_prepends`,
/// `rule_follows_window`, and `rule_leaves_visible`.
#[test]
fn a_new_window_goes_to_the_desktop_of_its_rule() {
    let mut harness = two_desktops(rule("virtual_workspace = 2"));
    let before = frames(&harness, [0, 1, 2]);

    open(&mut harness, 20);
    assert_eq!(
        desktops(&mut harness),
        [(vec![0, 1, 2], true), (vec![3, 20], false)]
    );
    assert!(all_parked(&harness, [3, 20]));
    assert_eq!(frames(&harness, [0, 1, 2]), before);
    assert_eq!(focused(&mut harness), Some(1));
    assert_eq!(harness.mock_state.front_window(), Some(1));

    // Later, the user picks it in the Dock or with Command-Tab.
    harness.advance(Duration::from_secs(3));
    harness.mock_state.focus_window(20);
    harness.advance(Duration::from_secs(1));
    assert_eq!(
        desktops(&mut harness),
        [(vec![0, 1, 2], false), (vec![3, 20], true)]
    );
    assert_eq!(focused(&mut harness), Some(20));
    assert!(!all_parked(&harness, [20]));
}

/// An app can come to the front a while after it opened its window. The user
/// stays (even if a second report from that activation arrives before focus
/// returns). Once macOS confirms focus back on the user's window, the next
/// activation counts, and an explicit focus command always wins.
#[test]
fn an_app_that_comes_to_the_front_late_does_not_take_the_user_along() {
    let mut harness = two_desktops(rule("virtual_workspace = 2"));
    open_behind(&mut harness, 20);
    harness.advance(Duration::from_secs(1));
    harness.mock_state.focus_window(20);
    harness.advance(Duration::from_millis(16));
    harness.mock_state.focus_window(20);
    harness.advance(Duration::from_millis(400));
    assert_eq!(focused(&mut harness), Some(1));
    assert_eq!(harness.mock_state.front_window(), Some(1));

    open_behind(&mut harness, 21);
    harness.advance(Duration::from_millis(100));
    harness.run_cmd(Operation::FocusId(21));
    harness.advance(Duration::from_secs(1));
    assert_eq!(
        desktops(&mut harness),
        [(vec![0, 1, 2], false), (vec![3, 20, 21], true)]
    );
    assert_eq!(focused(&mut harness), Some(21));
}

/// Empty desktops are added at the end until there are enough, also for users who
/// do not keep empty ones. Mutant `rule_skips_empty`.
#[test]
fn a_rule_adds_the_desktops_that_are_missing() {
    for reap in [false, true] {
        println!("reap: {reap}");
        let options = format!("reap_empty_workspaces = {reap}");
        let config = rule_with(&options, "virtual_workspace = 4");
        let mut harness = two_desktops(config);
        for (id, all) in [(20, vec![20]), (21, vec![20, 21])] {
            open(&mut harness, id);
            assert_eq!(
                desktops(&mut harness),
                [
                    (vec![0, 1, 2], true),
                    (vec![3], false),
                    (vec![], false),
                    (all, false)
                ]
            );
        }
    }
}

/// On its own desktop, a new window goes to the right end, or to the `index` of its
/// rule. On another one `index` counts, too.
#[test]
fn a_new_window_goes_to_the_right_end_or_to_its_index() {
    for (lines, first, second) in [
        ("virtual_workspace = 1", vec![0, 1, 2, 20], vec![3]),
        (
            "virtual_workspace = 1\nindex = 0",
            vec![20, 0, 1, 2],
            vec![3],
        ),
        (
            "virtual_workspace = 2\nindex = 0",
            vec![0, 1, 2],
            vec![20, 3],
        ),
        ("virtual_workspace = 17", vec![0, 1, 20, 2], vec![3]),
    ] {
        println!("{lines}");
        let mut harness = two_desktops(rule(lines));
        open(&mut harness, 20);
        let focus = if first.contains(&20) { 20 } else { 1 };
        assert_eq!(desktops(&mut harness), [(first, true), (second, false)]);
        assert_eq!(focused(&mut harness), Some(focus));
    }
}

/// A full-screen window has no number. Mutant `rule_counts_video`.
#[test]
fn a_rule_counts_no_full_screen_window() {
    let mut harness = two_desktops(rule("virtual_workspace = 2"));
    enter(&mut harness, 0);
    swipe_to_the_desktops(&mut harness);
    focus_window(&mut harness, 1);
    assert_eq!(row(&mut harness), "1 f0 2");
    open(&mut harness, 20);
    assert_eq!(row(&mut harness), "1 f0 2");
    let desktops = desktops(&mut harness);
    assert_eq!(desktops[1], (vec![3, 20], false));
    assert_eq!(focused(&mut harness), Some(1));
}

/// A floating window is on no desktop, also when another rule makes it float.
/// Mutant `rule_moves_float`.
#[test]
fn a_rule_sends_no_floating_window_to_a_desktop() {
    for lines in [
        "virtual_workspace = 3\nfloating = true",
        "virtual_workspace = 3\n[windows.other]\ntitle = \".*\"\n\
         bundle_id = \"test\"\nfloating = true",
    ] {
        let mut harness = two_desktops(rule("virtual_workspace = 3"));
        harness.world().insert_resource(rule(lines));
        open(&mut harness, 20);
        let entity = find_window_entity(20, harness.world());
        let unmanaged = harness.world().get::<Unmanaged>(entity);
        assert!(matches!(unmanaged, Some(Unmanaged::Floating)), "{lines}");
        assert_eq!(desktops(&mut harness).len(), 2, "{lines}");
        assert!(!all_parked(&harness, [20]), "{lines}");
        assert_eq!(focused(&mut harness), Some(20), "{lines}");
    }
}

/// A window that opens in full screen keeps its place in the row. Mutant
/// `rule_moves_video`.
#[test]
fn a_window_that_opens_in_full_screen_stays() {
    const SPACE: WorkspaceId = 120;
    let mut harness = two_desktops(rule("virtual_workspace = 3"));
    let state = harness.mock_state.clone();
    let frame = IRect::new(0, 0, TEST_DISPLAY_WIDTH, TEST_DISPLAY_HEIGHT);
    let window = state.spawn_window(TEST_PROCESS_ID, SPACE, 20, frame);
    state.update_window(20, |window| window.is_full_screen = true);
    state.activate_workspace(TEST_DISPLAY_ID, SPACE, true);
    harness.world().trigger(SpawnWindowTrigger(vec![window]));
    state.focus_window(20);
    harness.run_event(Event::SpaceChanged);
    harness.advance(Duration::from_secs(1));
    assert_eq!(row(&mut harness), "1 f20 2");
    assert_eq!(state.ax_frame(20), frame);
    assert_eq!(focused(&mut harness), Some(20));
}

/// On an empty desktop, no window gets the keyboard.
#[test]
fn a_new_window_leaves_an_empty_desktop_empty() {
    let mut harness = two_desktops(rule("virtual_workspace = 2"));
    run(&mut harness, "virtualadd");
    open(&mut harness, 20);
    assert_eq!(
        desktops(&mut harness),
        [(vec![0, 1, 2], false), (vec![3, 20], false), (vec![], true)]
    );
    assert_eq!(focused(&mut harness), None);
    assert_eq!(harness.mock_state.front_window(), None);
    assert!(all_parked(&harness, [0, 1, 2, 3, 20]));
}

/// An app that opens several windows at once has them all there, in their order.
#[test]
fn windows_that_open_at_once_go_to_the_desktop_together() {
    let mut harness = two_desktops(rule("virtual_workspace = 2"));
    for id in [20, 21, 22] {
        open_behind(&mut harness, id);
    }
    harness.mock_state.focus_window(22);
    harness.advance(Duration::from_secs(1));
    assert_eq!(
        desktops(&mut harness),
        [(vec![0, 1, 2], true), (vec![3, 20, 21, 22], false)]
    );
    assert_eq!(focused(&mut harness), Some(1));
}

/// A window of before the start stays where it was. An app that opens a closed
/// window again can use its old ID, and then the rule counts.
#[test]
fn a_rule_counts_for_windows_that_open_after_the_start() {
    let mut harness = two_desktops(rule("virtual_workspace = 2"));
    harness.existed_at_launch([20]);
    open(&mut harness, 20);
    assert_eq!(
        desktops(&mut harness),
        [(vec![0, 1, 20, 2], true), (vec![3], false)]
    );

    harness.mock_state.os_close_window(20);
    harness.advance(Duration::from_secs(1));
    harness.mock_state.os_settle_window_list();
    assert!(!has_entity(&mut harness, 20));
    focus_window(&mut harness, 1);
    open(&mut harness, 20);
    assert_eq!(
        desktops(&mut harness),
        [(vec![0, 1, 2], true), (vec![3, 20], false)]
    );
}

/// A window that the user moved stays there, whatever happens to its app, until it
/// opens again.
#[test]
fn a_rule_leaves_a_window_that_the_user_moved() {
    let mut harness = two_desktops(rule("virtual_workspace = 2"));
    open(&mut harness, 20);
    harness.advance(Duration::from_secs(3));
    focus_window(&mut harness, 20);
    run(&mut harness, "virtualmovenum 1");
    let moved = [(vec![0, 1, 2, 20], true), (vec![3], false)];
    assert_eq!(desktops(&mut harness), moved);

    harness.mock_state.os_minimize_window(20, true);
    harness.advance(Duration::from_secs(1));
    harness.mock_state.os_minimize_window(20, false);
    harness.advance(Duration::from_secs(1));
    assert_eq!(desktops(&mut harness), moved);
}

/// With a display, the number counts there, also when the two come from different
/// rules. An absent display leaves the window where it opens.
#[test]
fn a_rule_names_a_desktop_of_another_display() {
    for (lines, goes) in [
        ("display = \"external\"\nvirtual_workspace = 2", true),
        (
            "virtual_workspace = 2\n[windows.app]\ntitle = \".*\"\n\
             bundle_id = \"test\"\ndisplay = \"external\"",
            true,
        ),
        ("display = \"Studio Display\"\nvirtual_workspace = 2", false),
    ] {
        println!("{lines}");
        let mut harness = two_displays_with(rule(lines));
        harness.mock_state.set_spaces_follow_focus(true);
        focus_window(&mut harness, 10);
        let on = |harness: &mut TestHarness, id| {
            let space = harness.mock_state.shown_space(id);
            desktops_in_row(harness.world(), id, space).0
        };
        let (builtin, ext) = (on(&mut harness, BUILTIN), on(&mut harness, EXT));
        let before = frames(&harness, [10, 11, 12, 50, 51, 52, 53]);

        open(&mut harness, 20);
        if !goes {
            assert_eq!(on(&mut harness, BUILTIN).concat().len(), 4);
            assert_eq!(on(&mut harness, EXT), ext);
            assert_eq!(focused(&mut harness), Some(20));
            continue;
        }
        assert_eq!(on(&mut harness, BUILTIN), builtin);
        assert_eq!(on(&mut harness, EXT), [ext[0].clone(), vec![20]]);
        assert_eq!(focused(&mut harness), Some(10));
        assert_eq!(
            frames(&harness, [10, 11, 12, 50, 51, 52, 53]),
            before,
            "what the displays show stays"
        );
        let frame = harness.mock_state.ax_frame(20);
        assert!(ext_bounds().contains(frame.min), "{frame:?}");
        let shown = ext_bounds().intersect(frame).size();
        assert!(shown.min_element() <= 40, "{frame:?} is out of sight");
        assert!(builtin_bounds().intersect(frame).size().min_element() <= 40);
    }
}

/// A reload of the config moves no window to another desktop.
#[test]
fn a_reload_sends_no_window_to_a_desktop() {
    let mut harness = two_desktops(rule(""));
    let toml = "[windows.rule]\ntitle = \"^Window [1-3]$\"\nvirtual_workspace = 3\n";
    let file = format!("paneru-desktop-rules-{}.toml", std::process::id());
    let path = std::env::temp_dir().join(file);
    std::fs::write(&path, toml).expect("writing the config");
    let mut config = harness.world().resource_mut::<Config>();
    let reloaded = config.reload_config(&path);
    std::fs::remove_file(&path).expect("removing the config");
    reloaded.expect("a valid config");
    harness.advance(Duration::from_secs(1));
    assert_eq!(
        desktops(&mut harness),
        [(vec![0, 1, 2], true), (vec![3], false)]
    );
}

/// A new native tab stays with its window, which the user moved.
#[test]
fn a_new_tab_stays_with_its_window() {
    let mut harness = two_desktops(rule("virtual_workspace = 2"));
    open(&mut harness, 20);
    harness.advance(Duration::from_secs(3));
    focus_window(&mut harness, 20);
    run(&mut harness, "virtualmovenum 1");

    let state = harness.mock_state.clone();
    let frame = state.ax_frame(20);
    let tab = state.spawn_window(TEST_PROCESS_ID, TEST_WORKSPACE_ID, 21, frame);
    state.window_visible(20, false);
    harness.world().trigger(SpawnWindowTrigger(vec![tab]));
    state.focus_window(21);
    harness.advance(Duration::from_secs(1));
    let (mut first, in_view) = desktops(&mut harness)[0].clone();
    first.sort_unstable();
    assert_eq!((first, in_view), (vec![0, 1, 2, 20, 21], true));
    assert_eq!(focused(&mut harness), Some(21));
}

/// A window that a hidden app opens goes to its desktop once the app shows. The
/// user asked for the app, so they go along.
#[test]
fn a_window_of_a_hidden_app_goes_to_its_desktop_when_the_app_shows() {
    const APP: Pid = 77;
    let mut harness = two_desktops(rule("virtual_workspace = 2"));
    let state = harness.mock_state.clone();
    harness.add_app(APP, "hidden", "Hidden", |app| app.is_hidden = true);
    harness.advance(Duration::from_secs(1));
    let frame = IRect::new(0, 0, 400, 600);
    let window = state.spawn_window(APP, TEST_WORKSPACE_ID, 20, frame);
    harness.world().trigger(SpawnWindowTrigger(vec![window]));
    harness.advance(Duration::from_secs(1));
    let before = [(vec![0, 1, 2], true), (vec![3], false)];
    assert_eq!(desktops(&mut harness), before);

    state.update_app(APP, |app| app.is_hidden = false);
    harness
        .world()
        .write_message(Event::ApplicationVisible { pid: APP });
    harness.advance(Duration::from_millis(50));
    state.focus_window(20);
    harness.advance(Duration::from_secs(1));
    assert_eq!(
        desktops(&mut harness),
        [(vec![0, 1, 2], false), (vec![3, 20], true)]
    );
    assert_eq!(focused(&mut harness), Some(20));
}

/// When a rule names another display and a desktop, and that display currently
/// shows a full-screen window, the window stays on its own desktop instead of
/// moving to that desktop number on the wrong display.
#[test]
fn a_rule_for_a_display_in_full_screen_does_not_move_the_window_on_this_one() {
    const EXT_FS: WorkspaceId = 950;
    let mut harness = two_displays_with(rule("display = \"external\"\nvirtual_workspace = 2"));
    harness.mock_state.set_spaces_follow_focus(true);
    let state = harness.mock_state.clone();
    state.update_window(50, |window| {
        window.workspace_id = EXT_FS;
        window.is_full_screen = true;
        window.frame = ext_bounds();
    });
    state.activate_workspace(EXT, EXT_FS, true);
    harness.run_event(Event::SpaceChanged);
    harness.advance(Duration::from_secs(1));

    focus_window(&mut harness, 10);
    open(&mut harness, 20);
    let space = state.shown_space(BUILTIN);
    let (builtin, shown) = desktops_in_row(harness.world(), BUILTIN, space);
    assert_eq!(shown, Some(0));
    assert_eq!(
        builtin.len(),
        1,
        "built-in must not gain a second desktop for an external-display rule"
    );
    assert!(builtin[0].contains(&20));
}

/// When a rule sends the last window of the desktop in view away on a display
/// change, that desktop stays open and empty until the user leaves it (and is
/// reaped then only when `reap_empty_workspaces` is on).
#[test]
fn a_rule_sending_the_last_window_away_keeps_its_desktop_open_until_left() {
    for reap in [false, true] {
        println!("reap: {reap}");
        let toml = format!(
            "[options]\ndisplay_layout_policy = \"rules\"\n\
             reap_empty_workspaces = {reap}\n[bindings]\n\
             [windows.rule]\ntitle = \"^Window 0$\"\nvirtual_workspace = 2\n"
        );
        let mut harness = TestHarness::new()
            .with_config(Config::try_from(toml.as_str()).expect("valid config"))
            .with_windows(1)
            .with_finder();
        harness.settle();
        harness.mock_state.set_spaces_follow_focus(true);
        assert_eq!(desktops(&mut harness), [(vec![0], true)]);

        // A display change applies the `rules` policy and sends the only window
        // on Desktop 1 away to Desktop 2.
        harness.run_event(Event::DisplayConfigured {
            display_id: TEST_DISPLAY_ID,
        });
        harness.advance(Duration::from_secs(2));
        assert_eq!(
            desktops(&mut harness),
            [(vec![], true), (vec![0], false)],
            "reap={reap}: Desktop 1 stays open and empty while in view"
        );
        assert_eq!(focused(&mut harness), None, "reap={reap}");
        assert!(all_parked(&harness, [0]), "reap={reap}");

        // Leaving the empty desktop reaps it only when `reap_empty_workspaces` is on.
        run(&mut harness, "virtual east");
        let expected = if reap {
            vec![(vec![0], true)]
        } else {
            vec![(vec![], false), (vec![0], true)]
        };
        assert_eq!(desktops(&mut harness), expected, "reap={reap}");
        assert_eq!(focused(&mut harness), Some(0), "reap={reap}");
    }
}

/// A late app in the saved session keeps its saved desktop even when a rule
/// names another one, while a brand-new window of that app follows the rule.
#[test]
fn a_late_app_in_the_saved_session_keeps_its_saved_desktop_over_a_rule() {
    const LATE: Pid = 77;
    let mut harness = TestHarness::new().with_windows(1).with_finder();
    harness.settle();
    harness.add_app(LATE, "late.app", "Late", |app| app.is_frontmost = false);
    let frame = IRect::new(0, 0, TEST_WINDOW_WIDTH, TEST_WINDOW_HEIGHT);
    let window = harness
        .mock_state
        .spawn_window(LATE, TEST_WORKSPACE_ID, 20, frame);
    harness
        .mock_state
        .update_window(20, |window| window.title = "Saved Mail".into());
    harness.world().trigger(SpawnWindowTrigger(vec![window]));
    harness.advance(Duration::from_secs(2));
    run(&mut harness, "virtualadd");
    run(&mut harness, "virtualadd");
    run(&mut harness, "virtual first");
    focus_window(&mut harness, 20);
    run(&mut harness, "virtualsendnum 3");
    assert_eq!(
        desktops(&mut harness),
        [(vec![0], true), (vec![], false), (vec![20], false)]
    );
    let session = Session::new("late-rule").save(&mut harness);
    harness.mock_state.os_close_window(20);

    let config = Config::try_from(
        "[options]\n[bindings]\n\
         [windows.mail]\nbundle_id = \"late.app\"\ntitle = \".*\"\nvirtual_workspace = 2\n",
    )
    .expect("valid config");
    harness.restart_engine(&[TEST_PROCESS_ID], config, Some(session));
    harness.advance(Duration::from_secs(4));

    // Late app opens its saved window during startup restore grace: saved
    // Desktop 3 wins over the rule's Desktop 2.
    harness.add_app(LATE + 1, "late.app", "Late", |app| app.is_frontmost = false);
    let saved = harness
        .mock_state
        .spawn_window(LATE + 1, TEST_WORKSPACE_ID, 30, frame);
    harness
        .mock_state
        .update_window(30, |window| window.title = "Saved Mail".into());
    harness.world().trigger(SpawnWindowTrigger(vec![saved]));
    harness.advance(Duration::from_secs(2));
    assert_eq!(
        desktops(&mut harness),
        [(vec![0], true), (vec![], false), (vec![30], false)]
    );

    // A brand-new window of the same app (not in the saved session) goes to
    // Desktop 2 as the rule says.
    let fresh = harness
        .mock_state
        .spawn_window(LATE + 1, TEST_WORKSPACE_ID, 31, frame);
    harness
        .mock_state
        .update_window(31, |window| window.title = "Compose".into());
    harness.world().trigger(SpawnWindowTrigger(vec![fresh]));
    harness.advance(Duration::from_secs(2));
    assert_eq!(
        desktops(&mut harness),
        [(vec![0], true), (vec![31], false), (vec![30], false)]
    );
}

/// When two matching rules both name a desktop, the more specific rule wins in
/// the same order as `display`.
#[test]
fn two_matching_rules_use_the_same_order_for_desktop_and_display() {
    let config = Config::try_from(
        "[options]\n[bindings]\n\
         [windows.broad]\nbundle_id = \"test\"\ntitle = \".*\"\nvirtual_workspace = 2\n\
         [windows.narrow]\nbundle_id = \"test\"\ntitle = \"^Window 20$\"\nvirtual_workspace = 3\n",
    )
    .expect("valid config");
    let mut harness = two_desktops(config);
    open(&mut harness, 20);
    assert_eq!(
        desktops(&mut harness),
        [(vec![0, 1, 2], true), (vec![3], false), (vec![20], false)]
    );
    assert_eq!(focused(&mut harness), Some(1));
}

/// A window routed to a hidden desktop is parked on the very first engine frame
/// that processes its spawn, with no intermediate on-screen reposition write.
#[test]
fn a_rule_parks_a_new_window_on_its_first_frame_without_an_on_screen_write() {
    let mut harness = two_desktops(rule("virtual_workspace = 2"));
    let state = harness.mock_state.clone();
    open_behind(&mut harness, 20);
    harness.app.update();
    assert!(
        all_parked(&harness, [20]),
        "window 20 must be parked on frame 1: {:?}",
        state.ax_frame(20)
    );
    harness.app.update();
    assert!(
        all_parked(&harness, [20]),
        "window 20 must stay parked on frame 2: {:?}",
        state.ax_frame(20)
    );
}

/// Desktop N counts desktops from the left in the row order, even after
/// desktops have been reordered (e.g. `d1, d3, d2`).
#[test]
fn a_rule_counts_desktops_in_row_order() {
    let mut harness = two_desktops(rule("virtual_workspace = 2"));
    run(&mut harness, "virtualadd");
    run(&mut harness, "virtual first");
    {
        let world = harness.world();
        let mut strips = world
            .query::<(Entity, &LayoutStrip)>()
            .iter(world)
            .filter(|(_, s)| s.id() == TEST_WORKSPACE_ID)
            .map(|(e, s)| (s.virtual_index, e))
            .collect::<Vec<_>>();
        strips.sort_unstable();
        assert_eq!(strips.len(), 3);
        let (d2, d3) = (strips[1].1, strips[2].1);
        for mut row in world.query::<&mut Row>().iter_mut(world) {
            row.swap(d2, d3);
        }
    }
    open(&mut harness, 20);
    // Row order is now [d1 (0,1,2), d3 (empty -> gets 20), d2 (3)].
    let (by_row, shown) = desktops_in_row(harness.world(), TEST_DISPLAY_ID, TEST_WORKSPACE_ID);
    assert_eq!(shown, Some(0));
    assert_eq!(by_row, [vec![0, 1, 2], vec![20], vec![3]]);
    assert_eq!(focused(&mut harness), Some(1));
}

/// While the overview is open, a rule sending a new window to a hidden desktop
/// (or another display) adds any missing desktop without changing `Place` or
/// stealing the keyboard, whereas a new window routed to the stop in view
/// becomes selected and keeps the keyboard after Escape.
#[test]
fn a_rule_keeps_place_when_a_window_opens_while_the_overview_is_open() {
    // 1. Overview open on Desktop 1; new window routed to Desktop 2 stays out of view.
    let (mut harness, _) = open_overview(two_desktops(rule("virtual_workspace = 2")));
    harness.advance(SETTLE);
    assert_eq!(selected(&mut harness), Some(1));
    open(&mut harness, 20);
    assert!(is_open(&mut harness));
    assert_eq!(selected(&mut harness), Some(1));
    harness.run_event(Event::Overview(Input::Close));
    harness.advance(SETTLE);
    assert_eq!(
        desktops(&mut harness),
        [(vec![0, 1, 2], true), (vec![3, 20], false)]
    );
    assert_eq!(
        (focused(&mut harness), harness.mock_state.front_window()),
        (Some(1), Some(1))
    );

    // 2. Overview open on Desktop 2; new window routed to Desktop 2 (stop in view)
    //    becomes selected and keeps the keyboard on Escape.
    run(&mut harness, "virtualnum 2");
    let (mut harness, _) = open_overview(harness);
    harness.advance(SETTLE);
    assert_eq!(selected(&mut harness), Some(3));
    open(&mut harness, 21);
    assert!(is_open(&mut harness));
    assert_eq!(selected(&mut harness), Some(21));
    harness.run_event(Event::Overview(Input::Close));
    harness.advance(SETTLE);
    assert_eq!(
        desktops(&mut harness),
        [(vec![0, 1, 2], false), (vec![3, 20, 21], true)]
    );
    assert_eq!(
        (focused(&mut harness), harness.mock_state.front_window()),
        (Some(21), Some(21))
    );

    // 3. Overview open on a single desktop; new window routed to Desktop 2 adds
    //    Desktop 2 to the bar while `Place` stays on Desktop 1.
    let mut single = TestHarness::new()
        .with_config(rule("virtual_workspace = 2"))
        .with_windows(2)
        .with_finder();
    single.settle();
    single.mock_state.lag_like_macos(TEST_PROCESS_ID);
    single.mock_state.set_spaces_follow_focus(true);
    focus_window(&mut single, 0);
    let (mut single, log) = open_overview(single);
    single.advance(SETTLE);
    assert_eq!(bar(&log), "[1]");
    open(&mut single, 20);
    assert!(is_open(&mut single));
    assert_eq!(bar(&log), "[1] 2");
    assert_eq!(selected(&mut single), Some(0));
    single.run_event(Event::Overview(Input::Close));
    single.advance(SETTLE);
    assert_eq!(
        desktops(&mut single),
        [(vec![0, 1], true), (vec![20], false)]
    );
    assert_eq!(
        (focused(&mut single), single.mock_state.front_window()),
        (Some(0), Some(0))
    );

    // 4. Overview open on Built-in Desktop 1; new window routed to External
    //    Desktop 2 leaves `Place` on Built-in Desktop 1.
    let mut dual = two_displays_with(rule("display = \"external\"\nvirtual_workspace = 2"));
    dual.mock_state.set_spaces_follow_focus(true);
    focus_window(&mut dual, 10);
    let (mut dual, _) = open_overview(dual);
    dual.advance(SETTLE);
    let place_before = dual.world().resource::<Overview>().at();
    open(&mut dual, 20);
    assert!(is_open(&mut dual));
    assert_eq!(dual.world().resource::<Overview>().at(), place_before);
    dual.run_event(Event::Overview(Input::Close));
    dual.advance(SETTLE);
    let ext_space = dual.mock_state.shown_space(EXT);
    let (ext_desktops, ext_shown) = desktops_in_row(dual.world(), EXT, ext_space);
    assert_eq!(ext_shown, Some(0));
    assert_eq!(ext_desktops.len(), 2);
    assert_eq!(ext_desktops[1], [20]);
    assert_eq!(
        (focused(&mut dual), dual.mock_state.front_window()),
        (Some(10), Some(10))
    );
}

/// When the user is watching a full-screen window and a new window's rule puts
/// it on the selected desktop behind full screen, the user stays in full screen
/// and desktop shortcuts still leave full screen cleanly.
#[test]
fn a_rule_keeps_the_user_in_full_screen_when_a_window_opens_on_its_desktop_behind_it() {
    let mut harness = two_desktops(rule("virtual_workspace = 2"));
    run(&mut harness, "virtualnum 2");
    assert_eq!(focused(&mut harness), Some(3));
    enter(&mut harness, 3);
    let fs_space = harness.mock_state.shown_space(TEST_DISPLAY_ID);
    assert_ne!(fs_space, TEST_WORKSPACE_ID);

    let state = harness.mock_state.clone();
    let bounds = state
        .display_bounds_of(TEST_WORKSPACE_ID)
        .expect("a display");
    let min = bounds.min + bevy::math::IVec2::new(0, TEST_MENUBAR_HEIGHT);
    let frame = IRect::from_corners(min, min + bevy::math::IVec2::new(400, 600));
    let window = state.spawn_window(TEST_PROCESS_ID, TEST_WORKSPACE_ID, 20, frame);
    harness.world().trigger(SpawnWindowTrigger(vec![window]));
    state.set_spaces_follow_focus(false);
    state.focus_window(20);
    harness.advance(Duration::from_secs(1));
    state.set_spaces_follow_focus(true);

    assert_eq!(state.shown_space(TEST_DISPLAY_ID), fs_space);
    assert_eq!(focused(&mut harness), Some(3));
    assert_eq!(state.front_window(), Some(3));

    run(&mut harness, "virtual west");
    assert_eq!(state.shown_space(TEST_DISPLAY_ID), TEST_WORKSPACE_ID);
    assert_eq!(
        desktops(&mut harness),
        [(vec![0, 1, 2], false), (vec![20], true)]
    );
}

fn open_background_mail_on_desktop_2() -> TestHarness {
    let mut harness = two_desktops(rule("virtual_workspace = 2"));
    harness.add_app(77, "mail", "Mail", |app| app.is_frontmost = false);
    harness.advance(Duration::from_secs(1));
    let window =
        harness
            .mock_state
            .spawn_window(77, TEST_WORKSPACE_ID, 20, IRect::new(0, 0, 400, 600));
    harness.world().trigger(SpawnWindowTrigger(vec![window]));
    harness.advance(Duration::from_millis(200));
    assert!(all_parked(&harness, [20]));
    assert_eq!(focused(&mut harness), Some(1));
    harness
}

fn click_window_or_dock(harness: &mut TestHarness, window_id: Option<WinID>) {
    use crate::events::MouseButton;
    use crate::platform::Modifiers;
    use objc2_core_foundation::CGPoint;

    let point = window_id.map_or_else(
        || CGPoint::new(300.0, f64::from(TEST_DISPLAY_HEIGHT - 10)),
        |id| {
            let center = harness.mock_state.ax_frame(id).center();
            CGPoint::new(f64::from(center.x), f64::from(center.y))
        },
    );
    let (modifiers, button) = (Modifiers::empty(), MouseButton::Left);
    harness.world().write_message(Event::MouseDown {
        point,
        modifiers,
        button,
        window_id,
        clicks: 1,
        hold: None,
    });
    harness.world().write_message(Event::MouseUp {
        point,
        modifiers,
        button,
    });
}

/// A resizable window without an accessible full-screen button waits about one
/// second before tiling. If macOS gives it focus during that wait, parking it
/// onto a hidden rule desktop must still return the keyboard to the user.
#[test]
fn a_rule_window_without_a_full_screen_button_does_not_keep_the_keyboard() {
    for no_button in [false, true] {
        let mut harness = two_desktops(rule("virtual_workspace = 2"));
        let state = harness.mock_state.clone();
        let window = state.spawn_window(
            TEST_PROCESS_ID,
            TEST_WORKSPACE_ID,
            20,
            IRect::new(0, 0, 400, 600),
        );
        state.update_window(20, |w| w.traits.no_full_screen_button = no_button);
        harness.world().trigger(SpawnWindowTrigger(vec![window]));
        state.focus_window(20);
        harness.advance(Duration::from_millis(500));
        harness.advance(Duration::from_secs(5));
        assert!(all_parked(&harness, [20]), "no_button={no_button}");
        assert_eq!(
            desktops(&mut harness),
            [(vec![0, 1, 2], true), (vec![3, 20], false)],
            "no_button={no_button}"
        );
        assert_eq!(
            (focused(&mut harness), state.front_window()),
            (Some(1), Some(1)),
            "no_button={no_button}"
        );
    }
}

/// After an app's initial activation on a hidden desktop has bounced back and
/// macOS has confirmed focus on the user's window, Command-Tab to that app
/// counts even 500 ms later. A duplicate report before confirmation does not.
#[test]
fn command_tab_to_a_hidden_rule_window_works_once_focus_returns() {
    for delay in [3000, 500] {
        let mut harness = open_background_mail_on_desktop_2();
        harness.mock_state.focus_window(20);
        // Simulate a second report from the same activation arriving before
        // macOS has confirmed the bounce-back to window 1.
        harness.advance(Duration::from_millis(16));
        harness.mock_state.focus_window(20);
        harness.advance(Duration::from_millis(delay));
        assert_eq!(
            (focused(&mut harness), harness.mock_state.front_window()),
            (Some(1), Some(1)),
            "initial bounce, delay={delay}"
        );
        harness.mock_state.focus_window(20);
        harness.advance(Duration::from_secs(3));
        assert_eq!(
            (focused(&mut harness), harness.mock_state.front_window()),
            (Some(20), Some(20)),
            "Command-Tab, delay={delay}"
        );
        assert!(!all_parked(&harness, [20]), "delay={delay}");
    }
}

/// Clicking the Dock (no tracked window under the pointer) still lets the
/// user open a hidden rule window right away.
#[test]
fn clicking_the_dock_to_open_a_hidden_rule_window_works_immediately() {
    let mut harness = open_background_mail_on_desktop_2();
    harness.mock_state.focus_window(20);
    harness.advance(Duration::from_millis(500));
    assert_eq!(
        (focused(&mut harness), harness.mock_state.front_window()),
        (Some(1), Some(1))
    );
    click_window_or_dock(&mut harness, None);
    harness.mock_state.focus_window(20);
    harness.advance(Duration::from_secs(3));
    assert_eq!(
        (focused(&mut harness), harness.mock_state.front_window()),
        (Some(20), Some(20))
    );
    assert!(!all_parked(&harness, [20]));
}

/// Clicking in the current document while another app launches onto a hidden
/// desktop does not clear the newcomer hold, so the launching app's activation
/// 200 ms later still stays out of view.
#[test]
fn clicking_the_current_window_keeps_pending_rule_windows_from_stealing_focus() {
    let mut harness = open_background_mail_on_desktop_2();
    click_window_or_dock(&mut harness, Some(1));
    harness.mock_state.focus_window(1);
    harness.advance(Duration::from_millis(200));
    harness.mock_state.focus_window(20);
    harness.advance(Duration::from_secs(3));
    assert_eq!(
        (focused(&mut harness), harness.mock_state.front_window()),
        (Some(1), Some(1))
    );
}

/// A display-only rule with `dont_focus = true` keeps native focus off a
/// background app window arriving on an empty active desktop, matching the
/// behavior before desktop rules.
#[test]
fn a_background_app_with_display_and_dont_focus_does_not_take_focus_on_an_empty_desktop() {
    let mut harness =
        two_displays_with(rule("display = \"built-in\"\ndont_focus = true")).with_finder();
    harness.add_app(77, "mail", "Mail", |app| app.is_frontmost = false);
    harness.advance(Duration::from_secs(1));
    harness.mock_state.lag_like_macos(TEST_PROCESS_ID);
    harness.mock_state.set_spaces_follow_focus(true);
    focus_window(&mut harness, 10);
    run(&mut harness, "virtualadd");
    let state = harness.mock_state.clone();
    let external = state.shown_space(EXT);
    assert_eq!((focused(&mut harness), state.front_window()), (None, None));

    let frame = IRect::from_corners(
        ext_bounds().min,
        ext_bounds().min + bevy::math::IVec2::new(400, 600),
    );
    let window = state.spawn_window(77, external, 20, frame);
    harness.world().trigger(SpawnWindowTrigger(vec![window]));
    harness.advance(Duration::from_secs(3));
    assert_eq!(state.front_window(), None);
}

/// With `reap_empty_workspaces = true`, an empty desktop created to satisfy a
/// rule stays until the user visits it, and is reaped once the user leaves it.
#[test]
fn an_empty_desktop_added_for_a_rule_is_reaped_after_visiting_it() {
    let mut harness = two_desktops(rule_with(
        "reap_empty_workspaces = true",
        "virtual_workspace = 4",
    ));
    open(&mut harness, 20);
    run(&mut harness, "virtualnum 3");
    assert_eq!(focused(&mut harness), None);
    run(&mut harness, "virtual first");
    harness.advance(Duration::from_secs(2));
    assert_eq!(
        desktops(&mut harness),
        [(vec![0, 1, 2], true), (vec![3], false), (vec![20], false)]
    );
}

/// Opening `dont_focus = true` windows at `index = 0` on the desktop already in
/// view keeps the focused window at the same screen x, matching rules without
/// `virtual_workspace`.
#[test]
fn a_dont_focus_rule_at_index_zero_on_the_active_desktop_keeps_focus_in_place() {
    for desk in ["", "virtual_workspace = 1"] {
        let mut harness = two_desktops(rule(&format!("dont_focus = true\nindex = 0\n{desk}")));
        let before = harness.mock_state.ax_frame(1);
        for id in [20, 21, 22] {
            open_behind(&mut harness, id);
        }
        harness.advance(Duration::from_secs(2));
        let after = harness.mock_state.ax_frame(1);
        assert_eq!(
            (focused(&mut harness), harness.mock_state.front_window()),
            (Some(1), Some(1)),
            "desk={desk}"
        );
        assert_eq!(after, before, "desk={desk}");
    }
}
