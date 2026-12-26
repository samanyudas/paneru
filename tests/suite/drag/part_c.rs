use super::*;
use crate::config::{Config, MainOptions};
use crate::events::DestroySource;
use bevy::ecs::system::RunSystemOnce;

#[test]
fn background_window_destruction_before_termination_keeps_survivor_focus() {
    let config: Config = (
        MainOptions {
            focus_follows_mouse: Some(false),
            ..MainOptions::default()
        },
        vec![],
    )
        .into();
    let mut harness = TestHarness::new()
        .with_config(config)
        .with_app(2, "close.b", "Close-B", |_| {})
        .with_app(3, "close.c", "Close-C", |_| {})
        .with_app(4, "close.d", "Close-D", |_| {});
    let state = harness.mock_state.clone();
    let windows = (0..4)
        .map(|id| {
            state.spawn_window(
                id + 1,
                TEST_WORKSPACE_ID,
                id,
                IRect::new(id * 400, 24, id * 400 + 400, 764),
            )
        })
        .collect();
    harness.existed_at_launch(0..4);
    harness.world().trigger(SpawnWindowTrigger(windows));
    state.focus_window(3);
    harness.run(vec![
        Event::MenuOpened { window_id: 3 },
        Event::Command {
            command: Command::Window(Operation::Focus(Direction::Last)),
        },
    ]);
    crate::assert_focused!(harness.world(), 3);
    assert_eq!(state.window_order(&[0, 1, 2, 3]).last(), Some(&3));
    let center = TEST_DISPLAY_WIDTH / 2;
    let nearest =
        (1..4).min_by_key(|id| (state.create_window(*id).frame().center().x - center).abs());
    assert_eq!(nearest, Some(2), "C must be the old handoff recipient");
    let initial_size = state.create_window(3).frame().size();
    let removed = find_window_entity(0, harness.world());

    state.os_vanish_window(0);
    for event in [
        Event::WindowDestroyed {
            window_id: 0,
            source: DestroySource::SpaceNotification,
        },
        Event::ApplicationTerminated {
            psn: crate::platform::ProcessSerialNumber { high: 0, low: 1 },
        },
    ] {
        harness.run(vec![event]);
        let world = harness.world();
        let focused = world
            .query_filtered::<&crate::manager::Window, With<crate::ecs::FocusedMarker>>()
            .single(world)
            .ok()
            .map(|window| window.id());
        assert_eq!(
            (focused, state.window_order(&[1, 2, 3]).last().copied()),
            (Some(3), Some(3)),
            "background destruction must retain D's ECS and native mock focus"
        );
        assert!(
            world
                .query::<&Window>()
                .iter(world)
                .all(|window| window.id() != 0)
        );
        assert!(
            world
                .query::<&LayoutStrip>()
                .iter(world)
                .all(|strip| { !strip.all_windows().contains(&removed) })
        );
        let frame = state.create_window(3).frame();
        assert_eq!(frame.size(), initial_size);
        assert!(
            frame.min.x >= 0 && frame.max.x <= TEST_DISPLAY_WIDTH,
            "D's native frame must stay inside the viewport: {frame:?}"
        );
    }
}

#[test]
fn window_destruction_hands_off_focused_close_and_recovers_missing_focus() {
    for clear_focus in [false, true] {
        let mut harness = TestHarness::new().with_windows(3).with_focused_window(1);
        harness.run(vec![
            Event::MenuOpened { window_id: 1 },
            Event::Command {
                command: Command::Window(Operation::Focus(Direction::East)),
            },
        ]);
        crate::assert_focused!(harness.world(), 1);
        if clear_focus {
            let entity = find_window_entity(1, harness.world());
            harness
                .world()
                .entity_mut(entity)
                .remove::<crate::ecs::FocusedMarker>();
        }
        harness.mock_state.os_vanish_window(1);
        harness.run(vec![Event::WindowDestroyed {
            window_id: 1,
            source: DestroySource::SpaceNotification,
        }]);
        let world = harness.world();
        assert!(
            world
                .query::<&Window>()
                .iter(world)
                .all(|window| window.id() != 1)
        );
        crate::assert_focused!(world, 0);
        assert_eq!(
            harness.mock_state.focused_window_id(TEST_PROCESS_ID),
            Some(0)
        );
    }
}

#[test]
fn ending_a_press_replays_layout_changes_for_every_native_tab() {
    let mut control = three_columns();
    add_native_tab(&mut control, 1, 3);
    control.mock_state.os_close_window(0);
    control.advance(SETTLE);
    let expected = frame(control.world(), 3);

    let mut failures = Vec::new();
    for ending in [
        "mouse-up",
        "watchdog",
        "mouse-move",
        "resize",
        "confirmation",
    ] {
        let mut harness = three_columns();
        add_native_tab(&mut harness, 1, 3);
        let start = frame(harness.world(), 3);
        let point = grab(start);
        press_at(&mut harness, point);
        harness.advance(FRAME);
        assert!(is_pressed(&drag_state(harness.world())));
        harness.mock_state.os_close_window(0);
        harness.advance(SETTLE);
        assert_ne!(start, expected, "closing the neighbor reflows the strip");
        assert_eq!(
            frame(harness.world(), 3),
            start,
            "the press holds the window"
        );

        match ending {
            "watchdog" => harness.mock_state.set_left_button_down(false),
            "mouse-move" => {
                harness.mock_state.set_left_button_down(false);
                harness.world().write_message(Event::MouseMoved {
                    point: cg(point),
                    delta_y: 0,
                    timestamp: std::time::Instant::now(),
                    modifiers: Modifiers::empty(),
                });
            }
            // The resize ends the press, which keeps the window while the
            // button stays down, and lets it go at the release.
            "resize" => {
                harness
                    .world()
                    .write_message(Event::WindowResized { window_id: 3 });
                harness.advance(FRAME);
                assert_eq!(frame(harness.world(), 3), start, "held until release");
                release(&mut harness, point);
            }
            "confirmation" => {
                let moved = point + IVec2::new(20, 0);
                harness.world().write_message(mouse_dragged(moved));
                harness.advance(FRAME);
                release(&mut harness, moved);
                assert!(matches!(
                    drag_state(harness.world()),
                    DragState::Released { .. }
                ));
            }
            _ => release(&mut harness, point),
        }
        harness.advance(SETTLE);

        assert_eq!(drag_state(harness.world()), DragState::Idle);
        for id in [1, 3] {
            let actual = frame(harness.world(), id);
            if actual != expected {
                failures.push((ending, id, actual));
            }
        }
    }
    assert!(
        failures.is_empty(),
        "expected {expected:?}, got {failures:?}"
    );
}

fn ext_bounds(height: i32) -> IRect {
    IRect::new(
        TEST_DISPLAY_WIDTH,
        0,
        TEST_DISPLAY_WIDTH + EXT_DISPLAY_WIDTH,
        height,
    )
}

fn two_displays(config: &str, ext_height: i32) -> TestHarness {
    let config = crate::config::Config::try_from(config).expect("config parses");
    let ext = ext_bounds(ext_height);
    let mut harness = TestHarness::new()
        .with_config(config)
        .with_display(EXT_DISPLAY_ID, ext, vec![EXT_WORKSPACE_ID])
        .with_windows(3)
        .with_workspace_window(100, EXT_WORKSPACE_ID, |window| {
            window.frame = IRect::new(ext.min.x + 100, 20, ext.min.x + 900, ext.max.y);
        });
    harness.settle();
    harness.advance(SETTLE);
    harness
}

fn layout_on(world: &mut World, workspace: crate::platform::WorkspaceId) -> Vec<Vec<WinID>> {
    let ids = world
        .query::<(Entity, &Window)>()
        .iter(world)
        .map(|(entity, window)| (entity, window.id()))
        .collect::<std::collections::HashMap<_, _>>();
    world
        .query_filtered::<&LayoutStrip, With<crate::ecs::SelectedVirtualMarker>>()
        .iter(world)
        .find(|strip| strip.id() == workspace)
        .expect("a strip for the workspace")
        .columns()
        .map(|column| column.window_iter().map(|entity| ids[&entity]).collect())
        .collect()
}

/// macOS moves window `id` into the external display's space. The window
/// lands on that display, unless a drag already put it there.
fn macos_moves_to_ext(harness: &mut TestHarness, id: WinID) {
    harness.mock_state.update_window(id, |window| {
        window.workspace_id = EXT_WORKSPACE_ID;
        let shift = TEST_DISPLAY_WIDTH + 100 - window.frame.min.x;
        if window.frame.center().x < TEST_DISPLAY_WIDTH {
            window.frame.min.x += shift;
            window.frame.max.x += shift;
        }
    });
    harness.mock_state.os_activate_display(EXT_DISPLAY_ID);
}

fn title_drag_to_ext(harness: &mut TestHarness, id: WinID, to: Origin) -> IRect {
    let start = press_and_drag(harness, id, to);
    release(harness, to);
    macos_moves_to_ext(harness, id);
    harness.advance(SETTLE);
    start
}

#[test]
fn a_window_dropped_on_another_display_joins_a_column_there() {
    let mut harness = two_displays("", EXT_DISPLAY_HEIGHT);
    assert_eq!(
        layout_on(harness.world(), EXT_WORKSPACE_ID),
        vec![vec![100]]
    );

    let below_the_middle = middle_of(harness.world(), 100, 900);
    title_drag_to_ext(&mut harness, 2, below_the_middle);

    assert_eq!(
        layout_on(harness.world(), EXT_WORKSPACE_ID),
        vec![vec![100, 2]]
    );
    assert_eq!(
        layout_on(harness.world(), TEST_WORKSPACE_ID),
        vec![vec![0], vec![1]]
    );
    assert_one_column(harness.world(), &[100, 2]);
    assert!(ext_bounds(EXT_DISPLAY_HEIGHT).contains(frame(harness.world(), 2).center()));
    crate::assert_focused!(harness.world(), 2);
}

/// A snapping app's third right after a drop on another display returns
/// the window to the place the same drop gives it without the third, as on
/// the same display. macOS can report the move to the other display before
/// the release, between the release and the third, or after the third.
#[test]
fn a_snapping_apps_third_after_a_drop_on_another_display_returns_to_the_drops_place() {
    #[derive(Clone, Copy, Debug)]
    enum Report {
        DuringTheDrag,
        BeforeTheThird,
        AfterTheThird,
        RebuiltDuringTheDrag,
        RebuiltBeforeTheThird,
        RebuiltAfterTheThird,
    }
    // macOS moves the window, and the app rebuilds its AX element, as T3
    // Code does when a window changes Space.
    let rebuild = |harness: &mut TestHarness| {
        harness.mock_state.update_window(2, |window| {
            let shift = TEST_DISPLAY_WIDTH + 100 - window.frame.min.x;
            if window.frame.center().x < TEST_DISPLAY_WIDTH {
                window.frame.min.x += shift;
                window.frame.max.x += shift;
            }
        });
        harness.mock_state.os_transfer_window(2, EXT_WORKSPACE_ID);
        harness.mock_state.os_activate_display(EXT_DISPLAY_ID);
    };
    let ext = ext_bounds(EXT_DISPLAY_HEIGHT);
    let third = IRect::new(
        ext.min.x + EXT_DISPLAY_WIDTH * 2 / 3,
        ext.min.y + TEST_MENUBAR_HEIGHT,
        ext.max.x,
        ext.max.y,
    );
    let drop = |report: Report, snap: bool| {
        let mut harness = two_displays("", EXT_DISPLAY_HEIGHT);
        let below_the_middle = middle_of(harness.world(), 100, 900);
        press_and_drag(&mut harness, 2, below_the_middle);
        match report {
            Report::DuringTheDrag => macos_moves_to_ext(&mut harness, 2),
            Report::RebuiltDuringTheDrag => rebuild(&mut harness),
            _ => {}
        }
        if matches!(report, Report::DuringTheDrag | Report::RebuiltDuringTheDrag) {
            harness.advance(FRAME);
        }
        release(&mut harness, below_the_middle);
        match report {
            Report::BeforeTheThird => macos_moves_to_ext(&mut harness, 2),
            Report::RebuiltBeforeTheThird => rebuild(&mut harness),
            _ => {}
        }
        if matches!(
            report,
            Report::BeforeTheThird | Report::RebuiltBeforeTheThird
        ) {
            harness.advance(FRAME);
        }
        if snap {
            macos_tile(&mut harness, 2, third);
        }
        match report {
            Report::AfterTheThird => macos_moves_to_ext(&mut harness, 2),
            Report::RebuiltAfterTheThird => rebuild(&mut harness),
            _ => {}
        }
        harness.advance(SETTLE);
        (
            frame(harness.world(), 2),
            layout_on(harness.world(), EXT_WORKSPACE_ID),
        )
    };
    let mut failures = Vec::new();
    for report in [
        Report::DuringTheDrag,
        Report::BeforeTheThird,
        Report::AfterTheThird,
        Report::RebuiltDuringTheDrag,
        Report::RebuiltBeforeTheThird,
        Report::RebuiltAfterTheThird,
    ] {
        let expected = drop(report, false);
        assert_eq!(expected.1, vec![vec![100, 2]], "{report:?}");
        let actual = drop(report, true);
        if actual != expected {
            failures.push((report, expected, actual));
        }
    }
    assert!(failures.is_empty(), "{failures:?}");
}

/// macOS can move a window into another display's Space while it is dragged,
/// and its app can keep putting it back on that display after each of the
/// engine's writes for over a second, as T3 Code did in miri#390, with or
/// without a snapping app's quarter right after the release. A drop in its
/// own column still keeps the window in the strip of the display the pointer
/// was released on, at its place there.
#[test]
fn a_window_macos_keeps_moving_to_another_display_after_a_drop_home_stays_in_its_strip() {
    let quarter = IRect::new(TEST_DISPLAY_WIDTH / 2, 394, TEST_DISPLAY_WIDTH, 768);
    let ext = ext_bounds(EXT_DISPLAY_HEIGHT);
    for snap in [false, true] {
        let mut harness = two_displays("", EXT_DISPLAY_HEIGHT);
        harness.mock_state.set_spaces_follow_frames(true);
        let home = middle_of(harness.world(), 2, 600);
        press_and_drag(&mut harness, 2, home);
        macos_moves_to_ext(&mut harness, 2);
        harness.advance(FRAME);
        release(&mut harness, home);
        if snap {
            macos_tile(&mut harness, 2, quarter);
        }

        let mut bounces = 0;
        for _ in 0..65 {
            let now = harness.mock_state.create_window(2).frame();
            if !ext.contains(now.center()) {
                harness
                    .mock_state
                    .update_window(2, |window| window.workspace_id = EXT_WORKSPACE_ID);
                harness
                    .mock_state
                    .os_move_window(2, Origin::new(ext.min.x + 100, now.min.y));
                bounces += 1;
            }
            harness.advance(FRAME);
        }
        harness.advance(SETTLE);

        assert_eq!(
            layout_on(harness.world(), TEST_WORKSPACE_ID),
            vec![vec![0], vec![1], vec![2]],
            "snap={snap}"
        );
        assert_eq!(
            layout_on(harness.world(), EXT_WORKSPACE_ID),
            vec![vec![100]],
            "snap={snap}"
        );
        let entity = find_window_entity(2, harness.world());
        let placed = harness
            .world()
            .get::<crate::ecs::PresentedOrigin>(entity)
            .expect("a placed window")
            .0;
        let now = harness.mock_state.create_window(2).frame();
        assert_eq!(now.min, placed, "snap={snap}");
        assert!(now.center().x < TEST_DISPLAY_WIDTH, "snap={snap} {now:?}");
        assert!(
            bounces > 10,
            "snap={snap}: the app moved the window back {bounces} times"
        );
    }
}

/// macOS moves window `id` back onto the external display and into its
/// Space, as T3 Code did after the engine's writes in miri#390.
fn app_moves_back_to_ext(harness: &mut TestHarness, id: WinID) {
    let ext = ext_bounds(EXT_DISPLAY_HEIGHT);
    let now = harness.mock_state.create_window(id).frame();
    harness
        .mock_state
        .update_window(id, |window| window.workspace_id = EXT_WORKSPACE_ID);
    harness
        .mock_state
        .os_move_window(id, Origin::new(ext.min.x + 100, now.min.y));
}

/// A drop in its own column of a window macOS carried to another display,
/// with a slow slide back. The app moves the window back once, a moment
/// after the slide lands, and the window still goes home.
#[test]
fn a_carried_window_moved_back_after_a_slow_slide_home_stays_in_its_strip() {
    let mut harness = two_displays("[options]\nanimation_speed = 5\n", EXT_DISPLAY_HEIGHT);
    harness.mock_state.set_spaces_follow_frames(true);
    let home = middle_of(harness.world(), 2, 600);
    press_and_drag(&mut harness, 2, home);
    macos_moves_to_ext(&mut harness, 2);
    harness.advance(FRAME);
    release(&mut harness, home);
    let entity = find_window_entity(2, harness.world());
    let mut slid = Duration::ZERO;
    while harness
        .world()
        .get::<crate::ecs::RepositionMarker>(entity)
        .is_some()
        && slid < Duration::from_secs(5)
    {
        harness.advance(FRAME);
        slid += FRAME;
    }
    assert!(slid > ms(500), "the slide took {slid:?}");
    harness.advance(ms(240));
    app_moves_back_to_ext(&mut harness, 2);
    harness.advance(SETTLE);

    assert_eq!(
        layout_on(harness.world(), TEST_WORKSPACE_ID),
        vec![vec![0], vec![1], vec![2]]
    );
    assert_eq!(
        layout_on(harness.world(), EXT_WORKSPACE_ID),
        vec![vec![100]]
    );
}

/// A drop in its own column of a window macOS carried to another display.
/// While the engine runs no frame, its app moves the window back to that
/// display and the engine's write puts it home again, so no pass sees it
/// away. Only the move notifications tell. The app moves it back once more
/// after the quiet time counted from before those moves, and the window still
/// goes home, as T3 Code needed in miri#390 when the engine was busy for
/// 350 ms at a time.
#[test]
fn a_carried_window_moved_away_and_back_between_frames_stays_in_its_strip() {
    let mut harness = two_displays("", EXT_DISPLAY_HEIGHT);
    harness.mock_state.set_spaces_follow_frames(true);
    let home = middle_of(harness.world(), 2, 600);
    press_and_drag(&mut harness, 2, home);
    macos_moves_to_ext(&mut harness, 2);
    harness.advance(FRAME);
    release(&mut harness, home);
    let entity = find_window_entity(2, harness.world());
    let mut slid = Duration::ZERO;
    while harness
        .world()
        .get::<crate::ecs::RepositionMarker>(entity)
        .is_some()
        && slid < Duration::from_secs(5)
    {
        harness.advance(FRAME);
        slid += FRAME;
    }
    harness.advance(ms(350));

    let placed = harness.mock_state.create_window(2).frame().min;
    app_moves_back_to_ext(&mut harness, 2);
    harness
        .mock_state
        .update_window(2, |window| window.workspace_id = TEST_WORKSPACE_ID);
    harness.mock_state.os_move_window(2, placed);
    harness.advance(ms(250));
    app_moves_back_to_ext(&mut harness, 2);
    harness.advance(SETTLE);

    assert_eq!(
        layout_on(harness.world(), TEST_WORKSPACE_ID),
        vec![vec![0], vec![1], vec![2]]
    );
    assert_eq!(
        layout_on(harness.world(), EXT_WORKSPACE_ID),
        vec![vec![100]]
    );
    let now = harness.mock_state.create_window(2).frame();
    assert_eq!(now.min, placed, "{now:?}");
}

/// A drop in its own column of a window macOS carried to another display.
/// A busy app moves the window back to that display and tells the engine
/// only after the drop's quiet time ran out, so neither a pass nor a move
/// notification sees it away before then. The window still goes home, as T3
/// Code needed in miri#390 at a load average of 12.
#[test]
fn a_carried_window_moved_away_without_a_notification_stays_in_its_strip() {
    // Queued writes keep the frame the engine last wrote or read, as the real
    // window does, so a move nobody reports stays unseen.
    let config = crate::config::Config::try_from("").expect("config parses");
    let ext = ext_bounds(EXT_DISPLAY_HEIGHT);
    let harness = TestHarness::new();
    harness.mock_state.queue_writes(TEST_PROCESS_ID);
    let mut harness = harness
        .with_config(config)
        .with_display(EXT_DISPLAY_ID, ext, vec![EXT_WORKSPACE_ID])
        .with_windows(3)
        .with_workspace_window(100, EXT_WORKSPACE_ID, |window| {
            window.frame = IRect::new(ext.min.x + 100, 20, ext.min.x + 900, ext.max.y);
        });
    harness.settle();
    let settle = |harness: &mut TestHarness, duration: Duration| {
        let mut left = duration;
        while left > Duration::ZERO {
            harness.advance(FRAME);
            harness.mock_state.flush_writes(Duration::from_millis(100));
            left = left.saturating_sub(FRAME);
        }
    };
    settle(&mut harness, SETTLE);
    harness.mock_state.set_spaces_follow_frames(true);
    let home = middle_of(harness.world(), 2, 600);
    press_and_drag(&mut harness, 2, home);
    macos_moves_to_ext(&mut harness, 2);
    settle(&mut harness, FRAME);
    release(&mut harness, home);
    settle(&mut harness, ms(300));

    let placed = harness.mock_state.create_window(2).frame().min;
    harness.mock_state.update_window(2, |window| {
        let size = window.frame.size();
        window.frame.min = Origin::new(ext.min.x + 100, window.frame.min.y);
        window.frame.max = window.frame.min + size;
        window.workspace_id = EXT_WORKSPACE_ID;
    });
    settle(&mut harness, ms(1500));
    harness
        .app
        .world_mut()
        .write_message(Event::WindowMoved { window_id: 2 });
    settle(&mut harness, SETTLE);

    assert_eq!(
        layout_on(harness.world(), TEST_WORKSPACE_ID),
        vec![vec![0], vec![1], vec![2]]
    );
    assert_eq!(
        layout_on(harness.world(), EXT_WORKSPACE_ID),
        vec![vec![100]]
    );
    let now = harness.mock_state.create_window(2).frame();
    assert_eq!(now.min, placed, "{now:?}");
}

/// A drop in its own column of a window macOS carried to another display. A
/// busy app first moves the window back to that display 0.8 s after it
/// reached its place, as T3 Code did at a load average of 6 to 8 in miri#390.
/// The window still goes home.
#[test]
fn a_carried_window_its_app_moves_back_late_stays_in_its_strip() {
    let mut harness = two_displays("", EXT_DISPLAY_HEIGHT);
    harness.mock_state.set_spaces_follow_frames(true);
    let home = middle_of(harness.world(), 2, 600);
    press_and_drag(&mut harness, 2, home);
    macos_moves_to_ext(&mut harness, 2);
    harness.advance(FRAME);
    release(&mut harness, home);
    let entity = find_window_entity(2, harness.world());
    let mut slid = Duration::ZERO;
    while harness
        .world()
        .get::<crate::ecs::RepositionMarker>(entity)
        .is_some()
        && slid < Duration::from_secs(5)
    {
        harness.advance(FRAME);
        slid += FRAME;
    }
    let placed = harness.mock_state.create_window(2).frame().min;
    harness.advance(ms(800));
    app_moves_back_to_ext(&mut harness, 2);
    harness.advance(SETTLE);

    assert_eq!(
        layout_on(harness.world(), TEST_WORKSPACE_ID),
        vec![vec![0], vec![1], vec![2]]
    );
    assert_eq!(
        layout_on(harness.world(), EXT_WORKSPACE_ID),
        vec![vec![100]]
    );
    let now = harness.mock_state.create_window(2).frame();
    assert_eq!(now.min, placed, "{now:?}");
}

/// A person who grabs a carried window again while its drop still holds it
/// drags it where the pointer goes.
#[test]
fn a_carried_window_grabbed_again_follows_the_new_drag() {
    let mut harness = two_displays("", EXT_DISPLAY_HEIGHT);
    harness.mock_state.set_spaces_follow_frames(true);
    let home = middle_of(harness.world(), 2, 600);
    press_and_drag(&mut harness, 2, home);
    macos_moves_to_ext(&mut harness, 2);
    harness.advance(FRAME);
    release(&mut harness, home);
    harness.advance(ms(100));

    let start = harness.mock_state.create_window(2).frame();
    let to = grab(start) + IVec2::new(-200, 300);
    press_and_drag(&mut harness, 2, to);
    harness.advance(ms(200));

    let held = harness.mock_state.create_window(2).frame();
    assert_eq!(held.min, start.min + IVec2::new(-200, 300), "{held:?}");
    release(&mut harness, to);
}

#[test]
fn a_window_dropped_above_a_column_on_another_display_becomes_its_top_window() {
    let mut harness = two_displays("", EXT_DISPLAY_HEIGHT);

    let above_the_middle = middle_of(harness.world(), 100, 100);
    title_drag_to_ext(&mut harness, 2, above_the_middle);

    assert_eq!(
        layout_on(harness.world(), EXT_WORKSPACE_ID),
        vec![vec![2, 100]]
    );
    assert_one_column(harness.world(), &[2, 100]);
}

#[test]
fn a_new_column_on_another_display_keeps_its_width_relative_to_the_display() {
    let mut harness = two_displays("", EXT_DISPLAY_HEIGHT);
    let start = frame(harness.world(), 2);
    let target = frame(harness.world(), 100);

    let outer_quarter = Origin::new(target.max.x - 20, 600);
    title_drag_to_ext(&mut harness, 2, outer_quarter);

    assert_eq!(
        layout_on(harness.world(), EXT_WORKSPACE_ID),
        vec![vec![100], vec![2]]
    );
    let moved = frame(harness.world(), 2);
    let ratio = f64::from(start.width()) / f64::from(TEST_DISPLAY_WIDTH);
    let expected = crate::util::round_px(ratio * f64::from(EXT_DISPLAY_WIDTH));
    assert_eq!(moved.width(), expected, "{moved:?}");
    assert_eq!(moved.min.x, frame(harness.world(), 100).max.x, "{moved:?}");
    crate::assert_focused!(harness.world(), 2);
}

#[test]
fn a_drop_in_empty_space_on_another_display_opens_a_column_at_the_nearest_end() {
    let mut harness = two_displays("", EXT_DISPLAY_HEIGHT);
    let target = frame(harness.world(), 100);
    let empty_space = Origin::new(TEST_DISPLAY_WIDTH + EXT_DISPLAY_WIDTH - 30, 600);
    assert!(empty_space.x > target.max.x, "{target:?}");
    title_drag_to_ext(&mut harness, 2, empty_space);

    assert_eq!(
        layout_on(harness.world(), EXT_WORKSPACE_ID),
        vec![vec![100], vec![2]]
    );
}

#[test]
fn a_drop_on_another_display_lands_under_the_pointer_wherever_it_was_grabbed() {
    for right in [false, true] {
        for into_column in [false, true] {
            let mut harness = two_displays("", EXT_DISPLAY_HEIGHT);
            let target = frame(harness.world(), 100);
            let (to, expected) = if into_column {
                (middle_of(harness.world(), 100, 900), vec![vec![100, 2]])
            } else {
                (
                    Origin::new(target.min.x + 20, 600),
                    vec![vec![2], vec![100]],
                )
            };
            let press = grab_end(frame(harness.world(), 2), right);
            drag_from(&mut harness, 2, press, to);
            release(&mut harness, to);
            macos_moves_to_ext(&mut harness, 2);
            harness.advance(SETTLE);

            assert_eq!(
                layout_on(harness.world(), EXT_WORKSPACE_ID),
                expected,
                "right={right} into_column={into_column}"
            );
        }
    }
}

#[test]
fn a_full_stack_on_another_display_refuses_the_drop_and_the_window_returns() {
    let mut harness = two_displays("[options]\nstack_limit = 1\n", EXT_DISPLAY_HEIGHT);

    let into_the_column = middle_of(harness.world(), 100, 900);
    let start = press_and_drag(&mut harness, 2, into_the_column);
    assert!(matches!(
        drag_state(harness.world()),
        DragState::Dragging(Drag {
            target: DropTarget::Refused {
                reason: Refusal::StackFull,
                display: EXT_DISPLAY_ID,
            },
            ..
        })
    ));
    assert!(matches!(
        feedback(harness.world()),
        Some(OverlayShape::Refusal(_))
    ));
    release(&mut harness, into_the_column);
    harness.advance(SETTLE);

    assert_eq!(
        layout_on(harness.world(), EXT_WORKSPACE_ID),
        vec![vec![100]]
    );
    assert_eq!(
        layout_on(harness.world(), TEST_WORKSPACE_ID),
        vec![vec![0], vec![1], vec![2]]
    );
    assert_back_right_of(harness.world(), 1, 2, start);
}

#[test]
fn a_smaller_display_refuses_a_stack_it_cannot_fit_under_fit_display() {
    let mut harness = two_displays("[options]\nstack_limit = \"fit\"\n", 300);

    let into_the_column = middle_of(harness.world(), 100, 200);
    let start = title_drag(&mut harness, 2, into_the_column);

    assert_eq!(
        layout_on(harness.world(), EXT_WORKSPACE_ID),
        vec![vec![100]]
    );
    assert_eq!(
        layout_on(harness.world(), TEST_WORKSPACE_ID),
        vec![vec![0], vec![1], vec![2]]
    );
    assert_back_right_of(harness.world(), 1, 2, start);

    let into_a_main_column = middle_of(harness.world(), 0, 600);
    title_drag(&mut harness, 2, into_a_main_column);
    assert_eq!(
        layout_on(harness.world(), TEST_WORKSPACE_ID),
        vec![vec![0, 2], vec![1]]
    );
}

