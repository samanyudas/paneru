//! However the engine stops, every window of a hidden desktop comes back to
//! its display.

use std::time::{Duration, Instant};

use bevy::app::AppExit;
use bevy::ecs::message::MessageWriter;
use bevy::ecs::system::ResMut;
use bevy::ecs::system::RunSystemOnce as _;
use bevy::math::{IRect, IVec2};

use crate::config::{Config, MainOptions};
use crate::ecs::conflict::WindowConflictGuard;
use crate::events::Event;
use crate::manager::{Origin, WINDOW_CONFLICT_EXIT_CODE};
use crate::platform::{Pid, WinID};
use crate::types::argv::parse_command;

use super::virtual_workspaces::{desktops, desktops_of, focus_window, frames, run};
use super::*;

const HERE: IRect = IRect {
    min: IVec2::ZERO,
    max: IVec2::new(TEST_DISPLAY_WIDTH, TEST_DISPLAY_HEIGHT),
};
const RIGHT: IRect = IRect {
    min: IVec2::new(TEST_DISPLAY_WIDTH, 0),
    max: IVec2::new(TEST_DISPLAY_WIDTH + EXT_DISPLAY_WIDTH, EXT_DISPLAY_HEIGHT),
};

fn within(harness: &TestHarness, display: IRect, windows: impl IntoIterator<Item = WinID>) {
    for (id, frame) in windows
        .into_iter()
        .map(|id| (id, harness.mock_state.ax_frame(id)))
    {
        assert!(
            display.contains(frame.min) && display.contains(frame.max),
            "window {id} at {frame:?} is not inside {display:?}"
        );
    }
}

/// Two displays, each with its windows on hidden desktops. Windows 0 to 2 are
/// on desktop 1 of this display and window 3 on desktop 2, desktop 3 is empty
/// and in view. Windows 10 and 11 are on the hidden desktop of the display on
/// the right. Writes go through the writer of their app.
fn hidden_everywhere() -> TestHarness {
    let mut harness = TestHarness::new()
        .with_display(EXT_DISPLAY_ID, RIGHT, vec![EXT_WORKSPACE_ID])
        .with_windows(4)
        .with_workspace_window(10, EXT_WORKSPACE_ID, |window| {
            window.frame = IRect::new(RIGHT.min.x, 20, RIGHT.min.x + 400, 700);
        })
        .with_workspace_window(11, EXT_WORKSPACE_ID, |window| {
            window.frame = IRect::new(RIGHT.min.x + 400, 20, RIGHT.min.x + 800, 700);
        });
    harness.mock_state.queue_writes(TEST_PROCESS_ID);
    harness.mock_state.set_bottom_keep(32);
    harness.settle();
    focus_window(&mut harness, 10);
    run(&mut harness, "virtualadd");
    focus_window(&mut harness, 3);
    run(&mut harness, "virtualadd");
    run(&mut harness, "virtual first");
    focus_window(&mut harness, 3);
    run(&mut harness, "virtualsendnum 2");
    run(&mut harness, "virtual last");
    run(&mut harness, "virtualadd");
    harness.advance(Duration::from_secs(3));
    assert_eq!(
        desktops(&mut harness),
        [(vec![0, 1, 2], false), (vec![3], false), (vec![], true)]
    );
    assert_eq!(
        desktops_of(&mut harness, EXT_WORKSPACE_ID),
        [(vec![10, 11], false), (vec![], false)]
    );
    for frame in frames(&harness, [0, 1, 2, 3, 10, 11]) {
        let shown = [HERE, RIGHT].map(|display| display.intersect(frame).size());
        assert!(
            shown.iter().all(|size| size.x <= 10 || size.y <= 0),
            "test setup: {frame:?}"
        );
    }
    harness
}

fn exit(harness: &mut TestHarness, exit: AppExit) {
    let world = harness.world();
    world.write_message(exit);
    world
        .run_system_once(crate::ecs::systems::cleanup_on_exit)
        .expect("running cleanup_on_exit");
}

/// Stop, quit, and a clash with another window manager.
#[test]
fn every_way_out_brings_the_hidden_windows_back() {
    for code in [
        AppExit::Success,
        AppExit::from_code(WINDOW_CONFLICT_EXIT_CODE),
    ] {
        let mut harness = hidden_everywhere();
        exit(&mut harness, code);
        within(&harness, HERE, 0..4);
        within(&harness, RIGHT, [10, 11]);
    }
}