#[test]
fn a_drop_on_another_display_survives_the_app_rebuilding_its_window_element() {
    let mut harness = two_displays("", EXT_DISPLAY_HEIGHT);

    let below_the_middle = middle_of(harness.world(), 100, 900);
    press_and_drag(&mut harness, 2, below_the_middle);
    release(&mut harness, below_the_middle);
    harness.mock_state.os_transfer_window(2, EXT_WORKSPACE_ID);
    harness.mock_state.os_activate_display(EXT_DISPLAY_ID);
    harness.advance(SETTLE);

    assert_eq!(
        layout_on(harness.world(), EXT_WORKSPACE_ID),
        vec![vec![100, 2]]
    );
    assert_eq!(
        layout_on(harness.world(), TEST_WORKSPACE_ID),
        vec![vec![0], vec![1]]
    );
}

#[test]
fn a_floating_window_dragged_to_another_display_joins_no_layout() {
    let mut harness = two_displays("", EXT_DISPLAY_HEIGHT);
    harness.run(vec![
        command(Operation::Focus(Direction::Last)),
        command(Operation::Manage),
    ]);
    harness.advance(SETTLE);
    assert_eq!(
        layout_on(harness.world(), TEST_WORKSPACE_ID),
        vec![vec![0], vec![1]]
    );

    let into_the_column = middle_of(harness.world(), 100, 900);
    press_and_drag(&mut harness, 2, into_the_column);
    assert_eq!(drag_state(harness.world()), DragState::Idle);
    assert_eq!(feedback(harness.world()), None);
    release(&mut harness, into_the_column);
    macos_moves_to_ext(&mut harness, 2);
    harness.advance(SETTLE);

    assert_eq!(
        layout_on(harness.world(), EXT_WORKSPACE_ID),
        vec![vec![100]]
    );
    assert_eq!(
        layout_on(harness.world(), TEST_WORKSPACE_ID),
        vec![vec![0], vec![1]]
    );
}

fn strip_x(world: &mut World, workspace: crate::platform::WorkspaceId) -> i32 {
    world.query_filtered::<(&LayoutStrip, &crate::ecs::Position), With<crate::ecs::SelectedVirtualMarker>>()
        .iter(world).find(|(strip, _)| strip.id() == workspace).expect("shown strip").1.0.x
}

#[test]
fn an_outer_edge_scrolls_after_half_a_second_and_repeats_every_350ms() {
    let mut harness = TestHarness::new().with_windows(6);
    harness.settle();
    harness.advance(SETTLE);
    harness.run(vec![command(Operation::Focus(Direction::Last))]);
    harness.advance(SETTLE);
    let edge = Origin::new(2, 500);
    press_and_drag(&mut harness, 5, edge);
    let dragged = frame(harness.world(), 5);
    let before = strip_x(harness.world(), TEST_WORKSPACE_ID);
    harness.advance(ms(440));
    assert_eq!(strip_x(harness.world(), TEST_WORKSPACE_ID), before);
    harness.advance(ms(80));
    let first = strip_x(harness.world(), TEST_WORKSPACE_ID);
    assert_eq!(
        frame(harness.world(), 5),
        dragged,
        "scrolling must leave the grabbed window under the pointer"
    );
    assert!(
        first > before,
        "{first} must expose a column left of {before}"
    );
    harness.advance(ms(280));
    assert_eq!(strip_x(harness.world(), TEST_WORKSPACE_ID), first);
    harness.advance(ms(80));
    assert!(strip_x(harness.world(), TEST_WORKSPACE_ID) > first);
    release(&mut harness, edge);
    harness.advance(SETTLE);
    let dropped = strip_x(harness.world(), TEST_WORKSPACE_ID);
    harness.advance(ms(1000));
    assert_eq!(strip_x(harness.world(), TEST_WORKSPACE_ID), dropped);
}

#[test]
fn leaving_an_edge_cancels_the_hold_and_reentering_waits_again() {
    let mut harness = TestHarness::new().with_windows(6);
    harness.settle();
    harness.advance(SETTLE);
    harness.run(vec![command(Operation::Focus(Direction::Last))]);
    harness.advance(SETTLE);
    let edge = Origin::new(2, 500);
    press_and_drag(&mut harness, 5, edge);
    let before = strip_x(harness.world(), TEST_WORKSPACE_ID);
    harness.advance(ms(300));
    harness
        .world()
        .write_message(mouse_dragged(Origin::new(300, 500)));
    harness.advance(ms(400));
    assert_eq!(strip_x(harness.world(), TEST_WORKSPACE_ID), before);
    harness.world().write_message(mouse_dragged(edge));
    harness.advance(ms(400));
    assert_eq!(strip_x(harness.world(), TEST_WORKSPACE_ID), before);
    harness.advance(ms(120));
    assert!(strip_x(harness.world(), TEST_WORKSPACE_ID) > before);
}

#[test]
fn an_edge_with_a_neighboring_display_does_not_scroll() {
    let mut harness = overflowing_right_with_display(ext_bounds(EXT_DISPLAY_HEIGHT));
    assert!(!edge_hold_scrolls(
        &mut harness,
        0,
        Origin::new(TEST_DISPLAY_WIDTH - 2, 500)
    ));
}

#[test]
fn an_edge_scroll_retargets_the_feedback_and_the_drop() {
    let mut harness = TestHarness::new().with_windows(6);
    harness.settle();
    harness.advance(SETTLE);
    harness.run(vec![command(Operation::Focus(Direction::Last))]);
    harness.advance(SETTLE);
    let edge = Origin::new(2, 500);
    press_and_drag(&mut harness, 5, edge);
    let initial = drag_state(harness.world());
    harness.advance(ms(540));
    let DragState::Dragging(after) = drag_state(harness.world()) else {
        panic!("drag continues");
    };
    assert_ne!(initial, DragState::Dragging(after.clone()));
    assert_ne!(feedback(harness.world()), None);
    let snapshot_target = after.target;
    release(&mut harness, edge);
    harness.advance(SETTLE);
    let DropTarget::NewColumn { index, .. } = snapshot_target else {
        panic!("edge opens a column");
    };
    let result = layout(harness.world());
    assert_eq!(result[index], vec![5], "{result:?}");
}

#[test]
fn macos_tile_rectangles_include_halves_quarters_and_fill_with_rounding() {
    use crate::ecs::drag::is_macos_tile;
    let visible = IRect::new(100, 40, 1300, 840);
    for tile in [
        visible,
        IRect::new(100, 40, 700, 840),
        IRect::new(700, 40, 1300, 840),
        IRect::new(100, 40, 1300, 440),
        IRect::new(100, 440, 1300, 840),
        IRect::new(100, 40, 700, 440),
        IRect::new(700, 40, 1300, 440),
        IRect::new(100, 440, 700, 840),
        IRect::new(700, 440, 1300, 840),
    ] {
        assert!(is_macos_tile(tile, visible), "{tile:?}");
        let rounded = IRect::from_corners(tile.min + IVec2::ONE, tile.max - IVec2::ONE);
        assert!(is_macos_tile(rounded, visible), "{rounded:?}");
    }
    assert!(!is_macos_tile(IRect::new(100, 40, 800, 840), visible));
    assert!(!is_macos_tile(IRect::new(100, 60, 700, 840), visible));
}

fn macos_tile(harness: &mut TestHarness, id: WinID, tile: IRect) {
    harness
        .mock_state
        .update_window(id, |window| window.frame = tile);
    harness
        .world()
        .write_message(Event::WindowMoved { window_id: id });
    harness
        .world()
        .write_message(Event::WindowResized { window_id: id });
    harness.advance(FRAME);
}

#[test]
fn macos_half_quarter_and_fill_after_a_drop_return_to_the_windows_place() {
    for tile in [
        IRect::new(0, 20, 512, 768),
        IRect::new(512, 394, 1024, 768),
        IRect::new(0, 20, 1024, 768),
    ] {
        let mut harness = three_columns();
        let point = middle_of(harness.world(), 0, 600);
        let start = press_and_drag(&mut harness, 2, point);
        release(&mut harness, point);
        macos_tile(&mut harness, 2, tile);
        harness.advance(SETTLE);
        assert_eq!(layout(harness.world()), vec![vec![0], vec![1], vec![2]]);
        assert_eq!(frame(harness.world(), 2).size(), start.size());
        assert_ne!(frame(harness.world(), 2), tile);
        crate::assert_focused!(harness.world(), 2);
    }
}

/// A snapping app such as Magnet sets frames that macOS never tiles to, such
/// as thirds, right after a drop at the screen's bottom edge. The window
/// still goes back to its place with its own size.
#[test]
fn a_snapping_apps_third_after_a_drop_returns_to_the_windows_place() {
    for snap in [IRect::new(341, 20, 683, 768), IRect::new(0, 394, 683, 768)] {
        let mut harness = three_columns();
        let start = frame(harness.world(), 2);
        let point = Origin::new(grab(start).x, TEST_DISPLAY_HEIGHT - 1);
        press_and_drag(&mut harness, 2, point);
        release(&mut harness, point);
        macos_tile(&mut harness, 2, snap);
        harness.advance(SETTLE);
        assert_eq!(
            layout(harness.world()),
            vec![vec![0], vec![1], vec![2]],
            "{snap:?}"
        );
        assert_eq!(frame(harness.world(), 2).size(), start.size(), "{snap:?}");
        crate::assert_focused!(harness.world(), 2);
    }
}

/// T3 Code can apply the restore's first size late, at the third's place
/// and after the engine's other writes, so macOS puts the window beside its
/// slot. Once that frame holds still, the engine writes the slot again
/// instead of waiting for the tile hold to end (miri#386).
#[test]
fn a_restored_window_an_app_puts_beside_its_slot_returns_before_the_hold_ends() {
    let mut harness = three_columns();
    let id = 2;
    let start = frame(harness.world(), id);
    let point = Origin::new(grab(start).x, TEST_DISPLAY_HEIGHT - 1);
    press_and_drag(&mut harness, id, point);
    release(&mut harness, point);
    macos_tile(&mut harness, id, IRect::new(683, 20, 1024, 768));
    harness.advance(ms(100));
    let slot = frame(harness.world(), id);
    assert_eq!(slot.size(), start.size(), "the restore landed");
    let beside = IRect::from_corners(slot.min - IVec2::new(60, 0), slot.max - IVec2::new(60, 0));
    harness
        .mock_state
        .update_window(id, |window| window.frame = beside);
    harness
        .world()
        .write_message(Event::WindowMoved { window_id: id });
    let mut shown = beside;
    let mut elapsed = Duration::ZERO;
    while shown != slot && elapsed < ms(2000) {
        harness.advance(FRAME);
        elapsed += FRAME;
        harness
            .mock_state
            .update_window(id, |window| shown = window.frame);
    }
    assert_eq!(shown, slot);
    assert!(
        elapsed <= ms(200),
        "the slot came back {elapsed:?} after the window stopped beside it"
    );
}

/// The app can report the frame beside the slot while the engine still
/// checks the restored size. The wait for a still frame starts then, so
/// the slot is written again once the check is done.
#[test]
fn a_window_beside_its_slot_while_the_restore_is_checked_returns_before_the_hold_ends() {
    let mut harness = three_columns();
    let id = 2;
    let start = frame(harness.world(), id);
    let point = Origin::new(grab(start).x, TEST_DISPLAY_HEIGHT - 1);
    press_and_drag(&mut harness, id, point);
    release(&mut harness, point);
    macos_tile(&mut harness, id, IRect::new(683, 20, 1024, 768));
    let slot = frame(harness.world(), id);
    let above = IRect::from_corners(slot.min - IVec2::new(0, 8), slot.max - IVec2::new(0, 8));
    harness
        .mock_state
        .update_window(id, |window| window.frame = above);
    harness
        .world()
        .write_message(Event::WindowMoved { window_id: id });
    let mut shown = above;
    let mut elapsed = Duration::ZERO;
    while (shown != slot || elapsed < ms(100)) && elapsed < ms(2000) {
        harness.advance(FRAME);
        elapsed += FRAME;
        harness
            .mock_state
            .update_window(id, |window| shown = window.frame);
    }
    assert_eq!(shown, slot);
    assert!(
        elapsed <= ms(300),
        "the slot came back {elapsed:?} after the window stopped above it"
    );
}

/// A frame beside the slot that a tile then replaces does not keep the
/// engine writing the slot again while an app holds the tile.
#[test]
fn a_tile_after_a_frame_beside_the_slot_is_restored_once_while_the_app_holds_it() {
    let writes_while_held = |beside_first: bool| {
        let mut harness = three_columns();
        let id = 2;
        let start = frame(harness.world(), id);
        let point = Origin::new(grab(start).x, TEST_DISPLAY_HEIGHT - 1);
        press_and_drag(&mut harness, id, point);
        release(&mut harness, point);
        let third = IRect::new(683, 20, 1024, 768);
        macos_tile(&mut harness, id, third);
        harness.advance(ms(100));
        let slot = frame(harness.world(), id);
        if beside_first {
            let beside =
                IRect::from_corners(slot.min - IVec2::new(60, 0), slot.max - IVec2::new(60, 0));
            harness
                .mock_state
                .update_window(id, |window| window.frame = beside);
            harness
                .world()
                .write_message(Event::WindowMoved { window_id: id });
            harness.advance(FRAME);
        }
        harness.mock_state.update_window(id, |window| {
            window.late_writes = Some(Vec::new());
            window.position_writes = 0;
        });
        macos_tile(&mut harness, id, third);
        harness.advance(ms(400));
        let mut writes = 0;
        harness
            .mock_state
            .update_window(id, |window| writes = window.position_writes);
        writes
    };
    assert_eq!(writes_while_held(true), writes_while_held(false));
}

/// #386: Magnet's third reaches below the screen's bottom edge, so it is
/// taller than the column. macOS ignores a small shrink that leaves a
/// window's bottom edge near the screen's bottom, so the slot's height does
/// not land by itself. The window still gets its column's full frame at the
/// engine's first check after the snap, as Magnet snaps up to 0.6 s after
/// the release and the frame is due within 1 s of the release.
#[test]
fn a_snap_taller_than_the_column_returns_to_the_full_column_within_a_second() {
    let mut harness = three_columns();
    let id = 2;
    let start = frame(harness.world(), id);
    let point = Origin::new(grab(start).x, TEST_DISPLAY_HEIGHT - 1);
    press_and_drag(&mut harness, id, point);
    release(&mut harness, point);
    let slot = frame(harness.world(), id);
    harness.mock_state.update_window(id, |window| {
        window.sticky_bottom = Some(TEST_DISPLAY_HEIGHT);
    });
    let third = IRect::new(683, 20, 1024, TEST_DISPLAY_HEIGHT + 8);
    macos_tile(&mut harness, id, third);
    let mut shown = third;
    let mut elapsed = FRAME;
    while shown != slot && elapsed < ms(3000) {
        harness.advance(FRAME);
        elapsed += FRAME;
        harness
            .mock_state
            .update_window(id, |window| shown = window.frame);
    }
    assert_eq!(shown, slot);
    assert!(
        elapsed <= ms(300),
        "the column's full frame came {elapsed:?} after the snap"
    );
}

/// An app's own resize well after a drop is still the app's size.
#[test]
fn an_apps_resize_long_after_a_drop_keeps_its_width() {
    let mut harness = three_columns();
    let start = frame(harness.world(), 2);
    let point = grab(start) + IVec2::new(0, 200);
    press_and_drag(&mut harness, 2, point);
    release(&mut harness, point);
    harness.advance(SETTLE);
    let home = frame(harness.world(), 2);
    assert_eq!(home.size(), start.size());
    let mut resized = home;
    resized.max.x = resized.min.x + 300;
    macos_tile(&mut harness, 2, resized);
    harness.advance(SETTLE);
    assert_eq!(frame(harness.world(), 2).width(), 300);
}

/// An app like T3 Code can apply the engine's writes well after the engine
/// sent them, one by one with pauses, and cut each size write short so that
/// its bottom edge stays on screen. The frames it reports meanwhile are not
/// its own size, so the engine never starts the move home again from one of
/// them, and the window ends in its column's frame.
#[test]
fn frames_an_app_reports_while_it_lags_behind_the_engine_are_not_its_size() {
    let mut harness = harness_with(
        "[options]\nanimation_speed = 14.0\n",
        TEST_DISPLAY_HEIGHT,
        3,
    );
    let id = 2;
    let start = frame(harness.world(), id);
    let low = grab(start) + IVec2::new(0, 380);
    press_and_drag(&mut harness, id, low);
    harness.mock_state.update_window(id, |window| {
        window.resize_bottom_limit = Some(TEST_DISPLAY_HEIGHT);
        window.late_writes = Some(Vec::new());
    });
    release(&mut harness, low);
    // The app reports a frame cut short at the screen's bottom edge while
    // the engine moves the window home.
    let dropped = frame(harness.world(), id);
    let cut = IRect::from_corners(dropped.min, Origin::new(dropped.max.x, TEST_DISPLAY_HEIGHT));
    harness
        .mock_state
        .update_window(id, |window| window.frame = cut);
    harness
        .world()
        .write_message(Event::WindowResized { window_id: id });
    for _ in 0..30 {
        harness.advance(FRAME);
    }
    harness.mock_state.update_window(id, |window| {
        assert!(
            window
                .late_writes
                .as_ref()
                .is_some_and(|late| !late.is_empty()),
            "the engine moved the window home"
        );
    });
    // The app catches up in bursts of 20 writes every 300 ms, and its
    // frame holds still between them. The window only ever rises toward
    // its slot: the engine never starts the move again from a lower place.
    let mut top = cut.min.y;
    for _ in 0..20 {
        for _ in 0..20 {
            harness.mock_state.os_apply_late_write(id);
        }
        for _ in 0..15 {
            harness.advance(FRAME);
        }
        let mut now = 0;
        harness
            .mock_state
            .update_window(id, |window| now = window.frame.min.y);
        assert!(now <= top, "the window went back down from {top} to {now}");
        top = now;
    }
    harness.mock_state.os_apply_late_writes(id);
    harness.advance(SETTLE);
    let writes = |harness: &TestHarness| {
        let mut writes = 0;
        harness.mock_state.update_window(id, |window| {
            writes = window.position_writes + window.resize_writes;
        });
        writes
    };
    let settled = writes(&harness);
    harness.advance(SETTLE);
    assert_eq!(writes(&harness), settled, "the engine is done writing");
    let home = frame(harness.world(), id);
    assert_eq!(home.size(), start.size());
    assert_eq!(home.min.y, start.min.y);
}

/// An app like T3 Code applies the engine's writes late, and cuts a size
/// write at the screen's bottom edge, so it can take the move to the slot
/// while its last size write still waits. A hold that ends in that gap
/// takes the cut height as a refusal only until that write lands: the window
/// still ends in its slot, with no minimum height left from the cut.
#[test]
fn a_lagging_apps_size_after_the_tile_hold_is_no_refusal() {
    let mut harness = three_columns();
    let id = 2;
    let start = frame(harness.world(), id);
    let point = Origin::new(grab(start).x, TEST_DISPLAY_HEIGHT - 1);
    press_and_drag(&mut harness, id, point);
    release(&mut harness, point);
    harness.mock_state.update_window(id, |window| {
        window.resize_bottom_limit = Some(TEST_DISPLAY_HEIGHT);
        window.late_writes = Some(Vec::new());
    });
    let slot = frame(harness.world(), id);
    assert_eq!(slot.size(), start.size());
    macos_tile(&mut harness, id, IRect::new(0, 394, 683, 768));
    harness.advance(FRAME);
    // The app moves the window to the slot with a size cut at the screen's
    // bottom edge, and holds its last size write past the hold.
    let mut shown = IRect::default();
    for _ in 0..50 {
        harness
            .mock_state
            .update_window(id, |window| shown = window.frame);
        if shown.min == slot.min {
            break;
        }
        assert!(harness.mock_state.os_apply_late_write(id), "{shown:?}");
    }
    assert_eq!(shown.min, slot.min);
    assert_ne!(shown.size(), slot.size());
    harness.advance(ms(1100));
    harness.mock_state.os_apply_late_writes(id);
    harness.advance(SETTLE);
    assert_eq!(frame(harness.world(), id), slot);
    assert_eq!(layout(harness.world()), vec![vec![0], vec![1], vec![2]]);
    let entity = window_entity(&mut harness, id);
    assert!(
        !harness
            .world()
            .entity(entity)
            .contains::<crate::ecs::MinimumHeight>(),
        "the cut height is no minimum"
    );
}

/// #388: an app still applying the engine's resize after a tile hold can
/// reach the slot's origin before it reaches the slot's size. A frame that
/// is still changing there is no refusal, so the window gets its column's
/// width once the app finishes.
#[test]
fn an_app_that_reaches_the_slots_origin_mid_resize_keeps_its_column_width() {
    let mut harness = three_columns();
    let id = 2;
    let start = frame(harness.world(), id);
    let point = Origin::new(grab(start).x, TEST_DISPLAY_HEIGHT - 1);
    press_and_drag(&mut harness, id, point);
    release(&mut harness, point);
    let slot = frame(harness.world(), id);
    harness
        .mock_state
        .update_window(id, |window| window.late_writes = Some(Vec::new()));
    let quarter = IRect::new(0, 394, 683, 768);
    macos_tile(&mut harness, id, quarter);
    harness.advance(FRAME);
    // The app keeps the quarter through the hold, so the engine waits for it.
    harness.advance(ms(1000));
    let partial = IRect::from_corners(slot.min, slot.min + (slot.size() + quarter.size()) / 2);
    harness
        .mock_state
        .update_window(id, |window| window.frame = partial);
    harness.advance(ms(250));
    // The app then applies the engine's writes it held, in order.
    harness.mock_state.os_apply_late_writes(id);
    harness
        .mock_state
        .update_window(id, |window| window.late_writes = None);
    harness.advance(SETTLE);
    assert_eq!(frame(harness.world(), id), slot);
    assert_eq!(frame(harness.world(), id).size(), start.size());
}

/// #388: an app catching up after a tile hold can lose the engine's last
/// write of the slot and stop at the slot's origin with a size the engine
/// never wrote. A frame that held still only since after that write is no
/// refusal yet, so the engine writes the slot once more.
#[test]
fn an_app_that_stops_mid_resize_after_losing_the_slots_write_gets_the_slot_again() {
    let mut harness = three_columns();
    let id = 2;
    let start = frame(harness.world(), id);
    let point = Origin::new(grab(start).x, TEST_DISPLAY_HEIGHT - 1);
    press_and_drag(&mut harness, id, point);
    release(&mut harness, point);
    let slot = frame(harness.world(), id);
    harness
        .mock_state
        .update_window(id, |window| window.late_writes = Some(Vec::new()));
    let quarter = IRect::new(0, 394, 683, 768);
    macos_tile(&mut harness, id, quarter);
    harness.advance(FRAME);
    // The app keeps the quarter through the hold and the first check of the
    // wait, and holds every write the engine makes meanwhile.
    harness.advance(ms(1000));
    let partial = IRect::from_corners(slot.min, slot.min + (slot.size() + quarter.size()) / 2);
    harness
        .mock_state
        .update_window(id, |window| window.frame = partial);
    harness.advance(ms(250));
    // The app loses the writes it held and stays at the partial frame.
    harness
        .mock_state
        .update_window(id, |window| window.late_writes = None);
    harness.advance(ms(250));
    harness.advance(SETTLE);
    assert_eq!(frame(harness.world(), id), slot);
    assert_eq!(frame(harness.world(), id).size(), start.size());
}

/// A busy app can lose the engine's move back to the slot after a snap.
/// Once the hold ends with the window still off its slot, the engine writes
/// the slot again instead of waiting for the app.
#[test]
fn a_snapped_window_whose_app_lost_the_move_home_is_written_again() {
    let mut harness = three_columns();
    let id = 2;
    let start = frame(harness.world(), id);
    let point = Origin::new(grab(start).x, TEST_DISPLAY_HEIGHT - 1);
    press_and_drag(&mut harness, id, point);
    release(&mut harness, point);
    let slot = frame(harness.world(), id);
    harness
        .mock_state
        .update_window(id, |window| window.late_writes = Some(Vec::new()));
    macos_tile(&mut harness, id, IRect::new(0, 394, 683, 768));
    harness.advance(FRAME);
    harness
        .mock_state
        .update_window(id, |window| window.late_writes = None);
    harness.advance(ms(1500));
    assert_eq!(frame(harness.world(), id), slot);
    assert_eq!(layout(harness.world()), vec![vec![0], vec![1], vec![2]]);
}

/// An app that lags behind the engine can also lose the writes it held, and
/// then keep a frame the engine never wrote. Once the engine is done writing
/// and that frame holds still, the engine writes its own frame again instead
/// of waiting for the app.
#[test]
fn a_frame_an_app_keeps_after_losing_the_engines_writes_is_written_again() {
    let mut harness = harness_with(
        "[options]\nanimation_speed = 14.0\n",
        TEST_DISPLAY_HEIGHT,
        3,
    );
    let id = 2;
    let start = frame(harness.world(), id);
    let low = grab(start) + IVec2::new(0, 380);
    press_and_drag(&mut harness, id, low);
    harness.mock_state.update_window(id, |window| {
        window.resize_bottom_limit = Some(TEST_DISPLAY_HEIGHT);
        window.late_writes = Some(Vec::new());
    });
    release(&mut harness, low);
    let dropped = frame(harness.world(), id);
    let cut = IRect::from_corners(dropped.min, Origin::new(dropped.max.x, TEST_DISPLAY_HEIGHT));
    harness
        .mock_state
        .update_window(id, |window| window.frame = cut);
    harness
        .world()
        .write_message(Event::WindowResized { window_id: id });
    for _ in 0..30 {
        harness.advance(FRAME);
    }
    harness
        .mock_state
        .update_window(id, |window| window.late_writes = None);
    harness.advance(ms(1500));
    let home = frame(harness.world(), id);
    assert_eq!(home.size(), start.size());
    assert_eq!(home.min.y, start.min.y);
}

/// The menu bar belongs to its display, so a pointer there picks the
/// column below it, as one point lower does.
#[test]
fn a_drop_with_the_pointer_in_the_menu_bar_lands_as_just_below_it() {
    let drop_at = |y: i32| {
        let mut harness = three_columns();
        let point = middle_of(harness.world(), 0, y);
        press_and_drag(&mut harness, 2, point);
        release(&mut harness, point);
        harness.advance(SETTLE);
        (layout(harness.world()), frame(harness.world(), 2))
    };
    let below = drop_at(20);
    assert_ne!(below.0, vec![vec![0], vec![1], vec![2]]);
    assert_eq!(drop_at(5), below);
}

#[test]
fn a_drag_that_macos_tiles_at_a_screen_edge_returns_to_its_column() {
    for (to, tile) in [
        (
            Origin::new(TEST_DISPLAY_WIDTH - 1, 300),
            IRect::new(512, 20, 1024, 768),
        ),
        (Origin::new(0, 300), IRect::new(0, 20, 512, 768)),
        (Origin::new(600, 1), IRect::new(0, 20, 1024, 768)),
    ] {
        let mut harness = three_columns();
        let start = press_and_drag(&mut harness, 1, to);
        release(&mut harness, to);
        macos_tile(&mut harness, 1, tile);
        // macOS finishes the tile after the undo sent the window home.
        let home = frame(harness.world(), 1).min;
        macos_tile(
            &mut harness,
            1,
            IRect::from_corners(home, home + tile.size()),
        );
        harness.advance(SETTLE);
        assert_eq!(
            layout(harness.world()),
            vec![vec![0], vec![1], vec![2]],
            "{to:?}"
        );
        assert_eq!(frame(harness.world(), 1).size(), start.size(), "{to:?}");
        crate::assert_focused!(harness.world(), 1);
    }
}

/// Where window 2 and both strips end after a title-bar drop at `to` on
/// the external display, with macOS tiling it to `tile` there. `order`
/// says when the engine reads the tile: `None` never, as with the macOS
/// tiling options off.
fn drop_on_ext_that_macos_tiles(to: Origin, tile: IRect, order: Option<&str>) -> DropOutcome {
    let mut harness = two_displays("", EXT_DISPLAY_HEIGHT);
    press_and_drag(&mut harness, 2, to);
    // The drag already carried the window onto the external display, so
    // macOS files it in that display's space before the release.
    macos_moves_to_ext(&mut harness, 2);
    match order {
        None => release(&mut harness, to),
        // macOS applies the tile on mouse-up, so its move and resize can
        // reach the engine in the same frame as the release.
        Some("same frame as the release") => {
            harness
                .mock_state
                .update_window(2, |window| window.frame = tile);
            for event in [
                Event::WindowMoved { window_id: 2 },
                Event::WindowResized { window_id: 2 },
            ] {
                harness.world().write_message(event);
            }
            release(&mut harness, to);
        }
        Some("frame after the release") => {
            release(&mut harness, to);
            macos_tile(&mut harness, 2, tile);
        }
        Some(other) => panic!("unknown order {other}"),
    }
    harness.advance(SETTLE);
    let world = harness.world();
    DropOutcome {
        frame: frame(world, 2),
        ext: layout_on(world, EXT_WORKSPACE_ID),
        main: layout_on(world, TEST_WORKSPACE_ID),
    }
}

#[derive(Debug, PartialEq)]
struct DropOutcome {
    frame: IRect,
    ext: Vec<Vec<WinID>>,
    main: Vec<Vec<WinID>>,
}

/// #123: a drop on another display that macOS then tiles ends where the
/// same drop ends with the macOS tiling options off. macOS tiles a quarter
/// when the pointer reaches a top corner, which puts it in the menu bar,
/// while the window stays below it.
#[test]
fn a_drop_on_another_display_that_macos_tiles_keeps_the_drops_place() {
    let ext = ext_bounds(EXT_DISPLAY_HEIGHT);
    let visible_top = ext.min.y + TEST_MENUBAR_HEIGHT;
    let top_right_quarter = IRect::new(
        ext.center().x,
        visible_top,
        ext.max.x,
        i32::midpoint(visible_top, ext.max.y),
    );
    let mut failures = Vec::new();
    for (pointer, y) in [
        ("below the menu bar", 300),
        ("in the menu bar", ext.min.y + 5),
    ] {
        let far_corner = Origin::new(ext.max.x - 1, y);
        let below_the_menu_bar = Origin::new(far_corner.x, y.max(visible_top));
        let expected = drop_on_ext_that_macos_tiles(below_the_menu_bar, top_right_quarter, None);
        assert_eq!(expected.ext, vec![vec![100], vec![2]], "{pointer}");
        assert!(
            ext.contains(expected.frame.center()),
            "{pointer}: {expected:?}"
        );
        assert_ne!(expected.frame, top_right_quarter, "{pointer}");
        for order in [
            None,
            Some("frame after the release"),
            Some("same frame as the release"),
        ] {
            let actual = drop_on_ext_that_macos_tiles(far_corner, top_right_quarter, order);
            if actual != expected {
                failures.push((pointer, order, expected.frame, actual));
            }
        }
    }
    assert!(failures.is_empty(), "{failures:?}");
}