/// An app can drop the first moves, or still carry out the move to the corner
/// when the engine stops.
#[test]
fn an_exit_asks_busy_apps_again() {
    let mut harness = hidden_everywhere();
    for id in [0, 3, 10] {
        harness
            .mock_state
            .update_window(id, |window| window.dropped_positions = 2);
    }
    exit(&mut harness, AppExit::Success);
    within(&harness, HERE, 0..4);
    within(&harness, RIGHT, [10, 11]);

    let mut harness = TestHarness::new().with_windows(3);
    harness.mock_state.queue_writes(TEST_PROCESS_ID);
    harness.settle();
    harness.mock_state.hold_writes(TEST_PROCESS_ID);
    run(&mut harness, "virtualadd");
    within(&harness, HERE, [0]);
    harness
        .mock_state
        .on_next_wait_writes_landed(|state, _| state.release_writes(TEST_PROCESS_ID));
    exit(&mut harness, AppExit::Success);
    within(&harness, HERE, 0..3);

    // The app has the move to the corner, and carries it out after the exit.
    let mut harness = TestHarness::new().with_windows(1);
    harness.settle();
    harness
        .mock_state
        .update_window(0, |window| window.late_writes = Some(Vec::new()));
    run(&mut harness, "virtualadd");
    within(&harness, HERE, [0]);
    exit(&mut harness, AppExit::Success);
    harness.mock_state.os_apply_late_writes(0);
    within(&harness, HERE, [0]);
}

/// A window that was minimized on a hidden desktop must not come out of the
/// Dock into the corner.
#[test]
fn an_exit_brings_a_minimized_window_back_from_the_corner() {
    let mut harness = hidden_everywhere();
    harness.mock_state.os_minimize_window(1, true);
    harness.advance(Duration::from_secs(1));
    exit(&mut harness, AppExit::Success);
    within(&harness, HERE, 0..4);
}

/// Another window manager that moves the shown windows again and again stops
/// the engine. The hidden windows come back, and the shown ones stay where the
/// other window manager put them.
#[test]
fn a_clash_brings_only_the_hidden_windows_back() {
    let mut harness = TestHarness::new().with_windows(5);
    harness.mock_state.queue_writes(TEST_PROCESS_ID);
    harness.settle();
    run(&mut harness, "virtualadd");
    run(&mut harness, "virtual first");
    for id in [4, 3, 2] {
        focus_window(&mut harness, id);
        run(&mut harness, "virtualsendnum 2");
    }
    focus_window(&mut harness, 0);
    harness.advance(Duration::from_secs(3));
    assert_eq!(
        desktops(&mut harness),
        [(vec![0, 1], true), (vec![4, 3, 2], false)]
    );

    let clash = [(0, Origin::new(150, 300)), (1, Origin::new(600, 300))];
    for _ in 0..8 {
        for (id, origin) in clash {
            harness.mock_state.os_move_window(id, origin);
        }
        harness.run(vec![Event::MenuOpened { window_id: 0 }]);
        if harness
            .world()
            .resource::<WindowConflictGuard>()
            .is_tripped()
        {
            break;
        }
        harness.advance(Duration::from_millis(100));
        assert!(harness.mock_state.flush_writes(Duration::from_secs(5)));
    }
    assert!(
        harness
            .world()
            .resource::<WindowConflictGuard>()
            .is_tripped(),
        "the guard ends the clash"
    );
    let shown = frames(&harness, [0, 1]);
    exit(&mut harness, AppExit::from_code(WINDOW_CONFLICT_EXIT_CODE));
    within(&harness, HERE, 2..5);
    assert_eq!(frames(&harness, [0, 1]), shown, "the shown windows stay");
}

/// Another window manager has started, and Miri asks the engine to stop. The
/// engine stops in the next frame.
fn yield_now(harness: &mut TestHarness) {
    harness
        .world()
        .run_system_once(
            |mut guard: ResMut<WindowConflictGuard>, mut exit: MessageWriter<AppExit>| {
                guard.stop_now(&mut exit);
            },
        )
        .expect("asking the engine to yield");
    harness.app.update();
    assert_eq!(
        harness.app.should_exit(),
        Some(AppExit::from_code(WINDOW_CONFLICT_EXIT_CODE))
    );
}