/// Drags window `id` by its title bar to `to`, as [`press_and_drag`] does,
/// while macOS gives the window `untiled` at the first move. A window that
/// macOS tiled gets its size from before that tile back as soon as a
/// title-bar drag moves it, even after the engine resized it since.
fn press_and_drag_untiling(harness: &mut TestHarness, id: WinID, to: Origin, untiled: IVec2) {
    let start = frame(harness.world(), id);
    let press = grab(start);
    press_at(harness, press);
    harness.advance(FRAME);
    let steps = 6;
    for at in 1..=steps {
        let point = press + (to - press) * at / steps;
        harness.world().write_message(mouse_dragged(point));
        harness
            .mock_state
            .os_move_window(id, start.min + (point - press));
        if at == 1 {
            harness.mock_state.os_resize_window(id, untiled);
        }
        harness.advance(FRAME);
    }
}

/// #123: Sam's drops that still ended on the source display were drags of
/// a window that macOS had tiled at an earlier drop. macOS gave the window
/// its size from before that tile at the first move of the next drag, and
/// the drop counted as no drag. A drop on another display ends where the
/// same drop ends when macOS leaves the window's size alone, whether or not
/// macOS then tiles it.
#[test]
fn a_drop_on_another_display_keeps_its_place_when_macos_untiles_the_window_at_the_first_move() {
    let ext = ext_bounds(EXT_DISPLAY_HEIGHT);
    let visible_top = ext.min.y + TEST_MENUBAR_HEIGHT;
    let bottom_right_quarter = IRect::new(
        ext.center().x,
        i32::midpoint(visible_top, ext.max.y),
        ext.max.x,
        ext.max.y,
    );
    let far_corner = Origin::new(ext.max.x - 1, ext.max.y - 1);
    let expected = drop_on_ext_that_macos_tiles(far_corner, bottom_right_quarter, None);
    assert_eq!(expected.ext, vec![vec![100], vec![2]]);
    let mut failures = Vec::new();
    for tiled in [false, true] {
        let mut harness = two_displays("", EXT_DISPLAY_HEIGHT);
        let start = frame(harness.world(), 2);
        let untiled = start.size() - IVec2::new(0, 100);
        press_and_drag_untiling(&mut harness, 2, far_corner, untiled);
        macos_moves_to_ext(&mut harness, 2);
        release(&mut harness, far_corner);
        if tiled {
            macos_tile(&mut harness, 2, bottom_right_quarter);
        }
        harness.advance(SETTLE);
        let world = harness.world();
        let actual = DropOutcome {
            frame: frame(world, 2),
            ext: layout_on(world, EXT_WORKSPACE_ID),
            main: layout_on(world, TEST_WORKSPACE_ID),
        };
        if actual != expected {
            failures.push((if tiled { "tiled" } else { "not tiled" }, actual));
        }
    }
    assert!(
        failures.is_empty(),
        "expected {expected:?}, got {failures:?}"
    );
}

#[test]
fn green_button_tiling_without_a_drag_restores_the_existing_frame() {
    for tile in [
        IRect::new(0, 20, 512, 768),
        IRect::new(512, 394, 1024, 768),
        IRect::new(0, 20, 1024, 768),
    ] {
        let mut harness = three_columns();
        let expected = frame(harness.world(), 1);
        macos_tile(&mut harness, 1, tile);
        harness.advance(SETTLE);
        assert_eq!(frame(harness.world(), 1), expected);
        assert_eq!(layout(harness.world()), vec![vec![0], vec![1], vec![2]]);
    }
}

#[test]
fn a_user_edge_resize_to_a_tile_rectangle_keeps_the_users_size() {
    for released_before_resize in [false, true] {
        let mut harness = three_columns();
        let start = frame(harness.world(), 0);
        press_at(&mut harness, Origin::new(start.max.x - 1, start.center().y));
        harness.advance(FRAME);
        if released_before_resize {
            release(&mut harness, Origin::new(512, start.center().y));
        }
        let tile = IRect::new(0, 20, 512, 768);
        macos_tile(&mut harness, 0, tile);
        harness.advance(ms(200));
        assert_eq!(frame(harness.world(), 0).width(), 512);
        assert_eq!(frame(harness.world(), 0).min, tile.min);
    }
}

#[test]
fn a_programmatic_resize_that_is_not_a_tile_keeps_its_width() {
    let mut harness = three_columns();
    let expected_width = 560;
    let mut resized = frame(harness.world(), 0);
    resized.max.x = resized.min.x + expected_width;
    macos_tile(&mut harness, 0, resized);
    harness.advance(SETTLE);
    assert_eq!(frame(harness.world(), 0).width(), expected_width);
}

#[test]
fn macos_tiling_of_a_floating_window_is_left_unchanged() {
    let mut harness = three_columns();
    harness.run(vec![
        command(Operation::Focus(Direction::First)),
        command(Operation::Manage),
    ]);
    harness.advance(SETTLE);
    let tile = IRect::new(0, 20, 512, 768);
    macos_tile(&mut harness, 0, tile);
    harness.advance(SETTLE);
    assert_eq!(frame(harness.world(), 0), tile);
}

#[test]
fn macos_tiling_uses_the_dock_work_area_without_engine_edge_padding() {
    let mut harness = harness_with(
        "[padding]\ntop = 12\nleft = 12\nright = 12\nbottom = 12\n",
        TEST_DISPLAY_HEIGHT,
        3,
    );
    let display = harness
        .world()
        .query::<(Entity, &crate::manager::Display)>()
        .iter(harness.world())
        .find(|(_, display)| display.id() == TEST_DISPLAY_ID)
        .unwrap()
        .0;
    harness
        .world()
        .entity_mut(display)
        .insert(crate::ecs::DockPosition::Bottom(60));
    harness
        .world()
        .get_mut::<crate::manager::Display>(display)
        .unwrap()
        .set_changed();
    let world = harness.world();
    for mut strip in world.query::<&mut LayoutStrip>().iter_mut(world) {
        strip.set_changed();
    }
    harness.advance(SETTLE);
    let expected = frame(harness.world(), 1);
    macos_tile(&mut harness, 1, IRect::new(0, 20, 512, 708));
    harness.advance(SETTLE);
    assert_eq!(frame(harness.world(), 1), expected);
}

#[test]
fn a_native_tab_group_crosses_displays_as_one_stack_item() {
    let mut harness = two_displays("[options]\nstack_limit = 2\n", EXT_DISPLAY_HEIGHT);
    add_native_tab(&mut harness, 2, 3);
    let tabs = layout_on(harness.world(), TEST_WORKSPACE_ID)[2].clone();
    assert_eq!(tabs.len(), 2);
    let point = middle_of(harness.world(), 100, 900);
    press_and_drag(&mut harness, 3, point);
    release(&mut harness, point);
    macos_moves_to_ext(&mut harness, 2);
    macos_moves_to_ext(&mut harness, 3);
    harness.advance(SETTLE);
    let destination = layout_on(harness.world(), EXT_WORKSPACE_ID);
    assert_eq!(destination.len(), 1);
    assert_eq!(destination[0][0], 100);
    assert_eq!(destination[0][1..], tabs);
    assert_eq!(
        layout_on(harness.world(), TEST_WORKSPACE_ID),
        vec![vec![0], vec![1]]
    );
    assert_eq!(frame(harness.world(), 2), frame(harness.world(), 3));
    assert_eq!(
        frame(harness.world(), 3).width(),
        frame(harness.world(), 100).width()
    );
}

#[test]
fn a_display_removed_during_an_edge_hold_cancels_the_hold() {
    let mut harness = two_displays("", EXT_DISPLAY_HEIGHT);
    let edge = Origin::new(TEST_DISPLAY_WIDTH + EXT_DISPLAY_WIDTH - 2, 500);
    press_and_drag(&mut harness, 0, edge);
    harness.advance(ms(200));
    assert_eq!(
        harness
            .world()
            .query::<&crate::ecs::drag::EdgeHold>()
            .iter(harness.world())
            .count(),
        1
    );
    harness.mock_state.remove_display(EXT_DISPLAY_ID);
    harness.world().write_message(Event::DisplayRemoved {
        display_id: EXT_DISPLAY_ID,
    });
    harness.advance(ms(800));
    assert_eq!(
        harness
            .world()
            .query::<&crate::ecs::drag::EdgeHold>()
            .iter(harness.world())
            .count(),
        0
    );
}

#[test]
fn tiling_restore_keeps_an_apps_minimum_size_and_stops_retrying() {
    let mut harness = three_columns();
    harness
        .mock_state
        .update_window(0, |window| window.minimum_size = Some(Size::new(512, 748)));
    macos_tile(&mut harness, 0, IRect::new(0, 20, 512, 768));
    harness.advance(SETTLE);
    assert_eq!(frame(harness.world(), 0).size(), Size::new(512, 748));
    let mut resize_writes = 0;
    harness
        .mock_state
        .update_window(0, |window| resize_writes = window.resize_writes);
    harness.advance(SETTLE);
    harness
        .mock_state
        .update_window(0, |window| assert_eq!(window.resize_writes, resize_writes));
}

#[test]
fn a_lost_release_or_closed_window_clears_the_edge_hold() {
    for closed in [false, true] {
        let mut harness = TestHarness::new().with_windows(6);
        harness.run(vec![
            Event::MenuOpened { window_id: 0 },
            command(Operation::Focus(Direction::Last)),
        ]);
        harness.advance(SETTLE);
        let edge = Origin::new(2, 500);
        press_and_drag(&mut harness, 5, edge);
        harness.advance(ms(200));
        assert_eq!(
            harness
                .world()
                .query::<&crate::ecs::drag::EdgeHold>()
                .iter(harness.world())
                .count(),
            1
        );
        if closed {
            harness.mock_state.os_close_window(5);
        } else {
            harness.mock_state.set_left_button_down(false);
        }
        harness.advance(SETTLE);
        assert_eq!(drag_state(harness.world()), DragState::Idle);
        assert_eq!(
            harness
                .world()
                .query::<&crate::ecs::drag::EdgeHold>()
                .iter(harness.world())
                .count(),
            0
        );
        let position = strip_x(harness.world(), TEST_WORKSPACE_ID);
        harness.advance(ms(1000));
        assert_eq!(strip_x(harness.world(), TEST_WORKSPACE_ID), position);
    }
}

#[test]
fn a_drop_rechecks_the_destination_after_its_last_window_closes() {
    let mut harness = two_displays("", EXT_DISPLAY_HEIGHT);
    let point = middle_of(harness.world(), 100, 900);
    press_and_drag(&mut harness, 2, point);
    harness.mock_state.os_close_window(100);
    harness.advance(ms(100));
    release(&mut harness, point);
    macos_moves_to_ext(&mut harness, 2);
    harness.advance(SETTLE);
    assert_eq!(layout_on(harness.world(), EXT_WORKSPACE_ID), vec![vec![2]]);
    assert_eq!(
        layout_on(harness.world(), TEST_WORKSPACE_ID),
        vec![vec![0], vec![1]]
    );
}

#[test]
fn a_drop_rechecks_a_display_that_disappears_before_release() {
    let mut harness = two_displays("", EXT_DISPLAY_HEIGHT);
    let point = middle_of(harness.world(), 100, 900);
    press_and_drag(&mut harness, 2, point);
    harness.mock_state.remove_display(EXT_DISPLAY_ID);
    harness.world().write_message(Event::DisplayRemoved {
        display_id: EXT_DISPLAY_ID,
    });
    harness.advance(ms(100));
    release(&mut harness, point);
    harness.advance(SETTLE);
    let strips = layout_on(harness.world(), TEST_WORKSPACE_ID);
    assert_eq!(
        strips.iter().flatten().filter(|&&id| id == 2).count(),
        1,
        "{strips:?}"
    );
    assert!(
        IRect::new(0, 20, TEST_DISPLAY_WIDTH, TEST_DISPLAY_HEIGHT)
            .contains(frame(harness.world(), 2).center())
    );
}

#[test]
fn a_held_drop_is_refused_when_a_display_resize_reduces_the_fit_limit() {
    let mut harness = still_drag_over_a_stack_boundary();
    let DragState::Dragging(drag) = drag_state(harness.world()) else {
        panic!("drag in progress");
    };
    harness
        .mock_state
        .set_display_bounds(TEST_DISPLAY_ID, IRect::new(0, 0, TEST_DISPLAY_WIDTH, 500));
    harness.world().write_message(Event::DisplayConfigured {
        display_id: TEST_DISPLAY_ID,
    });
    harness.advance(ms(500));
    assert!(matches!(
        feedback(harness.world()),
        Some(OverlayShape::Refusal(_))
    ));
    release(&mut harness, drag.pointer);
    harness.advance(SETTLE);
    assert_eq!(layout(harness.world()), vec![vec![0, 1], vec![2]]);
}

#[test]
fn a_cross_display_drop_survives_macos_activating_the_destination_before_release() {
    let mut harness = two_displays("", EXT_DISPLAY_HEIGHT);
    let point = middle_of(harness.world(), 100, 900);
    press_and_drag(&mut harness, 2, point);
    macos_moves_to_ext(&mut harness, 2);
    harness.advance(ms(100));
    release(&mut harness, point);
    harness.advance(SETTLE);
    assert_eq!(
        layout_on(harness.world(), EXT_WORKSPACE_ID),
        vec![vec![100, 2]]
    );
    assert_eq!(
        layout_on(harness.world(), TEST_WORKSPACE_ID),
        vec![vec![0], vec![1]]
    );
}

#[test]
fn tiling_restore_matches_the_native_frame_of_a_padded_window() {
    for resizing in [false, true] {
        let mut harness = three_columns();
        let padding = (14, 12);
        harness.mock_state.update_window(0, |window| {
            window.horizontal_padding = padding.0;
            window.vertical_padding = padding.1;
        });
        let before = frame(harness.world(), 0);
        if resizing {
            let edge = Origin::new(before.max.x - padding.0 - 1, before.center().y);
            press_at(&mut harness, edge);
            harness.advance(FRAME);
        }
        let tile = crate::ecs::systems::padded(IRect::new(0, 20, 512, 768), padding);
        macos_tile(&mut harness, 0, tile);
        harness.advance(SETTLE);
        if resizing {
            assert_eq!(frame(harness.world(), 0).width(), tile.width());
        } else {
            assert_eq!(frame(harness.world(), 0), before);
        }
    }
}

/// With Option held, a corner resize grows the window from its center, so
/// no edge stays in place. A press two points inside the visible corner of a
/// padded window is on the resize edge, and the gesture never becomes a drag.
#[test]
fn a_symmetric_corner_resize_of_a_padded_window_is_not_a_drag() {
    let mut harness = three_columns();
    let padding = (14, 12);
    harness.mock_state.update_window(1, |window| {
        window.horizontal_padding = padding.0;
        window.vertical_padding = padding.1;
    });
    harness.advance(SETTLE);
    let before = frame(harness.world(), 1);
    let corner = before.min + Origin::new(padding.0 + 2, padding.1 + 2);
    press_at(&mut harness, corner);
    harness.advance(FRAME);
    for grown in [8, 16, 24, 32, 40] {
        harness
            .world()
            .write_message(mouse_dragged(corner - Origin::splat(grown)));
        harness
            .mock_state
            .update_window(1, |window| window.frame = before.inflate(grown));
        for event in [
            Event::WindowMoved { window_id: 1 },
            Event::WindowResized { window_id: 1 },
        ] {
            harness.world().write_message(event);
        }
        harness.advance(FRAME);
        assert!(
            !matches!(drag_state(harness.world()), DragState::Dragging(_)),
            "grown by {grown}"
        );
    }
    release(&mut harness, corner - Origin::splat(40));
    harness.advance(SETTLE);
    assert_eq!(layout(harness.world()), vec![vec![0], vec![1], vec![2]]);
}

#[test]
fn a_lost_mouse_up_keeps_grace_for_a_delayed_manual_edge_resize() {
    for pointer_moved in [false, true] {
        let mut harness = three_columns();
        let start = frame(harness.world(), 0);
        let edge = Origin::new(start.max.x - 1, start.center().y);
        press_at(&mut harness, edge);
        harness.advance(FRAME);
        harness.mock_state.set_left_button_down(false);
        if pointer_moved {
            harness.world().write_message(Event::MouseMoved {
                point: cg(edge + IVec2::new(60, 0)),
                delta_y: 0,
                timestamp: std::time::Instant::now(),
                modifiers: Modifiers::empty(),
            });
            harness.advance(ms(150));
        }
        let tile = IRect::new(0, 20, 512, 768);
        macos_tile(&mut harness, 0, tile);
        harness.advance(SETTLE);
        assert_eq!(frame(harness.world(), 0), tile);
        macos_tile(&mut harness, 0, IRect::new(0, 20, 512, 394));
        harness.advance(SETTLE);
        assert_eq!(
            frame(harness.world(), 0),
            tile,
            "release grace must expire for subsequent macOS tiling"
        );
    }
}

#[test]
fn early_display_activation_keeps_a_refused_drag_in_its_source() {
    for native_tabs in [false, true] {
        let mut harness = two_displays("[options]\nstack_limit = 1\n", EXT_DISPLAY_HEIGHT);
        let grabbed = if native_tabs {
            add_native_tab(&mut harness, 2, 3);
            3
        } else {
            2
        };
        let source = layout_on(harness.world(), TEST_WORKSPACE_ID);
        let members = source[2].clone();
        let point = middle_of(harness.world(), 100, 900);
        press_and_drag(&mut harness, grabbed, point);
        harness.mock_state.set_left_button_down(false);
        for member in members {
            macos_moves_to_ext(&mut harness, member);
        }
        harness.advance(ms(100));
        assert_eq!(layout_on(harness.world(), TEST_WORKSPACE_ID), source);
        release(&mut harness, point);
        harness.advance(SETTLE);
        assert_eq!(layout_on(harness.world(), TEST_WORKSPACE_ID), source);
        assert_eq!(
            layout_on(harness.world(), EXT_WORKSPACE_ID),
            vec![vec![100]]
        );
    }
}

#[test]
fn a_late_accessibility_element_keeps_a_cross_display_drop() {
    let mut harness = two_displays("", EXT_DISPLAY_HEIGHT);
    let point = middle_of(harness.world(), 100, 900);
    press_and_drag(&mut harness, 2, point);
    release(&mut harness, point);
    harness
        .mock_state
        .os_transfer_window_late(2, EXT_WORKSPACE_ID);
    harness.mock_state.os_activate_display(EXT_DISPLAY_ID);
    harness.advance(ms(400));
    harness.mock_state.os_list_window(2);
    harness.advance(SETTLE);
    assert_eq!(
        layout_on(harness.world(), EXT_WORKSPACE_ID),
        vec![vec![100, 2]]
    );
    assert_eq!(
        layout_on(harness.world(), TEST_WORKSPACE_ID),
        vec![vec![0], vec![1]]
    );
}

#[test]
fn a_batched_gesture_and_display_activation_keep_a_refused_drag_in_its_source() {
    let mut harness = two_displays("[options]\nstack_limit = 1\n", EXT_DISPLAY_HEIGHT);
    let start = frame(harness.world(), 2);
    let press = grab(start);
    let point = middle_of(harness.world(), 100, 900);
    press_at(&mut harness, press);
    for at in 1..=6 {
        let sample = press + (point - press) * at / 6;
        harness.world().write_message(mouse_dragged(sample));
        harness
            .mock_state
            .os_move_window(2, start.min + (sample - press));
        for event in harness.mock_state.drain_events() {
            harness.world().write_message(event);
        }
    }
    harness.mock_state.set_left_button_down(false);
    macos_moves_to_ext(&mut harness, 2);
    for event in harness.mock_state.drain_events() {
        harness.world().write_message(event);
    }
    harness.world().write_message(mouse_up(point));
    harness.advance(SETTLE);
    assert_eq!(
        layout_on(harness.world(), TEST_WORKSPACE_ID),
        vec![vec![0], vec![1], vec![2]]
    );
    assert_eq!(
        layout_on(harness.world(), EXT_WORKSPACE_ID),
        vec![vec![100]]
    );
}

#[test]
fn early_display_activation_preserves_the_width_ratio_of_a_new_column_and_its_native_tabs() {
    for native_tabs in [false, true] {
        let mut harness = two_displays("[options]\nstack_limit = 1\n", EXT_DISPLAY_HEIGHT);
        let grabbed = if native_tabs {
            add_native_tab(&mut harness, 2, 3);
            3
        } else {
            2
        };
        let members = layout_on(harness.world(), TEST_WORKSPACE_ID)[2].clone();
        let start = frame(harness.world(), grabbed);
        let target = frame(harness.world(), 100);
        let point = Origin::new(target.max.x - 20, 600);
        press_and_drag(&mut harness, grabbed, point);
        harness.mock_state.set_left_button_down(false);
        for &member in &members {
            macos_moves_to_ext(&mut harness, member);
        }
        harness.advance(ms(100));
        assert_eq!(layout_on(harness.world(), TEST_WORKSPACE_ID)[2], members);
        release(&mut harness, point);
        harness.advance(SETTLE);
        assert_eq!(
            layout_on(harness.world(), EXT_WORKSPACE_ID),
            vec![vec![100], members.clone()]
        );
        let expected = crate::util::round_px(
            f64::from(start.width()) / f64::from(TEST_DISPLAY_WIDTH) * f64::from(EXT_DISPLAY_WIDTH),
        );
        for member in members {
            assert_eq!(frame(harness.world(), member).width(), expected);
        }
    }
}

#[test]
fn native_batch_migration_of_other_windows_keeps_the_held_window_in_its_source() {
    let mut harness = two_displays("[options]\nstack_limit = 1\n", EXT_DISPLAY_HEIGHT);
    let point = middle_of(harness.world(), 100, 900);
    press_and_drag(&mut harness, 2, point);
    harness.mock_state.set_left_button_down(false);
    for id in [0, 1, 2] {
        macos_moves_to_ext(&mut harness, id);
    }
    harness.advance(ms(100));
    assert_eq!(layout_on(harness.world(), TEST_WORKSPACE_ID), vec![vec![2]]);
    let moved = harness
        .world()
        .query::<&LayoutStrip>()
        .iter(harness.world())
        .filter(|strip| strip.id() == EXT_WORKSPACE_ID)
        .map(|strip| strip.all_windows().len())
        .sum::<usize>();
    assert_eq!(
        moved, 3,
        "the native batch still moves windows 0 and 1 beside external 100"
    );
    release(&mut harness, point);
    harness.advance(SETTLE);
    let count = harness
        .world()
        .query::<&LayoutStrip>()
        .iter(harness.world())
        .map(|strip| strip.all_windows().len())
        .sum::<usize>();
    assert_eq!(
        count, 4,
        "the drop keeps every managed window in the layout"
    );
}

#[test]
fn review_lost_resize_release_expires_without_followup_events() {
    let mut harness = three_columns();
    let start = frame(harness.world(), 0);
    press_at(&mut harness, Origin::new(start.max.x - 1, start.center().y));
    harness.advance(FRAME);
    harness.mock_state.set_left_button_down(false);
    harness.advance(ms(2000));
    macos_tile(&mut harness, 0, IRect::new(0, 20, 512, 768));
    harness.advance(SETTLE);
    assert_eq!(
        frame(harness.world(), 0),
        start,
        "a later native tile must restore after the lost-release grace expires"
    );
}

#[test]
fn fresh_native_migration_after_a_drop_applies_without_a_deadline() {
    for before_expiry in [false, true] {
        let mut harness = two_displays("", EXT_DISPLAY_HEIGHT);
        let point = middle_of(harness.world(), 0, 600);
        press_and_drag(&mut harness, 2, point);
        release(&mut harness, point);
        harness.advance(if before_expiry { ms(100) } else { SETTLE });
        let body = frame(harness.world(), 2).center();
        press_at(&mut harness, body);
        harness.advance(FRAME);
        release(&mut harness, body);
        assert_eq!(drag_state(harness.world()), DragState::Idle);
        let entity = harness
            .world()
            .query::<(Entity, &Window)>()
            .iter(harness.world())
            .find_map(|(entity, window)| (window.id() == 2).then_some(entity))
            .unwrap();
        assert!(
            harness
                .world()
                .get::<crate::ecs::RepositionMarker>(entity)
                .is_none()
        );
        assert!(
            harness
                .world()
                .get::<crate::ecs::ResizeMarker>(entity)
                .is_none()
        );
        macos_moves_to_ext(&mut harness, 2);
        harness.advance(ms(2000));
        assert_eq!(
            layout_on(harness.world(), EXT_WORKSPACE_ID),
            vec![vec![100], vec![2]],
            "before_expiry={before_expiry}"
        );
        assert_eq!(
            layout_on(harness.world(), TEST_WORKSPACE_ID),
            vec![vec![0], vec![1]],
            "before_expiry={before_expiry}"
        );
    }
}

#[test]
fn review_display_reconciliation_preserves_refused_drag_source() {
    let mut harness = two_displays("[options]\nstack_limit = 1\n", EXT_DISPLAY_HEIGHT);
    let source = layout_on(harness.world(), TEST_WORKSPACE_ID);
    let point = middle_of(harness.world(), 100, 900);
    press_and_drag(&mut harness, 2, point);
    macos_moves_to_ext(&mut harness, 2);
    harness.world().write_message(Event::DisplayConfigured {
        display_id: EXT_DISPLAY_ID,
    });
    harness.advance(ms(450));
    assert_eq!(
        layout_on(harness.world(), TEST_WORKSPACE_ID),
        source,
        "display reconciliation must not migrate the held window before a refused drop"
    );
    release(&mut harness, point);
    harness.advance(SETTLE);
    assert_eq!(layout_on(harness.world(), TEST_WORKSPACE_ID), source);
    assert_eq!(
        layout_on(harness.world(), EXT_WORKSPACE_ID),
        vec![vec![100]]
    );
}

fn window_entity(harness: &mut TestHarness, id: WinID) -> Entity {
    harness
        .world()
        .query::<(Entity, &Window)>()
        .iter(harness.world())
        .find_map(|(entity, window)| (window.id() == id).then_some(entity))
        .unwrap()
}

fn refused_return_with_native_echo() -> TestHarness {
    let mut harness = two_displays("[options]\nstack_limit = 1\n", EXT_DISPLAY_HEIGHT);
    let point = middle_of(harness.world(), 100, 900);
    press_and_drag(&mut harness, 2, point);
    macos_moves_to_ext(&mut harness, 2);
    harness.advance(FRAME * 3);
    release(&mut harness, point);
    harness.advance(SETTLE);
    assert_eq!(
        layout_on(harness.world(), TEST_WORKSPACE_ID),
        vec![vec![0], vec![1], vec![2]]
    );
    harness
}

#[test]
fn deferred_activation_requeries_after_a_press_is_cancelled_without_another_activation() {
    let mut harness = two_displays("", EXT_DISPLAY_HEIGHT);
    let start = frame(harness.world(), 2);
    press_at(&mut harness, grab(start));
    harness.advance(FRAME);
    macos_moves_to_ext(&mut harness, 2);
    harness.advance(FRAME * 3);
    assert_eq!(
        layout_on(harness.world(), TEST_WORKSPACE_ID),
        vec![vec![0], vec![1], vec![2]]
    );
    let reads = harness.mock_state.membership_reads(EXT_WORKSPACE_ID);
    harness
        .world()
        .write_message(Event::WindowResized { window_id: 2 });
    harness.advance(FRAME);
    release(&mut harness, grab(start));
    harness.advance(FRAME * 3);
    assert!(harness.mock_state.membership_reads(EXT_WORKSPACE_ID) > reads);
    assert_eq!(
        layout_on(harness.world(), EXT_WORKSPACE_ID),
        vec![vec![100], vec![2]]
    );
}

#[test]
fn deferred_activation_uses_the_latest_native_destination() {
    let mut harness = two_displays("", EXT_DISPLAY_HEIGHT);
    let start = frame(harness.world(), 2);
    press_at(&mut harness, grab(start));
    harness.advance(FRAME);
    macos_moves_to_ext(&mut harness, 2);
    harness.advance(FRAME * 3);
    harness
        .mock_state
        .update_window(2, |window| window.workspace_id = TEST_WORKSPACE_ID);
    harness
        .world()
        .write_message(Event::WindowResized { window_id: 2 });
    harness.advance(SETTLE);
    assert_eq!(
        layout_on(harness.world(), TEST_WORKSPACE_ID),
        vec![vec![0], vec![1], vec![2]]
    );
    assert_eq!(
        layout_on(harness.world(), EXT_WORKSPACE_ID),
        vec![vec![100]]
    );
}

#[test]
fn verified_return_suppresses_duplicate_old_membership_without_a_deadline() {
    let mut harness = refused_return_with_native_echo();
    for _ in 0..3 {
        harness.world().write_message(Event::SpaceChanged);
        harness.advance(ms(1000));
    }
    assert_eq!(
        layout_on(harness.world(), TEST_WORKSPACE_ID),
        vec![vec![0], vec![1], vec![2]]
    );
    assert_eq!(
        layout_on(harness.world(), EXT_WORKSPACE_ID),
        vec![vec![100]]
    );
}

#[test]
fn verified_return_allows_a_changed_native_frame_without_new_pointer_input() {
    let mut harness = refused_return_with_native_echo();
    harness.mock_state.update_window(2, |window| {
        window.frame.min.x += 300;
        window.frame.max.x += 300;
    });
    harness.world().write_message(Event::SpaceChanged);
    harness.advance(SETTLE);
    assert_eq!(
        layout_on(harness.world(), EXT_WORKSPACE_ID),
        vec![vec![100], vec![2]]
    );
}

#[test]
fn verified_return_survives_later_engine_scroll_and_resize() {
    let mut harness = refused_return_with_native_echo();
    let entity = window_entity(&mut harness, 2);
    let strip = harness
        .world()
        .query::<(Entity, &LayoutStrip)>()
        .iter(harness.world())
        .find_map(|(entity, strip)| (strip.id() == TEST_WORKSPACE_ID).then_some(entity))
        .unwrap();
    harness
        .world()
        .get_mut::<crate::ecs::Position>(strip)
        .unwrap()
        .0
        .x -= 100;
    harness.advance(SETTLE);
    let size = harness.world().get::<crate::ecs::Bounds>(entity).unwrap().0;
    harness
        .world()
        .entity_mut(entity)
        .insert(crate::ecs::ResizeMarker(size.with_x(size.x + 50)));
    harness.advance(SETTLE);
    harness.world().write_message(Event::SpaceChanged);
    harness.advance(SETTLE);
    assert_eq!(
        layout_on(harness.world(), TEST_WORKSPACE_ID),
        vec![vec![0], vec![1], vec![2]]
    );
}

#[test]
fn a_press_during_late_handle_recovery_supersedes_the_old_placement() {
    let mut harness = two_displays("[options]\nstack_limit = 1\n", EXT_DISPLAY_HEIGHT);
    let point = middle_of(harness.world(), 100, 900);
    press_and_drag(&mut harness, 2, point);
    release(&mut harness, point);
    harness
        .mock_state
        .os_transfer_window_late(2, EXT_WORKSPACE_ID);
    harness.mock_state.os_activate_display(EXT_DISPLAY_ID);
    harness.advance(ms(100));
    let entity = window_entity(&mut harness, 2);
    assert!(
        harness
            .world()
            .get::<crate::ecs::AwaitingHandle>(entity)
            .is_some()
    );
    let body = frame(harness.world(), 2).center();
    harness.world().write_message(Event::MouseDown {
        point: crate::manager::origin_to(body),
        button: MouseButton::Left,
        window_id: Some(2),
        clicks: 1,
        hold: None,
        modifiers: Modifiers::empty(),
    });
    harness.advance(FRAME);
    release(&mut harness, body);
    harness.mock_state.os_list_window(2);
    harness.advance(SETTLE);
    assert_eq!(
        layout_on(harness.world(), EXT_WORKSPACE_ID),
        vec![vec![100], vec![2]]
    );
}

#[test]
fn a_failed_return_releases_membership_after_native_verification_fails() {
    let mut harness = two_displays("[options]\nstack_limit = 1\n", EXT_DISPLAY_HEIGHT);
    let point = middle_of(harness.world(), 100, 900);
    press_and_drag(&mut harness, 2, point);
    macos_moves_to_ext(&mut harness, 2);
    harness
        .mock_state
        .update_window(2, |window| window.dropped_positions = 1000);
    release(&mut harness, point);
    harness.advance(ms(2000));
    assert_eq!(
        layout_on(harness.world(), EXT_WORKSPACE_ID),
        vec![vec![100], vec![2]]
    );
}

#[test]
fn native_query_failure_backs_off_suspends_and_wakes_on_a_fresh_signal() {
    let mut harness = two_displays("", EXT_DISPLAY_HEIGHT);
    harness
        .mock_state
        .fail_membership_reads(EXT_WORKSPACE_ID, 1000);
    macos_moves_to_ext(&mut harness, 2);
    harness.advance(ms(3000));
    let reads = harness.mock_state.membership_reads(EXT_WORKSPACE_ID);
    harness.advance(ms(3000));
    assert_eq!(harness.mock_state.membership_reads(EXT_WORKSPACE_ID), reads);
    assert_eq!(
        layout_on(harness.world(), TEST_WORKSPACE_ID),
        vec![vec![0], vec![1], vec![2]]
    );
    harness
        .mock_state
        .fail_membership_reads(EXT_WORKSPACE_ID, 0);
    harness.world().write_message(Event::SpaceChanged);
    harness.advance(SETTLE);
    assert_eq!(
        layout_on(harness.world(), EXT_WORKSPACE_ID),
        vec![vec![100], vec![2]]
    );
}

#[test]
fn fresh_activation_migrates_unrelated_windows_while_another_group_remains_held() {
    let mut harness = two_displays("", EXT_DISPLAY_HEIGHT);
    let point = middle_of(harness.world(), 100, 900);
    press_and_drag(&mut harness, 2, point);
    macos_moves_to_ext(&mut harness, 2);
    harness.advance(FRAME * 3);
    macos_moves_to_ext(&mut harness, 0);
    harness.world().write_message(Event::SpaceChanged);
    harness.advance(FRAME * 3);
    assert_eq!(
        layout_on(harness.world(), TEST_WORKSPACE_ID),
        vec![vec![1], vec![2]]
    );
    assert_eq!(
        layout_on(harness.world(), EXT_WORKSPACE_ID),
        vec![vec![100], vec![0]]
    );
}

#[test]
fn one_native_tab_report_cannot_extract_another_held_tab() {
    let mut harness = two_displays("[options]\nstack_limit = 1\n", EXT_DISPLAY_HEIGHT);
    add_native_tab(&mut harness, 2, 3);
    let source = layout_on(harness.world(), TEST_WORKSPACE_ID);
    let point = middle_of(harness.world(), 100, 900);
    press_and_drag(&mut harness, 3, point);
    macos_moves_to_ext(&mut harness, 2);
    harness.world().write_message(Event::DisplayConfigured {
        display_id: EXT_DISPLAY_ID,
    });
    harness.advance(ms(450));
    assert_eq!(layout_on(harness.world(), TEST_WORKSPACE_ID), source);
    release(&mut harness, point);
    harness.advance(SETTLE);
    assert_eq!(layout_on(harness.world(), TEST_WORKSPACE_ID), source);
}

#[test]
fn removing_a_group_member_during_placement_does_not_keep_other_windows_owned() {
    let mut harness = two_displays("[options]\nstack_limit = 1\n", EXT_DISPLAY_HEIGHT);
    add_native_tab(&mut harness, 2, 3);
    let point = middle_of(harness.world(), 100, 900);
    press_and_drag(&mut harness, 3, point);
    release(&mut harness, point);
    harness
        .mock_state
        .os_transfer_window_late(3, EXT_WORKSPACE_ID);
    harness.advance(ms(100));
    harness.mock_state.os_close_window(3);
    let entity = window_entity(&mut harness, 3);
    harness.world().despawn(entity);
    macos_moves_to_ext(&mut harness, 2);
    harness.advance(SETTLE);
    assert_eq!(
        layout_on(harness.world(), TEST_WORKSPACE_ID),
        vec![vec![0], vec![1]]
    );
    assert_eq!(
        layout_on(harness.world(), EXT_WORKSPACE_ID),
        vec![vec![100], vec![2]]
    );
}

#[test]
fn a_deferred_activation_follows_a_different_live_space_on_replay() {
    let mut harness = two_displays("", EXT_DISPLAY_HEIGHT);
    let third_space = EXT_WORKSPACE_ID + 1;
    let display = harness
        .world()
        .query::<(Entity, &crate::manager::Display)>()
        .iter(harness.world())
        .find_map(|(entity, display)| (display.id() == EXT_DISPLAY_ID).then_some(entity))
        .unwrap();
    harness.world().spawn((
        LayoutStrip::new(third_space, 0),
        ChildOf(display),
        crate::ecs::Position(Origin::new(TEST_DISPLAY_WIDTH, 0)),
        crate::ecs::SelectedVirtualMarker,
    ));
    let start = frame(harness.world(), 2);
    press_at(&mut harness, grab(start));
    harness.advance(FRAME);
    macos_moves_to_ext(&mut harness, 2);
    harness.advance(FRAME * 3);
    harness
        .mock_state
        .update_window(2, |window| window.workspace_id = third_space);
    harness
        .world()
        .write_message(Event::WindowResized { window_id: 2 });
    harness.advance(FRAME);
    release(&mut harness, grab(start));
    harness.advance(SETTLE);
    let entity = window_entity(&mut harness, 2);
    assert!(
        harness
            .world()
            .query::<&LayoutStrip>()
            .iter(harness.world())
            .any(|strip| strip.id() == third_space && strip.contains(entity))
    );
    assert_eq!(
        layout_on(harness.world(), EXT_WORKSPACE_ID),
        vec![vec![100]]
    );
}

#[test]
fn a_new_resize_press_after_idle_grace_keeps_manual_resize_classification() {
    let mut harness = three_columns();
    let start = frame(harness.world(), 0);
    press_at(&mut harness, Origin::new(start.max.x - 1, start.center().y));
    harness.advance(FRAME);
    harness.mock_state.set_left_button_down(false);
    harness.advance(ms(2000));
    press_at(&mut harness, Origin::new(start.max.x - 1, start.center().y));
    harness.advance(FRAME);
    macos_tile(&mut harness, 0, IRect::new(0, 20, 512, 768));
    release(&mut harness, Origin::new(511, start.center().y));
    harness.advance(ms(100));
    assert_eq!(frame(harness.world(), 0).width(), 512);
}

#[test]
fn a_later_native_move_of_a_returned_window_applies() {
    let mut harness = refused_return_with_native_echo();
    harness
        .mock_state
        .update_window(2, |window| window.workspace_id = TEST_WORKSPACE_ID);
    harness.world().write_message(Event::SpaceChanged);
    harness.advance(FRAME * 3);
    macos_moves_to_ext(&mut harness, 2);
    harness.world().write_message(Event::SpaceChanged);
    harness.advance(SETTLE);
    assert_eq!(
        layout_on(harness.world(), EXT_WORKSPACE_ID),
        vec![vec![100], vec![2]]
    );
}

#[test]
fn failed_native_frame_readback_cannot_acknowledge_a_return() {
    let mut harness = two_displays("[options]\nstack_limit = 1\n", EXT_DISPLAY_HEIGHT);
    let point = middle_of(harness.world(), 100, 900);
    press_and_drag(&mut harness, 2, point);
    macos_moves_to_ext(&mut harness, 2);
    release(&mut harness, point);
    harness
        .mock_state
        .update_window(2, |window| window.frame_read_failures = 255);
    harness.advance(ms(1500));
    assert_eq!(
        layout_on(harness.world(), EXT_WORKSPACE_ID),
        vec![vec![100], vec![2]]
    );
}

#[test]
fn append_to_a_display_without_a_strip_finishes_its_pending_placement() {
    use bevy::ecs::system::RunSystemOnce;
    for native_tabs in [false, true] {
        let mut harness = TestHarness::new()
            .with_display(
                EXT_DISPLAY_ID,
                ext_bounds(EXT_DISPLAY_HEIGHT),
                vec![EXT_WORKSPACE_ID],
            )
            .with_windows(3);
        harness.settle();
        harness.advance(SETTLE);
        if native_tabs {
            add_native_tab(&mut harness, 0, 3);
        }
        let expected = layout_on(harness.world(), TEST_WORKSPACE_ID)[0].clone();
        let strips: Vec<_> = harness
            .world()
            .query::<(Entity, &LayoutStrip)>()
            .iter(harness.world())
            .filter_map(|(entity, strip)| (strip.id() == EXT_WORKSPACE_ID).then_some(entity))
            .collect();
        for strip in strips {
            harness.world().despawn(strip);
        }
        harness.world().write_message(Event::Command {
            command: Command::Window(Operation::ToNextDisplay(crate::commands::MoveFocus::Follow)),
        });
        harness.advance(SETTLE);
        assert!(
            !layout_on(harness.world(), TEST_WORKSPACE_ID)
                .iter()
                .flatten()
                .any(|id| *id == 0)
        );
        assert!(ext_bounds(EXT_DISPLAY_HEIGHT).contains(frame(harness.world(), 0).center()));
        let active = harness
            .world()
            .run_system_once(|activity: crate::ecs::params::FrameActivity| activity.mid_frame())
            .unwrap();
        assert!(
            !active,
            "the empty-display append must finish without a target strip"
        );
        harness.world().write_message(Event::SpaceChanged);
        harness.advance(ms(2000));
        assert!(
            !layout_on(harness.world(), TEST_WORKSPACE_ID)
                .iter()
                .flatten()
                .any(|id| expected.contains(id))
        );
        harness.mock_state.os_activate_display(EXT_DISPLAY_ID);
        harness.advance(FRAME * 3);
        harness.world().write_message(Event::SpaceCreated {
            space_id: EXT_WORKSPACE_ID,
        });
        harness.advance(FRAME * 3);
        harness.mock_state.os_activate_display(TEST_DISPLAY_ID);
        harness.advance(FRAME * 3);
        assert!(
            !layout_on(harness.world(), TEST_WORKSPACE_ID)
                .iter()
                .flatten()
                .any(|id| expected.contains(id))
        );
        for member in &expected {
            macos_moves_to_ext(&mut harness, *member);
        }
        harness.advance(SETTLE);
        assert_eq!(layout_on(harness.world(), EXT_WORKSPACE_ID), vec![expected]);
    }
}

#[test]
fn an_external_resize_keeps_a_returned_window_on_its_display() {
    let mut harness = refused_return_with_native_echo();
    let old = frame(harness.world(), 2);
    harness
        .mock_state
        .os_resize_window(2, old.size().with_x(old.width() + 73));
    harness.advance(FRAME * 3);
    harness.world().write_message(Event::SpaceChanged);
    harness.advance(SETTLE);
    assert_eq!(
        layout_on(harness.world(), TEST_WORKSPACE_ID),
        vec![vec![0], vec![1], vec![2]]
    );
    assert_eq!(
        layout_on(harness.world(), EXT_WORKSPACE_ID),
        vec![vec![100]]
    );
}

#[test]
fn a_closed_window_stays_removed_until_a_fresh_creation_reuses_its_id() {
    let mut harness = two_displays("", EXT_DISPLAY_HEIGHT);
    let removed = window_entity(&mut harness, 2);
    let old_frame = frame(harness.world(), 2);
    let element = harness.world().get::<Window>(removed).unwrap().element();
    harness
        .mock_state
        .fail_membership_reads(TEST_WORKSPACE_ID, 1);
    harness.world().write_message(Event::WindowDestroyed {
        window_id: 2,
        source: crate::events::DestroySource::Accessibility { element },
    });
    harness.advance(SETTLE);
    harness.world().write_message(Event::SpaceChanged);
    harness.advance(SETTLE);
    assert!(
        harness
            .world()
            .query::<&Window>()
            .iter(harness.world())
            .all(|window| window.id() != 2),
        "warm native and AX lists cannot recreate an authoritative close"
    );

    let replacement =
        harness
            .mock_state
            .spawn_window(TEST_PROCESS_ID, TEST_WORKSPACE_ID, 2, old_frame);
    harness
        .world()
        .trigger(crate::ecs::SpawnWindowTrigger(vec![replacement]));
    harness.advance(SETTLE);
    assert_ne!(window_entity(&mut harness, 2), removed);
    macos_moves_to_ext(&mut harness, 2);
    harness.advance(SETTLE);
    assert_eq!(
        layout_on(harness.world(), EXT_WORKSPACE_ID),
        vec![vec![100], vec![2]]
    );
}

fn click(harness: &mut TestHarness, at: Origin) {
    press_at(harness, at);
    harness.advance(FRAME);
    release(harness, at);
}

fn membership_reads(harness: &TestHarness) -> usize {
    harness.mock_state.membership_reads(TEST_WORKSPACE_ID)
        + harness.mock_state.membership_reads(EXT_WORKSPACE_ID)
}

#[test]
fn a_click_on_a_returned_window_keeps_it_on_its_display() {
    let mut harness = refused_return_with_native_echo();
    let body = frame(harness.world(), 2).center();
    click(&mut harness, body);
    harness.advance(SETTLE);
    assert_eq!(
        layout_on(harness.world(), TEST_WORKSPACE_ID),
        vec![vec![0], vec![1], vec![2]]
    );
    assert_eq!(
        layout_on(harness.world(), EXT_WORKSPACE_ID),
        vec![vec![100]]
    );
}

#[test]
fn clicks_read_no_native_membership_and_leave_other_windows_in_place() {
    let mut harness = two_displays("", EXT_DISPLAY_HEIGHT);
    harness
        .mock_state
        .update_window(1, |window| window.quirks.on_all_spaces = true);
    let reads = membership_reads(&harness);
    for _ in 0..5 {
        let body = frame(harness.world(), 0).center();
        click(&mut harness, body);
        harness.advance(ms(200));
    }
    assert_eq!(
        layout_on(harness.world(), TEST_WORKSPACE_ID),
        vec![vec![0], vec![1], vec![2]]
    );
    assert_eq!(
        layout_on(harness.world(), EXT_WORKSPACE_ID),
        vec![vec![100]]
    );
    assert_eq!(membership_reads(&harness), reads);
}

#[test]
fn an_edge_resize_from_a_shared_column_boundary_keeps_the_users_size() {
    // A press just inside the right column, named by the window server, and
    // a press on the boundary that names no window, as in a padded gap.
    for named in [true, false] {
        let mut harness = three_columns();
        let left = frame(harness.world(), 0);
        let right = frame(harness.world(), 1);
        let press = if named {
            Origin::new(right.min.x + 2, left.center().y)
        } else {
            Origin::new(left.max.x, left.center().y)
        };
        harness.mock_state.set_left_button_down(true);
        let window_id = named.then_some(1);
        if named {
            assert_eq!(harness.mock_state.window_at(press), window_id);
        }
        harness.world().write_message(Event::MouseDown {
            point: cg(press),
            modifiers: Modifiers::empty(),
            button: MouseButton::Left,
            window_id,
            clicks: 1,
            hold: None,
        });
        harness.advance(FRAME);
        let tile = IRect::new(0, 20, 512, 768);
        macos_tile(&mut harness, 0, tile);
        harness.advance(ms(200));
        assert_eq!(frame(harness.world(), 0), tile, "named={named}");
    }
}

#[test]
fn layout_changes_after_a_returned_drop_read_no_native_membership() {
    let mut harness = refused_return_with_native_echo();
    let reads = membership_reads(&harness);
    for swap in 0..10 {
        let direction = if swap % 2 == 0 {
            Direction::West
        } else {
            Direction::East
        };
        harness.world().write_message(Event::Command {
            command: Command::Window(Operation::Swap(direction)),
        });
        harness.advance(ms(100));
    }
    assert_eq!(membership_reads(&harness), reads);
}

fn has_window(harness: &mut TestHarness, id: WinID) -> bool {
    harness
        .world()
        .query::<&Window>()
        .iter(harness.world())
        .any(|window| window.id() == id)
}

#[test]
fn a_window_closed_while_its_handle_was_late_returns_once_the_app_lists_it() {
    let mut harness = two_displays("", EXT_DISPLAY_HEIGHT);
    crate::assert_focused!(harness.world(), 0);
    harness
        .mock_state
        .os_transfer_window_late(2, TEST_WORKSPACE_ID);
    harness.advance(SETTLE);
    assert!(
        !has_window(&mut harness, 2),
        "the handle recovery gave up and closed the window"
    );
    crate::assert_focused!(harness.world(), 0);
    harness.mock_state.os_list_window(2);
    harness.world().write_message(Event::SpaceChanged);
    harness.advance(SETTLE);
    assert!(has_window(&mut harness, 2));
    assert_eq!(
        layout_on(harness.world(), TEST_WORKSPACE_ID),
        vec![vec![0], vec![2], vec![1]],
        "the recovered window inserts after the still-focused window 0"
    );
}

#[test]
fn an_ignored_native_window_is_checked_again_after_a_while() {
    let mut harness = two_displays("", EXT_DISPLAY_HEIGHT);
    harness.mock_state.spawn_window(
        TEST_PROCESS_ID,
        TEST_WORKSPACE_ID,
        7,
        IRect::new(100, 20, 500, 768),
    );
    harness
        .mock_state
        .update_window(7, |window| window.ax.unlisted = true);
    harness.world().write_message(Event::SpaceChanged);
    harness.advance(SETTLE);
    assert!(!has_window(&mut harness, 7));
    harness.mock_state.os_list_window(7);
    harness.advance(ms(60_000));
    harness.world().write_message(Event::SpaceChanged);
    harness.advance(SETTLE);
    assert!(has_window(&mut harness, 7));
}

#[test]
fn a_stale_report_for_the_display_beside_a_parked_column_changes_nothing() {
    let ext = ext_bounds(EXT_DISPLAY_HEIGHT);
    let mut harness = TestHarness::new()
        .with_display(EXT_DISPLAY_ID, ext, vec![EXT_WORKSPACE_ID])
        .with_windows(4)
        .with_workspace_window(100, EXT_WORKSPACE_ID, |window| {
            window.frame = IRect::new(ext.min.x + 100, 20, ext.min.x + 900, ext.max.y);
        });
    harness.settle();
    harness.advance(SETTLE);
    let parked = frame(harness.world(), 3);
    assert!(
        parked.min.y >= TEST_DISPLAY_HEIGHT - TEST_BOTTOM_KEEP && parked.intersect(ext).is_empty(),
        "window 3 tucks below its display, off the external display: {parked:?}"
    );
    let source = layout_on(harness.world(), TEST_WORKSPACE_ID);
    assert!(source.iter().flatten().any(|id| *id == 3));

    harness
        .mock_state
        .update_window(3, |window| window.workspace_id = EXT_WORKSPACE_ID);
    harness.mock_state.os_activate_display(EXT_DISPLAY_ID);
    harness.advance(SETTLE);
    assert_eq!(layout_on(harness.world(), TEST_WORKSPACE_ID), source);
    assert_eq!(
        layout_on(harness.world(), EXT_WORKSPACE_ID),
        vec![vec![100]]
    );
}

#[test]
fn a_window_that_refuses_its_size_stays_on_its_display() {
    let ext = ext_bounds(EXT_DISPLAY_HEIGHT);
    let mut harness = TestHarness::new()
        .with_display(EXT_DISPLAY_ID, ext, vec![EXT_WORKSPACE_ID])
        .with_windows(2)
        .with_workspace_window(100, EXT_WORKSPACE_ID, |window| {
            window.frame = IRect::new(ext.min.x + 100, 20, ext.min.x + 900, ext.max.y);
        });
    harness.settle();
    harness.advance(SETTLE);
    let source = layout_on(harness.world(), TEST_WORKSPACE_ID);
    let placed = frame(harness.world(), 1);
    assert!(!ext.contains(placed.center()), "{placed:?}");

    // The app keeps a larger size at the origin the engine wrote, so the
    // window's center lands on the external display and macOS lists it there.
    let width = 2 * (ext.min.x - placed.min.x) + 200;
    harness.mock_state.update_window(1, |window| {
        window.frame = IRect::new(
            placed.min.x,
            placed.min.y,
            placed.min.x + width,
            placed.max.y,
        );
        window.workspace_id = EXT_WORKSPACE_ID;
    });
    harness.mock_state.os_activate_display(EXT_DISPLAY_ID);
    harness.advance(SETTLE);
    assert_eq!(layout_on(harness.world(), TEST_WORKSPACE_ID), source);
    assert_eq!(
        layout_on(harness.world(), EXT_WORKSPACE_ID),
        vec![vec![100]]
    );
}

#[test]
fn a_returned_window_parked_past_the_outer_edge_ignores_a_stale_report() {
    let config = crate::config::Config::try_from("[options]\nstack_limit = 1\n").unwrap();
    let ext = ext_bounds(EXT_DISPLAY_HEIGHT);
    let mut harness = TestHarness::new()
        .with_config(config)
        .with_display(EXT_DISPLAY_ID, ext, vec![EXT_WORKSPACE_ID])
        .with_windows(5)
        .with_workspace_window(100, EXT_WORKSPACE_ID, |window| {
            window.frame = IRect::new(ext.min.x + 100, 20, ext.min.x + 900, ext.max.y);
        });
    harness.settle();
    harness.advance(SETTLE);
    let source = layout_on(harness.world(), TEST_WORKSPACE_ID);
    assert_eq!(source.len(), 5);

    let point = middle_of(harness.world(), 100, 900);
    press_and_drag(&mut harness, 0, point);
    macos_moves_to_ext(&mut harness, 0);
    harness.advance(FRAME * 3);
    release(&mut harness, point);
    harness.advance(SETTLE);
    assert_eq!(layout_on(harness.world(), TEST_WORKSPACE_ID), source);

    harness.mock_state.os_activate_display(TEST_DISPLAY_ID);
    harness.advance(FRAME * 3);
    harness.world().write_message(Event::Command {
        command: Command::Window(Operation::Focus(Direction::Last)),
    });
    harness.advance(SETTLE);
    let parked = frame(harness.world(), 0);
    assert!(
        parked.center().x < 0,
        "window 0 parks past the outer edge: {parked:?}"
    );

    harness.mock_state.os_activate_display(EXT_DISPLAY_ID);
    harness.advance(SETTLE);
    assert_eq!(layout_on(harness.world(), TEST_WORKSPACE_ID), source);
    assert_eq!(
        layout_on(harness.world(), EXT_WORKSPACE_ID),
        vec![vec![100]]
    );
}

#[test]
fn a_warm_listed_closed_window_asks_only_its_own_app() {
    const OTHER_APP: i32 = TEST_PROCESS_ID + 1;
    let mut harness =
        two_displays("", EXT_DISPLAY_HEIGHT).with_app(OTHER_APP, "other", "Other", |_| {});
    harness.advance(SETTLE);
    let removed = window_entity(&mut harness, 2);
    let element = harness.world().get::<Window>(removed).unwrap().element();
    harness.world().write_message(Event::WindowDestroyed {
        window_id: 2,
        source: crate::events::DestroySource::Accessibility { element },
    });
    harness.advance(SETTLE);
    assert!(!has_window(&mut harness, 2));
    let reads = harness.mock_state.window_list_reads(OTHER_APP);
    for _ in 0..3 {
        harness.world().write_message(Event::SpaceChanged);
        harness.advance(ms(500));
    }
    assert!(!has_window(&mut harness, 2));
    assert_eq!(harness.mock_state.window_list_reads(OTHER_APP), reads);
}

#[test]
fn a_stale_report_while_a_tucked_column_scrolls_home_changes_nothing() {
    let config = crate::config::Config::try_from("[options]\nanimation_speed = 12.0\n").unwrap();
    let ext = ext_bounds(EXT_DISPLAY_HEIGHT);
    let mut harness = TestHarness::new()
        .with_config(config)
        .with_display(EXT_DISPLAY_ID, ext, vec![EXT_WORKSPACE_ID])
        .with_windows(4)
        .with_workspace_window(100, EXT_WORKSPACE_ID, |window| {
            window.frame = IRect::new(ext.min.x + 100, 20, ext.min.x + 900, ext.max.y);
        });
    harness.settle();
    harness.advance(SETTLE);
    let source = layout_on(harness.world(), TEST_WORKSPACE_ID);
    assert!(frame(harness.world(), 3).intersect(ext).is_empty());

    // macOS lists window 3 in the external space without moving it, and the
    // report arrives while a scroll brings the window back onto its display.
    harness
        .mock_state
        .update_window(3, |window| window.workspace_id = EXT_WORKSPACE_ID);
    harness.world().write_message(Event::Command {
        command: Command::Window(Operation::Focus(Direction::Last)),
    });
    harness.mock_state.os_activate_display(EXT_DISPLAY_ID);
    harness.advance(FRAME);
    let moving = frame(harness.world(), 3);
    assert!(moving.intersect(ext).is_empty(), "{moving:?}");
    harness.advance(SETTLE);
    assert_eq!(layout_on(harness.world(), TEST_WORKSPACE_ID), source);
    assert_eq!(
        layout_on(harness.world(), EXT_WORKSPACE_ID),
        vec![vec![100]]
    );
}

#[test]
fn an_edge_resize_of_a_native_tab_keeps_the_users_size_for_every_tab() {
    let mut harness = three_columns();
    add_native_tab(&mut harness, 0, 3);
    assert_eq!(layout(harness.world())[0].len(), 2, "one tab group");
    // The background tab reports wider frame insets, so its own edge band
    // misses a press on the visible tab's edge.
    let padding = (14, 0);
    harness
        .mock_state
        .update_window(0, |window| window.horizontal_padding = padding.0);
    let start = frame(harness.world(), 3);
    let edge = Origin::new(start.max.x - 1, start.center().y);
    press_at(&mut harness, edge);
    harness.advance(FRAME);
    let tile = IRect::new(0, 20, 512, 768);
    let padded_tile = crate::ecs::systems::padded(tile, padding);
    // The user resizes the visible tab, and the app reports the shared
    // resize for the background tab too.
    macos_tile(&mut harness, 3, tile);
    macos_tile(&mut harness, 0, padded_tile);
    harness.advance(ms(200));
    assert_eq!(frame(harness.world(), 3), tile);
    assert_eq!(frame(harness.world(), 0), padded_tile);
}

#[test]
fn a_real_native_move_during_an_engine_animation_applies() {
    let config = crate::config::Config::try_from("[options]\nanimation_speed = 12.0\n").unwrap();
    let ext = ext_bounds(EXT_DISPLAY_HEIGHT);
    let mut harness = TestHarness::new()
        .with_config(config)
        .with_display(EXT_DISPLAY_ID, ext, vec![EXT_WORKSPACE_ID])
        .with_windows(4)
        .with_workspace_window(100, EXT_WORKSPACE_ID, |window| {
            window.frame = IRect::new(ext.min.x + 100, 20, ext.min.x + 900, ext.max.y);
        });
    harness.settle();
    harness.advance(SETTLE);

    harness.world().write_message(Event::Command {
        command: Command::Window(Operation::Focus(Direction::Last)),
    });
    harness.advance(FRAME);
    let entity = window_entity(&mut harness, 0);
    assert!(
        harness
            .world()
            .get::<crate::ecs::RepositionMarker>(entity)
            .is_some(),
        "the scroll is animating window 0"
    );
    // macOS moves window 0 onto the external display and into its space, and
    // its move and the display change arrive together.
    macos_moves_to_ext(&mut harness, 0);
    harness
        .world()
        .write_message(Event::WindowMoved { window_id: 0 });
    for event in harness.mock_state.drain_events() {
        harness.world().write_message(event);
    }
    harness.advance(SETTLE);
    assert_eq!(
        layout_on(harness.world(), EXT_WORKSPACE_ID),
        vec![vec![100], vec![0]]
    );
    assert_eq!(
        layout_on(harness.world(), TEST_WORKSPACE_ID),
        vec![vec![1], vec![2], vec![3]]
    );
}