/// The hidden windows come back, and the shown ones stay where the other window
/// manager put them, also in the middle of a slide.
#[test]
fn a_request_to_yield_moves_only_the_hidden_windows() {
    let slides = MainOptions {
        animation_speed: Some(14.0),
        ..Default::default()
    };
    let config: Config = (slides, vec![]).into();
    for hidden in [true, false] {
        let mut harness = TestHarness::new()
            .with_config(config.clone())
            .with_windows(4);
        harness.mock_state.queue_writes(TEST_PROCESS_ID);
        harness.settle();
        if hidden {
            run(&mut harness, "virtualadd");
            run(&mut harness, "virtual first");
            focus_window(&mut harness, 3);
            run(&mut harness, "virtualsendnum 2");
        }
        focus_window(&mut harness, 0);
        harness.advance(Duration::from_secs(3));
        let rest = frames(&harness, [0, 1]);
        let command = parse_command(&["window", "focus", "last"]).expect("a command");
        harness.world().write_message(Event::Command { command });
        harness.advance(Duration::from_millis(40));
        assert!(harness.mock_state.flush_writes(Duration::from_secs(5)));
        assert_ne!(frames(&harness, [0, 1]), rest, "test setup: a slide");
        for (id, origin) in [(0, Origin::new(150, 300)), (1, Origin::new(600, 300))] {
            harness.mock_state.os_move_window(id, origin);
        }
        let shown = frames(&harness, [0, 1]);

        yield_now(&mut harness);
        assert_eq!(frames(&harness, [0, 1]), shown, "the shown windows stay");
        if hidden {
            within(&harness, HERE, [3]);
        }
    }
}

/// An app that hangs for the whole time keeps neither the engine nor the hidden
/// windows of other apps.
#[test]
fn a_hung_app_does_not_hold_up_a_request_to_yield() {
    const OTHER_APP: Pid = 2;
    let mut harness =
        TestHarness::new()
            .with_windows(1)
            .with_app(OTHER_APP, "other", "OtherApp", |_| {});
    for pid in [TEST_PROCESS_ID, OTHER_APP] {
        harness.mock_state.queue_writes(pid);
    }
    let frame = IRect::new(0, 20, TEST_WINDOW_WIDTH, 768);
    let window = harness
        .mock_state
        .spawn_window(OTHER_APP, TEST_WORKSPACE_ID, 5, frame);
    harness
        .world()
        .trigger(crate::ecs::SpawnWindowTrigger(vec![window]));
    harness.settle();
    run(&mut harness, "virtualadd");
    harness.advance(Duration::from_secs(3));
    for frame in frames(&harness, [0, 5]) {
        assert!(HERE.intersect(frame).width() <= 10, "test setup: {frame:?}");
    }

    harness.mock_state.hold_writes(TEST_PROCESS_ID);
    let asked = Instant::now();
    yield_now(&mut harness);
    let took = asked.elapsed();
    within(&harness, HERE, [5]);
    harness.mock_state.release_writes(TEST_PROCESS_ID);
    assert!(took < Duration::from_secs(3), "{took:?}");
}

/// An engine that ends before it can bring a window back, because the app hangs
/// or the engine has only just started, leaves it in the corner. The next
/// engine has it on the desktop in view.
#[test]
fn the_next_start_brings_back_what_is_still_in_the_corner() {
    let mut harness = TestHarness::new().with_windows(3);
    harness.settle();
    run(&mut harness, "virtualadd");
    harness.advance(Duration::from_secs(3));
    for frame in frames(&harness, 0..3) {
        assert!(HERE.intersect(frame).width() <= 10, "test setup: {frame:?}");
    }

    harness.restart_engine(&[TEST_PROCESS_ID], Config::default(), None);
    harness.advance(Duration::from_secs(3));
    let rows = desktops(&mut harness);
    assert!(rows.len() == 1 && rows[0].1, "{rows:?}");
    for id in 0..3 {
        focus_window(&mut harness, id);
        harness.advance(Duration::from_secs(1));
        within(&harness, HERE, [id]);
    }
}

/// The same when its desktop is empty now, or shows again when the engine
/// stops.
#[test]
fn an_exit_brings_the_minimized_windows_of_any_desktop_back() {
    for shown_again in [false, true] {
        let mut harness = TestHarness::new().with_windows(2);
        harness.settle();
        harness.mock_state.lag_like_macos(TEST_PROCESS_ID);
        run(&mut harness, "virtualadd");
        run(&mut harness, "virtual first");
        focus_window(&mut harness, 0);
        run(&mut harness, "virtualmovenum 2");
        for id in [1, 0] {
            harness.mock_state.os_minimize_window(id, true);
        }
        harness.advance(Duration::from_secs(1));
        if shown_again {
            run(&mut harness, "virtual first");
        }
        exit(&mut harness, AppExit::Success);
        harness.mock_state.os_minimize_window(1, false);
        within(&harness, HERE, [1]);
    }
}