#[test]
fn a_neighbor_display_showing_a_fullscreen_space_still_stops_the_edge_scroll() {
    let mut harness = overflowing_right_with_display(ext_bounds(EXT_DISPLAY_HEIGHT));
    // The external display shows a native fullscreen space, which has no
    // managed strip, so the drag snapshot leaves that display out.
    harness
        .mock_state
        .activate_workspace(EXT_DISPLAY_ID, EXT_WORKSPACE_ID + 1, true);
    assert!(!edge_hold_scrolls(
        &mut harness,
        0,
        Origin::new(TEST_DISPLAY_WIDTH - 2, 500)
    ));
}

/// The main display above a smaller, empty display, as on the native rig:
/// 2560x1440 at the origin, and 2048x1332 below it.
fn stacked_displays(config: &str) -> (TestHarness, IRect) {
    let config = crate::config::Config::try_from(config).expect("config parses");
    let lower = IRect::new(182, 1440, 2230, 2772);
    let harness = TestHarness::new().with_config(config);
    harness
        .mock_state
        .set_display_bounds(TEST_DISPLAY_ID, IRect::new(0, 0, 2560, 1440));
    let mut harness = harness
        .with_display(EXT_DISPLAY_ID, lower, vec![EXT_WORKSPACE_ID])
        .with_windows(3);
    harness.settle();
    harness.advance(SETTLE);
    (harness, lower)
}

#[test]
fn a_window_stacked_into_a_new_column_on_a_lower_display_stays_on_that_display() {
    let (mut harness, lower) = stacked_displays("[options]\nstack_limit = 2\n");
    title_drag(
        &mut harness,
        0,
        Origin::new(lower.center().x, lower.min.y + 120),
    );
    assert_eq!(layout_on(harness.world(), EXT_WORKSPACE_ID), vec![vec![0]]);
    let column = frame(harness.world(), 0);
    assert!(lower.contains(column.center()), "{column:?}");

    let bottom = Origin::new(column.center().x, lower.max.y - 100);
    title_drag(&mut harness, 1, bottom);
    assert_eq!(
        layout_on(harness.world(), EXT_WORKSPACE_ID),
        vec![vec![0, 1]]
    );
    let (top, below) = (frame(harness.world(), 0), frame(harness.world(), 1));
    for frame in [top, below] {
        assert!(
            frame.min.y >= lower.min.y && frame.max.y <= lower.max.y,
            "the stack stays inside the lower display: {top:?} {below:?}"
        );
    }
    assert_eq!(top.min.y, column.min.y, "the column top does not move");
}

#[test]
fn an_animated_macos_tile_returns_to_the_slot_it_had_before_the_animation() {
    let quarter = IRect::new(512, 20, 1024, 394);
    let half = IRect::new(0, 20, 512, 768);
    let fill = IRect::new(0, 20, 1024, 768);
    for tile in [half, quarter, fill] {
        let mut harness = three_columns();
        let start = frame(harness.world(), 1);
        // macOS animates the window toward the tile, and reports each step.
        for step in 1..=4 {
            let at = |from: i32, to: i32| from + (to - from) * step / 4;
            let frame = IRect::new(
                at(start.min.x, tile.min.x),
                at(start.min.y, tile.min.y),
                at(start.max.x, tile.max.x),
                at(start.max.y, tile.max.y),
            );
            macos_tile(&mut harness, 1, frame);
        }
        harness.advance(SETTLE);
        assert_eq!(frame(harness.world(), 1), start, "tile {tile:?}");
        assert_eq!(layout(harness.world()), vec![vec![0], vec![1], vec![2]]);
    }
}

#[test]
fn a_drag_whose_move_notification_arrives_late_still_drops() {
    let mut harness = three_columns();
    let start = frame(harness.world(), 2);
    let press = grab(start);
    let to = middle_of(harness.world(), 0, 600);
    press_at(&mut harness, press);
    harness.advance(FRAME);
    // The window follows the pointer, but the app's move notifications reach
    // the engine only 300ms later, as a slow window ID lookup delays them.
    for at in 1..=6 {
        let point = press + (to - press) * at / 6;
        harness.world().write_message(mouse_dragged(point));
        let origin = start.min + (point - press);
        harness.mock_state.update_window(2, |window| {
            window.frame = IRect::from_corners(origin, origin + start.size());
        });
        harness.advance(FRAME);
    }
    harness.advance(ms(300));
    harness
        .world()
        .write_message(Event::WindowMoved { window_id: 2 });
    harness.advance(FRAME);
    release(&mut harness, to);
    harness.advance(SETTLE);
    assert_eq!(layout(harness.world()), vec![vec![0, 2], vec![1]]);
}

#[test]
fn a_toolbar_text_selection_never_becomes_a_window_drag() {
    let mut harness = three_columns();
    let start = frame(harness.world(), 2);
    let press = grab(start);
    press_at(&mut harness, press);
    harness.advance(FRAME);
    for at in 1..=6 {
        harness
            .world()
            .write_message(mouse_dragged(press + IVec2::new(30 * at, 0)));
        harness.advance(FRAME);
    }
    harness.advance(ms(300));
    harness
        .world()
        .write_message(mouse_dragged(press + IVec2::new(190, 0)));
    harness.advance(FRAME);
    assert!(matches!(
        drag_state(harness.world()),
        DragState::Unconfirmed(_)
    ));
    release(&mut harness, press + IVec2::new(190, 0));
    assert_eq!(drag_state(harness.world()), DragState::Idle);
    harness.advance(SETTLE);
    assert_eq!(layout(harness.world()), vec![vec![0], vec![1], vec![2]]);
}

#[test]
fn a_window_held_at_a_screen_edge_still_drags_and_drops_at_the_pointer() {
    let mut harness = three_columns();
    let start = frame(harness.world(), 0);
    assert_eq!(start.min.x, 0, "window 0 sits on the screen's left edge");
    let press = grab(start);
    press_at(&mut harness, press);
    harness.advance(FRAME);
    // The pointer moves right and down, but the screen edge holds the
    // window's left edge, so macOS moves it only down.
    for at in 1..=6 {
        let pointer = press + IVec2::new(30 * at, 59 * at);
        harness.world().write_message(mouse_dragged(pointer));
        harness
            .mock_state
            .os_move_window(0, start.min.with_y(start.min.y + 59 * at));
        harness.advance(FRAME);
    }
    let to = middle_of(harness.world(), 1, 600);
    harness.world().write_message(mouse_dragged(to));
    harness.advance(FRAME);
    assert!(
        matches!(drag_state(harness.world()), DragState::Dragging(_)),
        "{:?}",
        drag_state(harness.world())
    );
    release(&mut harness, to);
    harness.advance(SETTLE);
    assert_eq!(layout(harness.world()), vec![vec![1, 0], vec![2]]);
}

#[test]
fn an_app_moving_its_window_across_the_pointer_is_not_a_drag() {
    let mut harness = three_columns();
    let start = frame(harness.world(), 1);
    let press = grab(start);
    press_at(&mut harness, press);
    harness.advance(FRAME);
    // The pointer moves right while the app moves its own window down.
    for at in 1..=6 {
        harness
            .world()
            .write_message(mouse_dragged(press + IVec2::new(30 * at, 0)));
        harness
            .mock_state
            .os_move_window(1, start.min.with_y(start.min.y + 40 * at));
        harness.advance(FRAME);
    }
    assert!(!matches!(
        drag_state(harness.world()),
        DragState::Dragging(_)
    ));
    release(&mut harness, press + IVec2::new(180, 0));
    harness.advance(SETTLE);
    assert_eq!(layout(harness.world()), vec![vec![0], vec![1], vec![2]]);
}

/// Presses window 1, away from every screen edge, and drags the pointer
/// right and down while macOS moves the window only down. Returns the
/// window's slot and the frame macOS left it at.
fn drag_window_one_on_one_axis(harness: &mut TestHarness) -> (IRect, IRect, Origin) {
    let start = frame(harness.world(), 1);
    let press = grab(start);
    press_at(harness, press);
    harness.advance(FRAME);
    let mut pointer = press;
    for at in 1..=6 {
        pointer = press + IVec2::new(30 * at, 59 * at);
        harness.world().write_message(mouse_dragged(pointer));
        harness
            .mock_state
            .os_move_window(1, start.min.with_y(start.min.y + 59 * at));
        harness.advance(FRAME);
    }
    // One more pointer sample after the confirm window ends the press.
    harness.advance(ms(300));
    harness.world().write_message(mouse_dragged(pointer));
    harness.advance(FRAME);
    let origin = start.min.with_y(start.min.y + 59 * 6);
    (
        start,
        IRect::from_corners(origin, origin + start.size()),
        pointer,
    )
}

#[test]
fn a_window_off_the_screen_edges_moving_on_one_axis_does_not_confirm() {
    let mut harness = three_columns();
    let (_, moved, pointer) = drag_window_one_on_one_axis(&mut harness);
    assert_eq!(frame(harness.world(), 1), moved);
    assert!(
        matches!(drag_state(harness.world()), DragState::Unconfirmed(_)),
        "{:?}",
        drag_state(harness.world())
    );
    release(&mut harness, pointer);
    harness.advance(SETTLE);
    assert_eq!(layout(harness.world()), vec![vec![0], vec![1], vec![2]]);
}

#[test]
fn an_unconfirmed_press_leaves_the_window_where_macos_put_it_until_the_release() {
    let mut harness = three_columns();
    let (start, moved, pointer) = drag_window_one_on_one_axis(&mut harness);
    harness.advance(SETTLE);
    assert_eq!(
        frame(harness.world(), 1),
        moved,
        "the engine does not pull back a window macOS may still be dragging"
    );
    release(&mut harness, pointer);
    harness.advance(SETTLE);
    assert_eq!(frame(harness.world(), 1), start);
}

#[test]
fn a_lost_release_with_the_button_up_returns_the_window_to_its_slot() {
    let mut harness = three_columns();
    let (start, moved, _) = drag_window_one_on_one_axis(&mut harness);
    assert_eq!(frame(harness.world(), 1), moved);
    // The release never reaches the tap, but the button reads up.
    harness.mock_state.set_left_button_down(false);
    harness.advance(ms(600));
    assert_eq!(drag_state(harness.world()), DragState::Idle);
    assert_eq!(frame(harness.world(), 1), start);
}

#[test]
fn a_button_stuck_down_ends_an_unconfirmed_press_at_the_press_limit() {
    for moved in [false, true] {
        let mut harness = three_columns();
        let start = frame(harness.world(), 1);
        if moved {
            drag_window_one_on_one_axis(&mut harness);
        } else {
            press_at(&mut harness, grab(start));
        }
        // No more events, and the button reads down forever.
        harness.advance(Duration::from_secs(9));
        assert_ne!(
            drag_state(harness.world()),
            DragState::Idle,
            "moved={moved}"
        );
        harness.advance(Duration::from_secs(2));
        assert_eq!(
            drag_state(harness.world()),
            DragState::Idle,
            "moved={moved}"
        );
        harness.advance(SETTLE);
        assert_eq!(frame(harness.world(), 1), start, "moved={moved}");
    }
}

#[test]
fn explicit_resize_width_commands_keep_requested_frames_after_an_app_resize() {
    use crate::commands::ResizeDirection::{Grow, Shrink};

    let mut failures = Vec::new();
    for (operation, initial_width, app_width, width) in [
        (Operation::SetWidth(0.5), 400, 560, 512),
        (Operation::Resize(Grow), 256, 384, 512),
        (Operation::ResizeStep(Shrink), 400, 768, 512),
    ] {
        let mut harness = harness_with(
            "[options]\nauto_center = false\npreset_column_widths = [0.25, 0.5, 0.75]\nwindow_resize_step = 0.25\n",
            TEST_DISPLAY_HEIGHT,
            1,
        );
        harness.run(vec![command(Operation::SetWidth(
            f64::from(initial_width) / f64::from(TEST_DISPLAY_WIDTH),
        ))]);
        harness.advance(SETTLE);
        let start = frame(harness.world(), 0);
        assert_eq!(start.width(), initial_width);
        let app_frame =
            IRect::from_corners(start.min, start.min + IVec2::new(app_width, start.height()));
        macos_tile(&mut harness, 0, app_frame);
        assert_eq!(frame(harness.world(), 0), app_frame);
        harness.advance(ms(300));

        harness.world().write_message(command(operation.clone()));
        harness.advance(FRAME);
        let expected =
            IRect::from_corners(start.min, start.min + IVec2::new(width, start.height()));
        assert_eq!(frame(harness.world(), 0), expected, "{operation:?}");
        harness
            .world()
            .write_message(Event::WindowResized { window_id: 0 });
        harness.advance(SETTLE);
        let actual = frame(harness.world(), 0);
        if actual != expected {
            failures.push((operation, expected, actual));
        }
    }
    assert!(failures.is_empty(), "{failures:?}");
}

#[test]
fn explicit_resize_width_replaces_slots_for_stacked_windows_and_native_tabs() {
    let mut harness = harness_with("[options]\nauto_center = false\n", TEST_DISPLAY_HEIGHT, 2);
    harness.run(vec![
        command(Operation::Focus(Direction::Last)),
        command(Operation::Stack(Side::West)),
    ]);
    harness.advance(SETTLE);
    add_native_tab(&mut harness, 0, 2);
    harness.mock_state.focus_window(1);
    harness.advance(SETTLE);
    assert_eq!(frame(harness.world(), 0), IRect::new(0, 20, 400, 394));
    assert_eq!(frame(harness.world(), 1), IRect::new(0, 394, 400, 768));
    assert_eq!(frame(harness.world(), 2), frame(harness.world(), 0));

    let expected = [0, 1, 2].map(|id| {
        let start = frame(harness.world(), id);
        let app_frame = IRect::from_corners(start.min, start.min + IVec2::new(560, start.height()));
        harness
            .mock_state
            .update_window(id, |window| window.frame = app_frame);
        harness
            .world()
            .write_message(Event::WindowResized { window_id: id });
        (
            id,
            IRect::from_corners(start.min, start.min + IVec2::new(512, start.height())),
        )
    });
    harness.advance(FRAME);
    harness
        .world()
        .write_message(command(Operation::SetWidth(0.5)));
    harness.advance(FRAME);
    for (id, expected) in expected {
        assert_eq!(frame(harness.world(), id), expected, "window {id}");
        harness
            .world()
            .write_message(Event::WindowResized { window_id: id });
    }
    harness.advance(SETTLE);
    let actual = [0, 1, 2].map(|id| (id, frame(harness.world(), id)));
    assert_eq!(actual, expected);
}

#[test]
fn maximize_fills_the_usable_area_for_every_native_tab() {
    let mut harness = harness_with("[options]\nauto_center = false\n", TEST_DISPLAY_HEIGHT, 1);
    add_native_tab(&mut harness, 0, 1);
    let start = frame(harness.world(), 1);
    let app_frame = IRect::from_corners(start.min, start.min + IVec2::new(560, start.height()));
    for id in [0, 1] {
        harness
            .mock_state
            .update_window(id, |window| window.frame = app_frame);
        harness
            .world()
            .write_message(Event::WindowResized { window_id: id });
    }
    harness.advance(FRAME);
    harness.world().write_message(command(Operation::Maximize));
    harness.advance(FRAME);
    let expected = IRect::new(
        0,
        TEST_MENUBAR_HEIGHT,
        TEST_DISPLAY_WIDTH,
        TEST_DISPLAY_HEIGHT,
    );
    assert_eq!(
        [frame(harness.world(), 0), frame(harness.world(), 1)],
        [expected; 2]
    );
    for id in [0, 1] {
        harness
            .world()
            .write_message(Event::WindowResized { window_id: id });
    }
    harness.advance(SETTLE);
    assert_eq!(
        [frame(harness.world(), 0), frame(harness.world(), 1)],
        [expected; 2]
    );
}

#[cfg(feature = "lua")]
#[test]
fn explicit_resize_declarative_width_replaces_the_focused_windows_old_slot() {
    use crate::types::windowset::LayoutOp;

    let mut harness = harness_with("[options]\nauto_center = false\n", TEST_DISPLAY_HEIGHT, 1);
    let start = frame(harness.world(), 0);
    macos_tile(
        &mut harness,
        0,
        IRect::new(0, start.min.y, 560, start.max.y),
    );
    harness.world().write_message(Event::Command {
        command: Command::Layout(vec![LayoutOp::SetWidth {
            window: 0,
            ratio: 0.5,
        }]),
    });
    harness.advance(FRAME * 2);
    let expected = IRect::new(0, start.min.y, 512, start.max.y);
    assert_eq!(frame(harness.world(), 0), expected);
    harness
        .world()
        .write_message(Event::WindowResized { window_id: 0 });
    harness.advance(SETTLE);
    assert_eq!(frame(harness.world(), 0), expected);
}

#[cfg(feature = "lua")]
#[test]
fn explicit_resize_declarative_width_replaces_a_nonfocused_windows_old_slot() {
    use crate::types::windowset::LayoutOp;

    let mut harness = harness_with("[options]\nauto_center = false\n", TEST_DISPLAY_HEIGHT, 2);
    harness.run(vec![command(Operation::Focus(Direction::Last))]);
    harness.advance(SETTLE);
    let start = frame(harness.world(), 0);
    let expected = IRect::new(0, start.min.y, 560, start.max.y);
    macos_tile(&mut harness, 0, expected);
    // Request the current width so this checks slot replacement independently
    // of whether nonfocused replay changes the live width.
    harness.world().write_message(Event::Command {
        command: Command::Layout(vec![LayoutOp::SetWidth {
            window: 0,
            ratio: 560.0 / f64::from(TEST_DISPLAY_WIDTH),
        }]),
    });
    harness.advance(FRAME * 2);
    macos_tile(
        &mut harness,
        0,
        IRect::new(0, start.min.y, 512, start.max.y),
    );
    harness.advance(SETTLE);
    assert_eq!(frame(harness.world(), 0), expected);
}

#[test]
fn explicit_resize_invalid_or_ineligible_command_keeps_a_pending_native_animation_slot() {
    for operation in [
        Operation::SetWidth(0.0),
        Operation::SetWidth(f64::NAN),
        Operation::ResizeVertical(crate::commands::ResizeDirection::Grow),
    ] {
        let mut harness = harness_with("[options]\nauto_center = false\n", TEST_DISPLAY_HEIGHT, 1);
        let start = frame(harness.world(), 0);
        macos_tile(
            &mut harness,
            0,
            IRect::new(0, start.min.y, 560, start.max.y),
        );
        harness.world().write_message(command(operation.clone()));
        harness.advance(FRAME);
        macos_tile(
            &mut harness,
            0,
            IRect::new(0, start.min.y, 512, start.max.y),
        );
        harness.advance(SETTLE);
        assert_eq!(frame(harness.world(), 0), start, "{operation:?}");
    }
}

#[test]
fn explicit_resize_of_another_window_keeps_a_pending_native_animation_slot() {
    let mut harness = harness_with("[options]\nauto_center = false\n", TEST_DISPLAY_HEIGHT, 2);
    harness.run(vec![command(Operation::Focus(Direction::Last))]);
    harness.advance(SETTLE);
    let start = frame(harness.world(), 0);
    macos_tile(
        &mut harness,
        0,
        IRect::new(0, start.min.y, 560, start.max.y),
    );
    harness
        .world()
        .write_message(command(Operation::SetWidth(0.25)));
    harness.advance(FRAME);
    macos_tile(
        &mut harness,
        0,
        IRect::new(0, start.min.y, 512, start.max.y),
    );
    harness.advance(SETTLE);
    assert_eq!(frame(harness.world(), 0), start);
    assert_eq!(
        frame(harness.world(), 1),
        IRect::new(400, start.min.y, 656, start.max.y)
    );
}

#[test]
fn explicit_resize_vertical_replaces_slots_for_both_stack_members() {
    use crate::commands::ResizeDirection::{Grow, Shrink};

    let mut harness = harness_with(
        "[options]\nauto_center = false\npreset_stack_heights = [0.333333, 0.5, 0.666667]\n",
        TEST_DISPLAY_HEIGHT,
        2,
    );
    harness.run(vec![
        command(Operation::Focus(Direction::Last)),
        command(Operation::Stack(Side::West)),
        command(Operation::Focus(Direction::North)),
        command(Operation::SetWidth(0.5)),
        command(Operation::ResizeVertical(Shrink)),
    ]);
    harness.advance(SETTLE);
    assert_eq!(frame(harness.world(), 0), IRect::new(0, 20, 512, 269));
    assert_eq!(frame(harness.world(), 1), IRect::new(0, 269, 512, 768));
    for (id, app_frame) in [
        (1, IRect::new(0, 320, 512, 768)),
        (0, IRect::new(0, 20, 512, 320)),
    ] {
        harness
            .mock_state
            .update_window(id, |window| window.frame = app_frame);
        harness
            .world()
            .write_message(Event::WindowResized { window_id: id });
    }
    harness.advance(FRAME);
    harness
        .world()
        .write_message(command(Operation::ResizeVertical(Grow)));
    harness.advance(FRAME * 2);
    let expected = [IRect::new(0, 20, 512, 394), IRect::new(0, 394, 512, 768)];
    assert_eq!(
        [frame(harness.world(), 0), frame(harness.world(), 1)],
        expected
    );
    for id in [0, 1] {
        harness
            .world()
            .write_message(Event::WindowResized { window_id: id });
    }
    harness.advance(SETTLE);
    assert_eq!(
        [frame(harness.world(), 0), frame(harness.world(), 1)],
        expected,
    );
}

#[test]
fn explicit_resize_equalize_replaces_slots_for_both_stack_members() {
    use crate::commands::ResizeDirection::Shrink;

    let mut harness = harness_with(
        "[options]\nauto_center = false\npreset_stack_heights = [0.333333, 0.5, 0.666667]\n",
        TEST_DISPLAY_HEIGHT,
        2,
    );
    harness.run(vec![
        command(Operation::Focus(Direction::Last)),
        command(Operation::Stack(Side::West)),
        command(Operation::Focus(Direction::North)),
        command(Operation::SetWidth(0.5)),
        command(Operation::ResizeVertical(Shrink)),
    ]);
    harness.advance(SETTLE);
    for (id, app_frame) in [
        (1, IRect::new(0, 320, 512, 768)),
        (0, IRect::new(0, 20, 512, 320)),
    ] {
        harness
            .mock_state
            .update_window(id, |window| window.frame = app_frame);
        harness
            .world()
            .write_message(Event::WindowResized { window_id: id });
    }
    harness.advance(FRAME);
    harness.world().write_message(command(Operation::Equalize));
    harness.advance(FRAME * 2);
    let expected = [IRect::new(0, 20, 512, 394), IRect::new(0, 394, 512, 768)];
    assert_eq!(
        [frame(harness.world(), 0), frame(harness.world(), 1)],
        expected
    );
    for id in [0, 1] {
        harness
            .world()
            .write_message(Event::WindowResized { window_id: id });
    }
    harness.advance(SETTLE);
    assert_eq!(
        [frame(harness.world(), 0), frame(harness.world(), 1)],
        expected
    );
}

#[test]
fn explicit_resize_balance_replaces_the_slot_of_a_resized_column() {
    let mut harness = harness_with("[options]\nauto_center = false\n", TEST_DISPLAY_HEIGHT, 2);
    harness.run(vec![command(Operation::SetWidth(0.5))]);
    harness.advance(SETTLE);
    let start = frame(harness.world(), 1);
    assert_eq!(start.min.x, 512, "window 1 starts beside the focused half");
    macos_tile(
        &mut harness,
        1,
        IRect::new(512, start.min.y, 1072, start.max.y),
    );
    harness.world().write_message(command(Operation::Balance));
    harness.advance(FRAME * 2);
    let expected = IRect::new(512, start.min.y, 1024, start.max.y);
    assert_eq!(frame(harness.world(), 1), expected);
    harness
        .world()
        .write_message(Event::WindowResized { window_id: 1 });
    harness.advance(SETTLE);
    assert_eq!(frame(harness.world(), 1), expected);
}

#[cfg(feature = "lua")]
#[test]
fn explicit_resize_declarative_frame_replaces_the_windows_old_slot() {
    use crate::types::state::Frame;
    use crate::types::windowset::LayoutOp;

    let mut harness = harness_with("[options]\nauto_center = false\n", TEST_DISPLAY_HEIGHT, 1);
    let start = frame(harness.world(), 0);
    macos_tile(
        &mut harness,
        0,
        IRect::new(0, start.min.y, 560, start.max.y),
    );
    let expected = IRect::new(0, start.min.y, 512, start.max.y);
    harness.world().write_message(Event::Command {
        command: Command::Layout(vec![LayoutOp::SetFrame {
            window: 0,
            frame: Frame {
                x: expected.min.x,
                y: expected.min.y,
                width: expected.width(),
                height: expected.height(),
            },
        }]),
    });
    harness.advance(FRAME * 2);
    assert_eq!(frame(harness.world(), 0), expected);
    harness
        .world()
        .write_message(Event::WindowResized { window_id: 0 });
    harness.advance(SETTLE);
    assert_eq!(frame(harness.world(), 0), expected);
}

fn bounds_of(harness: &mut TestHarness, id: WinID) -> IVec2 {
    let entity = window_entity(harness, id);
    harness.world().get::<crate::ecs::Bounds>(entity).unwrap().0
}

#[test]
fn a_macos_tile_that_macos_keeps_reapplying_returns_to_its_slot() {
    let half = IRect::new(0, 20, 512, 768);
    let fill = IRect::new(0, 20, 1024, 768);
    for tile in [half, fill] {
        let mut harness = three_columns();
        let start = frame(harness.world(), 1);
        let slot = bounds_of(&mut harness, 1);
        for step in 1..=4 {
            let at = |from: i32, to: i32| from + (to - from) * step / 4;
            let frame = IRect::new(
                at(start.min.x, tile.min.x),
                at(start.min.y, tile.min.y),
                at(start.max.x, tile.max.x),
                at(start.max.y, tile.max.y),
            );
            macos_tile(&mut harness, 1, frame);
        }
        for _ in 0..6 {
            macos_tile(&mut harness, 1, tile);
            harness
                .mock_state
                .update_window(1, |window| window.frame = tile);
            harness.advance(FRAME * 3);
        }
        macos_tile(&mut harness, 1, tile);
        harness.advance(SETTLE);
        assert_eq!(frame(harness.world(), 1), start, "tile {tile:?}");
        assert_eq!(bounds_of(&mut harness, 1), slot, "tile {tile:?}");
    }
}

#[test]
fn a_tile_that_macos_puts_back_without_a_notification_returns_to_its_slot() {
    let fill = IRect::new(0, 20, 1024, 768);
    let mut harness = three_columns();
    let start = frame(harness.world(), 1);
    let slot = bounds_of(&mut harness, 1);
    for step in 1..=4 {
        let at = |from: i32, to: i32| from + (to - from) * step / 4;
        let frame = IRect::new(
            at(start.min.x, fill.min.x),
            at(start.min.y, fill.min.y),
            at(start.max.x, fill.max.x),
            at(start.max.y, fill.max.y),
        );
        macos_tile(&mut harness, 1, frame);
    }
    harness.advance(FRAME * 5);
    // The app's resize notification never names the window, so the engine
    // sees macOS put the fill back only when it reads the frame again.
    harness
        .mock_state
        .update_window(1, |window| window.frame = fill);
    harness.advance(SETTLE);
    assert_eq!(frame(harness.world(), 1), start);
    assert_eq!(bounds_of(&mut harness, 1), slot);
}

#[test]
fn a_tile_reported_without_a_window_id_returns_to_its_slot() {
    let fill = IRect::new(0, 20, 1024, 768);
    let mut harness = three_columns();
    let start = frame(harness.world(), 1);
    let slot = bounds_of(&mut harness, 1);
    let entity = window_entity(&mut harness, 1);
    let element = harness
        .world()
        .get::<Window>(entity)
        .and_then(|window| window.element())
        .expect("window has an element");
    harness
        .mock_state
        .update_window(1, |window| window.frame = fill);
    // The app's notifications name no window ID, only the element.
    for resized in [false, true] {
        harness.world().write_message(Event::WindowChangedUnnamed {
            element: element.clone(),
            resized,
        });
    }
    harness.advance(SETTLE);
    assert_eq!(frame(harness.world(), 1), start);
    assert_eq!(bounds_of(&mut harness, 1), slot);
}

#[test]
fn a_tile_size_that_macos_finishes_after_the_restore_returns_to_its_slot() {
    let fill = IRect::new(0, 20, 1024, 768);
    let mut harness = three_columns();
    let start = frame(harness.world(), 1);
    let slot = bounds_of(&mut harness, 1);
    macos_tile(&mut harness, 1, fill);
    // macOS finishes the fill after the restore wrote the size, and the
    // restore's move then puts the filled window at its slot.
    let finished = IRect::from_corners(start.min, start.min + fill.size());
    macos_tile(&mut harness, 1, finished);
    harness.advance(SETTLE);
    assert_eq!(frame(harness.world(), 1), start);
    assert_eq!(bounds_of(&mut harness, 1), slot);
}

#[test]
fn a_native_resize_animation_is_not_fought_and_a_non_tile_end_is_adopted() {
    let mut harness = three_columns();
    let start = frame(harness.world(), 1);
    let writes = |harness: &mut TestHarness| {
        let mut writes = (0, 0);
        harness.mock_state.update_window(1, |window| {
            writes = (window.resize_writes, window.position_writes);
        });
        writes
    };
    let before = writes(&mut harness);
    let end = IRect::new(start.min.x, start.min.y, start.max.x + 160, start.max.y);
    for step in 1..=4 {
        let frame = IRect::new(
            start.min.x,
            start.min.y,
            start.max.x + 40 * step,
            start.max.y,
        );
        macos_tile(&mut harness, 1, frame);
        assert_eq!(writes(&mut harness), before, "step {step} is not fought");
    }
    harness.advance(SETTLE);
    assert_eq!(frame(harness.world(), 1), end);
    assert_eq!(bounds_of(&mut harness, 1), end.size());
}

#[test]
fn an_apps_size_refusal_outside_a_tile_hold_is_still_adopted() {
    let mut harness = three_columns();
    harness
        .mock_state
        .update_window(0, |window| window.maximum_size = Some(Size::new(450, 2000)));
    harness
        .world()
        .write_message(command(Operation::SetWidth(0.75)));
    harness.advance(SETTLE);
    assert_eq!(frame(harness.world(), 0).width(), 450);
    assert_eq!(bounds_of(&mut harness, 0).x, 450);
}

#[test]
fn tile_lifecycle_origin_changing_native_animation_is_not_fought() {
    let mut failures = Vec::new();
    for resized_first in [false, true] {
        let mut harness = three_columns();
        let start = frame(harness.world(), 1);
        let mut before = (0, 0);
        harness.mock_state.update_window(1, |window| {
            before = (window.resize_writes, window.position_writes);
        });
        for step in 1..=4 {
            let native = IRect::new(
                start.min.x - 40 * step,
                start.min.y,
                start.max.x,
                start.max.y,
            );
            harness
                .mock_state
                .update_window(1, |window| window.frame = native);
            let mut events = [
                Event::WindowMoved { window_id: 1 },
                Event::WindowResized { window_id: 1 },
            ];
            if resized_first {
                events.reverse();
            }
            for event in events {
                harness.world().write_message(event);
            }
            harness.advance(FRAME);
            harness.mock_state.update_window(1, |window| {
                let writes = (window.resize_writes, window.position_writes);
                if writes != before || window.frame != native {
                    failures.push(format!(
                        "resized_first={resized_first}, step={step}, expected={native:?}, actual={:?}, writes={before:?}->{writes:?}",
                        window.frame
                    ));
                }
            });
        }
        harness.advance(SETTLE);
        let end = IRect::new(start.min.x - 160, start.min.y, start.max.x, start.max.y);
        let actual = frame(harness.world(), 1);
        if actual != end {
            failures.push(format!(
                "resized_first={resized_first}, settled expected={end:?}, actual={actual:?}"
            ));
        }
    }
    assert!(
        failures.is_empty(),
        "native animation frame writes: {failures:?}"
    );
}

#[test]
fn tile_lifecycle_immediate_relative_width_uses_the_unsettled_native_frame() {
    use crate::commands::ResizeDirection::{Grow, Shrink};

    let mut failures = Vec::new();
    for (operation, initial_width, app_width, width) in [
        (Operation::ResizeStep(Shrink), 400, 768, 512),
        (Operation::Resize(Grow), 256, 560, 768),
    ] {
        let mut harness = harness_with(
            "[options]\nauto_center = false\npreset_column_widths = [0.25, 0.5, 0.75]\nwindow_resize_step = 0.25\n",
            TEST_DISPLAY_HEIGHT,
            1,
        );
        harness.run(vec![command(Operation::SetWidth(
            f64::from(initial_width) / f64::from(TEST_DISPLAY_WIDTH),
        ))]);
        harness.advance(SETTLE);
        let start = frame(harness.world(), 0);
        assert_eq!(start.width(), initial_width);
        let native =
            IRect::from_corners(start.min, start.min + IVec2::new(app_width, start.height()));
        macos_tile(&mut harness, 0, native);
        assert_eq!(frame(harness.world(), 0), native);
        harness.world().write_message(command(operation.clone()));
        harness.advance(FRAME);
        let expected =
            IRect::from_corners(start.min, start.min + IVec2::new(width, start.height()));
        let immediate = frame(harness.world(), 0);
        harness
            .world()
            .write_message(Event::WindowResized { window_id: 0 });
        harness.advance(SETTLE);
        let settled = frame(harness.world(), 0);
        if immediate != expected || settled != expected {
            failures.push((operation, expected, immediate, settled));
        }
    }
    assert!(failures.is_empty(), "relative command frames: {failures:?}");
}

#[test]
fn tile_lifecycle_repeated_tile_refusal_has_an_absolute_deadline() {
    let mut failures = Vec::new();
    for (tile, minimum, maximum) in [
        (IRect::new(0, 20, 512, 768), Size::new(512, 748), None),
        (
            IRect::new(0, 20, 512, 394),
            Size::new(512, 0),
            Some(Size::new(512, 374)),
        ),
    ] {
        let mut harness = harness_with("[options]\nauto_center = false\n", TEST_DISPLAY_HEIGHT, 1);
        assert_eq!(frame(harness.world(), 0), IRect::new(0, 20, 400, 768));
        harness.mock_state.update_window(0, |window| {
            window.minimum_size = Some(minimum);
            window.maximum_size = maximum;
        });
        for _ in 0..6 {
            macos_tile(&mut harness, 0, tile);
            harness.advance(ms(280));
        }
        let mut before = 0;
        harness
            .mock_state
            .update_window(0, |window| before = window.resize_writes);
        for _ in 0..4 {
            macos_tile(&mut harness, 0, tile);
            harness.advance(ms(280));
        }
        let active = harness
            .world()
            .run_system_once(|activity: crate::ecs::params::FrameActivity| activity.mid_frame())
            .unwrap();
        let mut native = (tile, 0);
        harness.mock_state.update_window(0, |window| {
            native = (window.frame, window.resize_writes);
        });
        let actual = (
            native.0,
            bounds_of(&mut harness, 0),
            native.1 - before,
            active,
        );
        if actual != (tile, tile.size(), 0, false) {
            failures.push((tile, actual));
        }
    }
    assert!(
        failures.is_empty(),
        "persistent refusal must be adopted without renewed restoration or active frames: {failures:?}"
    );
}

#[test]
fn tile_lifecycle_minimized_or_hidden_resize_retires_before_idle() {
    let mut failures = Vec::new();
    for hidden in [false, true] {
        let mut harness = harness_with("[options]\nauto_center = false\n", TEST_DISPLAY_HEIGHT, 1);
        let native = IRect::new(0, 20, 560, 768);
        macos_tile(&mut harness, 0, native);
        if hidden {
            harness.world().write_message(Event::ApplicationHidden {
                pid: TEST_PROCESS_ID,
            });
        } else {
            harness.mock_state.os_minimize_window(0, true);
        }
        harness.advance(SETTLE);
        let active = harness
            .world()
            .run_system_once(|activity: crate::ecs::params::FrameActivity| activity.mid_frame())
            .unwrap();
        let actual = frame(harness.world(), 0);
        if actual != native || active {
            failures.push((hidden, actual, active));
        }
    }
    assert!(
        failures.is_empty(),
        "ineligible window settlement: {failures:?}"
    );
}

#[test]
fn tile_lifecycle_settlement_retries_after_swipe_or_frame_read_failure() {
    let mut failures = Vec::new();
    for swipe in [false, true] {
        let mut harness = harness_with(
            "[options]\nauto_center = false\nswipe_gesture_fingers = 3\n",
            TEST_DISPLAY_HEIGHT,
            1,
        );
        let native = IRect::new(0, 20, 560, 768);
        macos_tile(&mut harness, 0, native);
        if swipe {
            for _ in 0..20 {
                for delta in [0.01, -0.01] {
                    harness.world().write_message(Event::Swipe {
                        delta,
                        fingers: 3,
                        distance_cm: 0.0,
                    });
                }
                harness.advance(FRAME * 2);
            }
            assert!(
                harness
                    .world()
                    .query::<&crate::ecs::Scrolling>()
                    .iter(harness.world())
                    .any(|scroll| scroll.is_user_swiping)
            );
        } else {
            harness
                .mock_state
                .update_window(0, |window| window.frame_read_failures = u8::MAX);
            harness.advance(ms(400));
            harness
                .mock_state
                .update_window(0, |window| window.frame_read_failures = 0);
        }
        harness.advance(SETTLE);
        let active = harness
            .world()
            .run_system_once(|activity: crate::ecs::params::FrameActivity| activity.mid_frame())
            .unwrap();
        let actual = frame(harness.world(), 0);
        let bounds = bounds_of(&mut harness, 0);
        if actual != native || bounds != native.size() || active {
            failures.push((swipe, actual, bounds, active));
        }
    }
    assert!(
        failures.is_empty(),
        "unacknowledged settlement: {failures:?}"
    );
}

#[test]
fn tile_lifecycle_move_only_or_split_native_frames_are_not_fought() {
    let moved = Event::WindowMoved { window_id: 1 };
    let resized = Event::WindowResized { window_id: 1 };
    let mut failures = Vec::new();
    for frames in [
        vec![vec![moved.clone()]],
        vec![vec![moved.clone()], vec![resized.clone()]],
        vec![vec![resized.clone()], vec![moved.clone()]],
    ] {
        let mut harness = three_columns();
        let start = frame(harness.world(), 1);
        let writes = |harness: &mut TestHarness| {
            let mut writes = (0, 0);
            harness.mock_state.update_window(1, |window| {
                writes = (window.resize_writes, window.position_writes);
            });
            writes
        };
        let before = writes(&mut harness);
        for step in 1..=4 {
            let native = IRect::new(
                start.min.x - 40 * step,
                start.min.y,
                start.max.x,
                start.max.y,
            );
            harness
                .mock_state
                .update_window(1, |window| window.frame = native);
            for events in &frames {
                for event in events {
                    harness.world().write_message(event.clone());
                }
                harness.advance(FRAME);
            }
            let actual = frame(harness.world(), 1);
            if writes(&mut harness) != before || actual != native {
                failures.push(format!("{frames:?}, step={step}, actual={actual:?}"));
            }
        }
        harness.advance(SETTLE);
        let end = IRect::new(start.min.x - 160, start.min.y, start.max.x, start.max.y);
        let actual = frame(harness.world(), 1);
        if actual != end || bounds_of(&mut harness, 1) != end.size() {
            failures.push(format!("{frames:?}, settled={actual:?}"));
        }
    }
    assert!(
        failures.is_empty(),
        "native animation frame writes: {failures:?}"
    );
}

#[test]
fn tile_lifecycle_relative_width_in_the_same_pump_as_a_native_resize_reads_it() {
    use crate::commands::ResizeDirection::{Grow, Shrink};

    let mut failures = Vec::new();
    for (operation, initial_width, app_width, width) in [
        (Operation::ResizeStep(Shrink), 400, 768, 512),
        (Operation::Resize(Grow), 256, 560, 768),
    ] {
        let mut harness = harness_with(
            "[options]\nauto_center = false\npreset_column_widths = [0.25, 0.5, 0.75]\nwindow_resize_step = 0.25\n",
            TEST_DISPLAY_HEIGHT,
            1,
        );
        harness.run(vec![command(Operation::SetWidth(
            f64::from(initial_width) / f64::from(TEST_DISPLAY_WIDTH),
        ))]);
        harness.advance(SETTLE);
        let start = frame(harness.world(), 0);
        let native =
            IRect::from_corners(start.min, start.min + IVec2::new(app_width, start.height()));
        harness
            .mock_state
            .update_window(0, |window| window.frame = native);
        for event in [
            Event::WindowMoved { window_id: 0 },
            Event::WindowResized { window_id: 0 },
            command(operation.clone()),
        ] {
            harness.world().write_message(event);
        }
        harness.advance(FRAME);
        let expected =
            IRect::from_corners(start.min, start.min + IVec2::new(width, start.height()));
        let immediate = frame(harness.world(), 0);
        harness.advance(SETTLE);
        let settled = frame(harness.world(), 0);
        if immediate != expected || settled != expected {
            failures.push((operation, expected, immediate, settled));
        }
    }
    assert!(failures.is_empty(), "relative command frames: {failures:?}");
}

#[test]
fn tile_lifecycle_repeated_relative_width_steps_from_the_pending_target() {
    use crate::commands::ResizeDirection::Shrink;

    let mut harness = harness_with(
        "[options]\nauto_center = false\nwindow_resize_step = 0.25\n",
        TEST_DISPLAY_HEIGHT,
        1,
    );
    let start = frame(harness.world(), 0);
    macos_tile(
        &mut harness,
        0,
        IRect::new(0, start.min.y, 768, start.max.y),
    );
    harness
        .mock_state
        .update_window(0, |window| window.dropped_resizes = 2);
    for _ in 0..2 {
        harness
            .world()
            .write_message(command(Operation::ResizeStep(Shrink)));
        harness.advance(FRAME);
    }
    harness.advance(SETTLE);
    assert_eq!(
        frame(harness.world(), 0),
        IRect::new(0, start.min.y, 256, start.max.y)
    );
}

#[test]
fn tile_lifecycle_relative_width_during_a_hold_uses_the_held_slot() {
    use crate::commands::ResizeDirection::Grow;

    let mut harness = harness_with(
        "[options]\nauto_center = false\nwindow_resize_step = 0.25\n",
        TEST_DISPLAY_HEIGHT,
        1,
    );
    let start = frame(harness.world(), 0);
    assert_eq!(start.width(), 400);
    let tile = IRect::new(0, start.min.y, 512, start.max.y);
    macos_tile(&mut harness, 0, tile);
    harness.advance(FRAME * 5);
    harness
        .mock_state
        .update_window(0, |window| window.frame = tile);
    harness
        .world()
        .write_message(command(Operation::ResizeStep(Grow)));
    harness.advance(FRAME);
    let expected = IRect::new(0, start.min.y, 656, start.max.y);
    assert_eq!(frame(harness.world(), 0), expected);
    harness.advance(SETTLE);
    assert_eq!(frame(harness.world(), 0), expected);
}

/// Six columns on the main display, the third focused so it ends at the right
/// edge and the last three overflow past it, with the external display at
/// `ext`. No column is cut off at the right edge, so only the edge band can
/// start a hold there.
fn overflowing_right_with_display(ext: IRect) -> TestHarness {
    let mut harness = TestHarness::new()
        .with_display(EXT_DISPLAY_ID, ext, vec![EXT_WORKSPACE_ID])
        .with_windows(6);
    harness.settle();
    harness.advance(SETTLE);
    harness.run(vec![command(Operation::Focus(Direction::Nth(2)))]);
    harness.advance(SETTLE);
    harness
}

/// Holds window `window` at `edge` on the main display for 1200ms, and
/// returns whether the strip scrolled.
fn edge_hold_scrolls(harness: &mut TestHarness, window: WinID, edge: Origin) -> bool {
    press_and_drag(harness, window, edge);
    assert!(
        matches!(drag_state(harness.world()), DragState::Dragging(_)),
        "an edge hold needs a confirmed drag"
    );
    let before = strip_x(harness.world(), TEST_WORKSPACE_ID);
    harness.advance(ms(1200));
    strip_x(harness.world(), TEST_WORKSPACE_ID) != before
}

#[test]
fn a_display_diagonally_below_right_is_no_neighbor_at_the_right_edge() {
    let ext = IRect::new(
        TEST_DISPLAY_WIDTH,
        TEST_DISPLAY_HEIGHT,
        TEST_DISPLAY_WIDTH + EXT_DISPLAY_WIDTH,
        TEST_DISPLAY_HEIGHT + EXT_DISPLAY_HEIGHT,
    );
    for x in [TEST_DISPLAY_WIDTH - 2, TEST_DISPLAY_WIDTH] {
        let mut harness = overflowing_right_with_display(ext);
        assert!(
            edge_hold_scrolls(&mut harness, 0, Origin::new(x, 500)),
            "x={x}"
        );
    }
}

/// Only the pointer at the edge starts an edge hold, wherever the window was
/// grabbed. Grabbed near its right end, the pointer reaches the edge while
/// most of the window is still inside. Grabbed near its left end and moved
/// until its middle reaches the edge, the pointer stays clear of it.
#[test]
fn only_the_pointer_at_an_edge_starts_an_edge_hold() {
    let ext = IRect::new(
        TEST_DISPLAY_WIDTH,
        TEST_DISPLAY_HEIGHT,
        TEST_DISPLAY_WIDTH + EXT_DISPLAY_WIDTH,
        TEST_DISPLAY_HEIGHT + EXT_DISPLAY_HEIGHT,
    );
    for (grab_right, scrolls) in [(true, true), (false, false)] {
        let mut harness = overflowing_right_with_display(ext);
        let start = frame(harness.world(), 1);
        let press = grab_end(start, grab_right);
        let to = if grab_right {
            Origin::new(TEST_DISPLAY_WIDTH - 2, 500)
        } else {
            Origin::new(TEST_DISPLAY_WIDTH - 2 - (start.center().x - press.x), 500)
        };
        drag_from(&mut harness, 1, press, to);
        let before = strip_x(harness.world(), TEST_WORKSPACE_ID);
        harness.advance(ms(1200));
        assert_eq!(
            strip_x(harness.world(), TEST_WORKSPACE_ID) != before,
            scrolls,
            "grab_right={grab_right}"
        );
    }
}

#[test]
fn a_display_beside_part_of_an_edge_is_a_neighbor_only_where_it_touches() {
    let ext = IRect::new(
        TEST_DISPLAY_WIDTH,
        TEST_DISPLAY_HEIGHT / 2,
        TEST_DISPLAY_WIDTH + EXT_DISPLAY_WIDTH,
        TEST_DISPLAY_HEIGHT / 2 + EXT_DISPLAY_HEIGHT,
    );
    for (y, scrolls) in [(200, true), (600, false)] {
        let mut harness = overflowing_right_with_display(ext);
        assert_eq!(
            edge_hold_scrolls(&mut harness, 0, Origin::new(TEST_DISPLAY_WIDTH - 2, y)),
            scrolls,
            "y={y}"
        );
    }
}

#[test]
fn left_and_right_edge_scrolls_follow_physical_contact_at_pointer_height() {
    for right in [false, true] {
        for (gap, top, bottom, y, scrolls) in [
            (0, 0, TEST_DISPLAY_HEIGHT, 500, false),
            (2, 0, TEST_DISPLAY_HEIGHT, 500, false),
            (3, 0, TEST_DISPLAY_HEIGHT, 500, true),
            (0, TEST_DISPLAY_HEIGHT, TEST_DISPLAY_HEIGHT * 2, 500, true),
            (0, -TEST_DISPLAY_HEIGHT, 0, 500, true),
            (0, 400, TEST_DISPLAY_HEIGHT, 399, true),
            (0, 400, TEST_DISPLAY_HEIGHT, 400, false),
            (0, 0, 400, 399, false),
            (0, 0, 400, 400, true),
        ] {
            let ext = if right {
                IRect::new(
                    TEST_DISPLAY_WIDTH + gap,
                    top,
                    TEST_DISPLAY_WIDTH + gap + EXT_DISPLAY_WIDTH,
                    bottom,
                )
            } else {
                IRect::new(-gap - EXT_DISPLAY_WIDTH, top, -gap, bottom)
            };
            let mut harness = overflowing_right_with_display(ext);
            let (window, x) = if right {
                (0, TEST_DISPLAY_WIDTH - 2)
            } else {
                // From the far end, the fourth column comes into view starting
                // at the left edge, so no column is cut off there.
                for column in [Direction::Last, Direction::Nth(3)] {
                    harness.run(vec![command(Operation::Focus(column))]);
                    harness.advance(SETTLE);
                }
                (5, 2)
            };
            press_and_drag(&mut harness, window, Origin::new(x, y));
            let DragState::Dragging(drag) = drag_state(harness.world()) else {
                panic!("edge hold must be a confirmed drag");
            };
            assert_eq!(drag.pointer, Origin::new(x, y));
            let before = strip_x(harness.world(), TEST_WORKSPACE_ID);
            harness.advance(ms(1200));
            let after = strip_x(harness.world(), TEST_WORKSPACE_ID);
            assert_eq!(
                after != before,
                scrolls,
                "right={right}, gap={gap}, vertical={top}..{bottom}, y={y}, strip={before}->{after}"
            );
            if scrolls {
                assert_eq!(after < before, right, "scroll exposes the held side");
            }
        }
    }
}

/// Six columns on the main display with another display touching its left
/// edge, the last column focused so the fourth is cut off at that edge with
/// 224 points showing.
fn cut_off_at_a_shared_left_edge() -> TestHarness {
    let left = IRect::new(-EXT_DISPLAY_WIDTH, 0, 0, TEST_DISPLAY_HEIGHT);
    let mut harness = overflowing_right_with_display(left);
    harness.run(vec![command(Operation::Focus(Direction::Last))]);
    harness.advance(SETTLE);
    assert_eq!(frame(harness.world(), 3).max.x, 224);
    harness
}

#[test]
fn holding_over_a_column_cut_off_at_a_shared_edge_scrolls_it_into_view_and_repeats() {
    let mut harness = cut_off_at_a_shared_left_edge();
    press_and_drag(&mut harness, 5, Origin::new(100, 500));
    let before = strip_x(harness.world(), TEST_WORKSPACE_ID);
    harness.advance(ms(440));
    assert_eq!(strip_x(harness.world(), TEST_WORKSPACE_ID), before);
    harness.advance(ms(80));
    let first = strip_x(harness.world(), TEST_WORKSPACE_ID);
    assert_eq!(
        first,
        before + 176,
        "the cut-off column comes fully into view"
    );
    harness.advance(ms(280));
    assert_eq!(strip_x(harness.world(), TEST_WORKSPACE_ID), first);
    harness.advance(ms(80));
    assert!(
        strip_x(harness.world(), TEST_WORKSPACE_ID) > first,
        "the hold goes on with the pointer still where it started"
    );
}

#[test]
fn a_cut_off_column_starts_no_hold_farther_than_200_points_from_the_edge() {
    let mut harness = cut_off_at_a_shared_left_edge();
    assert!(edge_hold_scrolls(&mut harness, 5, Origin::new(190, 500)));
    let mut harness = cut_off_at_a_shared_left_edge();
    assert!(!edge_hold_scrolls(&mut harness, 5, Origin::new(210, 500)));
}

#[test]
fn a_cut_off_column_holding_the_dragged_window_starts_no_hold() {
    let mut harness = cut_off_at_a_shared_left_edge();
    assert!(!edge_hold_scrolls(&mut harness, 3, Origin::new(100, 500)));
}

#[test]
fn leaving_the_zone_a_hold_started_in_stops_the_scrolling() {
    let mut harness = cut_off_at_a_shared_left_edge();
    let start = Origin::new(100, 500);
    press_and_drag(&mut harness, 5, start);
    let before = strip_x(harness.world(), TEST_WORKSPACE_ID);
    harness.advance(ms(520));
    let scrolled = strip_x(harness.world(), TEST_WORKSPACE_ID);
    assert_ne!(scrolled, before);
    harness
        .world()
        .write_message(mouse_dragged(Origin::new(300, 500)));
    harness.advance(ms(1200));
    assert_eq!(strip_x(harness.world(), TEST_WORKSPACE_ID), scrolled);
    harness.world().write_message(mouse_dragged(start));
    harness.advance(ms(1200));
    assert_eq!(
        strip_x(harness.world(), TEST_WORKSPACE_ID),
        scrolled,
        "no column is cut off at the edge any more, so coming back starts no hold"
    );
}

fn drop_slot_harness(cross_display: bool, native_tabs: bool) -> TestHarness {
    let config =
        crate::config::Config::try_from("[options]\nauto_center = false\nstack_limit = 2\n")
            .unwrap();
    let mut harness = TestHarness::new().with_config(config);
    if cross_display {
        harness = harness.with_display(
            EXT_DISPLAY_ID,
            IRect::new(1024, 0, 2048, 768),
            vec![EXT_WORKSPACE_ID],
        );
    }
    harness = harness.with_windows(2);
    if cross_display {
        harness = harness.with_workspace_window(100, EXT_WORKSPACE_ID, |window| {
            window.frame = IRect::new(1024, 20, 1536, 768);
        });
    }
    harness.settle();
    if !cross_display {
        harness.run(vec![command(Operation::SetWidth(0.5))]);
    }
    harness.advance(SETTLE);
    if native_tabs {
        add_native_tab(&mut harness, 1, 3);
    }
    harness
}

fn drop_slot_survives_a_preexisting_tile_hold(cross_display: bool) {
    let mut failures = Vec::new();
    for native_tabs in [false, true] {
        let mut harness = drop_slot_harness(cross_display, native_tabs);
        let members = layout_on(harness.world(), TEST_WORKSPACE_ID)
            .into_iter()
            .find(|column| column.contains(&1))
            .unwrap();
        let grabbed = if native_tabs { 3 } else { 1 };
        let start = frame(harness.world(), grabbed);
        let deadline = harness.world().resource::<Time>().elapsed() + ms(1000);
        for &id in &members {
            macos_tile(&mut harness, id, IRect::new(0, 20, 512, 768));
        }
        harness.advance(ms(100));
        for &id in &members {
            assert_eq!(
                frame(harness.world(), id),
                start,
                "tile returns before drag"
            );
        }
        let x = if cross_display { 1024 } else { 0 };
        let destination = IRect::new(x, 394, x + 512, 768);
        let point = Origin::new(x + 256, 600);
        press_and_drag(&mut harness, grabbed, point);
        assert!(matches!(
            drag_state(harness.world()),
            DragState::Dragging(_)
        ));
        release(&mut harness, point);
        if cross_display {
            for &id in &members {
                macos_moves_to_ext(&mut harness, id);
            }
        }
        harness.advance(FRAME * 3);
        assert!(harness.world().resource::<Time>().elapsed() < deadline);
        let workspace = if cross_display {
            EXT_WORKSPACE_ID
        } else {
            TEST_WORKSPACE_ID
        };
        let target = if cross_display { 100 } else { 0 };
        let mut expected_column = vec![target];
        expected_column.extend(&members);
        let columns = layout_on(harness.world(), workspace);
        assert!(
            columns.contains(&expected_column),
            "tabs={native_tabs}, {columns:?}, expected {expected_column:?}"
        );
        for &id in &members {
            assert_eq!(
                frame(harness.world(), id),
                destination,
                "accepted drop, tabs={native_tabs}"
            );
        }
        for &id in &members {
            macos_tile(&mut harness, id, destination);
        }
        assert!(harness.world().resource::<Time>().elapsed() < deadline);
        for (stage, wait) in [
            ("echo", FRAME * 3),
            ("old deadline", ms(1000)),
            ("idle", SETTLE),
        ] {
            harness.advance(wait);
            for &id in &members {
                let cached = frame(harness.world(), id);
                let mut actual = cached;
                harness
                    .mock_state
                    .update_window(id, |window| actual = window.frame);
                if actual != destination || cached != destination {
                    failures.push((native_tabs, id, stage, destination, actual, cached));
                }
            }
        }
        assert_eq!(drag_state(harness.world()), DragState::Idle);
        let active = harness
            .world()
            .run_system_once(|activity: crate::ecs::params::FrameActivity| activity.mid_frame())
            .unwrap();
        assert!(
            !active,
            "placement eventually becomes idle, tabs={native_tabs}"
        );
    }
    assert!(
        failures.is_empty(),
        "cross_display={cross_display}, {failures:#?}"
    );
}

#[test]
fn drop_slot_cross_display_replaces_a_preexisting_tile_hold() {
    drop_slot_survives_a_preexisting_tile_hold(true);
}

#[test]
fn drop_slot_same_display_replaces_a_preexisting_tile_hold() {
    drop_slot_survives_a_preexisting_tile_hold(false);
}

/// A size macOS reports while a drag holds the window waits for the drop,
/// which retires it and keeps the drop's slot.
fn drop_slot_survives_an_adopting_resize(cross_display: bool) {
    for native_tabs in [false, true] {
        let config =
            crate::config::Config::try_from("[options]\nauto_center = false\nstack_limit = 2\n")
                .unwrap();
        let mut harness = TestHarness::new().with_config(config);
        if cross_display {
            harness = harness
                .with_display(
                    EXT_DISPLAY_ID,
                    IRect::new(1024, 0, 2048, 768),
                    vec![EXT_WORKSPACE_ID],
                )
                .with_workspace_window(100, EXT_WORKSPACE_ID, |window| {
                    window.frame = IRect::new(1024, 20, 1536, 768);
                });
        }
        harness = harness.with_windows(2);
        harness.settle();
        if !cross_display {
            harness.run(vec![command(Operation::SetWidth(0.5))]);
        }
        harness.advance(SETTLE);
        if native_tabs {
            add_native_tab(&mut harness, 1, 3);
        }
        let members = if native_tabs { vec![1, 3] } else { vec![1] };
        let grabbed = *members.last().unwrap();
        let x = if cross_display { 1024 } else { 0 };
        let point = Origin::new(x + 256, 100);
        press_and_drag(&mut harness, grabbed, point);
        assert!(matches!(
            drag_state(harness.world()),
            DragState::Dragging(_)
        ));
        for &id in &members {
            let current = frame(harness.world(), id);
            let native =
                IRect::from_corners(current.min, current.min + IVec2::new(560 + id * 10, 748));
            macos_tile(&mut harness, id, native);
        }
        harness.advance(ms(240));
        for &id in &members {
            let entity = window_entity(&mut harness, id);
            let start = harness
                .world()
                .get::<crate::ecs::drag::NativeResizeStart>(entity)
                .expect("native resize remains pending at drop");
            assert!(start.needs_frame());
        }
        release(&mut harness, point);
        if cross_display {
            for &id in &members {
                macos_moves_to_ext(&mut harness, id);
            }
        }
        harness.advance(SETTLE);
        let accepted = IRect::new(x, 20, x + 512, 394);
        for &id in &members {
            assert_eq!(
                frame(harness.world(), id),
                accepted,
                "accepted cached frame, cross={cross_display}, tabs={native_tabs}, id={id}"
            );
            harness.mock_state.update_window(id, |window| {
                assert_eq!(window.frame, accepted, "accepted mock frame, id={id}");
            });
        }
        for &id in &members {
            macos_tile(&mut harness, id, IRect::new(x, 20, x + 512, 768));
        }
        harness.advance(SETTLE);
        for &id in &members {
            assert_eq!(
                frame(harness.world(), id),
                accepted,
                "fresh tile restores the accepted cached slot, id={id}"
            );
            harness.mock_state.update_window(id, |window| {
                assert_eq!(
                    window.frame, accepted,
                    "fresh tile restores the mock slot, id={id}"
                );
            });
        }
    }
}

#[test]
fn drop_slot_same_display_preserves_bounds_when_retiring_an_observing_resize() {
    drop_slot_survives_an_adopting_resize(false);
}

#[test]
fn drop_slot_cross_display_preserves_bounds_when_retiring_an_observing_resize() {
    drop_slot_survives_an_adopting_resize(true);
}

/// macOS moves window `id` into the main display's space, as it does once a
/// drag or a display command puts the window there.
fn macos_moves_to_main(harness: &mut TestHarness, id: WinID) {
    harness
        .mock_state
        .update_window(id, |window| window.workspace_id = TEST_WORKSPACE_ID);
    harness.mock_state.os_activate_display(TEST_DISPLAY_ID);
}

fn main_frames(world: &mut World) -> Vec<IRect> {
    [0, 1, 2].map(|id| frame(world, id)).to_vec()
}

/// Drags window 100 from the external display and drops it at `to` on the
/// main display, then checks that it pushed the main strip's columns aside.
fn drop_from_ext(harness: &mut TestHarness, to: Origin) {
    let before = main_frames(harness.world());
    press_and_drag(harness, 100, to);
    release(harness, to);
    macos_moves_to_main(harness, 100);
    harness.advance(SETTLE);
    assert!(
        layout_on(harness.world(), TEST_WORKSPACE_ID)
            .iter()
            .any(|column| column == &[100]),
        "window 100 is a new column on the main display"
    );
    assert_ne!(
        main_frames(harness.world()),
        before,
        "the dropped column pushes the main strip's columns aside"
    );
}

fn empty_space_on_ext() -> Origin {
    Origin::new(TEST_DISPLAY_WIDTH + EXT_DISPLAY_WIDTH - 30, 600)
}

#[test]
fn a_window_dragged_back_off_a_strip_lets_its_columns_slide_back() {
    let mut harness = two_displays("", EXT_DISPLAY_HEIGHT);
    let before = main_frames(harness.world());
    for round in 1..=3 {
        drop_from_ext(&mut harness, Origin::new(20, 600));
        title_drag_to_ext(&mut harness, 100, empty_space_on_ext());
        assert_eq!(
            layout_on(harness.world(), TEST_WORKSPACE_ID),
            vec![vec![0], vec![1], vec![2]]
        );
        assert_eq!(
            main_frames(harness.world()),
            before,
            "drag back {round}: the main strip's columns return to where they were before the drop"
        );
    }
}

#[test]
fn a_window_moved_off_a_strip_by_keyboard_lets_its_columns_slide_back() {
    let mut harness = two_displays("", EXT_DISPLAY_HEIGHT);
    let before = main_frames(harness.world());
    drop_from_ext(&mut harness, Origin::new(20, 600));
    crate::assert_focused!(harness.world(), 100);
    harness.run(vec![command(Operation::MoveToDisplay(Direction::East))]);
    macos_moves_to_ext(&mut harness, 100);
    harness.advance(SETTLE);
    assert_eq!(
        layout_on(harness.world(), TEST_WORKSPACE_ID),
        vec![vec![0], vec![1], vec![2]]
    );
    assert_eq!(
        main_frames(harness.world()),
        before,
        "the main strip's columns return to where they were before the drop"
    );
}

/// A column that reaches the end of a strip wider than its display scrolls
/// the strip to show itself. When it leaves, the strip keeps its scroll but
/// never leaves empty space past its end, so no band shows at the display
/// edge.
#[test]
fn a_window_leaving_the_end_of_an_overflowing_strip_leaves_no_empty_space() {
    let mut harness = two_displays("", EXT_DISPLAY_HEIGHT);
    drop_from_ext(&mut harness, Origin::new(20, 600));
    for _ in 0..3 {
        harness.run(vec![command(Operation::Swap(Direction::East))]);
        harness.advance(SETTLE);
    }
    assert_eq!(
        layout_on(harness.world(), TEST_WORKSPACE_ID),
        vec![vec![0], vec![1], vec![2], vec![100]],
        "window 100 is the strip's last column"
    );
    harness.run(vec![command(Operation::MoveToDisplay(Direction::East))]);
    macos_moves_to_ext(&mut harness, 100);
    harness.advance(SETTLE);
    assert_eq!(
        layout_on(harness.world(), TEST_WORKSPACE_ID),
        vec![vec![0], vec![1], vec![2]]
    );
    let last = frame(harness.world(), 2);
    assert!(
        last.max.x >= TEST_DISPLAY_WIDTH,
        "the strip's last column reaches the display's right edge: {last:?}"
    );
}

/// #489: a window-snapping app moves an idle tiled window without resizing
/// it, as Rectangle's Move Left and Move Right do. The window keeps its
/// place in the strip, so the engine puts it back in its column.
#[test]
fn a_tiled_window_an_app_moves_without_a_resize_returns_to_its_column() {
    for shift in [IVec2::new(-150, 0), IVec2::new(150, 0), IVec2::new(0, 40)] {
        let mut harness = three_columns();
        let id = 1;
        let slot = harness.mock_state.ax_frame(id);
        let before = layout(harness.world());
        harness.mock_state.os_move_window(id, slot.min + shift);
        harness.advance(SETTLE);
        assert_eq!(
            harness.mock_state.ax_frame(id),
            slot,
            "moved by {shift:?}, the window is back in its column"
        );
        assert_eq!(layout(harness.world()), before, "moved by {shift:?}");
    }
}

/// A window that follows the pointer while the left button is held is the
/// person's drag, even from outside its title bar, as with a drag from an
/// app's own drag area. The engine leaves it where the pointer takes it.
#[test]
fn a_tiled_window_moved_while_the_button_is_held_is_left_where_it_goes() {
    let mut harness = three_columns();
    let id = 1;
    let slot = harness.mock_state.ax_frame(id);
    harness.mock_state.set_left_button_down(true);
    let moved = slot.min + IVec2::new(150, 0);
    harness.mock_state.os_move_window(id, moved);
    harness.advance(SETTLE);
    assert_eq!(harness.mock_state.ax_frame(id).min, moved);
    harness.mock_state.set_left_button_down(false);
}

/// #489: right after a drop, while the dropped window settles home, a
/// window-snapping app moves it without a resize. The engine still puts the
/// window back in its column.
#[test]
fn a_dropped_window_an_app_moves_while_it_settles_returns_to_its_column() {
    let mut harness = three_columns();
    let id = 1;
    let start = frame(harness.world(), id);
    let point = Origin::new(grab(start).x, TEST_DISPLAY_HEIGHT - 100);
    press_and_drag(&mut harness, id, point);
    release(&mut harness, point);
    harness.advance(ms(300));
    let slot = harness.mock_state.ax_frame(id);
    assert_eq!(slot, start, "the drop slid the window home");
    harness
        .mock_state
        .os_move_window(id, slot.min + IVec2::new(150, 0));
    harness.advance(SETTLE);
    assert_eq!(harness.mock_state.ax_frame(id), slot);
}

/// #489: an app that moves its tiled window off its column again after each
/// time the engine puts it back. The engine stops after a few answers and
/// lets the app keep the place it chose, instead of fighting it without end.
#[test]
fn an_app_that_keeps_moving_its_window_off_its_column_gets_a_few_answers() {
    let mut harness = three_columns();
    let id = 1;
    let slot = harness.mock_state.ax_frame(id);
    let off = slot.min + IVec2::new(150, 0);
    let mut answers = 0;
    for _ in 0..10 {
        harness.mock_state.os_move_window(id, off);
        harness.advance(ms(60));
        if harness.mock_state.ax_frame(id).min == slot.min {
            answers += 1;
        }
    }
    assert!(
        (1..=3).contains(&answers),
        "the engine put the window back {answers} times"
    );
    assert_eq!(harness.mock_state.ax_frame(id).min, off);
}

/// #489: an app that keeps moving its tiled window to a new place each time.
/// Once the engine stops answering, the place the app chose last does not
/// start the answers again, and a later answer puts the window back in its
/// column, never at a place the app chose.
#[test]
fn an_app_that_keeps_moving_its_window_to_new_places_gets_a_few_answers() {
    let mut harness = three_columns();
    let id = 1;
    let slot = harness.mock_state.ax_frame(id);
    let places = [slot.min + IVec2::new(150, 0), slot.min + IVec2::new(250, 0)];
    let mut answers = 0;
    for step in 0..10 {
        let place = places[step % 2];
        harness.mock_state.os_move_window(id, place);
        harness.advance(ms(60));
        let now = harness.mock_state.ax_frame(id).min;
        if now != place {
            answers += 1;
        }
    }
    assert!(
        (1..=3).contains(&answers),
        "the engine undid the app's move {answers} times"
    );
    assert_eq!(harness.mock_state.ax_frame(id).min, places[1]);

    // After a quiet second, a new move is answered, and the window goes back
    // to its column, not to the place the app chose last.
    harness.advance(ms(1500));
    harness.mock_state.os_move_window(id, places[0]);
    harness.advance(SETTLE);
    assert_eq!(harness.mock_state.ax_frame(id), slot);
}

/// #489: an app that moves its window off its column every 400 ms for
/// several seconds still gets only a few answers, because its moves never
/// leave a quiet second between them.
#[test]
fn an_app_that_moves_its_window_off_its_column_every_400_ms_gets_a_few_answers() {
    let mut harness = three_columns();
    let id = 1;
    let slot = harness.mock_state.ax_frame(id);
    let off = slot.min + IVec2::new(150, 0);
    let mut answers = 0;
    for _ in 0..12 {
        harness.mock_state.os_move_window(id, off);
        harness.advance(ms(400));
        if harness.mock_state.ax_frame(id).min == slot.min {
            answers += 1;
        }
    }
    assert!(
        (1..=3).contains(&answers),
        "the engine put the window back {answers} times"
    );
    assert_eq!(harness.mock_state.ax_frame(id).min, off);
}

/// #489: with the menu bar height set in the configuration, the engine's
/// displays differ from freshly read ones only by that setting. The engine
/// still puts a tiled window an app moved back in its column.
#[test]
fn a_tiled_window_an_app_moves_returns_with_a_menu_bar_height_setting() {
    let mut harness = three_columns();
    let world = harness.world();
    for mut display in world
        .query::<&mut crate::manager::Display>()
        .iter_mut(world)
    {
        display.set_menubar_height_override(Some(0));
    }
    let id = 1;
    let slot = harness.mock_state.ax_frame(id);
    harness
        .mock_state
        .os_move_window(id, slot.min + IVec2::new(150, 0));
    harness.advance(SETTLE);
    assert_eq!(harness.mock_state.ax_frame(id), slot);
}

/// #489: an app moves a tiled window that the strip parks as an edge sliver
/// onto the display, and then moves it again there. The engine does not send
/// the window back offscreen to its sliver, and leaves it where the app put
/// it, as it did before the first move.
#[test]
fn a_parked_window_an_app_moves_onto_the_display_stays_there() {
    let mut harness = harness_with("", TEST_DISPLAY_HEIGHT, 5);
    let id = 3;
    let parked = harness.mock_state.ax_frame(id);
    assert!(parked.center().x > TEST_DISPLAY_WIDTH, "parked: {parked:?}");
    for x in [300, 350] {
        let place = Origin::new(x, parked.min.y);
        harness.mock_state.os_move_window(id, place);
        harness.advance(SETTLE);
        assert_eq!(harness.mock_state.ax_frame(id).min, place, "moved to x={x}");
    }
}

/// Dropping a stacked (half-height) window into a new full-height column must
/// not be undone by `undo_tiled_drop` when the app emits a late resize echo
/// between its pre-drop size and the new column's size after verification
/// finishes.
#[test]
fn a_late_resize_echo_after_a_stack_to_column_drop_does_not_undo_the_drop() {
    let mut harness = three_columns();
    // Stack window 0 onto column 1 so column 1 has [1, 0] (half-height).
    let target_stack = middle_of(harness.world(), 1, 600);
    press_and_drag(&mut harness, 0, target_stack);
    release(&mut harness, target_stack);
    harness.advance(SETTLE);
    assert_eq!(layout(harness.world()), vec![vec![1, 0], vec![2]]);

    let stacked_size = frame(harness.world(), 0).size();
    // Drag window 0 out of the stack into a new column after column 1 (right of window 2).
    let right_of_two = {
        let f2 = frame(harness.world(), 2);
        Origin::new(f2.max.x - 10, f2.center().y)
    };
    press_and_drag(&mut harness, 0, right_of_two);
    release(&mut harness, right_of_two);
    // Advance past VerifyWindowSize so `engine == false`, still inside the 1 s TILED_DROP_WINDOW.
    harness.advance(ms(250));
    assert_eq!(layout(harness.world()), vec![vec![1], vec![2], vec![0]]);

    // App emits a late resize echo at 250 ms that holds for 250 ms (past the
    // 200 ms observation pause) before reporting the landed frame at 500 ms.
    let dropped_frame = frame(harness.world(), 0);
    let mid_height = i32::midpoint(stacked_size.y, dropped_frame.size().y);
    let echo = IRect::from_corners(
        dropped_frame.min,
        dropped_frame.min + IVec2::new(dropped_frame.size().x, mid_height),
    );
    harness.mock_state.update_window(0, |w| w.frame = echo);
    harness
        .world()
        .write_message(Event::WindowResized { window_id: 0 });
    harness.advance(ms(250));
    harness
        .mock_state
        .update_window(0, |w| w.frame = dropped_frame);
    harness
        .world()
        .write_message(Event::WindowResized { window_id: 0 });
    harness.advance(SETTLE);

    assert_eq!(
        layout(harness.world()),
        vec![vec![1], vec![2], vec![0]],
        "a late resize echo within [before, target] that clears after 250 ms must not undo the drop"
    );
}

/// A delayed third-party snap (such as Magnet's middle third or a same-origin
/// left third arriving as late as 850 ms after the drop) after a wider window
/// joins a narrower stack can land at a size between `before` and `target`.
/// Both different-origin and same-origin third snaps must still undo the drop.
#[test]
fn a_delayed_third_snap_after_joining_a_narrower_stack_undoes_the_drop() {
    for (label, third, target_y, delay_ms) in [
        (
            "different-origin middle third",
            IRect::new(341, 20, 682, 768),
            600,
            250,
        ),
        (
            "same-origin left third at 250 ms",
            IRect::new(0, 20, 341, 768),
            30,
            250,
        ),
        (
            "same-origin left third at 850 ms",
            IRect::new(0, 20, 341, 768),
            30,
            850,
        ),
    ] {
        let mut harness = three_columns();
        // Widen column 1 to 600 pt and narrow column 0 to 300 pt (so column 0
        // sits at the leftmost origin (0, 20) for the same-origin cases).
        for (id, width) in [(0, 300), (1, 600)] {
            let mut f = frame(harness.world(), id);
            f.max.x = f.min.x + width;
            harness.mock_state.update_window(id, |w| w.frame = f);
            let entity = harness
                .world()
                .query::<(Entity, &Window)>()
                .iter(harness.world())
                .find_map(|(e, w)| (w.id() == id).then_some(e))
                .unwrap();
            harness
                .world()
                .get_mut::<crate::ecs::Bounds>(entity)
                .unwrap()
                .0
                .x = width;
        }
        harness.advance(SETTLE);

        // Drop the 600 pt window 1 into the 300 pt leftmost column 0.
        let into_col0 = middle_of(harness.world(), 0, target_y);
        press_and_drag(&mut harness, 1, into_col0);
        release(&mut harness, into_col0);
        // Advance past VerifyWindowSize so `engine == false`, still inside TILED_DROP_WINDOW.
        harness.advance(ms(delay_ms));
        assert_eq!(
            layout(harness.world()).len(),
            2,
            "{label}: window 1 joined column 0"
        );

        // Magnet snaps window 1 to a persistent 341 x 748 third.
        macos_tile(&mut harness, 1, third);
        harness.advance(SETTLE);

        assert_eq!(
            layout(harness.world()),
            vec![vec![0], vec![1], vec![2]],
            "{label}: a delayed third-party snap must still undo the drop"
        );
    }
}

/// Paneru's own width presets include 1/3 columns. When a wider window (e.g.
/// 600 pt) joins the top of a narrower leftmost stack (300 pt), a transient AX
/// echo matching a 1/3 display rectangle (`341 x 748`) that clears back to the
/// landed frame during observation must not undo the drop.
#[test]
fn an_in_range_one_third_echo_that_clears_to_landed_does_not_undo_the_drop() {
    let mut harness = three_columns();
    for (id, width) in [(0, 300), (1, 600)] {
        let mut f = frame(harness.world(), id);
        f.max.x = f.min.x + width;
        harness.mock_state.update_window(id, |w| w.frame = f);
        let entity = harness
            .world()
            .query::<(Entity, &Window)>()
            .iter(harness.world())
            .find_map(|(e, w)| (w.id() == id).then_some(e))
            .unwrap();
        harness
            .world()
            .get_mut::<crate::ecs::Bounds>(entity)
            .unwrap()
            .0
            .x = width;
    }
    harness.advance(SETTLE);

    let into_col0_top = middle_of(harness.world(), 0, 30);
    press_and_drag(&mut harness, 1, into_col0_top);
    release(&mut harness, into_col0_top);
    harness.advance(ms(250));
    let expected = layout(harness.world());
    assert_eq!(expected.len(), 2, "window 1 joined column 0");
    let landed = frame(harness.world(), 1);

    // Transient echo matching a left-third rectangle at the landed origin,
    // clearing back to the landed frame before observation finishes.
    let echo = IRect::new(0, 20, 341, 768);
    harness.mock_state.update_window(1, |w| w.frame = echo);
    harness
        .world()
        .write_message(Event::WindowResized { window_id: 1 });
    harness.advance(ms(80));
    harness.mock_state.update_window(1, |w| w.frame = landed);
    harness
        .world()
        .write_message(Event::WindowResized { window_id: 1 });
    harness.advance(SETTLE);

    assert_eq!(
        layout(harness.world()),
        expected,
        "a transient 1/3-width echo that clears back to landed must not undo the drop"
    );
}

/// #603: A late macOS snap on a previously dropped window must not undo the
/// earlier drop or steal focus/corrupt layout while a second drag is active.
#[test]
fn a_late_snap_on_a_dropped_window_does_not_corrupt_a_second_drag() {
    let mut harness = three_columns();
    let target = middle_of(harness.world(), 0, 600);
    press_and_drag(&mut harness, 2, target);
    release(&mut harness, target);
    harness.advance(ms(100));
    assert_eq!(layout(harness.world()), vec![vec![0, 2], vec![1]]);
    assert!(
        harness
            .world()
            .resource::<crate::ecs::drag::DropUndo>()
            .is_pending(),
        "dropping W1 must arm DropUndo"
    );

    harness.mock_state.focus_window_unreported(1);
    harness
        .world()
        .write_message(Event::WindowFocused { window_id: 1 });
    harness.advance(FRAME);
    let w1 = window_entity(&mut harness, 1);
    press_and_drag(&mut harness, 1, Origin::new(300, 300));
    assert!(drag_state(harness.world()).is_dragging());
    assert_eq!(drag_state(harness.world()).window(), Some(w1));
    assert!(
        !harness
            .world()
            .resource::<crate::ecs::drag::DropUndo>()
            .is_pending(),
        "starting a second drag must clear stale DropUndo"
    );
    crate::assert_focused!(harness.world(), 1);

    let w1_bounds_before = harness.world().get::<crate::ecs::Bounds>(w1).unwrap().0;
    let w1_frame_before = frame(harness.world(), 1);

    macos_tile(&mut harness, 2, IRect::new(0, 20, 512, 768));
    harness.advance(ms(100));

    assert_eq!(
        layout(harness.world()),
        vec![vec![0, 2], vec![1]],
        "late snap on W1 must not revert layout during W2 drag"
    );
    assert!(drag_state(harness.world()).is_dragging());
    assert_eq!(drag_state(harness.world()).window(), Some(w1));
    assert_eq!(
        harness.world().get::<crate::ecs::Bounds>(w1).unwrap().0,
        w1_bounds_before,
        "late snap on W1 must not reset W2 Bounds during W2 drag"
    );
    assert_eq!(
        frame(harness.world(), 1),
        w1_frame_before,
        "late snap on W1 must not move W2 during W2 drag"
    );
    crate::assert_focused!(harness.world(), 1);
}

/// #604: Undoing a macOS snap after edge-scrolling during a drag must restore
/// the strip offset and retarget `NativeResizeStart` to the true restored slot
/// origin without fighting layout.
#[test]
fn undo_tiled_drop_after_edge_scroll_restores_strip_without_fighting_layout() {
    let mut harness = TestHarness::new().with_windows(6);
    harness.settle();
    harness.advance(SETTLE);
    harness.run(vec![command(Operation::Focus(Direction::Last))]);
    harness.advance(SETTLE);

    let before_layout = layout(harness.world());
    let before_strip_x = strip_x(harness.world(), TEST_WORKSPACE_ID);
    let before_frame = frame(harness.world(), 4);

    let edge = Origin::new(2, 500);
    press_and_drag(&mut harness, 4, edge);
    harness.advance(ms(540));
    assert!(
        strip_x(harness.world(), TEST_WORKSPACE_ID) > before_strip_x,
        "edge scroll must shift the strip right"
    );
    release(&mut harness, edge);
    assert_ne!(
        layout(harness.world()),
        before_layout,
        "dropping after edge scroll must change layout"
    );

    macos_tile(&mut harness, 4, IRect::new(0, 20, 1024, 768));
    assert_eq!(
        layout(harness.world()),
        before_layout,
        "undo_tiled_drop must restore the pre-drop layout"
    );
    assert_eq!(
        strip_x(harness.world(), TEST_WORKSPACE_ID),
        before_strip_x,
        "undo_tiled_drop must restore the pre-drag strip offset"
    );
    {
        let w4 = window_entity(&mut harness, 4);
        let world = harness.world();
        let current_strip_pos = world
            .query_filtered::<(&LayoutStrip, &crate::ecs::Position), With<crate::ecs::SelectedVirtualMarker>>()
            .iter(world)
            .find(|(strip, _)| strip.id() == TEST_WORKSPACE_ID)
            .expect("shown strip")
            .1
            .0;
        let target_origin = world
            .get::<crate::ecs::drag::NativeResizeStart>(w4)
            .expect("NativeResizeStart active after undo")
            .target_origin();
        let presented_origin = world.get::<crate::ecs::PresentedOrigin>(w4).unwrap().0;
        let layout_pos = world.get::<crate::ecs::LayoutPosition>(w4).unwrap().0;
        assert_eq!(target_origin, before_frame.min);
        assert_eq!(target_origin, presented_origin);
        assert_eq!(target_origin, layout_pos + current_strip_pos);
    }

    harness.advance(ms(600));
    assert_eq!(
        frame(harness.world(), 4),
        before_frame,
        "window must settle at its restored slot origin and size"
    );

    let total_writes = |harness: &TestHarness| {
        let mut writes = 0;
        harness.mock_state.update_window(4, |w| {
            writes = w.position_writes + w.resize_writes;
        });
        writes
    };
    let writes_after_restore = total_writes(&harness);

    for step in 0..55 {
        harness.advance(ms(100));
        assert_eq!(
            frame(harness.world(), 4),
            before_frame,
            "restored window must stay at its slot at step {step} without layout fighting"
        );
    }
    assert_eq!(
        total_writes(&harness),
        writes_after_restore,
        "undo_tiled_drop must not fight layout with extra position/resize writes"
    );
    assert_eq!(
        strip_x(harness.world(), TEST_WORKSPACE_ID),
        before_strip_x,
        "strip offset must remain at the restored pre-drag offset"
    );
    crate::assert_focused!(harness.world(), 4);
}

/// #605: Once `snap_candidate` is set during `Observing` for a same-origin
/// thirds snap, minor 1px frame jitter arriving past `TILED_DROP_WINDOW` must
/// preserve `snap_candidate` until observation finishes so the drop still undoes.
#[test]
fn a_1px_jitter_past_the_drop_window_does_not_drop_a_pending_thirds_snap_undo() {
    for (initial_right, jitter_right, fail_settlement_read) in
        [(341, 342, false), (343, 344, false), (343, 344, true)]
    {
        let mut harness = three_columns();
        for (id, width) in [(0, 300), (1, 600)] {
            let mut f = frame(harness.world(), id);
            f.max.x = f.min.x + width;
            harness.mock_state.update_window(id, |w| w.frame = f);
            let entity = window_entity(&mut harness, id);
            harness
                .world()
                .get_mut::<crate::ecs::Bounds>(entity)
                .unwrap()
                .0
                .x = width;
        }
        harness.advance(SETTLE);

        let into_col0_top = middle_of(harness.world(), 0, 30);
        press_and_drag(&mut harness, 1, into_col0_top);
        release(&mut harness, into_col0_top);
        harness.advance(ms(880));
        assert_eq!(
            layout(harness.world()),
            vec![vec![1, 0], vec![2]],
            "window 1 joined column 0"
        );

        // Same-origin thirds snap near the end of the 1s drop window enters Observing { snap_candidate: true }.
        macos_tile(&mut harness, 1, IRect::new(0, 20, initial_right, 768));

        if fail_settlement_read {
            // Fail the settlement read so NativeResizeStart enters Phase::Settling { Adopt(343) }
            // past TILED_DROP_WINDOW, then deliver the 1px jitter on the retry read.
            harness
                .mock_state
                .update_window(1, |w| w.frame_read_failures = u8::MAX);
            harness.advance(ms(250));
            harness.mock_state.update_window(1, |w| {
                w.frame_read_failures = 0;
                w.frame = IRect::new(0, 20, jitter_right, 768);
            });
            harness.advance(ms(250));
        } else {
            // Advance past TILED_DROP_WINDOW (1s), still within NATIVE_RESIZE_SETTLE (200ms).
            harness.advance(ms(120));

            // 1px jitter past TILED_DROP_WINDOW must preserve snap_candidate (even across 343 -> 344).
            harness
                .mock_state
                .update_window(1, |w| w.frame = IRect::new(0, 20, jitter_right, 768));
            harness
                .world()
                .write_message(Event::WindowResized { window_id: 1 });
            harness.advance(FRAME);
        }

        harness.advance(SETTLE);
        assert_eq!(
            layout(harness.world()),
            vec![vec![0], vec![1], vec![2]],
            "1px jitter ({initial_right} -> {jitter_right}, fail_read={fail_settlement_read}) past TILED_DROP_WINDOW must not drop a pending thirds-snap undo"
        );
        assert_eq!(frame(harness.world(), 1).width(), 600);
        crate::assert_focused!(harness.world(), 1);
    }
}

/// #603 (Sol R1 S1): A late macOS snap on W1 arriving in the same update batch
/// as W2's new drag start must be suppressed instead of reverting layout or
/// stealing focus before `drag_events` runs.
#[test]
fn late_snap_and_new_drag_in_one_batch_do_not_undo_earlier_drop() {
    let mut harness = three_columns();
    let target = middle_of(harness.world(), 0, 600);
    press_and_drag(&mut harness, 2, target);
    release(&mut harness, target);
    harness.advance(ms(100));
    assert_eq!(layout(harness.world()), vec![vec![0, 2], vec![1]]);

    harness.mock_state.focus_window_unreported(1);
    harness
        .world()
        .write_message(Event::WindowFocused { window_id: 1 });
    harness.advance(FRAME);

    let start_1 = frame(harness.world(), 1);
    let grab_1 = grab(start_1);
    let dragged_to = grab_1 + Origin::new(20, 20);
    let w1 = window_entity(&mut harness, 1);

    // Deliver W1's (wid 2) macOS tile snap and W2's (wid 1) drag start in one update batch.
    harness
        .mock_state
        .update_window(2, |w| w.frame = IRect::new(0, 20, 512, 768));
    harness
        .world()
        .write_message(Event::WindowMoved { window_id: 2 });
    harness
        .world()
        .write_message(Event::WindowResized { window_id: 2 });

    harness.mock_state.set_left_button_down(true);
    harness.world().write_message(mouse_down(grab_1, Some(1)));
    harness.world().write_message(mouse_dragged(dragged_to));
    harness.mock_state.update_window(1, |w| {
        let size = w.frame.size();
        let origin = start_1.min + (dragged_to - grab_1);
        w.frame = IRect::from_corners(origin, origin + size);
    });
    harness
        .world()
        .write_message(Event::WindowMoved { window_id: 1 });
    harness.advance(FRAME);

    assert_eq!(
        layout(harness.world()),
        vec![vec![0, 2], vec![1]],
        "same-batch snap on W1 must not revert layout when W2 starts dragging"
    );
    assert!(
        !harness
            .world()
            .resource::<crate::ecs::drag::DropUndo>()
            .is_pending(),
        "W2's accepted drag start must clear DropUndo in the same batch"
    );
    assert_eq!(drag_state(harness.world()).window(), Some(w1));
    crate::assert_focused!(harness.world(), 1);
}

fn is_maximized_in_strip(harness: &mut TestHarness, id: WinID) -> bool {
    let entity = window_entity(harness, id);
    let world = harness.world();
    world
        .query::<&LayoutStrip>()
        .iter(world)
        .any(|strip| strip.maximized(entity).is_some())
}

/// #603 (Sol R1 S2, R4 S9): Non-drag clicks (content click, empty desktop click,
/// single title-bar press-and-release, and a title-bar control double-click
/// that leaves layout intact) must leave `DropUndo` armed.
#[test]
fn non_drag_clicks_after_drop_keep_drop_undo_armed() {
    for kind in ["content", "desktop", "title-bar", "double-click"] {
        let mut harness = three_columns();
        let target = middle_of(harness.world(), 0, 600);
        press_and_drag(&mut harness, 2, target);
        release(&mut harness, target);
        harness.advance(ms(100));
        assert_eq!(layout(harness.world()), vec![vec![0, 2], vec![1]]);
        assert!(
            harness
                .world()
                .resource::<crate::ecs::drag::DropUndo>()
                .is_pending()
        );

        match kind {
            "content" => {
                let inside = frame(harness.world(), 1).center();
                press_at(&mut harness, inside);
                harness.advance(FRAME);
                release(&mut harness, inside);
                harness.advance(FRAME);
            }
            "desktop" => {
                let empty = Origin::new(980, 400);
                harness.mock_state.set_left_button_down(true);
                harness.world().write_message(mouse_down(empty, None));
                harness.advance(FRAME);
                release(&mut harness, empty);
                harness.advance(FRAME);
            }
            "title-bar" => {
                let title = grab(frame(harness.world(), 1));
                harness.mock_state.update_window(1, |w| {
                    w.controls
                        .push(IRect::from_center_size(title, Origin::new(16, 16)));
                });
                press_at(&mut harness, title);
                harness.advance(FRAME);
                assert!(
                    matches!(drag_state(harness.world()), DragState::Pressed(_)),
                    "single title-bar press must enter DragState::Pressed"
                );
                assert!(
                    harness
                        .world()
                        .resource::<crate::ecs::drag::DropUndo>()
                        .is_pending(),
                    "single title-bar press must keep pending DropUndo until a drag is confirmed"
                );
                release(&mut harness, title);
                harness.advance(FRAME);
            }
            "double-click" => {
                let title = grab(frame(harness.world(), 1));
                harness.mock_state.update_window(1, |w| {
                    w.controls
                        .push(IRect::from_center_size(title, Origin::new(16, 16)));
                });
                harness.mock_state.simulate_double_click(title);
                harness.advance(FRAME);
                harness.advance(FRAME);
                assert_eq!(drag_state(harness.world()), DragState::Idle);
                assert!(
                    !is_maximized_in_strip(&mut harness, 1),
                    "control double-click must not maximize window 1"
                );
            }
            _ => unreachable!(),
        }

        assert!(
            harness
                .world()
                .resource::<crate::ecs::drag::DropUndo>()
                .is_pending(),
            "{kind} click must not clear pending DropUndo"
        );

        macos_tile(&mut harness, 2, IRect::new(0, 20, 512, 768));
        harness.advance(SETTLE);
        assert_eq!(
            layout(harness.world()),
            vec![vec![0], vec![1], vec![2]],
            "late snap after {kind} click must still undo the drop"
        );
    }
}

/// #603 (Sol R4 S9): A macOS tile snap arriving while another window is in
/// `DragState::Pressed` must defer `DropUndo` until the press ends: releasing
/// without dragging executes the undo, while confirming a drag discards it.
#[test]
fn snap_during_pressed_title_bar_defers_undo_until_release_or_cancels_on_drag() {
    // 1. Direct snap before the 1s drop deadline still executes after release past 1s.
    {
        let mut harness = three_columns();
        let target = middle_of(harness.world(), 0, 600);
        press_and_drag(&mut harness, 2, target);
        release(&mut harness, target);
        harness.advance(ms(800));

        let title = grab(frame(harness.world(), 1));
        press_at(&mut harness, title);
        harness.advance(FRAME);
        assert!(matches!(drag_state(harness.world()), DragState::Pressed(_)));

        // Direct macOS half-tile snap arrives at ~900 ms (before the 1 s drop deadline).
        harness.advance(ms(100));
        macos_tile(&mut harness, 2, IRect::new(0, 20, 512, 768));
        harness.advance(FRAME);
        assert_eq!(
            layout(harness.world()),
            vec![vec![0, 2], vec![1]],
            "snap during Pressed must defer undo while a drag may still confirm"
        );
        assert!(
            harness
                .world()
                .resource::<crate::ecs::drag::DropUndo>()
                .is_pending(),
            "DropUndo must stay armed while Pressed has not confirmed a drag"
        );

        // Hold past TILED_DROP_WINDOW (1 s) and beyond TILE_RESTORE_HOLD (1 s after the 900 ms
        // snap) so W1's NativeResizeStart exits Holding before W2 releases without dragging.
        for _ in 0..12 {
            harness.advance(ms(100));
        }
        let dropped_entity = harness
            .world()
            .query::<(Entity, &Window)>()
            .iter(harness.world())
            .find_map(|(entity, window)| (window.id() == 2).then_some(entity))
            .expect("dropped window 2 entity");
        assert!(
            harness
                .world()
                .get::<crate::ecs::drag::NativeResizeStart>(dropped_entity)
                .is_none_or(|start| !start.restores_tile()),
            "NativeResizeStart must have left Holding before W2 releases"
        );
        assert!(
            harness
                .world()
                .resource::<crate::ecs::drag::DropUndo>()
                .is_pending(),
            "qualified DropUndo deferred during Pressed must survive past NativeResizeStart exit"
        );

        release(&mut harness, title);
        harness.advance(FRAME);
        assert_eq!(
            layout(harness.world()),
            vec![vec![0], vec![1], vec![2]],
            "releasing a non-drag title-bar press after Holding ends must still apply the qualified undo"
        );
    }

    // 2. Confirming a drag after a snap during Pressed (including past Holding) discards DropUndo.
    for hold_ms in [0u64, 1200] {
        let mut harness = three_columns();
        let target = middle_of(harness.world(), 0, 600);
        press_and_drag(&mut harness, 2, target);
        release(&mut harness, target);
        harness.advance(FRAME);

        let start_1 = frame(harness.world(), 1);
        let grab_1 = grab(start_1);
        press_at(&mut harness, grab_1);
        harness.advance(FRAME);
        assert!(matches!(drag_state(harness.world()), DragState::Pressed(_)));

        macos_tile(&mut harness, 2, IRect::new(0, 20, 512, 768));
        harness.advance(FRAME);
        for _ in 0..(hold_ms / 100) {
            harness.advance(ms(100));
        }

        let dragged_to = grab_1 + Origin::new(20, 20);
        harness.mock_state.update_window(1, |w| {
            let size = w.frame.size();
            let origin = start_1.min + (dragged_to - grab_1);
            w.frame = IRect::from_corners(origin, origin + size);
        });
        harness
            .world()
            .write_message(Event::WindowMoved { window_id: 1 });
        harness.world().write_message(mouse_dragged(dragged_to));
        harness.advance(FRAME);
        assert!(drag_state(harness.world()).is_dragging());
        assert!(
            !harness
                .world()
                .resource::<crate::ecs::drag::DropUndo>()
                .is_pending(),
            "confirming a drag on window 1 must discard pending DropUndo"
        );
        release(&mut harness, dragged_to);
        harness.advance(FRAME);
        assert_eq!(
            layout(harness.world()),
            vec![vec![0, 2], vec![1]],
            "layout must stay dropped once the second drag confirmed"
        );
    }
}

/// #603 (Sol R7 S10): A strip-reordering command (such as swapping columns)
/// while a title-bar press holds must clear a qualified deferred `DropUndo` so
/// releasing the press cannot overwrite the newer layout.
#[test]
fn column_swap_during_pressed_title_bar_clears_deferred_drop_undo() {
    let mut harness = three_columns();
    let target = middle_of(harness.world(), 0, 600);
    press_and_drag(&mut harness, 2, target);
    release(&mut harness, target);
    harness.advance(ms(800));

    let title = grab(frame(harness.world(), 1));
    press_at(&mut harness, title);
    harness.advance(ms(100));
    macos_tile(&mut harness, 2, IRect::new(0, 20, 512, 768));
    harness.advance(FRAME);
    for _ in 0..12 {
        harness.advance(ms(100));
    }

    harness.mock_state.focus_window(1);
    harness.settle();
    harness.world().write_message(Event::Command {
        command: crate::commands::Command::Window(crate::commands::Operation::Swap(
            crate::commands::Direction::West,
        )),
    });
    harness.settle();
    assert_eq!(layout(harness.world()), vec![vec![1], vec![0, 2]]);
    assert!(
        !harness
            .world()
            .resource::<crate::ecs::drag::DropUndo>()
            .is_pending(),
        "swapping columns while a press holds must clear deferred DropUndo"
    );

    release(&mut harness, title);
    harness.advance(FRAME);
    assert_eq!(
        layout(harness.world()),
        vec![vec![1], vec![0, 2]],
        "releasing the title-bar press after a column swap must preserve the swap"
    );
}

/// #603 (Sol R8 S11): A width command that leaves column order and stack
/// membership unchanged while a title-bar press holds must clear a qualified
/// deferred `DropUndo` so releasing the press cannot restore pre-drop widths.
#[test]
fn width_command_during_pressed_title_bar_clears_deferred_drop_undo() {
    let mut harness = three_columns();
    let target = middle_of(harness.world(), 0, 600);
    press_and_drag(&mut harness, 2, target);
    release(&mut harness, target);
    harness.advance(ms(800));

    let title = grab(frame(harness.world(), 1));
    press_at(&mut harness, title);
    harness.advance(ms(100));
    macos_tile(&mut harness, 2, IRect::new(0, 20, 512, 768));
    harness.advance(FRAME);
    for _ in 0..12 {
        harness.advance(ms(100));
    }

    harness.mock_state.focus_window(0);
    harness.settle();
    harness.world().write_message(Event::Command {
        command: crate::commands::Command::Window(crate::commands::Operation::SetWidth(0.75)),
    });
    harness.settle();
    let resized_width = frame(harness.world(), 0).width();
    assert_eq!(resized_width, 768);
    assert_eq!(layout(harness.world()), vec![vec![0, 2], vec![1]]);
    assert!(
        !harness
            .world()
            .resource::<crate::ecs::drag::DropUndo>()
            .is_pending(),
        "resizing a column while a press holds must clear deferred DropUndo"
    );

    release(&mut harness, title);
    harness.advance(SETTLE);
    assert_eq!(
        frame(harness.world(), 0).width(),
        resized_width,
        "releasing the title-bar press after a width command must keep the resized width"
    );
    assert_eq!(layout(harness.world()), vec![vec![0, 2], vec![1]]);
}

/// #603 (Sol R9 S13): When an app resizes itself via `NativeFrame::Settled`
/// in the same strip while a title-bar press holds, a qualified deferred
/// `DropUndo` must be cleared so releasing the press cannot overwrite the
/// adopted width.
#[test]
fn native_settled_resize_during_pressed_title_bar_clears_deferred_drop_undo() {
    let mut harness = three_columns();
    let target = middle_of(harness.world(), 0, 600);
    press_and_drag(&mut harness, 2, target);
    release(&mut harness, target);
    harness.advance(ms(800));

    let title = grab(frame(harness.world(), 1));
    press_at(&mut harness, title);
    harness.advance(ms(100));
    macos_tile(&mut harness, 2, IRect::new(0, 20, 512, 768));
    harness.advance(FRAME);
    for _ in 0..12 {
        harness.advance(ms(100));
    }

    let before_0 = frame(harness.world(), 0);
    let app_resized_0 = IRect::new(
        before_0.min.x,
        before_0.min.y,
        before_0.min.x + 560,
        before_0.max.y,
    );
    harness
        .mock_state
        .update_window(0, |w| w.frame = app_resized_0);
    harness
        .world()
        .write_message(Event::WindowResized { window_id: 0 });
    for _ in 0..3 {
        harness.advance(ms(100));
    }
    harness.settle();
    assert_eq!(frame(harness.world(), 0).width(), 560);
    assert_eq!(layout(harness.world()), vec![vec![0, 2], vec![1]]);
    assert!(
        !harness
            .world()
            .resource::<crate::ecs::drag::DropUndo>()
            .is_pending(),
        "adopting a native resize while a press holds must clear deferred DropUndo"
    );

    release(&mut harness, title);
    harness.advance(SETTLE);
    assert_eq!(
        frame(harness.world(), 0).width(),
        560,
        "releasing the title-bar press after a native resize must keep the adopted width"
    );
    assert_eq!(layout(harness.world()), vec![vec![0, 2], vec![1]]);
}

/// #603 (Sol R2 S5): Maximizing another window in the same strip (via a
/// title-bar double-click) must invalidate `DropUndo` so a subsequent late
/// snap on the previously dropped window cannot overwrite the maximized strip.
#[test]
fn maximize_in_same_strip_invalidates_drop_undo_so_late_snap_preserves_maximize() {
    let mut harness = three_columns();
    let target = middle_of(harness.world(), 0, 600);
    press_and_drag(&mut harness, 2, target);
    release(&mut harness, target);
    harness.advance(ms(100));
    assert_eq!(layout(harness.world()), vec![vec![0, 2], vec![1]]);
    assert!(
        harness
            .world()
            .resource::<crate::ecs::drag::DropUndo>()
            .is_pending(),
        "dropping window 2 onto column 0 must arm DropUndo"
    );

    let title = grab(frame(harness.world(), 1));
    harness.mock_state.simulate_double_click(title);
    harness.advance(ms(100));

    assert!(
        is_maximized_in_strip(&mut harness, 1),
        "title-bar double-click must maximize window 1"
    );
    assert!(
        !harness
            .world()
            .resource::<crate::ecs::drag::DropUndo>()
            .is_pending(),
        "maximizing in the same strip must invalidate pending DropUndo"
    );

    macos_tile(&mut harness, 2, IRect::new(0, 20, 512, 768));
    harness.advance(SETTLE);
    assert!(
        is_maximized_in_strip(&mut harness, 1),
        "late snap after same-strip maximize must keep window 1 maximized"
    );
    assert_eq!(layout(harness.world()), vec![vec![0, 2], vec![1]]);
}

/// #605 (Sol R2 S6): When top edge padding offsets the managed slot to `y = 22`,
/// a 1px jitter past `TILED_DROP_WINDOW` (`y = 20` -> `y = 19`) crosses the
/// 2pt slot-proximity threshold while remaining inside the thirds rectangle and
/// must still preserve `snap_candidate`.
#[test]
fn thirds_snap_candidate_survives_jitter_past_slot_proximity_with_padding() {
    let mut harness = harness_with("[padding]\ntop = 2\n", TEST_DISPLAY_HEIGHT, 3);
    for (id, width) in [(0, 300), (1, 600)] {
        let mut f = frame(harness.world(), id);
        f.max.x = f.min.x + width;
        harness.mock_state.update_window(id, |w| w.frame = f);
        let entity = window_entity(&mut harness, id);
        harness
            .world()
            .get_mut::<crate::ecs::Bounds>(entity)
            .unwrap()
            .0
            .x = width;
    }
    harness.advance(SETTLE);

    let into_col0_top = middle_of(harness.world(), 0, 32);
    press_and_drag(&mut harness, 1, into_col0_top);
    release(&mut harness, into_col0_top);
    harness.advance(ms(880));
    assert_eq!(
        layout(harness.world()),
        vec![vec![1, 0], vec![2]],
        "window 1 joined column 0"
    );
    assert_eq!(frame(harness.world(), 1).min.y, 22);

    // Thirds snap at y=20 sits 2pt above the padded slot at y=22.
    macos_tile(&mut harness, 1, IRect::new(0, 20, 341, 768));
    harness.advance(ms(150));

    // Past TILED_DROP_WINDOW, 1px upward jitter to y=19 is 3pt from the slot
    // (> RESIZE_STEP_TOLERANCE) yet still within is_third_tile's y=20 +/- 2pt.
    harness
        .mock_state
        .update_window(1, |w| w.frame = IRect::new(0, 19, 341, 768));
    harness
        .world()
        .write_message(Event::WindowResized { window_id: 1 });
    harness.advance(FRAME);
    harness.advance(SETTLE);

    assert_eq!(
        layout(harness.world()),
        vec![vec![0], vec![1], vec![2]],
        "thirds jitter past slot proximity with padding must keep snap_candidate and undo the drop"
    );
    crate::assert_focused!(harness.world(), 1);
}

/// #605 (Sol R1 S3): Leaving the detected thirds rectangle for an unrelated
/// size must clear `snap_candidate` instead of undoing the drop.
#[test]
fn non_thirds_frame_after_thirds_candidate_clears_snap_candidate_and_does_not_undo() {
    let mut harness = three_columns();
    for (id, width) in [(0, 300), (1, 600)] {
        let mut f = frame(harness.world(), id);
        f.max.x = f.min.x + width;
        harness.mock_state.update_window(id, |w| w.frame = f);
        let entity = window_entity(&mut harness, id);
        harness
            .world()
            .get_mut::<crate::ecs::Bounds>(entity)
            .unwrap()
            .0
            .x = width;
    }
    harness.advance(SETTLE);

    let into_col0_top = middle_of(harness.world(), 0, 30);
    press_and_drag(&mut harness, 1, into_col0_top);
    release(&mut harness, into_col0_top);
    harness.advance(ms(880));
    assert_eq!(
        layout(harness.world()),
        vec![vec![1, 0], vec![2]],
        "window 1 joined column 0"
    );

    // Same-origin thirds echo starts Observing { snap_candidate: true }.
    macos_tile(&mut harness, 1, IRect::new(0, 20, 341, 768));
    harness.advance(ms(120));

    // Window settles at an unrelated size outside any thirds rectangle.
    macos_tile(&mut harness, 1, IRect::new(0, 20, 320, 500));
    harness.advance(SETTLE);

    assert_eq!(
        layout(harness.world()),
        vec![vec![1, 0], vec![2]],
        "non-thirds frame must clear snap_candidate rather than undoing the drop"
    );
}

/// #603 / #604 (Sol R3 S5): If window A is maximized and refusing width while
/// window B is dropped onto another column of the same strip, rolling back A's
/// refused maximize must invalidate `DropUndo` so a subsequent macOS snap on B
/// cannot reinstate A's refused maximize.
#[test]
fn refused_maximize_rollback_invalidates_pending_drop_undo() {
    let mut harness = harness_with(
        "[options]\nanimation_speed = 10000.0\nfocus_follows_mouse = false\n",
        TEST_DISPLAY_HEIGHT,
        3,
    );
    harness.run(vec![command(Operation::Focus(Direction::First))]);
    let max_width = frame(harness.world(), 0).width() + 40;
    harness.mock_state.update_window(0, |window| {
        window.maximum_size = Some(Size::new(max_width, 4000));
    });
    let title = grab(frame(harness.world(), 0));
    harness.mock_state.simulate_double_click(title);
    harness.advance(ms(50));
    assert!(
        is_maximized_in_strip(&mut harness, 0),
        "window 0 must enter strip maximize before refusal rollback"
    );

    // Reveal columns 1 and 2 on screen while window 0 remains maximized and
    // within the refusal grace window.
    harness
        .world()
        .write_message(command(Operation::Focus(Direction::Last)));
    harness.advance(ms(50));

    let target = middle_of(harness.world(), 1, 600);
    press_and_drag(&mut harness, 2, target);
    release(&mut harness, target);
    harness.advance(FRAME);
    assert!(
        is_maximized_in_strip(&mut harness, 0),
        "window 0 must stay maximized when DropUndo arms"
    );
    assert_eq!(layout(harness.world()), vec![vec![0], vec![1, 2]]);
    assert!(
        harness
            .world()
            .resource::<crate::ecs::drag::DropUndo>()
            .is_pending(),
        "dropping window 2 onto column 1 must arm DropUndo"
    );

    // Let maximize refusal roll back within TILED_DROP_WINDOW (1s).
    harness.advance(ms(450));
    assert!(
        !is_maximized_in_strip(&mut harness, 0),
        "refused maximize must roll back to tiled"
    );
    assert!(
        !harness
            .world()
            .resource::<crate::ecs::drag::DropUndo>()
            .is_pending(),
        "refused maximize rollback must invalidate pending DropUndo for that strip"
    );

    // A macOS snap on the dropped window must not reinstate the refused maximize.
    macos_tile(&mut harness, 2, IRect::new(0, 20, 512, 768));
    harness.advance(SETTLE);
    assert!(
        !is_maximized_in_strip(&mut harness, 0),
        "late snap after refused maximize rollback must keep window 0 unmaximized"
    );
    assert_eq!(layout(harness.world()), vec![vec![0], vec![1, 2]]);
}

/// Self-validating `DropUndo`: vertical resize, tabbed-display, and balance
/// commands on the dropped strip must clear pending `DropUndo` centrally
/// without caller-side hooks.
#[test]
fn self_validating_drop_undo_clears_on_strip_mutations() {
    for op in [
        Operation::ResizeVertical(crate::commands::ResizeDirection::Grow),
        Operation::ToggleTabbedDisplay,
    ] {
        let mut harness = three_columns();
        let target = middle_of(harness.world(), 0, 600);
        press_and_drag(&mut harness, 2, target);
        release(&mut harness, target);
        harness.advance(ms(100));
        assert_eq!(layout(harness.world()), vec![vec![0, 2], vec![1]]);
        assert!(
            harness
                .world()
                .resource::<crate::ecs::drag::DropUndo>()
                .is_pending(),
            "dropping window 2 onto column 0 must arm DropUndo"
        );

        harness.mock_state.focus_window(0);
        harness.settle();
        harness.world().write_message(command(op.clone()));
        harness.settle();
        assert!(
            !harness
                .world()
                .resource::<crate::ecs::drag::DropUndo>()
                .is_pending(),
            "{op:?} on the dropped strip must centrally clear pending DropUndo"
        );
    }

    let mut harness = three_columns();
    let mut f1 = frame(harness.world(), 1);
    f1.max.x = f1.min.x + 500;
    harness.mock_state.update_window(1, |w| w.frame = f1);
    let w1 = window_entity(&mut harness, 1);
    harness
        .world()
        .get_mut::<crate::ecs::Bounds>(w1)
        .unwrap()
        .0
        .x = 500;
    harness.advance(SETTLE);

    let target = middle_of(harness.world(), 0, 600);
    press_and_drag(&mut harness, 2, target);
    release(&mut harness, target);
    harness.advance(ms(100));
    assert!(
        harness
            .world()
            .resource::<crate::ecs::drag::DropUndo>()
            .is_pending()
    );

    harness.mock_state.focus_window(0);
    harness.settle();
    harness.world().write_message(command(Operation::Balance));
    harness.settle();
    assert!(
        !harness
            .world()
            .resource::<crate::ecs::drag::DropUndo>()
            .is_pending(),
        "Balance changing another column's width must centrally clear pending DropUndo"
    );
}

/// Self-validating `DropUndo`: a pre-existing animated `ResizeMarker`
/// completing on an unrelated column after a drop must not falsely invalidate
/// pending `DropUndo`.
#[test]
fn self_validating_drop_undo_survives_preexisting_resize() {
    let mut harness = harness_with(
        "[options]\nanimation_speed = 5.0\nfocus_follows_mouse = false\n",
        TEST_DISPLAY_HEIGHT,
        3,
    );
    // Start an animated width resize on rightmost window 2 so columns 0 and 1
    // stay stationary for dragging window 0 onto column 1.
    harness.mock_state.focus_window(2);
    harness.settle();
    let initial_width = frame(harness.world(), 2).width();
    harness
        .world()
        .write_message(command(Operation::SetWidth(0.4)));
    harness.advance(FRAME);
    let w2 = window_entity(&mut harness, 2);
    assert_ne!(initial_width, 410);
    assert!(
        harness
            .world()
            .get::<crate::ecs::ResizeMarker>(w2)
            .is_some(),
        "window 2 must have an in-flight ResizeMarker before the drop"
    );

    let target = middle_of(harness.world(), 1, 600);
    press_and_drag(&mut harness, 0, target);
    release(&mut harness, target);
    assert_eq!(layout(harness.world()), vec![vec![1, 0], vec![2]]);
    assert!(
        harness
            .world()
            .resource::<crate::ecs::drag::DropUndo>()
            .is_pending(),
        "dropping window 0 onto column 1 must arm DropUndo"
    );
    harness.advance(ms(400));
    assert!(
        harness
            .world()
            .get::<crate::ecs::ResizeMarker>(w2)
            .is_none(),
        "window 2's pre-existing ResizeMarker should have finished animating"
    );
    assert!(
        harness
            .world()
            .resource::<crate::ecs::drag::DropUndo>()
            .is_pending(),
        "completion of a pre-existing ResizeMarker must not falsely clear DropUndo"
    );

    macos_tile(&mut harness, 0, IRect::new(0, 20, 512, 768));
    harness.advance(SETTLE);
    assert_eq!(
        layout(harness.world()),
        vec![vec![0], vec![1], vec![2]],
        "late snap must still undo the drop after an unrelated pre-existing resize completed"
    );
}

/// Regression (81b200ea Part 1): dropping a focused window onto another display
/// must immediately move `ActiveDisplayMarker` and `ActiveWorkspaceMarker` to
/// the destination display/strip (before any `Event::DisplayChanged`) so
/// subsequent swipes scroll the destination display's strip.
#[test]
fn cross_display_drop_updates_active_display_and_workspace_immediately() {
    use crate::ecs::ActiveDisplayMarker;
    use crate::manager::Display;

    let config = crate::config::Config::try_from(
        "[options]\nfocus_follows_mouse = false\nauto_center = false\n\n[swipe]\ncontinuous = true\n\n[swipe.gesture]\nfingers_count = 3\ntarget = \"focused\"\n",
    )
    .expect("config parses");
    let ext = ext_bounds(EXT_DISPLAY_HEIGHT);
    let mut harness = TestHarness::new()
        .with_config(config)
        .with_display(EXT_DISPLAY_ID, ext, vec![EXT_WORKSPACE_ID])
        .with_windows(3)
        .with_workspace_window(100, EXT_WORKSPACE_ID, |window| {
            window.frame = IRect::new(ext.min.x, 20, ext.min.x + 800, ext.max.y);
        })
        .with_workspace_window(101, EXT_WORKSPACE_ID, |window| {
            window.frame = IRect::new(ext.min.x + 800, 20, ext.min.x + 1600, ext.max.y);
        })
        .with_workspace_window(102, EXT_WORKSPACE_ID, |window| {
            window.frame = IRect::new(ext.min.x + 1600, 20, ext.min.x + 2400, ext.max.y);
        });
    harness.settle();
    harness.advance(SETTLE);

    // Drag focused window 0 onto the external display without sending any
    // Event::DisplayChanged.
    let target = Origin::new(ext.min.x + 100, 600);
    press_and_drag(&mut harness, 0, target);
    release(&mut harness, target);
    harness.advance(SETTLE);

    let active_display_id = harness
        .world()
        .query_filtered::<&Display, With<ActiveDisplayMarker>>()
        .single(harness.world())
        .expect("one active display")
        .id();
    assert_eq!(
        active_display_id, EXT_DISPLAY_ID,
        "ActiveDisplayMarker must move to the destination display immediately on drop"
    );
    let active_workspace_id = harness
        .world()
        .query_filtered::<&LayoutStrip, With<ActiveWorkspaceMarker>>()
        .single(harness.world())
        .expect("one active workspace")
        .id();
    assert_eq!(
        active_workspace_id, EXT_WORKSPACE_ID,
        "ActiveWorkspaceMarker must move to the destination strip immediately on drop"
    );

    let main_before = strip_x(harness.world(), TEST_WORKSPACE_ID);
    let ext_before = strip_x(harness.world(), EXT_WORKSPACE_ID);
    harness.world().write_message(Event::TouchpadDown);
    harness.world().write_message(Event::Swipe {
        delta: 0.1,
        fingers: 3,
        distance_cm: 0.0,
    });
    harness.advance(FRAME);
    harness.world().write_message(Event::TouchpadUp);
    harness.advance(SETTLE);

    assert_ne!(
        strip_x(harness.world(), EXT_WORKSPACE_ID),
        ext_before,
        "subsequent swipe must scroll the destination display's strip"
    );
    assert_eq!(
        strip_x(harness.world(), TEST_WORKSPACE_ID),
        main_before,
        "subsequent swipe must leave the source display's strip stationary"
    );
}

/// Regression (4598fb75): an edge connected to another display via
/// `horizontal_mouse_warp` behaves as a virtual crossing seam, so holding a
/// dragged window inside `EDGE_BAND` on that edge must not edge-scroll, while
/// the opposite outer edge with no warp neighbor still edge-scrolls.
#[test]
fn horizontal_mouse_warp_edge_does_not_edge_scroll_during_drag() {
    let config = crate::config::Config::try_from(
        "[options]\nhorizontal_mouse_warp = 1\nfocus_follows_mouse = false\n",
    )
    .expect("config parses");
    // Vertically stacked displays: external display directly above main display.
    // With horizontal_mouse_warp = 1, the main display's right edge warps up to
    // the external display (virtual seam), while its left edge has no display
    // below it (outer edge).
    let ext_above = IRect::new(0, -EXT_DISPLAY_HEIGHT, EXT_DISPLAY_WIDTH, 0);

    // Right edge (virtual warp seam): must NOT edge-scroll.
    let mut harness = TestHarness::new()
        .with_config(config.clone())
        .with_display(EXT_DISPLAY_ID, ext_above, vec![EXT_WORKSPACE_ID])
        .with_windows(6);
    harness.settle();
    harness.advance(SETTLE);
    harness.run(vec![command(Operation::Focus(Direction::Nth(2)))]);
    harness.advance(SETTLE);
    assert!(
        !edge_hold_scrolls(&mut harness, 0, Origin::new(TEST_DISPLAY_WIDTH - 4, 500)),
        "holding inside EDGE_BAND on a horizontal_mouse_warp seam must not edge-scroll"
    );

    // Left edge (no warp neighbor below): MUST still edge-scroll.
    let mut harness = TestHarness::new()
        .with_config(config)
        .with_display(EXT_DISPLAY_ID, ext_above, vec![EXT_WORKSPACE_ID])
        .with_windows(6);
    harness.settle();
    harness.advance(SETTLE);
    for column in [Direction::Last, Direction::Nth(3)] {
        harness.run(vec![command(Operation::Focus(column))]);
        harness.advance(SETTLE);
    }
    assert!(
        edge_hold_scrolls(&mut harness, 5, Origin::new(4, 500)),
        "holding inside EDGE_BAND on an outer edge with no warp neighbor must still edge-scroll"
    );
}
