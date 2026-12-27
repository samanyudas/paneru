use std::sync::Arc;
use std::time::Duration;

use bevy::prelude::*;
use objc2_core_foundation::CGPoint;

use crate::commands::{Command, Direction, Operation, Side};
use crate::config::{Config, MainOptions, WindowParams, parse_command};
use crate::ecs::focus::FocusHistory;
use crate::ecs::{
    ActiveWorkspaceMarker, FocusedMarker, ManualStripOffset, NativeFullscreenMarker, Position,
    Unmanaged, layout::LayoutStrip,
};
use crate::ecs::{RepositionMarker, SpawnWindowTrigger};
use crate::events::Event;
use crate::manager::{Origin, Size, Window};
use crate::platform::{Modifiers, WinID};
use crate::{assert_focused, assert_window_at, assert_window_size};

use super::*;
use crate::ecs::PreLaunchFrame;

#[test]
fn test_auto_center_keeps_new_focus_centered_during_strip_animation() {
    let config: Config = (
        MainOptions {
            auto_center: Some(crate::config::AutoCenter::Always),
            animation_speed: Some(8.0),
            ..Default::default()
        },
        vec![],
    )
        .into();
    let mut harness = TestHarness::new().with_config(config).with_windows(3);
    harness.run(vec![
        Event::MenuOpened { window_id: 0 },
        focus(Direction::First),
    ]);
    harness.world().write_message(focus(Direction::Last));
    harness.advance(Duration::from_millis(40));
    harness.world().write_message(focus(Direction::First));
    harness.advance(Duration::from_secs(3));
    assert_focused!(harness.world(), 0);
    assert_window_at!(
        harness.world(),
        0,
        (TEST_DISPLAY_WIDTH - TEST_WINDOW_WIDTH) / 2,
        TEST_MENUBAR_HEIGHT
    );
}

#[test]
fn test_fixed_edge_focus_during_center_animation_matches_settled_focus() {
    for center_duration in [Duration::from_secs(3), Duration::from_millis(60)] {
        let config: Config = (
            MainOptions {
                continuous_swipe: Some(false),
                animation_speed: Some(8.0),
                ..Default::default()
            },
            vec![],
        )
            .into();
        let mut harness = TestHarness::new().with_config(config).with_windows(2);
        harness.run(vec![
            Event::MenuOpened { window_id: 0 },
            focus(Direction::First),
        ]);
        harness.world().write_message(Event::Command {
            command: Command::Window(Operation::Center),
        });
        harness.advance(center_duration);
        harness.mock_state.set_focused_window(1);
        harness
            .world()
            .write_message(Event::WindowFocused { window_id: 1 });
        harness.advance(Duration::from_secs(3));
        assert_focused!(harness.world(), 1);
        assert_eq!(
            window_x(harness.world(), 0),
            0,
            "focus timing {center_duration:?}"
        );
    }
}

#[test]
fn test_hidden_ratio_focus_during_center_animation_matches_settled_focus() {
    for center_duration in [Duration::from_secs(3), Duration::from_millis(60)] {
        let config: Config = (
            MainOptions {
                continuous_swipe: Some(true),
                window_hidden_ratio: Some(0.5),
                animation_speed: Some(8.0),
                ..Default::default()
            },
            vec![],
        )
            .into();
        let mut harness = TestHarness::new().with_config(config).with_windows(3);
        harness.run(vec![
            Event::MenuOpened { window_id: 0 },
            focus(Direction::East),
        ]);
        assert_focused!(harness.world(), 1);
        harness.world().write_message(Event::Command {
            command: Command::Window(Operation::Center),
        });
        harness.advance(center_duration);
        harness.mock_state.set_focused_window(0);
        harness
            .world()
            .write_message(Event::WindowFocused { window_id: 0 });
        harness.advance(Duration::from_secs(3));
        assert_focused!(harness.world(), 0);
        assert_eq!(
            window_x(harness.world(), 0),
            -88,
            "focus timing {center_duration:?}"
        );
    }
}

#[test]
fn test_fully_hidden_focus_during_center_animation_matches_settled_focus() {
    for center_duration in [Duration::from_secs(3), Duration::from_millis(60)] {
        let config: Config = (
            MainOptions {
                continuous_swipe: Some(true),
                window_hidden_ratio: Some(1.0),
                animation_speed: Some(8.0),
                ..Default::default()
            },
            vec![],
        )
            .into();
        let mut harness = TestHarness::new().with_config(config).with_windows(3);
        harness.run(vec![
            Event::MenuOpened { window_id: 0 },
            focus(Direction::First),
        ]);
        harness.world().write_message(Event::Command {
            command: Command::Window(Operation::Center),
        });
        harness.advance(center_duration);
        harness.mock_state.set_focused_window(2);
        harness
            .world()
            .write_message(Event::WindowFocused { window_id: 2 });
        harness.advance(Duration::from_secs(3));
        assert_focused!(harness.world(), 2);
        let x = window_x(harness.world(), 2);
        assert!(
            x >= 0 && x + TEST_WINDOW_WIDTH <= TEST_DISPLAY_WIDTH,
            "fully hidden window must return into view after focus at {center_duration:?}, got x={x}"
        );
    }
}

#[test]
fn test_edge_touching_focus_during_center_animation_returns_into_view() {
    let mut placements = Vec::new();
    for (centered, focused) in [(0, 2), (2, 0)] {
        for center_duration in [Duration::from_secs(3), Duration::from_millis(60)] {
            let config: Config = (
                MainOptions {
                    continuous_swipe: Some(true),
                    window_hidden_ratio: Some(1.0),
                    animation_speed: Some(8.0),
                    ..Default::default()
                },
                vec![],
            )
                .into();
            let mut harness = TestHarness::new()
                .with_config(config)
                .with_window(0, |window| window.frame.max.x = 512)
                .with_window(1, |window| window.frame.max.x = 256)
                .with_window(2, |window| window.frame.max.x = 512);
            harness.run(vec![
                Event::MenuOpened { window_id: 0 },
                focus(if centered == 0 {
                    Direction::First
                } else {
                    Direction::Last
                }),
            ]);
            assert_focused!(harness.world(), centered);
            harness.world().write_message(Event::Command {
                command: Command::Window(Operation::Center),
            });
            harness.advance(center_duration);
            harness.mock_state.set_focused_window(focused);
            harness
                .world()
                .write_message(Event::WindowFocused { window_id: focused });
            harness.advance(Duration::from_secs(3));
            assert_focused!(harness.world(), focused);
            let x = window_x(harness.world(), focused);
            placements.push((focused, center_duration, x));
        }
    }
    assert!(
        placements
            .iter()
            .all(|(_, _, x)| *x >= 0 && *x + 512 <= TEST_DISPLAY_WIDTH),
        "edge-touching windows must return into view after focus, got {placements:?}"
    );
}

// Exercise late AX readiness through the production lifecycle.
#[test]
fn delayed_application_keeps_observer_and_discovers_late_window() {
    use crate::ecs::{BProcess, FreshMarker, Timeout};
    use crate::manager::Application;

    let mut harness = TestHarness::new().with_windows(1);
    harness.advance(Duration::from_secs(1));
    let pid = 42;
    harness.mock_state.spawn_app(pid, "org.gnu.Emacs", "Emacs");
    let mut wm = harness.mock_state.create_window_manager();
    let state = harness.mock_state.clone();
    wm.expect_new_application()
        .returning(move |process| Ok(state.create_application(process.pid())));
    harness
        .world()
        .insert_resource(crate::manager::WindowManager(Box::new(wm)));
    let process = harness.mock_state.create_process(pid);
    harness
        .world()
        .spawn((BProcess(Box::new(process)), FreshMarker));
    harness.advance(Duration::from_secs(12));
    let world = harness.world();
    let app_entity = world
        .query::<(Entity, &Application)>()
        .iter(world)
        .find(|(_, app)| app.pid() == pid)
        .map(|(entity, _)| entity)
        .expect("timeout must retain application and AX observer");
    assert!(world.get::<FreshMarker>(app_entity).is_none());
    assert!(world.get::<Timeout>(app_entity).is_none());
    assert!(
        world
            .get::<crate::ecs::systems::PendingWindowRecovery>(app_entity)
            .is_some()
    );

    // No second creation/focus event: AX becomes usable after polling expires.
    harness.mock_state.spawn_window(
        pid,
        TEST_WORKSPACE_ID,
        42,
        IRect::new(0, 0, TEST_WINDOW_WIDTH, TEST_WINDOW_HEIGHT),
    );
    harness.advance(Duration::from_secs(2));
    find_window_entity(42, harness.world());
    harness.advance(Duration::from_secs(2));
    let world = harness.world();
    assert!(
        world
            .get::<crate::ecs::systems::PendingWindowRecovery>(app_entity)
            .is_none(),
        "window discovery must clear post-launch recovery polling"
    );
    assert_eq!(
        world
            .query::<&Window>()
            .iter(world)
            .filter(|w| w.id() == 42)
            .count(),
        1
    );
}

#[derive(Resource, Default)]
struct PagingHapticCount(usize);

fn count_paging_haptics(
    mut requests: MessageReader<crate::ecs::focus::PageHapticRequest>,
    mut count: ResMut<PagingHapticCount>,
) {
    count.0 += requests.read().count();
}

fn with_paging_haptic_counter(mut harness: TestHarness) -> TestHarness {
    harness.app.init_resource::<PagingHapticCount>();
    harness.app.add_systems(PostUpdate, count_paging_haptics);
    harness
}

#[test]
fn native_fullscreen_transition_removes_window_from_original_strip_without_focus_marker() {
    const FULLSCREEN_WORKSPACE_ID: WorkspaceId = TEST_WORKSPACE_ID + 100;

    TestHarness::new()
        .with_windows(2)
        .on_iteration(0, |world, state| {
            let focused = world
                .query_filtered::<Entity, With<FocusedMarker>>()
                .iter(world)
                .collect::<Vec<_>>();
            for entity in focused {
                world.entity_mut(entity).remove::<FocusedMarker>();
            }

            state.update_window(0, |window| {
                window.workspace_id = FULLSCREEN_WORKSPACE_ID;
                window.is_full_screen = true;
            });
            state.activate_workspace(TEST_DISPLAY_ID, FULLSCREEN_WORKSPACE_ID, true);
        })
        .on_iteration(1, |world, _state| {
            let fullscreen_window = find_window_entity(0, world);
            let sibling_window = find_window_entity(1, world);
            let mut strips = world.query::<(&LayoutStrip, Option<&NativeFullscreenMarker>)>();

            let original_strip = strips
                .iter(world)
                .find_map(|(strip, marker)| {
                    (strip.id() == TEST_WORKSPACE_ID && marker.is_none()).then_some(strip)
                })
                .expect("original strip");
            assert!(
                !original_strip.contains(fullscreen_window),
                "fullscreen window must not leave a reserved column in the original strip"
            );
            assert!(original_strip.contains(sibling_window));

            let (fullscreen_strip, fullscreen_marker) = strips
                .iter(world)
                .find(|(strip, _)| strip.id() == FULLSCREEN_WORKSPACE_ID)
                .expect("fullscreen strip");
            assert!(fullscreen_strip.contains(fullscreen_window));
            assert!(fullscreen_marker.is_some());
        })
        .on_iteration(2, |world, _state| {
            let fullscreen_window = find_window_entity(0, world);
            let sibling_window = find_window_entity(1, world);
            let mut strips = world.query::<&LayoutStrip>();

            let original_strip = strips
                .iter(world)
                .find(|strip| strip.id() == TEST_WORKSPACE_ID)
                .expect("original strip");
            assert!(original_strip.contains(fullscreen_window));
            assert!(original_strip.contains(sibling_window));
            assert_eq!(
                original_strip
                    .index_of(fullscreen_window)
                    .expect("restored fullscreen window index"),
                0
            );
            assert!(
                strips
                    .iter(world)
                    .all(|strip| strip.id() != FULLSCREEN_WORKSPACE_ID)
            );
        })
        .run(vec![
            Event::Command {
                command: Command::PrintState,
            },
            Event::SpaceChanged,
            Event::SpaceDestroyed {
                space_id: FULLSCREEN_WORKSPACE_ID,
            },
        ]);
}

#[test]
fn frontmost_floating_window_is_focused_after_setup() {
    let mut params = WindowParams::new(".*", None);
    params.floating = Some(true);
    let config: Config = (MainOptions::default(), vec![params]).into();

    TestHarness::new()
        .with_config(config)
        .with_windows(1)
        .with_focused_window(0)
        .on_iteration(0, |world, _state| {
            assert_focused!(world, 0);
            let entity = find_window_entity(0, world);
            assert!(world.entity(entity).contains::<Unmanaged>());
        })
        .run(vec![Event::MenuOpened { window_id: 0 }]);
}

/// Regression: a floating window placed by a grid rule must land at the active
/// display's usable origin (menubar + padding offset), not at (0, 0). Dropping
/// the display bounds origin previously sent grid windows to the primary
/// display's top-left corner (and onto the wrong display in multi-display
/// setups).
#[test]
fn floating_grid_window_uses_active_display_usable_origin() {
    let options = MainOptions {
        padding_left: Some(40),
        padding_top: Some(15),
        ..MainOptions::default()
    };

    let mut params = WindowParams::new(".*", None);
    params.floating = Some(true);
    // Cell (0,0) spanning the full 1x1 grid: origin should equal the usable
    // top-left, independent of the display size.
    params.grid = Some("1:1:0:0:1:1".to_string());
    let config: Config = (options, vec![params]).into();

    TestHarness::new()
        .with_config(config)
        .on_iteration(1, |world, state| {
            let origin = Origin::new(0, 0);
            let size = Size::new(TEST_WINDOW_WIDTH, TEST_WINDOW_HEIGHT);
            let frame = IRect::from_corners(origin, origin + size);
            let window = state.spawn_window(TEST_PROCESS_ID, TEST_WORKSPACE_ID, 0, frame);
            world.trigger(SpawnWindowTrigger(vec![window]));
        })
        .on_iteration(3, |world, _state| {
            // usable origin = (pad_left, menubar + pad_top) = (40, 20 + 15).
            assert_window_at!(world, 0, 40, TEST_MENUBAR_HEIGHT + 15);
        })
        .run(vec![
            Event::MenuOpened { window_id: 0 },
            Event::Command {
                command: Command::PrintState,
            },
            Event::Command {
                command: Command::PrintState,
            },
            Event::Command {
                command: Command::PrintState,
            },
        ]);
}

#[test]
fn test_dont_focus() {
    let commands = vec![
        Event::MenuOpened { window_id: 0 }, // 0
        Event::Command {
            command: Command::Window(Operation::Focus(Direction::Last)),
        }, // 1
        Event::Command {
            command: Command::Window(Operation::Focus(Direction::First)),
        }, // 2
        Event::Command {
            command: Command::PrintState,
        }, // 3
    ];

    let offscreen_right = TEST_DISPLAY_WIDTH - 5;

    let mut params = WindowParams::new(".*", None);
    params.dont_focus = Some(true);
    params.index = Some(100);
    let config: Config = (MainOptions::default(), vec![params]).into();

    let harness = TestHarness::new().with_config(config).with_windows(3);

    harness
        .on_iteration(1, move |world, state| {
            let origin = Origin::new(0, 0);
            let size = Size::new(TEST_WINDOW_WIDTH, TEST_WINDOW_HEIGHT);
            let frame = IRect::from_corners(origin, origin + size);
            let window = state.spawn_window(TEST_PROCESS_ID, TEST_WORKSPACE_ID, 3, frame);
            world.trigger(SpawnWindowTrigger(vec![window]));
        })
        .on_iteration(3, move |world, _| {
            assert_window_at!(world, 0, 0, TEST_MENUBAR_HEIGHT);
            assert_window_at!(world, 1, 400, TEST_MENUBAR_HEIGHT);
            assert_window_at!(world, 2, 800, TEST_MENUBAR_HEIGHT);
            assert_window_at!(world, 3, offscreen_right, TEST_MENUBAR_HEIGHT);
            assert_focused!(world, 0);
        })
        .run(commands);
}

#[test]
fn test_focus_window_by_number() {
    assert!(parse_command(&["window", "focus", "0"]).is_err());
    let command = parse_command(&["window", "focus", "2"]).unwrap();

    TestHarness::new()
        .with_windows(3)
        .on_iteration(1, |world, _state| assert_focused!(world, 1))
        .on_iteration(2, |world, _state| assert_focused!(world, 1))
        .on_iteration(3, |world, _state| assert_focused!(world, 2))
        .run(vec![
            Event::MenuOpened { window_id: 0 },
            Event::Command {
                command: command.clone(),
            },
            Event::Command {
                command: Command::Window(Operation::Manage),
            },
            Event::Command { command },
        ]);
}

#[test]
fn test_offscreen_windows_preserve_height() {
    let expected_height = TEST_DISPLAY_HEIGHT - TEST_MENUBAR_HEIGHT;

    let commands = vec![
        Event::MenuOpened { window_id: 0 },
        Event::Command {
            command: Command::Window(Operation::Focus(Direction::First)),
        },
    ];

    TestHarness::new()
        .with_windows(5)
        .on_iteration(1, move |world, _state| {
            assert_window_size!(world, 4, TEST_WINDOW_WIDTH, expected_height);
            assert_window_size!(world, 3, TEST_WINDOW_WIDTH, expected_height);
            assert_window_size!(world, 2, TEST_WINDOW_WIDTH, expected_height);
            assert_window_size!(world, 1, TEST_WINDOW_WIDTH, expected_height);
            assert_window_size!(world, 0, TEST_WINDOW_WIDTH, expected_height);
        })
        .run(commands);
}

#[test]
fn test_sliver_smaller_than_edge_padding() {
    const PADDING: u16 = 8;
    const SLIVER: u16 = 1;

    let commands = vec![
        Event::MenuOpened { window_id: 0 },
        Event::Command {
            command: Command::Window(Operation::Focus(Direction::Last)),
        },
        Event::Command {
            command: Command::Window(Operation::Focus(Direction::First)),
        },
        Event::Command {
            command: Command::Window(Operation::Focus(Direction::Last)),
        },
    ];

    let top_edge = TEST_MENUBAR_HEIGHT + i32::from(PADDING);
    let right_edge = TEST_DISPLAY_WIDTH - i32::from(PADDING);
    let offscreen_right = TEST_DISPLAY_WIDTH - i32::from(SLIVER);
    let offscreen_left = i32::from(SLIVER) - TEST_WINDOW_WIDTH;
    let left_edge = i32::from(PADDING);

    let config: Config = (
        MainOptions {
            sliver_width: Some(SLIVER),
            padding_top: Some(PADDING),
            padding_bottom: Some(PADDING),
            padding_left: Some(PADDING),
            padding_right: Some(PADDING),
            ..Default::default()
        },
        vec![],
    )
        .into();

    TestHarness::new()
        .with_config(config)
        .with_windows(5)
        .on_iteration(2, move |world, _state| {
            assert_window_at!(world, 0, left_edge, top_edge);
            assert_window_at!(world, 1, left_edge + TEST_WINDOW_WIDTH, top_edge);
            assert_window_at!(world, 2, left_edge + 2 * TEST_WINDOW_WIDTH, top_edge);
            assert_window_at!(world, 3, offscreen_right, top_edge);
            assert_window_at!(world, 4, offscreen_right, top_edge);
        })
        .on_iteration(3, move |world, _state| {
            assert_window_at!(world, 0, offscreen_left, top_edge);
            assert_window_at!(world, 1, offscreen_left, top_edge);
            assert_window_at!(world, 2, right_edge - 3 * TEST_WINDOW_WIDTH, top_edge);
            assert_window_at!(world, 3, right_edge - 2 * TEST_WINDOW_WIDTH, top_edge);
            assert_window_at!(world, 4, right_edge - TEST_WINDOW_WIDTH, top_edge);
        })
        .run(commands);
}

#[test]
fn test_scrolling() {
    let commands = vec![
        Event::MenuOpened { window_id: 0 },
        Event::Command {
            command: Command::Window(Operation::Focus(Direction::Last)),
        },
        Event::Command {
            command: Command::Window(Operation::Focus(Direction::First)),
        },
        Event::Command {
            command: Command::PrintState,
        },
        // A single event's delta is a fraction of the viewport travelled in
        // one frame, and the gesture velocity it produces is `delta / dt`.
        // 0.04 over a 20ms frame is two viewport widths per second — a brisk
        // but ordinary swipe, which is the regime this test is about. An order
        // of magnitude more and the strip simply flies into its clamp bound
        // and every window parks off-screen at the sliver, which asserts
        // nothing about scrolling.
        Event::Swipe {
            delta: 0.04,
            fingers: 3,
            distance_cm: 0.0,
        },
        Event::Command {
            command: Command::PrintState,
        },
    ];

    let config: Config = (
        MainOptions {
            swipe_gesture_fingers: Some(3),
            ..Default::default()
        },
        vec![],
    )
        .into();

    TestHarness::new()
        .with_config(config)
        .with_windows(3)
        .on_iteration(3, move |world, _state| {
            assert_window_at!(world, 0, 0, TEST_MENUBAR_HEIGHT);
            assert_window_at!(world, 1, 400, TEST_MENUBAR_HEIGHT);
            assert_window_at!(world, 2, 800, TEST_MENUBAR_HEIGHT);
        })
        // The flick's momentum stops with window 1 nearest the center, but
        // 60px short of the strip end. The settle brings the strip end to the
        // right edge so no empty space shows. Still one contiguous run of
        // 400px columns, none parked at an edge sliver.
        .on_iteration(5, move |world, _state| {
            assert_window_at!(world, 0, -176, TEST_MENUBAR_HEIGHT);
            assert_window_at!(world, 1, 224, TEST_MENUBAR_HEIGHT);
            assert_window_at!(world, 2, 624, TEST_MENUBAR_HEIGHT);
            assert_focused!(world, 1);
        })
        .run(commands);
}

#[test]
fn paging_waits_for_distance_then_focuses_without_free_scrolling() {
    let config = Config::try_from(
        "[swipe.gesture]\nfingers_count = 3\npaging = true\npage_distance_cm = 2.0\n",
    )
    .unwrap();
    let mut h = TestHarness::new().with_config(config).with_windows(4);
    h.run(vec![Event::MenuOpened { window_id: 0 }]);

    h.world().write_message::<Event>(Event::Swipe {
        delta: 0.1,
        fingers: 3,
        distance_cm: 1.5,
    });
    h.advance(Duration::from_millis(40));
    let world = h.world();
    assert_focused!(world, 0);
    assert_eq!(
        world.query::<&crate::ecs::Scrolling>().iter(world).count(),
        0
    );

    h.world().write_message::<Event>(Event::Swipe {
        delta: 0.1,
        fingers: 3,
        distance_cm: 0.5,
    });
    h.advance(Duration::from_millis(100));
    let world = h.world();
    assert_focused!(world, 1);
    assert_eq!(
        world.query::<&crate::ecs::Scrolling>().iter(world).count(),
        0
    );
}

#[test]
fn paging_first_reveals_a_mouse_focused_window_clipped_on_the_swipe_side() {
    // Miri turns focus follows mouse off by default; this test needs it.
    let config = Config::try_from(
        "[options]\nanimation_speed = 10000.0\nfocus_follows_mouse = true\n[swipe.gesture]\nfingers_count = 3\npaging = true\n",
    )
    .unwrap();
    let mut h = with_paging_haptic_counter(TestHarness::new().with_config(config).with_windows(3));
    h.run(vec![
        Event::MenuOpened { window_id: 0 },
        Event::Command {
            command: Command::Window(Operation::Focus(Direction::East)),
        },
        Event::Command {
            command: Command::Window(Operation::Center),
        },
    ]);
    assert!(window_x(h.world(), 0) < 0);

    // Centering window 1 leaves window 0 partly visible on the left. Mouse
    // focus changes to window 0 without moving the strip.
    h.world().write_message::<Event>(Event::MouseMoved {
        point: CGPoint { x: 25.0, y: 400.0 },
        delta_y: 0,
        timestamp: std::time::Instant::now(),
        modifiers: Modifiers::empty(),
    });
    h.advance(Duration::from_millis(100));
    assert_focused!(h.world(), 0);
    assert!(window_x(h.world(), 0) < 0);

    h.world().write_message::<Event>(Event::Swipe {
        delta: -0.2,
        fingers: 3,
        distance_cm: -2.0,
    });
    h.advance(Duration::from_millis(100));
    assert_focused!(h.world(), 0);
    assert_eq!(window_x(h.world(), 0), 0);
    assert_eq!(h.world().resource::<PagingHapticCount>().0, 1);

    // A further westward page at the strip edge cannot change anything.
    h.world().write_message::<Event>(Event::Swipe {
        delta: -0.2,
        fingers: 3,
        distance_cm: -2.0,
    });
    h.advance(Duration::from_millis(100));
    assert_focused!(h.world(), 0);
    assert_eq!(h.world().resource::<PagingHapticCount>().0, 1);
}

#[test]
fn paging_fast_swipe_keeps_each_step_and_signed_remainder() {
    let config = Config::try_from("[swipe.gesture]\nfingers_count = 3\npaging = true\n").unwrap();
    let mut h = TestHarness::new().with_config(config).with_windows(4);
    h.run(vec![Event::MenuOpened { window_id: 0 }]);

    h.world().write_message::<Event>(Event::Swipe {
        delta: 0.3,
        fingers: 3,
        distance_cm: 4.5,
    });
    h.advance(Duration::from_millis(100));
    assert_focused!(h.world(), 2);

    h.world().write_message::<Event>(Event::Swipe {
        delta: -0.1,
        fingers: 3,
        distance_cm: -0.6,
    });
    h.advance(Duration::from_millis(40));
    assert_focused!(h.world(), 2);

    h.world().write_message::<Event>(Event::Swipe {
        delta: -0.2,
        fingers: 3,
        distance_cm: -1.9,
    });
    h.advance(Duration::from_millis(100));
    assert_focused!(h.world(), 1);
}

#[test]
fn paging_lift_discards_only_fractional_travel() {
    let config = Config::try_from("[swipe.gesture]\nfingers_count = 3\npaging = true\n").unwrap();
    let mut h = TestHarness::new().with_config(config).with_windows(3);
    h.run(vec![Event::MenuOpened { window_id: 0 }]);

    h.world().write_message::<Event>(Event::Swipe {
        delta: 0.1,
        fingers: 3,
        distance_cm: 1.5,
    });
    h.advance(Duration::from_millis(40));
    h.world().write_message::<Event>(Event::TouchpadUp);
    h.advance(Duration::from_millis(20));
    h.world().write_message::<Event>(Event::TouchpadDown);
    h.world().write_message::<Event>(Event::Swipe {
        delta: 0.1,
        fingers: 3,
        distance_cm: 0.6,
    });
    h.advance(Duration::from_millis(100));
    assert_focused!(h.world(), 0);
}

#[test]
fn paging_ignores_a_stale_focus_request_after_gesture_reset() {
    let config = Config::try_from("[swipe.gesture]\nfingers_count = 3\npaging = true\n").unwrap();
    let mut h = TestHarness::new().with_config(config).with_windows(3);
    h.run(vec![Event::MenuOpened { window_id: 0 }]);

    h.world()
        .write_message(crate::ecs::scroll::PageFocusRequest {
            direction: crate::commands::Direction::East,
            generation: 0,
        });
    h.advance(Duration::from_millis(20));
    assert_focused!(h.world(), 0);
}

#[test]
fn paging_respects_reversed_direction_and_strip_edges() {
    let config = Config::try_from(
        "[swipe.gesture]\nfingers_count = 3\npaging = true\ndirection = 'Reversed'\n",
    )
    .unwrap();
    let mut h = TestHarness::new().with_config(config).with_windows(3);
    h.run(vec![Event::MenuOpened { window_id: 0 }]);

    h.world().write_message::<Event>(Event::Swipe {
        delta: 0.2,
        fingers: 3,
        distance_cm: 2.0,
    });
    h.advance(Duration::from_millis(60));
    assert_focused!(h.world(), 0);

    h.world().write_message::<Event>(Event::Swipe {
        delta: -0.2,
        fingers: 3,
        distance_cm: -2.0,
    });
    h.advance(Duration::from_millis(100));
    assert_focused!(h.world(), 1);
}

#[test]
fn paging_inactivity_resets_partial_distance() {
    let config = Config::try_from("[swipe.gesture]\nfingers_count = 3\npaging = true\n").unwrap();
    let mut h = TestHarness::new().with_config(config).with_windows(3);
    h.run(vec![Event::MenuOpened { window_id: 0 }]);

    h.world().write_message::<Event>(Event::Swipe {
        delta: 0.1,
        fingers: 3,
        distance_cm: 1.5,
    });
    h.advance(Duration::from_millis(200));
    h.world().write_message::<Event>(Event::Swipe {
        delta: 0.1,
        fingers: 3,
        distance_cm: 0.6,
    });
    h.advance(Duration::from_millis(100));
    assert_focused!(h.world(), 0);
}

#[test]
fn paging_haptics_default_on_and_off_setting_only_changes_pulses() {
    let config = Config::try_from("[swipe.gesture]\nfingers_count = 3\npaging = true\n").unwrap();
    let mut h = with_paging_haptic_counter(TestHarness::new().with_config(config).with_windows(4));
    h.run(vec![Event::MenuOpened { window_id: 0 }]);

    h.world().write_message::<Event>(Event::Swipe {
        delta: 0.2,
        fingers: 3,
        distance_cm: 2.0,
    });
    h.advance(Duration::from_millis(100));
    assert_focused!(h.world(), 1);
    assert_eq!(h.world().resource::<PagingHapticCount>().0, 1);

    let disabled =
        Config::try_from("[swipe.gesture]\nfingers_count = 3\npaging = true\nhaptics = false\n")
            .unwrap();
    h.world().insert_resource(disabled);
    h.world().write_message::<Event>(Event::Swipe {
        delta: 0.2,
        fingers: 3,
        distance_cm: 2.0,
    });
    h.advance(Duration::from_millis(100));
    assert_focused!(h.world(), 2);
    assert_eq!(h.world().resource::<PagingHapticCount>().0, 1);

    let enabled =
        Config::try_from("[swipe.gesture]\nfingers_count = 3\npaging = true\nhaptics = true\n")
            .unwrap();
    h.world().insert_resource(enabled);
    h.world().write_message::<Event>(Event::Swipe {
        delta: 0.2,
        fingers: 3,
        distance_cm: 2.0,
    });
    h.advance(Duration::from_millis(100));
    assert_focused!(h.world(), 3);
    assert_eq!(h.world().resource::<PagingHapticCount>().0, 2);

    h.world().write_message::<Event>(Event::Swipe {
        delta: 0.2,
        fingers: 3,
        distance_cm: 2.0,
    });
    h.advance(Duration::from_millis(100));
    assert_focused!(h.world(), 3);
    assert_eq!(h.world().resource::<PagingHapticCount>().0, 2);
}

#[test]
fn keyboard_focus_never_requests_paging_haptics() {
    let config = Config::try_from("[swipe.gesture]\nfingers_count = 3\npaging = true\n").unwrap();
    let mut h = with_paging_haptic_counter(TestHarness::new().with_config(config).with_windows(3));
    h.run(vec![
        Event::MenuOpened { window_id: 0 },
        Event::Command {
            command: Command::Window(Operation::Focus(Direction::East)),
        },
    ]);
    assert_focused!(h.world(), 1);
    assert_eq!(h.world().resource::<PagingHapticCount>().0, 0);
}

#[test]
fn keyboard_focus_in_same_frame_does_not_stall_later_pages() {
    let config = Config::try_from("[swipe.gesture]\nfingers_count = 3\npaging = true\n").unwrap();
    let mut h = TestHarness::new().with_config(config).with_windows(4);
    h.run(vec![Event::MenuOpened { window_id: 0 }]);

    h.world().write_message::<Event>(Event::Command {
        command: Command::Window(Operation::Focus(Direction::East)),
    });
    h.world().write_message::<Event>(Event::Swipe {
        delta: 0.2,
        fingers: 3,
        distance_cm: 2.0,
    });
    h.advance(Duration::from_millis(16));
    assert_focused!(h.world(), 1);

    h.advance(Duration::from_millis(100));
    assert_focused!(h.world(), 2);

    h.world().write_message::<Event>(Event::Swipe {
        delta: 0.2,
        fingers: 3,
        distance_cm: 2.0,
    });
    h.advance(Duration::from_millis(100));
    assert_focused!(h.world(), 3);
}

/// Fingers that touch the trackpad while the strip still moves stop it.
#[test]
fn test_scrolling_stop() {
    let config: Config = (
        MainOptions {
            swipe_gesture_fingers: Some(3),
            // Slow enough to still be coasting a whole command later.
            swipe_deceleration: Some(0.1),
            ..Default::default()
        },
        vec![],
    )
        .into();
    let mut h = TestHarness::new().with_config(config).with_windows(3);
    h.run(vec![Event::MenuOpened { window_id: 0 }]);

    h.world().write_message::<Event>(Event::Swipe {
        delta: 0.3,
        fingers: 3,
        distance_cm: 0.0,
    });
    h.advance(Duration::from_millis(40));
    let moving = {
        let mut query = h.world().query::<&crate::ecs::Scrolling>();
        query.single(h.world()).unwrap().velocity
    };
    assert_ne!(moving, 0.0, "the swipe moves the strip");

    h.world().write_message::<Event>(Event::TouchpadDown);
    h.advance(Duration::from_millis(20));
    let mut query = h.world().query::<&crate::ecs::Scrolling>();
    let scroll = query.single(h.world()).unwrap();
    assert_eq!(scroll.velocity, 0.0);
    assert!(scroll.is_user_swiping);
}

#[test]
fn test_window_swap_brings_focused_into_view() {
    // After Center, id=4 is at the centered position. Swap(Last) bubbles
    // id=4 to column 4 (layout x=1600); with the strip at +312 that would
    // put id=4 off-screen to the right (1912). ensure_visible_in_strip
    // scrolls the strip by exactly the shortfall so id=4 sits at the right
    // edge of the viewport (max.x - width = 624). The strip does NOT
    // re-anchor id=4 to its old centered position — there was room to the
    // right, so it slides there. id=0 takes the slot immediately to the
    // left.
    let commands = vec![
        Event::MenuOpened { window_id: 0 },
        Event::Command {
            command: Command::PrintState,
        },
        Event::Command {
            command: Command::Window(Operation::Center),
        },
        Event::Command {
            command: Command::Window(Operation::Swap(Direction::Last)),
        },
        Event::Command {
            command: Command::PrintState,
        },
    ];

    let config: Config = (
        MainOptions {
            animation_speed: Some(10000.0),
            ..Default::default()
        },
        vec![],
    )
        .into();

    let centered = (TEST_DISPLAY_WIDTH - TEST_WINDOW_WIDTH) / 2;
    let right_edge = TEST_DISPLAY_WIDTH - TEST_WINDOW_WIDTH;

    TestHarness::new()
        .with_config(config)
        .with_windows(5)
        .on_iteration(2, move |world, _state| {
            assert_window_at!(world, 0, centered, TEST_MENUBAR_HEIGHT);
        })
        .on_iteration(4, move |world, _state| {
            assert_window_at!(world, 0, right_edge, TEST_MENUBAR_HEIGHT);
            assert_window_at!(
                world,
                4,
                right_edge - TEST_WINDOW_WIDTH,
                TEST_MENUBAR_HEIGHT
            );
            assert_focused!(world, 0);
        })
        .run(commands);
}

#[test]
fn test_window_swap_keeps_strip_when_in_view() {
    // Two windows fit the viewport. Swap(West) on the focused (right)
    // window swaps the columns: both new layout slots are still inside the
    // viewport with the strip where it is, so ensure_visible_in_strip does
    // nothing. The per-window animation slides each window into the other's
    // old position.
    let commands = vec![
        Event::MenuOpened { window_id: 0 },
        Event::Command {
            command: Command::Window(Operation::Focus(Direction::Last)),
        },
        Event::Command {
            command: Command::Window(Operation::Swap(Direction::West)),
        },
    ];

    let config: Config = (
        MainOptions {
            animation_speed: Some(10000.0),
            ..Default::default()
        },
        vec![],
    )
        .into();

    TestHarness::new()
        .with_config(config)
        .with_windows(2)
        .on_iteration(2, |world, _state| {
            assert_window_at!(world, 1, 0, TEST_MENUBAR_HEIGHT);
            assert_window_at!(world, 0, TEST_WINDOW_WIDTH, TEST_MENUBAR_HEIGHT);
            assert_focused!(world, 1);
        })
        .run(commands);
}

#[test]
fn test_rapid_focus_not_swallowed() {
    let mut harness = TestHarness::new().with_windows(5);

    harness.run(vec![
        Event::MenuOpened { window_id: 0 },
        Event::Command {
            command: Command::Window(Operation::Focus(Direction::Last)),
        },
        Event::Command {
            command: Command::PrintState,
        },
    ]);

    assert_focused!(harness.world(), 4);

    let focus_west = Event::Command {
        command: Command::Window(Operation::Focus(Direction::West)),
    };
    for _ in 0..3 {
        harness
            .app
            .world_mut()
            .write_message::<Event>(focus_west.clone());
        harness.app.update();
    }

    assert_focused!(harness.world(), 1);
}

#[test]
fn test_stale_focus_event_ignored() {
    let commands = vec![
        Event::MenuOpened { window_id: 0 },
        Event::Command {
            command: Command::Window(Operation::Focus(Direction::East)),
        },
        Event::WindowFocused { window_id: 4 },
        Event::Command {
            command: Command::PrintState,
        },
    ];

    TestHarness::new()
        .with_windows(5)
        .on_iteration(1, |world, _state| {
            assert_focused!(world, 1);
        })
        .on_iteration(2, |world, _state| {
            assert_focused!(world, 1);
        })
        .run(commands);
}

/// An office app opens a document together with its tip-of-the-day dialog and
/// reports the dialog as its focused window. The dialog floats and keeps the
/// focus, but the document must still come into view under it, and closing the
/// dialog must hand the focus to the document rather than to whichever column
/// sits in the middle of the display.
#[test]
fn a_window_opened_with_a_focused_dialog_comes_into_view_and_takes_focus_when_it_closes() {
    const DIALOG_PID: i32 = TEST_PROCESS_ID + 1;
    const DOCUMENT: WinID = 10;
    const DIALOG: WinID = 11;

    let mut harness = TestHarness::new().with_windows(4).with_app(
        DIALOG_PID,
        "org.libreoffice.script",
        "LibreOffice",
        |_| {},
    );
    harness.run(vec![
        Event::MenuOpened { window_id: 0 },
        Event::Command {
            command: Command::Window(Operation::Focus(Direction::Last)),
        },
    ]);
    assert_focused!(harness.world(), 3);

    let state = harness.mock_state.clone();
    let document = state.spawn_window(
        DIALOG_PID,
        TEST_WORKSPACE_ID,
        DOCUMENT,
        IRect::new(0, 0, TEST_WINDOW_WIDTH, TEST_WINDOW_HEIGHT),
    );
    let dialog = state.spawn_window(
        DIALOG_PID,
        TEST_WORKSPACE_ID,
        DIALOG,
        IRect::new(300, 300, 300 + 300, 300 + 150),
    );
    state.update_window(DIALOG, |window| window.traits.fixed_size = true);
    state.set_focused_window(DIALOG);
    harness
        .world()
        .trigger(SpawnWindowTrigger(vec![document, dialog]));
    harness.advance(Duration::from_secs(2));

    assert_focused!(harness.world(), DIALOG);
    let frame = state.create_window(DOCUMENT).frame();
    assert!(
        frame.min.x >= 0 && frame.max.x <= TEST_DISPLAY_WIDTH,
        "the document should be in view under its dialog, got {frame:?}"
    );

    state.os_close_window(DIALOG);
    state.set_focused_window(DOCUMENT);
    harness.advance(Duration::from_secs(1));

    assert_focused!(harness.world(), DOCUMENT);
}

/// Opens four columns of one app with the last focused, then a second app's
/// document together with a dialog that app reports as its focused window.
/// The engine never receives the dialog, as when it ignores an `AXDialog`
/// window, so the dialog has no entity.
fn open_document_with_unmanaged_dialog(harness: &mut TestHarness) -> MockState {
    const DIALOG_PID: i32 = TEST_PROCESS_ID + 1;
    harness.run(vec![
        Event::MenuOpened { window_id: 0 },
        Event::Command {
            command: Command::Window(Operation::Focus(Direction::Last)),
        },
    ]);
    assert_focused!(harness.world(), 3);

    let state = harness.mock_state.clone();
    let document = state.spawn_window(
        DIALOG_PID,
        TEST_WORKSPACE_ID,
        20,
        IRect::new(0, 0, TEST_WINDOW_WIDTH, TEST_WINDOW_HEIGHT),
    );
    state.spawn_window(
        DIALOG_PID,
        TEST_WORKSPACE_ID,
        21,
        IRect::new(300, 300, 300 + 300, 300 + 150),
    );
    state.update_window(21, |window| window.subrole = "AXDialog".to_string());
    state.set_focused_window(21);
    harness.world().trigger(SpawnWindowTrigger(vec![document]));
    harness.advance(Duration::from_secs(2));
    let mut windows = harness.world().query::<&Window>();
    assert!(
        windows
            .iter(harness.world())
            .all(|window| window.id() != 21),
        "the engine must not track the dialog"
    );
    state
}

fn unmanaged_dialog_harness() -> TestHarness {
    TestHarness::new().with_windows(4).with_app(
        TEST_PROCESS_ID + 1,
        "com.example.dialogs",
        "Dialogs",
        |_| {},
    )
}

/// While the dialog shows, the document stays where the strip parked it,
/// which `docs/limitations.md` in Miri records. Once the dialog closes and
/// the app reports the document as focused, the document takes the focus and
/// comes into view.
#[test]
fn a_window_opened_with_an_unmanaged_dialog_takes_focus_when_the_dialog_closes() {
    let mut harness = unmanaged_dialog_harness();
    let state = open_document_with_unmanaged_dialog(&mut harness);

    state.os_close_window(21);
    state.set_focused_window(20);
    harness
        .world()
        .write_message(Event::WindowFocused { window_id: 20 });
    harness.advance(Duration::from_secs(1));

    assert_focused!(harness.world(), 20);
    let frame = state.create_window(20).frame();
    assert!(
        frame.min.x >= 0 && frame.max.x <= TEST_DISPLAY_WIDTH,
        "the document should be in view once its dialog closes, got {frame:?}"
    );
}

#[test]
fn test_repeated_external_focus_reshuffles_already_focused_window() {
    let commands = vec![
        Event::MenuOpened { window_id: 0 },
        Event::Command {
            command: Command::PrintState,
        },
        Event::Command {
            command: Command::PrintState,
        },
        Event::Command {
            command: Command::PrintState,
        },
        Event::Command {
            command: Command::PrintState,
        },
    ];

    TestHarness::new()
        .with_windows(5)
        .on_iteration(1, |world, _state| {
            assert_focused!(world, 0);

            let mut query = world.query::<(Entity, &LayoutStrip, Has<ActiveWorkspaceMarker>)>();
            let (entity, _, _) = query
                .iter(world)
                .find(|(_, _, active)| *active)
                .expect("active strip");
            world.commands().entity(entity).insert((
                Position(Origin::new(0, 0)),
                RepositionMarker(Origin::new(-TEST_DISPLAY_WIDTH, 0)),
            ));
        })
        .on_iteration(2, |_world, state| {
            state.focus_window(0);
        })
        .on_iteration(4, |world, _state| {
            assert_focused!(world, 0);
            assert_window_at!(world, 0, 0, TEST_MENUBAR_HEIGHT);
        })
        .run(commands);
}

#[test]
fn test_native_space_switch_flashes_workspace_number() {
    let other_space = TEST_WORKSPACE_ID + 1;
    TestHarness::new()
        .with_workspace_popup()
        .with_display(
            TEST_DISPLAY_ID,
            IRect::new(0, 0, TEST_DISPLAY_WIDTH, TEST_DISPLAY_HEIGHT),
            vec![TEST_WORKSPACE_ID, other_space],
        )
        .on_iteration(0, move |_world, state| {
            state.activate_workspace(TEST_DISPLAY_ID, other_space, false);
        })
        .on_iteration(1, |world, _state| {
            let mut messages = world.query::<&crate::ecs::FlashMessage>();
            assert!(
                messages.iter(world).any(|message| message.0 == "1"),
                "switching macOS Spaces should flash the selected virtual workspace number"
            );
        })
        .run(vec![
            Event::Command {
                command: Command::PrintState,
            },
            Event::SpaceChanged,
        ]);
}

#[test]
fn test_initial_workspace_does_not_flash() {
    let mut harness = TestHarness::new().with_workspace_popup().with_windows(1);
    harness.advance(Duration::from_millis(20));

    let world = harness.world();
    let mut messages = world.query::<&crate::ecs::FlashMessage>();
    assert!(messages.iter(world).next().is_none());
}

#[test]
fn test_workspace_popup_setting_disables_native_space_switch_flash() {
    let config = Config::try_from("[decorations]\nworkspace_popup_status = false\n[bindings]\n")
        .expect("config should parse");
    let other_space = TEST_WORKSPACE_ID + 1;

    TestHarness::new()
        .with_config(config)
        .with_display(
            TEST_DISPLAY_ID,
            IRect::new(0, 0, TEST_DISPLAY_WIDTH, TEST_DISPLAY_HEIGHT),
            vec![TEST_WORKSPACE_ID, other_space],
        )
        .on_iteration(0, move |_world, state| {
            state.activate_workspace(TEST_DISPLAY_ID, other_space, false);
        })
        .on_iteration(1, |world, _state| {
            let mut messages = world.query::<&crate::ecs::FlashMessage>();
            assert!(
                messages.iter(world).next().is_none(),
                "macOS Space switches should not flash while popups are disabled"
            );
        })
        .run(vec![
            Event::Command {
                command: Command::PrintState,
            },
            Event::SpaceChanged,
        ]);
}

#[test]
fn test_native_space_switch_does_not_flash_by_default() {
    let other_space = TEST_WORKSPACE_ID + 1;
    TestHarness::new()
        .with_display(
            TEST_DISPLAY_ID,
            IRect::new(0, 0, TEST_DISPLAY_WIDTH, TEST_DISPLAY_HEIGHT),
            vec![TEST_WORKSPACE_ID, other_space],
        )
        .on_iteration(0, move |_world, state| {
            state.activate_workspace(TEST_DISPLAY_ID, other_space, false);
        })
        .on_iteration(1, |world, _state| {
            let mut messages = world.query::<&crate::ecs::FlashMessage>();
            assert!(
                messages.iter(world).next().is_none(),
                "Miri hides virtual workspace numbers unless the popup is turned on"
            );
        })
        .run(vec![
            Event::Command {
                command: Command::PrintState,
            },
            Event::SpaceChanged,
        ]);
}

// When the focused window leaves the active strip (e.g. it just became
// floating, or the OS handed focus to an off-strip window), window_focus
// east/west must enter the strip from the appropriate side rather than
// silently doing nothing.
fn focused_window_id(world: &mut World) -> i32 {
    let mut q = world.query::<(&Window, Has<crate::ecs::FocusedMarker>)>();
    q.iter(world)
        .find_map(|(w, f)| f.then_some(w.id()))
        .expect("a focused window")
}

fn entity_to_window_id(world: &mut World, entity: Entity) -> i32 {
    let mut q = world.query::<(&Window, Entity)>();
    q.iter(world)
        .find_map(|(w, e)| (e == entity).then_some(w.id()))
        .expect("entity must be a Window")
}

fn active_strip_first_id(world: &mut World) -> i32 {
    let entity = {
        let mut q = world.query_filtered::<&LayoutStrip, With<ActiveWorkspaceMarker>>();
        let strip = q.single(world).expect("a single active strip");
        strip
            .first()
            .expect("strip should have a column")
            .top()
            .expect("column should have a top entity")
    };
    entity_to_window_id(world, entity)
}

fn active_strip_last_id(world: &mut World) -> i32 {
    let entity = {
        let mut q = world.query_filtered::<&LayoutStrip, With<ActiveWorkspaceMarker>>();
        let strip = q.single(world).expect("a single active strip");
        strip
            .last()
            .expect("strip should have a column")
            .top()
            .expect("column should have a top entity")
    };
    entity_to_window_id(world, entity)
}

// Strip the currently focused entity out of every LayoutStrip so the
// "focused window not in active strip" condition is reproduced regardless
// of how the harness happened to populate the strip. Without this, the
// init-time duplicate-insertion in the test scheduler keeps the entity in
// the strip and the bug is masked.
fn remove_focused_from_all_strips(world: &mut World) {
    let entity = {
        let mut q = world.query_filtered::<Entity, With<crate::ecs::FocusedMarker>>();
        q.single(world).expect("a single focused entity")
    };
    let mut q = world.query::<&mut LayoutStrip>();
    for mut strip in q.iter_mut(world) {
        while strip.contains(entity) {
            strip.remove(entity);
        }
    }
}

#[test]
fn test_focus_recovers_when_focused_window_is_outside_strip() {
    let commands = vec![
        Event::MenuOpened { window_id: 0 },
        Event::Command {
            command: Command::Window(Operation::Focus(Direction::East)),
        },
    ];

    TestHarness::new()
        .with_windows(3)
        .on_iteration(0, |world, _state| {
            // Make the focused entity genuinely live outside any strip,
            // mirroring the state the user reported: the OS handed focus
            // to a window Paneru doesn't track on its active strip.
            remove_focused_from_all_strips(world);
        })
        .on_iteration(1, |world, _state| {
            // Before the fix: get_window_in_direction returns None because
            // active_strip.index_of(focused) fails for a window that's not
            // in the strip, so East is a silent no-op and focus stays on 0.
            let focused = focused_window_id(world);
            assert_ne!(
                focused, 0,
                "focus must leave the off-strip window 0 when pressing East",
            );
            let expected = active_strip_first_id(world);
            assert_eq!(
                focused, expected,
                "East from outside the strip enters at the first (leftmost) column",
            );
        })
        .run(commands);
}

/// A background native tab that ended up with a column of its own is folded
/// back into the column of the tab that is showing, so the strip stops holding
/// a slot nothing can ever appear in.
#[test]
fn test_stray_background_tab_is_folded_into_the_visible_tab() {
    use bevy::ecs::system::RunSystemOnce as _;

    use crate::ecs::{Bounds, Position};

    let mut harness = TestHarness::new().with_windows(2);
    for _ in 0..3 {
        harness.app.update();
    }

    // Window 1 is a background tab of window 0: same app, same frame, and the
    // window server does not report it on screen.
    harness.mock_state.update_window(1, |window| {
        window.visible = false;
    });

    let world = harness.app.world_mut();
    let leader = find_window_entity(0, world);
    let background = find_window_entity(1, world);
    let position = world.get::<Position>(leader).expect("a position").clone();
    let bounds = world.get::<Bounds>(leader).expect("bounds").clone();
    world.entity_mut(background).insert((position, bounds));

    {
        let mut strips = world.query_filtered::<&LayoutStrip, With<ActiveWorkspaceMarker>>();
        let strip = strips.single(world).expect("one active strip");
        assert_eq!(strip.len(), 2, "the tabs start out in columns of their own");
    }

    world
        .run_system_once(crate::ecs::systems::regroup_stray_native_tabs)
        .expect("the regrouping system runs");

    let mut strips = world.query_filtered::<&LayoutStrip, With<ActiveWorkspaceMarker>>();
    let strip = strips.single(world).expect("one active strip");
    assert_eq!(strip.len(), 1, "the stray column is gone");
    assert!(strip.tabbed(background), "the background tab is a tab now");
    assert!(strip.tabbed(leader));
}

/// Ghostty keeps every background tab in the window server's on-screen list,
/// so "not on screen" never becomes true and the fold above cannot fire. What
/// it does do is drop the background tab from its accessibility window list,
/// which is the signal this leans on instead.
#[test]
fn test_on_screen_background_tab_is_folded_into_the_visible_tab() {
    use bevy::ecs::system::RunSystemOnce as _;

    use crate::ecs::{Bounds, Position};

    let mut harness = TestHarness::new().with_windows(2);
    for _ in 0..3 {
        harness.app.update();
    }

    // Both windows stay on screen, exactly as the window server reports a
    // Ghostty tab group. Only the app's accessibility list tells them apart.
    harness.mock_state.set_background_tab(1, true);

    let world = harness.app.world_mut();
    let leader = find_window_entity(0, world);
    let background = find_window_entity(1, world);
    let position = world.get::<Position>(leader).expect("a position").clone();
    let bounds = world.get::<Bounds>(leader).expect("bounds").clone();
    world.entity_mut(background).insert((position, bounds));

    {
        let mut strips = world.query_filtered::<&LayoutStrip, With<ActiveWorkspaceMarker>>();
        let strip = strips.single(world).expect("one active strip");
        assert_eq!(strip.len(), 2, "the tabs start out in columns of their own");
    }

    world
        .run_system_once(crate::ecs::systems::regroup_stray_native_tabs)
        .expect("the regrouping system runs");

    let mut strips = world.query_filtered::<&LayoutStrip, With<ActiveWorkspaceMarker>>();
    let strip = strips.single(world).expect("one active strip");
    assert_eq!(strip.len(), 1, "the stray column is gone");
    assert!(strip.tabbed(background), "the background tab is a tab now");
    assert!(strip.tabbed(leader));
}

/// An app that does not answer an accessibility window list query must not be
/// read as showing nothing: every window of that app would fold into one
/// column.
#[test]
fn test_silent_accessibility_list_does_not_fold_visible_windows() {
    use bevy::ecs::system::RunSystemOnce as _;

    use crate::ecs::{Bounds, Position};

    let mut harness = TestHarness::new().with_windows(2);
    for _ in 0..3 {
        harness.app.update();
    }

    harness.mock_state.set_background_tab(0, true);
    harness.mock_state.set_background_tab(1, true);

    let world = harness.app.world_mut();
    let leader = find_window_entity(0, world);
    let other = find_window_entity(1, world);
    let position = world.get::<Position>(leader).expect("a position").clone();
    let bounds = world.get::<Bounds>(leader).expect("bounds").clone();
    world.entity_mut(other).insert((position, bounds));

    world
        .run_system_once(crate::ecs::systems::regroup_stray_native_tabs)
        .expect("the regrouping system runs");

    let mut strips = world.query_filtered::<&LayoutStrip, With<ActiveWorkspaceMarker>>();
    let strip = strips.single(world).expect("one active strip");
    assert_eq!(strip.len(), 2, "both windows keep their own column");
}

/// Without an overlapping column-top pair on the active strip,
/// `regroup_stray_native_tabs` must not touch `windows_on_screen` or
/// `ax_window_ids` on its periodic timer.
#[test]
fn test_regroup_stray_native_tabs_skips_os_queries_without_overlapping_columns() {
    use crate::manager::{MockWindowManagerApi, WindowManager};
    use std::time::Duration;

    let mut harness = TestHarness::new().with_windows(2);
    harness.advance(Duration::from_millis(100));

    // Replace WindowManager with a strict mock that panics if
    // `windows_on_screen` is called when no columns share a frame.
    let mut wm = MockWindowManagerApi::new();
    wm.expect_windows_on_screen().never();
    wm.expect_window_ordered_in().returning(|_| Ok(true));
    wm.expect_screen_locked().return_const(false);
    wm.expect_screen_locked_fresh().never();
    wm.expect_displays_unsettled().never();
    wm.expect_present_displays().returning(Vec::new);
    harness
        .app
        .world_mut()
        .insert_resource(WindowManager(Box::new(wm)));

    // Advance past the 1-second CLOSED_WINDOW_CHECK_FREQ timer.
    harness.advance(Duration::from_millis(1100));
}

/// Separate off-screen columns of the same app and width are clamped onto the
/// same edge sliver; if one is absent from `windows_on_screen` (for example on
/// another macOS Space), `regroup_stray_native_tabs` must not fold them into a
/// fake native tab group.
#[test]
fn test_regroup_stray_native_tabs_ignores_offscreen_sliver_overlap() {
    use bevy::ecs::system::RunSystemOnce as _;

    use crate::ecs::{Bounds, Position};
    use crate::manager::{Origin, Size};

    let mut harness = TestHarness::new().with_windows(2);
    for _ in 0..3 {
        harness.app.update();
    }

    harness.mock_state.update_window(1, |window| {
        window.visible = false;
    });

    let sliver = harness.app.world().resource::<Config>().sliver_width();
    let right_sliver = Origin::new(TEST_DISPLAY_WIDTH - sliver, TEST_MENUBAR_HEIGHT);
    let left_sliver = Origin::new(-TEST_WINDOW_WIDTH + sliver, TEST_MENUBAR_HEIGHT);
    let size = Size::new(TEST_WINDOW_WIDTH, TEST_WINDOW_HEIGHT);

    for edge in [right_sliver, left_sliver] {
        let world = harness.app.world_mut();
        let w0 = find_window_entity(0, world);
        let w1 = find_window_entity(1, world);
        world.entity_mut(w0).insert((Position(edge), Bounds(size)));
        world.entity_mut(w1).insert((Position(edge), Bounds(size)));

        world
            .run_system_once(crate::ecs::systems::regroup_stray_native_tabs)
            .expect("the regrouping system runs");

        let mut strips = world.query_filtered::<&LayoutStrip, With<ActiveWorkspaceMarker>>();
        let strip = strips.single(world).expect("one active strip");
        assert_eq!(
            strip.len(),
            2,
            "off-screen sliver overlap at {edge:?} must not merge unrelated windows"
        );
        assert!(!strip.tabbed(w0));
        assert!(!strip.tabbed(w1));
    }
}

/// While a `SessionRestore` grace period is active, scheduled
/// `regroup_stray_native_tabs` must wait before folding overlapping windows.
#[test]
fn test_regroup_stray_native_tabs_skips_during_session_restore() {
    use std::time::Duration;

    use crate::ecs::restore::SessionRestore;
    use crate::ecs::state::PaneruState;
    use crate::ecs::{Bounds, Position, RestoreWindowState};

    let mut harness = TestHarness::new().with_windows(2);
    harness.advance(Duration::from_millis(100));

    harness.mock_state.update_window(1, |window| {
        window.visible = false;
    });

    let world = harness.app.world_mut();
    let leader = find_window_entity(0, world);
    let background = find_window_entity(1, world);
    let position = world.get::<Position>(leader).expect("a position").clone();
    assert_eq!(
        world.get::<Bounds>(leader).map(|b| b.0),
        world.get::<Bounds>(background).map(|b| b.0),
        "test windows share bounds before overlapping"
    );
    // Avoid touching `Bounds`, which would trigger `position_layout_windows` to
    // re-place column 1 next to column 0 before the periodic timer fires.
    world.entity_mut(background).insert(position.clone());
    world.insert_resource(PaneruState {
        version: 2,
        timestamp: 0,
        active_display_id: None,
        displays: Vec::new(),
        workspaces: Vec::new(),
    });
    world.trigger(RestoreWindowState);
    harness.app.update();
    assert!(
        harness.app.world().contains_resource::<SessionRestore>(),
        "test setup: RestoreWindowState must install SessionRestore grace period"
    );

    // Advance past the 1-second CLOSED_WINDOW_CHECK_FREQ timer while SessionRestore is active.
    harness.advance(Duration::from_millis(1200));
    {
        let world = harness.app.world_mut();
        assert_eq!(
            world.get::<Position>(background).map(|p| p.0),
            Some(position.0),
            "windows must still overlap so suppression is actually exercised"
        );
        let mut strips = world.query_filtered::<&LayoutStrip, With<ActiveWorkspaceMarker>>();
        let strip = strips.single(world).expect("one active strip");
        assert_eq!(
            strip.len(),
            2,
            "regroup_stray_native_tabs must stay suppressed during SessionRestore"
        );
    }

    // Once SessionRestore finishes, the next periodic check folds the genuine on-screen stray tab.
    harness.advance(Duration::from_secs(3));
    let world = harness.app.world_mut();
    let mut strips = world.query_filtered::<&LayoutStrip, With<ActiveWorkspaceMarker>>();
    let strip = strips.single(world).expect("one active strip");
    assert_eq!(
        strip.len(),
        1,
        "after SessionRestore ends, on-screen stray tab should be folded"
    );
    assert!(strip.tabbed(leader));
    assert!(strip.tabbed(background));
}

/// Ghostty can drop a background tab from its accessibility list some time
/// after the tab's frame last changed. The periodic check must still fold it,
/// so a strip with an overlapping pair is rechecked until the pair folds.
#[test]
fn test_overlapping_tab_folds_when_the_app_drops_it_later_without_a_frame_change() {
    use crate::ecs::{Bounds, Position};

    let mut harness = TestHarness::new().with_windows(2);
    for _ in 0..3 {
        harness.app.update();
    }

    let world = harness.app.world_mut();
    let leader = find_window_entity(0, world);
    let background = find_window_entity(1, world);
    let position = world.get::<Position>(leader).expect("a position").clone();
    let bounds = world.get::<Bounds>(leader).expect("bounds").clone();
    world.entity_mut(background).insert((position, bounds));

    // A registered system keeps its local state between runs, as the
    // scheduled one does between timer ticks.
    let regroup = world.register_system(crate::ecs::systems::regroup_stray_native_tabs);
    let strip_len = |world: &mut World| {
        let mut strips = world.query_filtered::<&LayoutStrip, With<ActiveWorkspaceMarker>>();
        strips.single(world).expect("one active strip").len()
    };

    world.run_system(regroup).expect("the first check runs");
    assert_eq!(
        strip_len(world),
        2,
        "a tab the app still lists keeps its column"
    );

    harness.mock_state.set_background_tab(1, true);
    let world = harness.app.world_mut();
    world.run_system(regroup).expect("the later check runs");

    assert_eq!(strip_len(world), 1, "the stray column is gone");
    let mut strips = world.query_filtered::<&LayoutStrip, With<ActiveWorkspaceMarker>>();
    let strip = strips.single(world).expect("one active strip");
    assert!(strip.tabbed(background), "the background tab is a tab now");
}

/// An app with native tabs answers "which window is focused?" with whichever
/// member of the tab group it decided to show, so the id on a focus event can
/// already be out of date. Paneru has to follow the app to that window; drop
/// the event and the strip stays parked where it was, which is what makes
/// Cmd-Tab into a tabbed terminal look like nothing happened.
#[test]
fn test_focus_event_follows_the_window_the_app_says_is_focused() {
    let commands = vec![
        Event::MenuOpened { window_id: 0 },
        Event::Command {
            command: Command::PrintState,
        },
        Event::WindowFocused { window_id: 0 },
        Event::Command {
            command: Command::PrintState,
        },
    ];

    TestHarness::new()
        .with_windows(2)
        .on_iteration(1, |world, state| {
            assert_eq!(focused_window_id(world), 0);
            // The app has moved on to its other window without telling us.
            state.set_focused_window(1);
        })
        .on_iteration(3, |world, _state| {
            assert_eq!(
                focused_window_id(world),
                1,
                "the focus event must follow the app to the window it actually focused",
            );
        })
        .run(commands);
}

#[test]
fn test_focus_west_from_outside_strip_enters_at_last_column() {
    let commands = vec![
        Event::MenuOpened { window_id: 0 },
        Event::Command {
            command: Command::Window(Operation::Focus(Direction::West)),
        },
    ];

    TestHarness::new()
        .with_windows(3)
        .on_iteration(0, |world, _state| {
            remove_focused_from_all_strips(world);
        })
        .on_iteration(1, |world, _state| {
            let focused = focused_window_id(world);
            let expected = active_strip_last_id(world);
            assert_ne!(focused, 0);
            assert_eq!(
                focused, expected,
                "West from outside the strip enters at the last (rightmost) column",
            );
        })
        .run(commands);
}

#[test]
fn test_external_focus_restores_hidden_window_without_visible_event() {
    let ignored_repositions = Arc::new(std::sync::atomic::AtomicUsize::new(0));

    let commands = vec![
        Event::Command {
            command: Command::PrintState,
        },
        Event::ApplicationHidden {
            pid: TEST_PROCESS_ID,
        },
        Event::WindowFocused { window_id: 0 },
        Event::Command {
            command: Command::PrintState,
        },
    ];

    TestHarness::new()
        .with_windows(1)
        .on_iteration(1, move |world, _state| {
            let mut query = world.query::<&mut Window>();
            let mut window = query
                .iter_mut(world)
                .find(|window| window.id() == 0)
                .expect("window 0");
            window.reposition(Origin::new(0, TEST_DISPLAY_HEIGHT));
            ignored_repositions.store(1, std::sync::atomic::Ordering::SeqCst);
        })
        .on_iteration(3, |world, _state| {
            let mut query = world.query::<(&LayoutStrip, Has<ActiveWorkspaceMarker>)>();
            let active = query
                .iter(world)
                .find_map(|(strip, active)| active.then_some(strip.virtual_index))
                .expect("an active virtual strip");
            assert_eq!(active, 0);
            assert_window_at!(world, 0, 0, TEST_MENUBAR_HEIGHT);
            assert_focused!(world, 0);
        })
        .run(commands);
}

#[test]
fn mouse_in_bottom_right_corner_does_not_change_focus() {
    // Focus window 2 explicitly, then move cursor into the bottom-right 30x30
    // dead zone. The corner gate should suppress the focus-follow-mouse event,
    // so focus stays on window 2.
    //
    // Test display is 1024x768 with no Dock, so the dead zone is
    // x >= 994, y >= 738. Cursor at (1010, 750) is inside it. The mock's
    // find_window_at_point always returns window 0, so without the gate the
    // FFM event would shift focus to window 0; with the gate it should not.
    let commands = vec![
        Event::MenuOpened { window_id: 0 },
        Event::Command {
            command: Command::Window(Operation::Focus(Direction::West)),
        },
        Event::MouseMoved {
            point: CGPoint {
                x: 1010.0,
                y: 750.0,
            },
            delta_y: 0,
            timestamp: std::time::Instant::now(),
            modifiers: Modifiers::empty(),
        },
    ];

    let config: Config = (
        MainOptions {
            focus_follows_mouse: Some(true),
            ..Default::default()
        },
        vec![],
    )
        .into();
    TestHarness::new()
        .with_config(config)
        .with_windows(3)
        .on_iteration(2, |world, _state| {
            // After MouseMoved into corner dead zone: focus should remain on window 2
            // because the corner gate suppressed the focus-follow-mouse event.
            assert_focused!(world, 0);
        })
        .run(commands);
}

#[test]
fn mouse_outside_corner_still_changes_focus() {
    use crate::events::Event;
    use crate::platform::Modifiers;
    use objc2_core_foundation::CGPoint;

    // Cursor at (500, 400), middle of the display, outside the dead zone.
    // FFM should fire normally and switch focus.
    //
    // Focus window 2 first, then move cursor away from the corner. The mock's
    // find_window_at_point always returns window 0, so FFM lands focus on
    // window 0.
    let commands = vec![
        Event::MenuOpened { window_id: 0 },
        Event::Command {
            command: Command::Window(Operation::Focus(Direction::West)),
        },
        Event::MouseMoved {
            point: CGPoint { x: 500.0, y: 400.0 },
            delta_y: 0,
            timestamp: std::time::Instant::now(),
            modifiers: Modifiers::empty(),
        },
    ];

    let config: Config = (
        MainOptions {
            focus_follows_mouse: Some(true),
            ..Default::default()
        },
        vec![],
    )
        .into();
    TestHarness::new()
        .with_config(config)
        .with_windows(3)
        .on_iteration(2, |world, _state| {
            // After MouseMoved outside corner: FFM should have fired and changed focus.
            assert_focused!(world, 1);
        })
        .run(commands);
}

/// By default, moving the pointer over another window does not focus it.
#[test]
fn mouse_movement_does_not_change_focus_by_default() {
    let commands = vec![
        Event::MenuOpened { window_id: 0 },
        Event::Command {
            command: Command::Window(Operation::Focus(Direction::West)),
        },
        Event::MouseMoved {
            point: CGPoint { x: 500.0, y: 400.0 },
            delta_y: 0,
            timestamp: std::time::Instant::now(),
            modifiers: Modifiers::empty(),
        },
    ];

    TestHarness::new()
        .with_windows(3)
        .on_iteration(2, |world, _state| {
            assert_focused!(world, 0);
        })
        .run(commands);
}

#[test]
fn toggle_floating_layer_flips_state() {
    fn floats_in_front(world: &World) -> bool {
        world
            .resource::<FocusHistory>()
            .floating_front(TEST_WORKSPACE_ID)
    }

    let commands = vec![
        Event::Command {
            command: Command::PrintState,
        },
        Event::Command {
            command: Command::Window(Operation::ToggleFloatingLayer),
        },
        Event::Command {
            command: Command::Window(Operation::ToggleFloatingLayer),
        },
    ];

    TestHarness::new()
        .with_config(Config::default())
        .with_windows(3)
        .on_iteration(0, |world, _state| {
            assert!(floats_in_front(world), "floats start in front");
        })
        .on_iteration(1, |world, _state| {
            assert!(!floats_in_front(world));
        })
        .on_iteration(2, |world, _state| {
            assert!(floats_in_front(world));
        })
        .run(commands);
}

#[test]
fn focus_unmanaged_ignores_floats_from_other_workspaces() {
    let workspaces = vec![TEST_WORKSPACE_ID, TEST_WORKSPACE_ID + 1];
    let harness = TestHarness::new()
        .with_display(
            TEST_DISPLAY_ID,
            IRect::new(0, 0, TEST_DISPLAY_WIDTH, TEST_DISPLAY_HEIGHT),
            workspaces,
        )
        .with_workspace_window(0, TEST_WORKSPACE_ID, |_| {})
        .with_workspace_window(99, TEST_WORKSPACE_ID + 1, |w| {
            w.frame = IRect::new(600, 0, 600 + TEST_WINDOW_WIDTH, TEST_WINDOW_HEIGHT);
        });

    let commands = vec![
        Event::MenuOpened { window_id: 0 },
        Event::Command {
            command: Command::PrintState,
        },
        Event::Command {
            command: Command::Window(Operation::FocusUnmanaged),
        },
        Event::Command {
            command: Command::Window(Operation::FocusUnmanaged),
        },
        Event::Command {
            command: Command::Window(Operation::FocusUnmanaged),
        },
    ];

    harness
        .on_iteration(1, |world, _state| {
            let off_workspace_float = find_window_entity(99, world);
            world
                .entity_mut(off_workspace_float)
                .insert(Unmanaged::Floating);
        })
        .on_iteration(2, |world, _state| {
            assert_focused!(world, 0);
            let active_float = find_window_entity(0, world);
            world.entity_mut(active_float).insert(Unmanaged::Floating);
        })
        .on_iteration(3, |world, _state| {
            assert_focused!(world, 0);
        })
        .run(commands);
}

/// Regression: `show_active_workspace` defers the "expose the arriving
/// focus window" correction to `ensure_visible_in_strip` because that
/// system's own `is_added(ActiveWorkspaceMarker)` guard would otherwise skip
/// it on the very tick it's needed. By the time it actually runs (one tick
/// later), `is_added` is no longer true, so without the `snap` flag it fell
/// back to always animating — sliding the whole strip (everything in it,
/// stacked or not) into place even with `virtual_workspace_animations =
/// false`. This exercises `ensure_visible_in_strip` directly (via the same
/// `EnsureVisibleMarker { snap }` `show_active_workspace` inserts) rather
/// than reproducing the full VW-restore choreography, since only that one
/// system's snap-vs-animate decision is under test here.
#[test]
fn test_ensure_visible_snap_does_not_animate_with_animations_off() {
    let config: Config = (
        MainOptions {
            virtual_workspace_animations: Some(false),
            animation_speed: Some(12.0),
            ..Default::default()
        },
        vec![],
    )
        .into();

    // 5 windows @ 400px = 2000px strip on a 1024px display → scrollable, so
    // window 4 sits off the right edge at scroll position 0.
    let mut h = TestHarness::new().with_config(config).with_windows(5);
    h.app.world_mut().write_message::<Event>(Event::Command {
        command: Command::PrintState,
    });
    for _ in 0..8 {
        h.app.update();
        for e in h.mock_state.drain_events() {
            h.app.world_mut().write_message::<Event>(e);
        }
    }

    let off_screen_window = find_window_entity(4, h.app.world_mut());
    h.app
        .world_mut()
        .entity_mut(off_screen_window)
        .insert(crate::ecs::EnsureVisibleMarker { snap: true });

    for step in 0..10 {
        h.app.update();
        for e in h.mock_state.drain_events() {
            h.app.world_mut().write_message::<Event>(e);
        }
        let world = h.app.world_mut();
        let mut q = world.query_filtered::<Entity, (With<LayoutStrip>, With<RepositionMarker>)>();
        assert!(
            q.iter(world).next().is_none(),
            "step {step}: strip must never animate when EnsureVisibleMarker::snap is true \
             and virtual_workspace_animations is false"
        );
    }

    let world = h.app.world_mut();
    let mut q = world.query_filtered::<&Position, With<ActiveWorkspaceMarker>>();
    let strip_x = q.single(world).expect("exactly one active strip").0.x;
    assert_ne!(
        strip_x, 0,
        "test setup: the strip must actually have scrolled to expose window 4"
    );
}

/// Companion regression: the *ordinary* (non-restore) `ensure_visible` path
/// — the one every other caller uses — must keep animating exactly as
/// before. This is the guard against a fix for the case above accidentally
/// making every scroll-to-reveal instant.
#[test]
fn test_ensure_visible_without_snap_still_animates() {
    let config: Config = (
        MainOptions {
            virtual_workspace_animations: Some(false),
            animation_speed: Some(0.5),
            ..Default::default()
        },
        vec![],
    )
        .into();

    let mut h = TestHarness::new().with_config(config).with_windows(5);
    h.app.world_mut().write_message::<Event>(Event::Command {
        command: Command::PrintState,
    });
    for _ in 0..8 {
        h.app.update();
        for e in h.mock_state.drain_events() {
            h.app.world_mut().write_message::<Event>(e);
        }
    }

    let off_screen_window = find_window_entity(4, h.app.world_mut());
    h.app
        .world_mut()
        .entity_mut(off_screen_window)
        .insert(crate::ecs::EnsureVisibleMarker { snap: false });

    h.app.update();
    for e in h.mock_state.drain_events() {
        h.app.world_mut().write_message::<Event>(e);
    }

    let world = h.app.world_mut();
    let mut q = world.query_filtered::<Entity, (With<LayoutStrip>, With<RepositionMarker>)>();
    assert!(
        q.iter(world).next().is_some(),
        "an ordinary (non-restore) ensure_visible correction must still animate, \
         regardless of virtual_workspace_animations"
    );
}

/// Regression: `position_layout_windows`'s offscreen/parking magnitude
/// heuristic has no way to know a virtual-workspace restore is in progress.
/// A member window whose last position differs from its recomputed target
/// by less than the "offscreen" distance (and isn't at the parked corner
/// either) gets animated by the ordinary layout-change path even with
/// `virtual_workspace_animations = false`, because nothing about the move
/// looks large enough to be restore-driven. This happens for real: a lower
/// stack member parked while its strip was hidden can land at a Y just
/// under both thresholds. `SnapStripMarker` closes the gap by naming the
/// strip explicitly, rather than inferring "was this restore-driven?" from
/// move magnitude. Reproduces the mechanism directly (perturb + retrigger),
/// since replicating the exact real-world "parked just under threshold"
/// numbers through natural VW-switch parking isn't reliable in the mock
/// harness.
#[test]
fn test_snap_strip_marker_forces_snap_for_under_threshold_move() {
    let config: Config = (
        MainOptions {
            virtual_workspace_animations: Some(false),
            animation_speed: Some(12.0),
            ..Default::default()
        },
        vec![],
    )
        .into();

    let mut h = TestHarness::new().with_config(config).with_windows(3);
    let pump = |h: &mut TestHarness, c: Command| {
        h.app
            .world_mut()
            .write_message::<Event>(Event::Command { command: c });
        for _ in 0..8 {
            h.app.update();
            for e in h.mock_state.drain_events() {
                h.app.world_mut().write_message::<Event>(e);
            }
        }
    };

    pump(&mut h, Command::PrintState);
    pump(&mut h, Command::Window(Operation::Focus(Direction::East)));
    pump(&mut h, Command::Window(Operation::Stack(Side::West)));
    // Let the stack's own build-out animation fully settle before
    // perturbing anything, so the "before" position is a true resting
    // state, not a value still mid-transit.
    for _ in 0..20 {
        h.app.update();
        for e in h.mock_state.drain_events() {
            h.app.world_mut().write_message::<Event>(e);
        }
    }

    let stack_member = find_window_entity(1, h.app.world_mut());
    let strip_entity = {
        let world = h.app.world_mut();
        let mut q = world.query_filtered::<Entity, With<ActiveWorkspaceMarker>>();
        q.single(world).expect("exactly one active strip")
    };
    assert!(
        h.app
            .world_mut()
            .get::<RepositionMarker>(stack_member)
            .is_none(),
        "test setup: the stack must have fully settled before perturbing it"
    );

    // Perturb the stack member well under both the parking threshold and
    // the 80%-of-viewport "offscreen" distance (748 * 0.8 ~= 598 in this
    // harness), spawn the guard, then re-touch the strip's own Position -
    // the same trigger `show_active_workspace` uses on a restore.
    h.app
        .world_mut()
        .get_mut::<Position>(stack_member)
        .expect("stack member has a Position")
        .0
        .y -= 300;
    h.app
        .world_mut()
        .spawn(crate::ecs::workspace::SnapStripMarker {
            strip: strip_entity,
        });
    h.app
        .world_mut()
        .get_mut::<Position>(strip_entity)
        .expect("strip has a Position")
        .set_changed();

    for _ in 0..5 {
        h.app.update();
        for e in h.mock_state.drain_events() {
            h.app.world_mut().write_message::<Event>(e);
        }
    }

    assert!(
        h.app
            .world_mut()
            .get::<RepositionMarker>(stack_member)
            .is_none(),
        "a strip named by a live SnapStripMarker must snap its members directly, not animate"
    );
}

/// Companion regression: the same under-threshold perturbation, without a
/// `SnapStripMarker`, must still animate exactly as before — the guard from
/// the test above is name-scoped to the strip, not a blanket behavior
/// change to `position_layout_windows`.
#[test]
fn test_under_threshold_move_animates_without_snap_strip_marker() {
    let config: Config = (
        MainOptions {
            virtual_workspace_animations: Some(false),
            animation_speed: Some(12.0),
            ..Default::default()
        },
        vec![],
    )
        .into();

    let mut h = TestHarness::new().with_config(config).with_windows(3);
    let pump = |h: &mut TestHarness, c: Command| {
        h.app
            .world_mut()
            .write_message::<Event>(Event::Command { command: c });
        for _ in 0..8 {
            h.app.update();
            for e in h.mock_state.drain_events() {
                h.app.world_mut().write_message::<Event>(e);
            }
        }
    };

    pump(&mut h, Command::PrintState);
    pump(&mut h, Command::Window(Operation::Focus(Direction::East)));
    pump(&mut h, Command::Window(Operation::Stack(Side::West)));
    // Let the stack's own build-out animation fully settle before
    // perturbing anything, so the "before" position is a true resting
    // state, not a value still mid-transit.
    for _ in 0..20 {
        h.app.update();
        for e in h.mock_state.drain_events() {
            h.app.world_mut().write_message::<Event>(e);
        }
    }

    let stack_member = find_window_entity(1, h.app.world_mut());
    let strip_entity = {
        let world = h.app.world_mut();
        let mut q = world.query_filtered::<Entity, With<ActiveWorkspaceMarker>>();
        q.single(world).expect("exactly one active strip")
    };
    assert!(
        h.app
            .world_mut()
            .get::<RepositionMarker>(stack_member)
            .is_none(),
        "test setup: the stack must have fully settled before perturbing it"
    );

    h.app
        .world_mut()
        .get_mut::<Position>(stack_member)
        .expect("stack member has a Position")
        .0
        .y -= 300;
    h.app
        .world_mut()
        .get_mut::<Position>(strip_entity)
        .expect("strip has a Position")
        .set_changed();

    let mut saw_reposition_marker = false;
    for _ in 0..5 {
        h.app.update();
        for e in h.mock_state.drain_events() {
            h.app.world_mut().write_message::<Event>(e);
        }
        if h.app
            .world_mut()
            .get::<RepositionMarker>(stack_member)
            .is_some()
        {
            saw_reposition_marker = true;
            break;
        }
    }

    assert!(
        saw_reposition_marker,
        "without a SnapStripMarker, the under-threshold move must still animate"
    );
}

/// With `auto_center` off, a reshuffle around the leftmost window of a
/// scrollable strip must pin the strip to the left edge — the leftmost
/// window's left edge must touch the display's left edge, never leaving empty
/// space to its left.
///
/// Regression: after a virtual-workspace switch parks the inactive strip at
/// `bounds.max - 10`, every window's on-screen frame is momentarily stale at
/// the right-edge sliver. A focus-driven `reshuffle_layout_strip` that read
/// that stale frame computed a large positive strip offset and pushed column 0
/// away from the left edge (leftmost window ended up right-aligned). This test
/// injects the stale right-edge frame directly (the real trigger is a delayed
/// duplicate OS focus event that the mock platform doesn't emit) and asserts
/// the reshuffle clamps the strip back to the left edge.
#[test]
fn test_reshuffle_leftmost_pins_strip_to_left_edge_with_stale_frame() {
    use crate::ecs::{Position, ReshuffleAroundMarker};

    let config: Config = (
        MainOptions {
            auto_center: Some(crate::config::AutoCenter::Off),
            animation_speed: Some(30.0),
            continuous_swipe: Some(false),
            ..Default::default()
        },
        vec![],
    )
        .into();

    // 5 windows @ 400px = 2000px strip on a 1024px display → scrollable.
    let mut h = TestHarness::new().with_config(config).with_windows(5);

    let pump = |h: &mut TestHarness, c: Command| {
        h.app
            .world_mut()
            .write_message::<Event>(Event::Command { command: c });
        for _ in 0..10 {
            h.app.update();
            for e in h.mock_state.drain_events() {
                h.app.world_mut().write_message::<Event>(e);
            }
        }
    };

    // Boot the strip; column 0 (window id 0) sits at layout x 0.
    pump(&mut h, Command::PrintState);

    let leftmost = find_window_entity(0, h.app.world_mut());

    // Simulate the stale post-VW-switch state: the leftmost window's on-screen
    // frame is parked at the right-edge sliver while its layout position is
    // still 0. Clear any in-flight animation so moving_frame reads the origin.
    {
        let world = h.app.world_mut();
        if let Ok(mut e) = world.get_entity_mut(leftmost) {
            e.insert(Position(Origin::new(
                TEST_DISPLAY_WIDTH - 5,
                TEST_MENUBAR_HEIGHT,
            )));
            e.remove::<RepositionMarker>();
            // Trigger a reshuffle around the leftmost window, as focus would.
            e.insert(ReshuffleAroundMarker);
        }
    }

    for _ in 0..15 {
        h.app.update();
        for e in h.mock_state.drain_events() {
            h.app.world_mut().write_message::<Event>(e);
        }
    }

    // The strip must be pinned to the left edge (offset 0): column 0 has
    // layout x 0, so its on-screen left edge lands at the display's left edge.
    let world = h.app.world_mut();
    let mut q = world.query_filtered::<&Position, With<ActiveWorkspaceMarker>>();
    let strip_x = q.single(world).expect("exactly one active strip").0.x;
    assert_eq!(
        strip_x, 0,
        "reshuffle around leftmost window must pin strip to left edge (offset 0), got {strip_x}"
    );
}

/// Stacking or unstacking the focused window must bring it fully back into
/// view. Regression: `stack_windows_handler` mutated the strip but never
/// reshuffled, so when the strip was scrolled such that the focused window's
/// new column slot fell off-screen, the window stayed partially or fully
/// invisible even though it kept focus. It now reshuffles around the focused
/// window; the edge-clamp in `reshuffle_layout_strip` keeps the strip pinned to
/// the edges.
#[test]
fn test_stack_unstack_brings_focused_window_into_view() {
    fn check_if_offscreen(world: &mut World, _state: MockState) {
        let mut q = world.query_filtered::<(&Window, &Position), With<crate::ecs::FocusedMarker>>();
        let (_, position) = q.single(world).expect("a focused window");

        assert!(
            position.x < -(TEST_WINDOW_WIDTH / 4),
            "focused window should be somewhat offscreen after the scroll, got x={}",
            position.x
        );
    }

    // A swipe now settles focus on a column it leaves fully visible, so it
    // can no longer strand the focused window. Scroll the strip directly.
    fn scroll_away(world: &mut World, _state: MockState) {
        let strip = active_strip_entity(world);
        world.get_mut::<Position>(strip).expect("strip position").x = -1000;
    }

    let config: Config = (
        MainOptions {
            focus_follows_mouse: Some(false),
            auto_center: Some(crate::config::AutoCenter::Off),
            animation_speed: Some(10000.0),
            swipe_gesture_fingers: Some(3),
            ..Default::default()
        },
        vec![],
    )
        .into();

    // 5 windows @ 400px = 2000px strip on a 1024px display → scrollable.
    let harness = TestHarness::new().with_config(config).with_windows(5);
    let commands = vec![
        Event::MenuOpened { window_id: 0 },
        Event::Command {
            command: Command::Window(Operation::Focus(Direction::East)),
        },
        // Scroll windows 0 and 1 off screen.
        Event::MenuOpened { window_id: 0 },
        Event::MenuOpened { window_id: 0 },
        Event::Command {
            command: Command::Window(Operation::Stack(Side::West)),
        },
        // Now scroll the stacked windows off screen again.
        Event::MenuOpened { window_id: 0 },
        Event::MenuOpened { window_id: 0 },
        Event::Command {
            command: Command::Window(Operation::Unstack(Side::East)),
        },
    ];

    harness
        .on_iteration(2, scroll_away)
        .on_iteration(3, check_if_offscreen)
        .on_iteration(4, |world, _state| {
            // Check that both window are stacked and moved into view.
            assert_window_at!(world, 0, 0, 20);
            assert_window_at!(world, 1, 0, 394);
        })
        .on_iteration(5, scroll_away)
        .on_iteration(6, check_if_offscreen)
        .on_iteration(7, |world, _state| {
            // Check that both window are stacked and moved into view.
            assert_window_at!(world, 1, 0, 20);
        })
        .run(commands);
}

/// A `WindowMoved` notification for a tiled window paneru is not currently
/// moving is an app moving it, and paneru must not ignore it. The window
/// keeps its place in the layout, so paneru writes that place back (#489).
#[test]
fn test_foreign_window_move_is_written_back() {
    let commands = vec![
        Event::MenuOpened { window_id: 0 },
        Event::Command {
            command: Command::PrintState,
        },
        Event::Command {
            command: Command::PrintState,
        },
        Event::Command {
            command: Command::PrintState,
        },
    ];

    let config: Config = (
        MainOptions {
            // Snappy, so no `RepositionMarker` is still in flight when the
            // notification below arrives.
            animation_speed: Some(10000.0),
            ..Default::default()
        },
        vec![],
    )
        .into();

    let slot = std::sync::Arc::new(std::sync::Mutex::new(None));
    let recorded = slot.clone();
    TestHarness::new()
        .with_config(config)
        .with_windows(2)
        .on_iteration(0, move |world, state| {
            let entity = find_window_entity(0, world);
            let position = world.get::<Position>(entity).expect("window position");
            *recorded.lock().unwrap() = Some(position.0);
            state.os_move_window(0, Origin::new(77, 88));
        })
        .on_iteration(3, move |world, state| {
            let slot = slot.lock().unwrap().expect("slot recorded");
            let entity = find_window_entity(0, world);
            let position = world.get::<Position>(entity).expect("window position");
            assert_eq!(position.0, slot, "the window keeps its place in the layout");
            assert_eq!(
                state.ax_frame(0).min,
                slot,
                "paneru wrote the window's place back"
            );
        })
        .run(commands);
}

/// A `WindowMoved` echo of a move paneru itself just made must not perturb the
/// in-flight animation — reading it back naively made the animation and the
/// echo chase each other, causing jitter on every reflow.
///
/// Driven directly at the system instead of through the harness loop: the mock
/// applies its reposition synchronously, so a normal frame would resolve the
/// move before the notification could ever be read back.
#[test]
fn test_own_window_move_echo_is_ignored() {
    use bevy::ecs::system::RunSystemOnce as _;

    let mut harness = TestHarness::new().with_windows(2);
    harness.app.update();

    let state = harness.mock_state.clone();
    let world = harness.world();
    let entity = find_window_entity(0, world);
    let before = world.get::<Position>(entity).expect("window position").0;

    // A move of ours is in flight, and the app reports a frame we didn't ask
    // for. Displaced on the axis the animation leaves alone, so the assertion
    // can't be confused by how far the lerp has run.
    world
        .entity_mut(entity)
        .insert(RepositionMarker(Origin::new(5000, before.y)));
    state.os_move_window(0, Origin::new(before.x, before.y + 888));
    world.write_message(Event::WindowMoved { window_id: 0 });

    world
        .run_system_once(crate::ecs::systems::window_frame_update)
        .expect("running window_frame_update");

    assert_eq!(
        world.get::<Position>(entity).expect("window position").0,
        before,
        "the echo of our own move must not be read back over the animation"
    );
}

/// Focusing an unknown window (e.g. clicking an unmanaged tab or window)
/// must trigger auto-discovery and manage it on the fly into ECS.
#[test]
fn test_auto_discover_unmanaged_focused_window() {
    let events = vec![
        // Iteration 0: Boot with 1 managed window (window 0).
        Event::Command {
            command: Command::PrintState,
        },
        // Iteration 1: Send focus event for unmanaged window 1.
        Event::WindowFocused { window_id: 1 },
    ];

    TestHarness::new()
        .with_windows(1)
        .on_iteration(0, |world, state| {
            // Verify window 1 is not in ECS yet.
            let mut query = world.query::<&crate::manager::Window>();
            let is_managed = query.iter(world).any(|w| w.id() == 1);
            assert!(!is_managed, "Window 1 should not be managed yet");

            // Spawn window 1 in mock state without sending AX notification to Paneru (unmanaged tab).
            state.spawn_window(
                TEST_PROCESS_ID,
                TEST_WORKSPACE_ID,
                1,
                bevy::math::IRect::from_corners(
                    bevy::math::IVec2::new(0, 0),
                    bevy::math::IVec2::new(400, 400),
                ),
            );
            state.focus_window(1);
        })
        .on_iteration(1, |world, _state| {
            // Verify window 1 is now auto-discovered and managed in ECS.
            let mut query = world.query::<&crate::manager::Window>();
            let is_managed = query.iter(world).any(|w| w.id() == 1);
            assert!(
                is_managed,
                "Window 1 should be auto-discovered and managed in ECS after receiving focus"
            );
        })
        .run(events);
}

/// A focus event can name a window no tracked app owns, such as the caret
/// indicator macOS shows beside a focused text field. The engine asks no app
/// for its windows then, so a busy app cannot hold up the frame. (#162)
#[test]
fn a_focused_window_no_app_owns_asks_no_app() {
    const BUSY_APP: crate::platform::Pid = 8;
    const CARET_SERVICE: crate::platform::Pid = 9;
    const CARET: WinID = 90;
    let mut harness =
        TestHarness::new()
            .with_windows(1)
            .with_app(BUSY_APP, "com.example.busy", "Busy", |app| {
                app.ax.busy = true;
            });
    let state = harness.mock_state.clone();
    state.spawn_window(
        CARET_SERVICE,
        TEST_WORKSPACE_ID,
        CARET,
        IRect::new(100, 100, 164, 164),
    );
    harness.advance(Duration::from_secs(1));
    let reads = || {
        [TEST_PROCESS_ID, BUSY_APP].map(|pid| {
            (
                state.focused_window_reads(pid),
                state.window_list_reads(pid),
            )
        })
    };
    let before = reads();

    harness
        .world()
        .write_message(Event::WindowFocused { window_id: CARET });
    harness.advance(Duration::from_millis(200));

    assert_eq!(reads(), before, "no app was asked for a window");
}

/// Focus on a window the engine missed finds it by asking the app that owns
/// it, and no other app. (#162)
#[test]
fn a_focused_unknown_window_is_found_through_its_own_app() {
    const OTHER_APP: crate::platform::Pid = 8;
    const MISSED: WinID = 80;
    let mut harness = TestHarness::new().with_windows(1).with_app(
        OTHER_APP,
        "com.example.other",
        "Other",
        |app| app.is_frontmost = false,
    );
    let state = harness.mock_state.clone();
    harness.advance(Duration::from_secs(1));
    state.spawn_window(
        OTHER_APP,
        TEST_WORKSPACE_ID,
        MISSED,
        IRect::new(0, 0, TEST_WINDOW_WIDTH, TEST_WINDOW_HEIGHT),
    );
    let reads = || {
        (
            state.focused_window_reads(TEST_PROCESS_ID),
            state.window_list_reads(TEST_PROCESS_ID),
        )
    };
    let before = reads();

    harness
        .world()
        .write_message(Event::WindowFocused { window_id: MISSED });
    harness.advance(Duration::from_millis(200));

    let mut windows = harness.world().query::<&Window>();
    assert!(
        windows.iter(harness.world()).any(|w| w.id() == MISSED),
        "the missed window is managed"
    );
    assert_eq!(
        reads(),
        before,
        "the app that does not own the window was not asked"
    );
}

/// Focus on a window the engine missed can come while its app is too busy to
/// answer for it. The engine asks the app again when the window is focused
/// again, instead of ignoring that window from then on. (#63)
#[test]
fn a_focused_window_its_app_did_not_answer_for_is_found_at_its_next_focus() {
    const BUSY_APP: crate::platform::Pid = 8;
    const MISSED: WinID = 80;
    let mut harness =
        TestHarness::new()
            .with_windows(1)
            .with_app(BUSY_APP, "com.example.busy", "Busy", |app| {
                app.is_frontmost = false;
            });
    let state = harness.mock_state.clone();
    harness.advance(Duration::from_secs(1));
    state.spawn_window(
        BUSY_APP,
        TEST_WORKSPACE_ID,
        MISSED,
        IRect::new(0, 0, TEST_WINDOW_WIDTH, TEST_WINDOW_HEIGHT),
    );
    state.update_window(MISSED, |window| window.ax.unanswered = true);
    let managed = |harness: &mut TestHarness| {
        let world = harness.world();
        world
            .query::<&Window>()
            .iter(world)
            .any(|w| w.id() == MISSED)
    };

    harness
        .world()
        .write_message(Event::WindowFocused { window_id: MISSED });
    harness.advance(Duration::from_millis(200));
    assert!(
        !managed(&mut harness),
        "an unanswered window is not managed"
    );

    state.update_window(MISSED, |window| window.ax.unanswered = false);
    harness
        .world()
        .write_message(Event::WindowFocused { window_id: MISSED });
    harness.advance(Duration::from_millis(200));
    assert!(
        managed(&mut harness),
        "the window is managed when it is focused again"
    );
}

/// The centering config the manual-offset tests share: `auto_center` off and
/// `continuous_swipe` off is the combination that arms the edge invariant in
/// `reshuffle_layout_strip`, which is what used to snap a centered strip back
/// to the display's left edge.
fn manual_offset_config() -> Config {
    (
        MainOptions {
            auto_center: Some(crate::config::AutoCenter::Off),
            continuous_swipe: Some(false),
            animation_speed: Some(10000.0),
            swipe_gesture_fingers: Some(3),
            ..Default::default()
        },
        vec![],
    )
        .into()
}

/// Where window 0 sits once `Operation::Center` has placed it.
const CENTERED_X: i32 = (TEST_DISPLAY_WIDTH - TEST_WINDOW_WIDTH) / 2;

fn active_strip_entity(world: &mut World) -> Entity {
    let mut query =
        world.query_filtered::<Entity, (With<LayoutStrip>, With<ActiveWorkspaceMarker>)>();
    query.single(world).expect("exactly one active strip")
}

fn has_manual_offset(world: &mut World) -> bool {
    let entity = active_strip_entity(world);
    world.get::<ManualStripOffset>(entity).is_some()
}

/// A repeated OS focus event for the window that already holds focus — what a
/// browser emits when a new tab opens — is not new layout information. It used
/// to run a full reshuffle, which re-derived the strip offset and threw away a
/// manual centering.
#[test]
fn test_center_survives_repeated_focus_event() {
    let commands = vec![
        // 0: boot with focus on window 0.
        Event::MenuOpened { window_id: 0 },
        // 1: center it.
        Event::Command {
            command: Command::Window(Operation::Center),
        },
        // 2: the repeated focus event queued below plays out here.
        Event::Command {
            command: Command::PrintState,
        },
    ];

    TestHarness::new()
        .with_config(manual_offset_config())
        .with_windows(5)
        .on_iteration(1, |world, state| {
            assert_eq!(window_x(world, 0), CENTERED_X, "window 0 must be centered");
            // The app re-announces the window that already holds focus.
            state.focus_window(0);
        })
        .on_iteration(2, |world, _state| {
            assert_eq!(
                window_x(world, 0),
                CENTERED_X,
                "a repeated focus event must not undo the centering"
            );
            assert!(
                has_manual_offset(world),
                "the manual offset must survive a repeated focus event"
            );
        })
        .run(commands);
}

/// The offset is only a claim about the layout it was taken on. Adding a window
/// changes that layout, so the next reshuffle derives a fresh offset and the
/// strip goes back to the edge invariant.
#[test]
fn test_center_dropped_when_window_added() {
    let commands = vec![
        Event::MenuOpened { window_id: 0 },
        // 1: center window 0.
        Event::Command {
            command: Command::Window(Operation::Center),
        },
        // 2: the sixth window spawned below joins the strip.
        Event::Command {
            command: Command::PrintState,
        },
        // 3: a focus change asks for a reshuffle on the new layout.
        Event::Command {
            command: Command::Window(Operation::Focus(Direction::East)),
        },
    ];

    TestHarness::new()
        .with_config(manual_offset_config())
        .with_windows(5)
        .on_iteration(1, |world, state| {
            assert_eq!(window_x(world, 0), CENTERED_X, "window 0 must be centered");

            let window = state.spawn_window(
                TEST_PROCESS_ID,
                TEST_WORKSPACE_ID,
                5,
                IRect::new(0, 0, TEST_WINDOW_WIDTH, TEST_WINDOW_HEIGHT),
            );
            world.trigger(SpawnWindowTrigger(vec![window]));
        })
        .on_iteration(3, |world, _state| {
            assert_eq!(
                window_x(world, 0),
                0,
                "a reshuffle on a changed layout must re-derive the offset"
            );
            assert!(
                !has_manual_offset(world),
                "adding a window must invalidate the manual offset"
            );
        })
        .run(commands);
}

/// Skipping the reshuffle must not strand a window off-screen: if the strip has
/// scrolled the focused window past an edge, a focus event still has to bring
/// it back — and the manual placement it contradicts is dropped with it.
#[test]
fn test_partly_hidden_window_still_scrolled_into_view_after_center() {
    let commands = vec![
        Event::MenuOpened { window_id: 0 },
        // 1: center window 0.
        Event::Command {
            command: Command::Window(Operation::Center),
        },
        // 2: the strip is dragged left below, hiding half of window 0.
        Event::Command {
            command: Command::PrintState,
        },
        // 3: the focus event queued below plays out here.
        Event::Command {
            command: Command::PrintState,
        },
    ];

    TestHarness::new()
        .with_config(manual_offset_config())
        .with_windows(5)
        .on_iteration(1, |world, _state| {
            assert_eq!(window_x(world, 0), CENTERED_X, "window 0 must be centered");

            // Push the strip a full window width further left than the
            // centering did, which drags window 0 off the left edge.
            let strip_entity = active_strip_entity(world);
            let displaced = {
                let position = world.get::<Position>(strip_entity).expect("strip position");
                Origin::new(position.0.x - TEST_WINDOW_WIDTH, position.0.y)
            };
            world.entity_mut(strip_entity).insert(Position(displaced));
        })
        .on_iteration(2, |_world, state| {
            state.focus_window(0);
        })
        .on_iteration(3, |world, _state| {
            assert!(
                window_x(world, 0) >= 0,
                "a window scrolled off the left edge must be brought back into view, got {}",
                window_x(world, 0)
            );
            assert!(
                !has_manual_offset(world),
                "a manual offset that hides its own window is stale"
            );
        })
        .run(commands);
}

/// Once the user drives the strip by hand, the earlier placement no longer
/// describes where they want it.
#[test]
fn test_center_dropped_on_user_swipe() {
    let commands = vec![
        Event::MenuOpened { window_id: 0 },
        // 1: center window 0.
        Event::Command {
            command: Command::Window(Operation::Center),
        },
        // 2: the user swipes the strip.
        Event::Swipe {
            delta: -0.2,
            fingers: 3,
            distance_cm: 0.0,
        },
    ];

    TestHarness::new()
        .with_config(manual_offset_config())
        .with_windows(5)
        .on_iteration(1, |world, _state| {
            assert!(has_manual_offset(world), "center must mark the strip");
        })
        .on_iteration(2, |world, _state| {
            assert!(
                !has_manual_offset(world),
                "a user swipe must invalidate the manual offset"
            );
        })
        .run(commands);
}

/// Invoking `Operation::CopyRule` copies a valid window rule snippet
/// for the focused window to the clipboard.
#[test]
fn test_copy_window_rule_command() {
    let commands = vec![
        // 0: boot with focus on window 0.
        Event::MenuOpened { window_id: 0 },
        // 1: copy window rule for the focused window.
        Event::Command {
            command: Command::Window(Operation::CopyRule),
        },
    ];

    TestHarness::new()
        .with_windows(1)
        .on_iteration(1, |_world, _state| {
            let copied = crate::pasteboard::get_test_clipboard()
                .expect("clipboard should have been populated");
            assert!(
                copied.contains("[windows.testapp]") || copied.contains("windows = {"),
                "copied snippet should contain window rule, got: {copied}"
            );
            assert!(
                copied.contains("bundle_id = \"test\""),
                "copied snippet should contain bundle id, got: {copied}"
            );
            assert!(
                copied.contains("title = \"^Window 0$\""),
                "copied snippet should contain exact anchored window title, got: {copied}"
            );
        })
        .run(commands);
}

/// Issuing a keyboard focus command to an off-edge window must compute the
/// strip target, project all window targets against that strip target, and
/// start the row on the very first `app.update()` frame (Frame 0), rather
/// than lagging by extra frames. Windows the engine has not yet seen take
/// their moves in time are paced: the window furthest behind in the
/// direction of motion moves on Frame 0, and each window ahead of it a
/// frame after the window behind it shows its move.
#[test]
fn test_focus_command_starts_animation_on_first_frame() {
    let config: Config = (
        MainOptions {
            animation_speed: Some(10.0),
            ..Default::default()
        },
        vec![],
    )
        .into();
    let mut harness = TestHarness::new().with_config(config).with_windows(3);
    harness.settle();

    let initial_strip_x = {
        let world = harness.world();
        world
            .query_filtered::<&Position, With<ActiveWorkspaceMarker>>()
            .single(world)
            .expect("active strip")
            .x
    };
    let initial_x = |harness: &mut TestHarness, id| {
        let world = harness.world();
        let entity = find_window_entity(id, world);
        world.get::<Position>(entity).expect("window pos").x
    };
    let initial_win0_x = initial_x(&mut harness, 0);
    let initial_win2_x = initial_x(&mut harness, 2);

    // Issue Focus(Last) to move focus from window 0 (at index 0) to window 2
    // (at index 2, x=800..1200, partially offscreen right), scrolling the strip on Frame 0.
    harness
        .app
        .world_mut()
        .write_message::<Event>(Event::Command {
            command: Command::Window(Operation::Focus(Direction::Last)),
        });

    // Run a single frame (Frame 0).
    harness.app.update();

    let world = harness.world();
    let (strip_pos, strip_reposition) = world
        .query_filtered::<(&Position, Option<&RepositionMarker>), With<ActiveWorkspaceMarker>>()
        .single(world)
        .expect("active strip");
    assert!(
        strip_reposition.is_some(),
        "active strip should have RepositionMarker on Frame 0"
    );
    assert_ne!(
        strip_pos.x, initial_strip_x,
        "active strip should already have advanced on Frame 0"
    );

    let win0_entity = find_window_entity(0, world);
    assert!(
        world.get::<RepositionMarker>(win0_entity).is_some(),
        "window 0 should have RepositionMarker on Frame 0"
    );
    let win2_entity = find_window_entity(2, world);
    let win2_pos = world.get::<Position>(win2_entity).expect("window 2 pos");
    assert_ne!(
        win2_pos.x, initial_win2_x,
        "window 2, furthest behind, should already have advanced on Frame 0"
    );

    harness.app.update();
    harness.app.update();
    let world = harness.world();
    let win0_pos = world.get::<Position>(win0_entity).expect("window 0 pos");
    assert_ne!(
        win0_pos.x, initial_win0_x,
        "window 0 should have advanced once windows 1 and 2 showed their moves"
    );
}

/// The (column, row) slot of each window in the active strip, by window id.
fn strip_slots(world: &mut World, count: WinID) -> Vec<(usize, usize)> {
    let entities = (0..count)
        .map(|id| find_window_entity(id, world))
        .collect::<Vec<_>>();
    let mut query = world.query_filtered::<&LayoutStrip, With<ActiveWorkspaceMarker>>();
    let strip = query.single(world).expect("an active strip");
    entities
        .into_iter()
        .map(|entity| {
            let column = strip.index_of(entity).expect("window in the strip");
            let row = strip.get(column).unwrap().position_of(entity).unwrap();
            (column, row)
        })
        .collect()
}

/// The stack commands move only the focused window, one column per press, and
/// pop it out on the requested side.
#[test]
fn test_stack_commands_move_only_the_focused_window() {
    let commands = vec![
        Event::MenuOpened { window_id: 0 },
        Event::Command {
            command: Command::Window(Operation::Focus(Direction::First)),
        },
        Event::Command {
            command: Command::Window(Operation::Stack(Side::East)),
        },
        Event::Command {
            command: Command::Window(Operation::Stack(Side::East)),
        },
        Event::Command {
            command: Command::Window(Operation::Stack(Side::East)),
        },
        Event::Command {
            command: Command::Window(Operation::Unstack(Side::West)),
        },
    ];

    TestHarness::new()
        .with_windows(3)
        .on_iteration(2, |world, _state| {
            assert_eq!(strip_slots(world, 3), [(0, 1), (0, 0), (1, 0)]);
        })
        .on_iteration(3, |world, _state| {
            assert_eq!(strip_slots(world, 3), [(1, 1), (0, 0), (1, 0)]);
        })
        .on_iteration(4, |world, _state| {
            assert_eq!(strip_slots(world, 3), [(1, 1), (0, 0), (1, 0)]);
        })
        .on_iteration(5, |world, _state| {
            assert_eq!(strip_slots(world, 3), [(1, 0), (0, 0), (2, 0)]);
        })
        .run(commands);
}

fn exit_frame_of(world: &mut World, id: WinID) -> IRect {
    world
        .query::<&Window>()
        .iter(world)
        .find(|window| window.id() == id)
        .expect("window exists")
        .frame()
}

/// Stop and Quit must leave a floating window exactly where the user put it,
/// while a tiled window opened during the session and parked off-screen comes
/// back only as far as the nearest display edge.
#[test]
fn exit_cleanup_brings_a_parked_window_to_the_edge_and_leaves_floating_windows_alone() {
    const FLOAT_PID: i32 = TEST_PROCESS_ID + 1;
    const TILED: WinID = 0;
    const FLOATING: WinID = 1;

    let mut params = WindowParams::new(".*", Some("float.app".to_string()));
    params.floating = Some(true);
    let config: Config = (MainOptions::default(), vec![params]).into();

    let mut harness =
        TestHarness::new()
            .with_config(config)
            .with_app(FLOAT_PID, "float.app", "FloatApp", |_| {});
    // Startup finishes before these windows open, so neither has a frame from
    // before management began.
    harness.advance(Duration::from_secs(1));
    let state = harness.mock_state.clone();
    let tiled = state.spawn_window(
        TEST_PROCESS_ID,
        TEST_WORKSPACE_ID,
        TILED,
        IRect::new(0, 0, TEST_WINDOW_WIDTH, 600),
    );
    let floating = state.spawn_window(
        FLOAT_PID,
        TEST_WORKSPACE_ID,
        FLOATING,
        IRect::new(37, 41, 37 + 300, 41 + 200),
    );
    harness
        .world()
        .trigger(SpawnWindowTrigger(vec![tiled, floating]));
    harness.advance(Duration::from_secs(1));

    let world = harness.world();
    let floating_entity = find_window_entity(FLOATING, world);
    assert!(
        matches!(
            world.entity(floating_entity).get::<Unmanaged>(),
            Some(Unmanaged::Floating)
        ),
        "the floating rule should apply"
    );

    // A scrolled strip parks tiled windows past the display edge.
    state.os_move_window(
        TILED,
        Origin::new(TEST_DISPLAY_WIDTH + 500, TEST_MENUBAR_HEIGHT),
    );
    let size = exit_frame_of(world, TILED).size();

    run_exit_cleanup(world);

    assert_eq!(
        exit_frame_of(world, FLOATING),
        IRect::new(37, 41, 337, 241),
        "exit cleanup must not move or resize a floating window"
    );
    assert_eq!(
        exit_frame_of(world, TILED),
        IRect::from_corners(
            Origin::new(TEST_DISPLAY_WIDTH - size.x, TEST_MENUBAR_HEIGHT),
            Origin::new(TEST_DISPLAY_WIDTH, TEST_MENUBAR_HEIGHT + size.y)
        ),
        "a parked window comes back only as far as the display edge"
    );
}

/// A window that was open before management began gets back the position and
/// size it had then, not a centered frame.
#[test]
fn exit_cleanup_restores_the_frame_a_window_had_before_management() {
    let before = [
        IRect::new(100, 120, 100 + 300, 120 + 400),
        IRect::new(500, 150, 500 + 350, 150 + 300),
    ];
    let mut harness = TestHarness::new()
        .with_window(0, move |window| window.frame = before[0])
        .with_window(1, move |window| window.frame = before[1]);
    harness.settle();

    let world = harness.world();
    assert_ne!(
        exit_frame_of(world, 0),
        before[0],
        "tiling has moved the window"
    );

    run_exit_cleanup(world);

    assert_eq!(exit_frame_of(world, 0), before[0]);
    assert_eq!(exit_frame_of(world, 1), before[1]);
}

/// When Accessibility permission was revoked before shutdown, exit cleanup
/// still clears dimming/overlays but skips AX placement writes that would fail
/// with `kAXErrorAPIDisabled`.
#[test]
fn exit_cleanup_skips_ax_placement_when_accessibility_is_revoked() {
    let before = IRect::new(100, 120, 100 + 300, 120 + 400);
    let mut harness = TestHarness::new().with_window(0, move |window| window.frame = before);
    harness.settle();

    let state = harness.mock_state.clone();
    let world = harness.world();
    let tiled_frame = exit_frame_of(world, 0);
    assert_ne!(tiled_frame, before, "tiling has moved the window");

    state.os_set_accessibility_trusted(false);
    run_exit_cleanup(world);

    assert_eq!(
        exit_frame_of(world, 0),
        tiled_frame,
        "exit cleanup must not attempt AX window moves after Accessibility revocation"
    );
}

/// A window opened during the session that is fully on screen stays exactly
/// where the strip left it.
#[test]
fn exit_cleanup_leaves_a_visible_window_opened_during_the_session() {
    let mut harness = TestHarness::new();
    harness.advance(Duration::from_secs(1));
    let state = harness.mock_state.clone();
    let window = state.spawn_window(
        TEST_PROCESS_ID,
        TEST_WORKSPACE_ID,
        0,
        IRect::new(0, 0, TEST_WINDOW_WIDTH, 600),
    );
    harness.world().trigger(SpawnWindowTrigger(vec![window]));
    harness.advance(Duration::from_secs(1));
    state.os_move_window(0, Origin::new(200, TEST_MENUBAR_HEIGHT));

    let world = harness.world();
    let left = exit_frame_of(world, 0);
    run_exit_cleanup(world);

    assert_eq!(exit_frame_of(world, 0), left);
    assert_eq!(left.min.x, 200);
}

/// A frame from before management that is no longer on any display, such as
/// one on a display that was since disconnected, is not restored.
#[test]
fn exit_cleanup_skips_a_frame_from_a_disconnected_display() {
    let mut harness = TestHarness::new().with_window(0, |window| {
        window.frame = IRect::new(3000, 100, 3000 + 300, 100 + 400);
    });
    harness.settle();
    let state = harness.mock_state.clone();
    state.os_move_window(0, Origin::new(-1000, TEST_MENUBAR_HEIGHT));

    let world = harness.world();
    run_exit_cleanup(world);

    let frame = exit_frame_of(world, 0);
    let display = IRect::new(0, 0, TEST_DISPLAY_WIDTH, TEST_DISPLAY_HEIGHT);
    assert_eq!(
        frame.min.x, 0,
        "it comes back to the nearest edge, got {frame:?}"
    );
    assert!(
        display.contains(frame.min) && display.contains(frame.max),
        "it ends fully on the display, got {frame:?}"
    );
}

/// Paneru adds its padding to a window only after it first sees it, so the
/// recorded frame is the bare macOS frame. Restoring it must put the macOS
/// window back there, not one padding further in.
#[test]
fn exit_cleanup_restores_the_macos_frame_under_padding() {
    let before = IRect::new(100, 120, 100 + 300, 120 + 400);
    let mut harness = TestHarness::new().with_window(0, move |window| window.frame = before);
    harness.settle();
    // The window rules apply their padding once the window is known.
    harness.mock_state.update_window(0, |window| {
        window.horizontal_padding = 4;
        window.vertical_padding = 4;
    });

    let world = harness.world();
    run_exit_cleanup(world);

    assert_eq!(
        exit_frame_of(world, 0),
        crate::ecs::systems::padded(before, (4, 4)),
        "the tracked frame includes the padding around the macOS frame"
    );
}

/// An app can refuse a height at the old position that it accepts at the
/// recorded one, so the size is set again after the move.
#[test]
fn exit_cleanup_sets_the_size_again_after_moving() {
    let before = IRect::new(100, 50, 100 + 300, 50 + 600);
    let mut harness = TestHarness::new().with_window(0, move |window| window.frame = before);
    harness.settle();
    let state = harness.mock_state.clone();
    state.update_window(0, |window| {
        window.resize_bottom_limit = Some(TEST_DISPLAY_HEIGHT);
    });
    state.os_move_window(0, Origin::new(100, 500));

    let world = harness.world();
    run_exit_cleanup(world);

    assert_eq!(exit_frame_of(world, 0), before);
}

/// An app that applies a size only after the call returns can drop the sizes
/// that arrive while it is still changing. Exit cleanup checks again and
/// places the window until it lands.
#[test]
fn exit_cleanup_places_again_a_window_that_drops_sizes() {
    let before = IRect::new(100, 50, 100 + 300, 50 + 600);
    let mut harness = TestHarness::new().with_window(0, move |window| window.frame = before);
    harness.settle();
    harness
        .mock_state
        .update_window(0, |window| window.dropped_resizes = 3);

    let world = harness.world();
    run_exit_cleanup(world);

    assert_eq!(exit_frame_of(world, 0), before);
}

/// Quitting while the strip is still animating must not let the animation
/// write over the frames exit cleanup restores in the same frame.
#[test]
fn exit_mid_animation_keeps_the_restored_frames() {
    use bevy::app::{AppExit, Last, PostUpdate};

    let before = [
        IRect::new(100, 120, 100 + 700, 120 + 400),
        IRect::new(200, 150, 200 + 700, 150 + 300),
    ];
    let config: Config = (
        MainOptions {
            animation_speed: Some(8.0),
            ..Default::default()
        },
        vec![],
    )
        .into();
    let mut harness = TestHarness::new()
        .with_config(config)
        .with_window(0, move |window| window.frame = before[0])
        .with_window(1, move |window| window.frame = before[1]);
    harness.settle();
    harness.advance(Duration::from_secs(3));
    harness
        .world()
        .write_message::<Event>(focus(Direction::East));
    harness.advance(Duration::from_millis(40));

    let world = harness.world();
    assert!(
        world
            .query_filtered::<(), With<RepositionMarker>>()
            .iter(world)
            .next()
            .is_some(),
        "the strip is still animating"
    );

    // The exit frame: its animation and frame writes run, then the runner
    // stops. The state-saving systems in Update are left out because they
    // write the real user state file.
    world.write_message(AppExit::Success);
    world.run_schedule(PostUpdate);
    world.run_schedule(Last);

    assert_eq!(exit_frame_of(world, 0), before[0]);
    assert_eq!(exit_frame_of(world, 1), before[1]);
}

/// A window whose frame cannot be read is checked once and then left, so an
/// app that has stopped answering cannot stall Stop or Quit.
#[test]
fn exit_cleanup_does_not_retry_an_unreadable_window() {
    let mut harness = TestHarness::new().with_window(0, |window| {
        window.frame = IRect::new(100, 50, 400, 650);
    });
    harness.settle();
    let state = harness.mock_state.clone();
    state.update_window(0, |window| window.frame_read_failures = u8::MAX);

    let world = harness.world();
    run_exit_cleanup(world);

    // Every failed read uses up one of the injected failures.
    let mut failures_left = 0;
    state.update_window(0, |window| failures_left = window.frame_read_failures);
    assert_eq!(u8::MAX - failures_left, 1, "read once, never again");
}

/// A frame read that finishes after the recheck deadline starts no new
/// placement, so a slow app holds up Stop or Quit by one call at most.
#[test]
fn exit_cleanup_places_nothing_after_the_recheck_deadline() {
    let mut harness = TestHarness::new().with_window(0, |window| {
        window.frame = IRect::new(100, 50, 400, 650);
    });
    harness.settle();
    let state = harness.mock_state.clone();
    let mut writes_before = 0;
    state.update_window(0, |window| {
        // Every size is dropped, so the window never lands, and the first
        // recheck read ends past the one-second deadline.
        window.dropped_resizes = u8::MAX;
        window.frame_read_delay = Duration::from_millis(1100);
        writes_before = window.position_writes;
    });

    let world = harness.world();
    run_exit_cleanup(world);

    let mut writes_after = 0;
    state.update_window(0, |window| writes_after = window.position_writes);
    assert_eq!(writes_after - writes_before, 1, "only the first placement");
}

/// A window that was open at launch but that a slow scan finds only after
/// startup still gets its frame back. A window that opens during startup is
/// not one of them.
#[test]
fn exit_cleanup_records_launch_windows_however_late_they_are_found() {
    let late = IRect::new(150, 60, 150 + 300, 60 + 400);
    let mut harness = TestHarness::new();
    let state = harness.mock_state.clone();
    let opened = state.spawn_window(
        TEST_PROCESS_ID,
        TEST_WORKSPACE_ID,
        1,
        IRect::new(0, 0, 300, 400),
    );
    harness.world().trigger(SpawnWindowTrigger(vec![opened]));
    harness.advance(Duration::from_secs(1));

    harness.existed_at_launch([0]);
    let found = state.spawn_window(TEST_PROCESS_ID, TEST_WORKSPACE_ID, 0, late);
    harness.world().trigger(SpawnWindowTrigger(vec![found]));
    harness.advance(Duration::from_secs(1));

    let world = harness.world();
    let opened_entity = find_window_entity(1, world);
    assert!(
        world
            .entity(opened_entity)
            .get::<PreLaunchFrame>()
            .is_none(),
        "a window that opened during startup has no frame from before"
    );
    assert_ne!(exit_frame_of(world, 0), late, "tiling has moved the window");

    run_exit_cleanup(world);

    assert_eq!(exit_frame_of(world, 0), late);
}

/// The display choice and the accessibility guarantee, driven at the pure
/// placement function.
#[test]
fn exit_frame_keeps_every_window_reachable_with_the_shortest_move() {
    use crate::ecs::systems::exit_frame;

    let upper = IRect::new(0, -1000, 1000, 0);
    let lower = IRect::new(0, 0, 1000, 800);
    let saved = IRect::new(100, -500, 400, 700);

    // On both displays, the recorded frame is restored as it was.
    let inside = IRect::new(100, -500, 400, -100);
    assert_eq!(
        exit_frame(lower, Some(inside), &[upper, lower]),
        Some(inside)
    );

    // The upper display is gone. The center of the recorded frame is on the
    // lower one, but its title bar is not, so it moves down onto it.
    assert_eq!(
        exit_frame(lower, Some(saved), &[lower]),
        Some(IRect::new(100, 0, 400, 720)),
        "a recorded frame keeps its size and moves fully onto the display"
    );

    // With no overlap anywhere, the nearest edge wins: straight down onto the
    // wide display, not across and down onto the small one beside it.
    let wide = IRect::new(0, 0, 4000, 2000);
    let small = IRect::new(4000, 0, 5000, 1000);
    let above = IRect::new(3800, -400, 4000, -200);
    assert_eq!(
        exit_frame(above, None, &[wide, small]),
        Some(IRect::new(3800, 0, 4000, 200))
    );

    assert_eq!(exit_frame(above, None, &[]), None);
}

fn focus(direction: Direction) -> Event {
    Event::Command {
        command: Command::Window(Operation::Focus(direction)),
    }
}

/// A numbered, first, or last jump into a stack focuses the window that last
/// had focus in that column, not the stack's top window.
#[test]
fn test_column_jumps_focus_the_stacks_last_focused_window() {
    let commands = vec![
        Event::MenuOpened { window_id: 0 },
        focus(Direction::First),
        // Column 0 becomes [1, 0], with window 0 focused at the bottom.
        Event::Command {
            command: Command::Window(Operation::Stack(Side::East)),
        },
        focus(Direction::Last),
        focus(Direction::First),
        focus(Direction::Last),
        focus(Direction::Nth(0)),
        // Window 1, at the top, now has focus last.
        focus(Direction::North),
        focus(Direction::Last),
        focus(Direction::Nth(0)),
    ];

    TestHarness::new()
        .with_windows(3)
        .on_iteration(2, |world, _state| {
            assert_eq!(strip_slots(world, 3), [(0, 1), (0, 0), (1, 0)]);
            assert_focused!(world, 0);
        })
        .on_iteration(3, |world, _state| assert_focused!(world, 2))
        .on_iteration(4, |world, _state| assert_focused!(world, 0))
        .on_iteration(5, |world, _state| assert_focused!(world, 2))
        .on_iteration(6, |world, _state| assert_focused!(world, 0))
        .on_iteration(7, |world, _state| assert_focused!(world, 1))
        .on_iteration(8, |world, _state| assert_focused!(world, 2))
        .on_iteration(9, |world, _state| assert_focused!(world, 1))
        .run(commands);
}

/// The same for a stack in the last column.
#[test]
fn test_last_column_jump_focuses_the_stacks_last_focused_window() {
    let commands = vec![
        Event::MenuOpened { window_id: 0 },
        focus(Direction::Last),
        // Column 1 becomes [1, 2], with window 2 focused at the bottom.
        Event::Command {
            command: Command::Window(Operation::Stack(Side::West)),
        },
        focus(Direction::First),
        focus(Direction::Last),
    ];

    TestHarness::new()
        .with_windows(3)
        .on_iteration(2, |world, _state| {
            assert_eq!(strip_slots(world, 3), [(0, 0), (1, 0), (1, 1)]);
            assert_focused!(world, 2);
        })
        .on_iteration(3, |world, _state| assert_focused!(world, 0))
        .on_iteration(4, |world, _state| assert_focused!(world, 2))
        .run(commands);
}

#[test]
fn previous_window_toggles_between_two_distinct_windows() {
    let previous = || Event::Command {
        command: Command::Window(Operation::FocusPrevious),
    };
    let by_id = |id| Event::Command {
        command: Command::Window(Operation::FocusId(id)),
    };
    TestHarness::new()
        .with_windows(3)
        .on_iteration(3, |world, _state| assert_focused!(world, 2))
        .on_iteration(4, |world, _state| assert_focused!(world, 1))
        .on_iteration(5, |world, _state| assert_focused!(world, 2))
        .on_iteration(6, |world, _state| assert_focused!(world, 2))
        .on_iteration(8, |world, _state| assert_focused!(world, 0))
        .run(vec![
            Event::MenuOpened { window_id: 0 },
            focus(Direction::First),
            by_id(1),
            by_id(2),
            previous(),
            previous(),
            by_id(999),
            Event::WindowMinimized { window_id: 1 },
            previous(),
        ]);
}

fn focus_step(operation: Operation) -> Event {
    Event::Command {
        command: Command::Window(operation),
    }
}

#[test]
fn focus_back_and_forward_walk_the_visit_history() {
    let by_id = |id| focus_step(Operation::FocusId(id));
    TestHarness::new()
        .with_windows(3)
        .on_iteration(3, |world, _state| assert_focused!(world, 2))
        .on_iteration(4, |world, _state| assert_focused!(world, 1))
        .on_iteration(5, |world, _state| assert_focused!(world, 0))
        .on_iteration(6, |world, _state| assert_focused!(world, 0))
        .on_iteration(7, |world, _state| assert_focused!(world, 1))
        .on_iteration(8, |world, _state| assert_focused!(world, 2))
        .on_iteration(9, |world, _state| assert_focused!(world, 2))
        // Choosing another window after stepping back drops the old Forward.
        .on_iteration(12, |world, _state| assert_focused!(world, 0))
        .on_iteration(13, |world, _state| assert_focused!(world, 0))
        .on_iteration(14, |world, _state| assert_focused!(world, 1))
        // The two-window toggle still works alongside the visit history.
        .on_iteration(15, |world, _state| assert_focused!(world, 0))
        .on_iteration(16, |world, _state| assert_focused!(world, 1))
        .run(vec![
            Event::MenuOpened { window_id: 0 },
            by_id(0),
            by_id(1),
            by_id(2),
            focus_step(Operation::FocusBack),
            focus_step(Operation::FocusBack),
            focus_step(Operation::FocusBack),
            focus_step(Operation::FocusForward),
            focus_step(Operation::FocusForward),
            focus_step(Operation::FocusForward),
            focus_step(Operation::FocusBack),
            by_id(0),
            focus_step(Operation::FocusForward),
            focus_step(Operation::FocusForward),
            focus_step(Operation::FocusBack),
            focus_step(Operation::FocusPrevious),
            focus_step(Operation::FocusPrevious),
        ]);
}

#[test]
fn focus_back_skips_closed_and_minimized_windows() {
    let by_id = |id| focus_step(Operation::FocusId(id));
    let mut harness = TestHarness::new().with_windows(4);
    harness.run(vec![
        Event::MenuOpened { window_id: 0 },
        by_id(0),
        by_id(1),
        by_id(2),
        by_id(3),
        Event::WindowMinimized { window_id: 2 },
    ]);
    harness.mock_state.os_vanish_window(1);
    harness.run(vec![Event::WindowDestroyed {
        window_id: 1,
        source: crate::events::DestroySource::Accessibility { element: None },
    }]);
    harness.advance(Duration::from_secs(1));
    assert_focused!(harness.world(), 3);

    harness.run(vec![focus_step(Operation::FocusBack)]);
    assert_focused!(harness.world(), 0);
    harness.run(vec![focus_step(Operation::FocusForward)]);
    assert_focused!(harness.world(), 3);
}

#[test]
fn focus_back_skips_hidden_apps_floating_window() {
    const FLOAT_PID: i32 = TEST_PROCESS_ID + 1;
    let by_id = |id| focus_step(Operation::FocusId(id));

    let mut params = WindowParams::new(".*", Some("float.app".to_string()));
    params.floating = Some(true);
    let config: Config = (MainOptions::default(), vec![params]).into();

    let mut harness = TestHarness::new()
        .with_config(config)
        .with_windows(2)
        .with_app(FLOAT_PID, "float.app", "FloatApp", |_| {});
    harness.advance(Duration::from_secs(1));
    let state = harness.mock_state.clone();
    let floating = state.spawn_window(
        FLOAT_PID,
        TEST_WORKSPACE_ID,
        2,
        IRect::new(40, 40, 340, 240),
    );
    harness.world().trigger(SpawnWindowTrigger(vec![floating]));
    harness.advance(Duration::from_secs(1));

    harness
        .on_iteration(2, |world, _state| assert_focused!(world, 2))
        .on_iteration(3, |world, state| {
            assert_focused!(world, 1);
            state.update_app(FLOAT_PID, |app| app.is_hidden = true);
        })
        .on_iteration(5, |world, _state| assert_focused!(world, 0))
        .run(vec![
            Event::MenuOpened { window_id: 0 },
            by_id(0),
            by_id(2),
            by_id(1),
            Event::ApplicationHidden { pid: FLOAT_PID },
            focus_step(Operation::FocusBack),
        ]);
}

#[test]
fn focus_back_in_same_frame_as_focus_change_does_not_swallow_later_click() {
    let by_id = |id| focus_step(Operation::FocusId(id));
    let mut harness = TestHarness::new().with_windows(4);
    harness.run(vec![
        Event::MenuOpened { window_id: 0 },
        by_id(0),
        by_id(1),
        by_id(2),
    ]);
    assert_focused!(harness.world(), 2);

    let entity_2 = find_window_entity(2, harness.world());
    let entity_3 = find_window_entity(3, harness.world());

    // Deliver WindowFocused(3) followed by FocusBack in one frame while window 2
    // is frontmost and focused. FocusBack keeps focus on window 2, so
    // UpdateSet::Focus drops the stale WindowFocused(3) notification.
    harness
        .world()
        .write_message(Event::WindowFocused { window_id: 3 });
    harness
        .world()
        .write_message(focus_step(Operation::FocusBack));
    harness.app.update();
    harness.advance(Duration::from_millis(200));
    assert_focused!(harness.world(), 2);

    // Later genuine click on window 3 must record window 3 in VisitHistory so
    // the next FocusBack returns to window 2.
    harness.mock_state.focus_window(3);
    harness.advance(Duration::from_millis(200));
    assert_focused!(harness.world(), 3);
    {
        let world = harness.world();
        let mut history = world.resource_mut::<crate::ecs::focus::FocusHistory>();
        let (visits, cursor) = history.visits_mut().entries();
        assert_eq!(visits.get(cursor).copied(), Some(entity_3));
        assert!(visits[..cursor].contains(&entity_2));
    }

    harness.run(vec![focus_step(Operation::FocusBack)]);
    assert_focused!(harness.world(), 2);

    // Multi-frame FocusBack and FocusForward continue stepping across visits.
    harness.run(vec![focus_step(Operation::FocusBack)]);
    assert_focused!(harness.world(), 1);
    harness.run(vec![focus_step(Operation::FocusForward)]);
    assert_focused!(harness.world(), 2);
    harness.run(vec![focus_step(Operation::FocusForward)]);
    assert_focused!(harness.world(), 3);
}

/// #600 (Sol R1 S2): If `WindowFocused(D)` starts an async `WindowFocusQuestion`
/// in the `FocusBack` frame and answers `D` on a later frame after bookkeeping
/// clears `batch_suppressed`, the carried `suppress_visit` prevents `D` from
/// overwriting the Back step, while a later genuine click on `D` still records.
#[test]
fn deferred_focus_question_from_back_frame_does_not_overwrite_back_or_swallow_fresh_click() {
    let by_id = |id| focus_step(Operation::FocusId(id));
    let harness = TestHarness::new();
    harness.mock_state.queue_writes(TEST_PROCESS_ID);
    let mut harness = harness.with_windows(4);
    harness.run(vec![
        Event::MenuOpened { window_id: 0 },
        by_id(0),
        by_id(1),
        by_id(2),
    ]);
    assert!(harness.mock_state.flush_writes(Duration::from_secs(2)));
    assert_focused!(harness.world(), 2);

    let entity_1 = find_window_entity(1, harness.world());
    let entity_2 = find_window_entity(2, harness.world());
    let entity_3 = find_window_entity(3, harness.world());

    // Simulate Frame N: duplicate WindowFocused(3) notifications and FocusBack
    // arrive in one batch while window 2 is currently focused and the app is
    // held so the second notification supersedes the first deferred
    // `WindowFocusQuestion` and still inherits `batch_suppressed` for `entity_3`.
    harness.mock_state.lag_like_macos(TEST_PROCESS_ID);
    harness.mock_state.focus_window_unreported(3);
    harness.mock_state.hold_writes(TEST_PROCESS_ID);
    harness.mock_state.hold_reads_with_writes(TEST_PROCESS_ID);
    harness
        .world()
        .write_message(Event::WindowFocused { window_id: 3 });
    harness
        .world()
        .write_message(Event::WindowFocused { window_id: 3 });
    harness
        .world()
        .write_message(focus_step(Operation::FocusBack));
    harness.app.update();
    assert_focused!(harness.world(), 2);

    // Bookkeeping at end of Frame N clears `batch_suppressed`; replacement question stays pending.
    let q_count = harness
        .world()
        .query::<&crate::ecs::WindowFocusQuestion>()
        .iter(harness.world())
        .count();
    assert_eq!(q_count, 1, "deferred WindowFocusQuestion must stay pending");
    assert!(
        !harness
            .world()
            .resource_mut::<crate::ecs::focus::FocusHistory>()
            .visits_mut()
            .is_batch_suppressed(entity_3),
        "PostUpdateSet::Bookkeeping must have cleared batch_suppressed"
    );

    // Frame N+1: app answers window 3 to the deferred question before any newer
    // notification arrives. Focus applies to window 3, while carried suppression
    // keeps VisitHistory's cursor on entity_2.
    harness.mock_state.release_writes(TEST_PROCESS_ID);
    assert!(harness.mock_state.flush_writes(Duration::from_secs(2)));
    harness.app.update();

    assert_eq!(
        harness
            .world()
            .query::<&crate::ecs::WindowFocusQuestion>()
            .iter(harness.world())
            .count(),
        0,
        "deferred WindowFocusQuestion must complete once writes release"
    );
    assert_focused!(harness.world(), 3);
    {
        let world = harness.world();
        let mut history = world.resource_mut::<crate::ecs::focus::FocusHistory>();
        let (visits, cursor) = history.visits_mut().entries();
        assert_eq!(
            visits.get(cursor).copied(),
            Some(entity_2),
            "deferred WindowFocusQuestion answer must not undo FocusBack in VisitHistory"
        );
    }

    // Subsequent genuine click path: focus window 1 then click window 3 again.
    harness.run(vec![by_id(1)]);
    assert!(harness.mock_state.flush_writes(Duration::from_secs(2)));
    assert_focused!(harness.world(), 1);
    harness.mock_state.focus_window(3);
    // An app that answers late is asked twice: its answer to the front switch
    // reports the focus again, which replaces the first question.
    for _ in 0..2 {
        harness.advance(Duration::from_millis(200));
        assert!(harness.mock_state.flush_writes(Duration::from_secs(2)));
    }
    harness.advance(Duration::from_millis(100));
    assert_focused!(harness.world(), 3);

    {
        let world = harness.world();
        let mut history = world.resource_mut::<crate::ecs::focus::FocusHistory>();
        let (visits, cursor) = history.visits_mut().entries();
        assert_eq!(
            visits.get(cursor).copied(),
            Some(entity_3),
            "later genuine click on window 3 must record normally"
        );
        assert!(visits[..cursor].contains(&entity_1));
    }
}

#[test]
fn focus_by_id_selects_the_requested_stack_member() {
    TestHarness::new()
        .with_windows(3)
        .on_iteration(2, |world, _state| {
            assert_eq!(strip_slots(world, 3), [(0, 0), (0, 1), (1, 0)]);
            assert_focused!(world, 1);
        })
        .on_iteration(3, |world, _state| assert_focused!(world, 2))
        .on_iteration(4, |world, _state| assert_focused!(world, 1))
        .run(vec![
            Event::MenuOpened { window_id: 0 },
            focus(Direction::Nth(1)),
            Event::Command {
                command: Command::Window(Operation::Stack(Side::West)),
            },
            focus(Direction::Last),
            Event::Command {
                command: Command::Window(Operation::FocusId(1)),
            },
        ]);
}

#[test]
fn previous_window_skips_hidden_apps_floating_window() {
    const FLOAT_PID: i32 = TEST_PROCESS_ID + 1;
    let previous = || Event::Command {
        command: Command::Window(Operation::FocusPrevious),
    };
    let by_id = |id| Event::Command {
        command: Command::Window(Operation::FocusId(id)),
    };

    let mut params = WindowParams::new(".*", Some("float.app".to_string()));
    params.floating = Some(true);
    let config: Config = (MainOptions::default(), vec![params]).into();

    let mut harness = TestHarness::new()
        .with_config(config)
        .with_windows(2)
        .with_app(FLOAT_PID, "float.app", "FloatApp", |_| {});
    harness.advance(Duration::from_secs(1));
    let state = harness.mock_state.clone();
    let floating = state.spawn_window(
        FLOAT_PID,
        TEST_WORKSPACE_ID,
        2,
        IRect::new(40, 40, 340, 240),
    );
    harness.world().trigger(SpawnWindowTrigger(vec![floating]));
    harness.advance(Duration::from_secs(1));

    harness
        .on_iteration(2, |world, _state| assert_focused!(world, 2))
        .on_iteration(3, |world, state| {
            assert_focused!(world, 1);
            state.update_app(FLOAT_PID, |app| app.is_hidden = true);
        })
        .on_iteration(5, |world, _state| assert_focused!(world, 0))
        .run(vec![
            Event::MenuOpened { window_id: 0 },
            by_id(0),
            by_id(2),
            by_id(1),
            Event::ApplicationHidden { pid: FLOAT_PID },
            previous(),
        ]);
}

/// A wakeup must update the clock in the same frame: alternating long and
/// short pump intervals must not feed the preceding interval to animation.
#[test]
fn test_clock_samples_the_current_event_pump_interval() {
    use bevy::app::First;
    use bevy::ecs::schedule::IntoScheduleConfigs;
    use bevy::ecs::system::{Local, ResMut};
    use bevy::time::{Real, Time, TimeUpdateStrategy};

    let mut harness = TestHarness::new().with_windows(1);
    harness.run(vec![Event::MenuOpened { window_id: 0 }]);
    let start = harness
        .world()
        .resource::<Time<Real>>()
        .last_update()
        .expect("clock initialized by warm-up");
    // Simulate the time observed when a blocking pump returns. Updating the
    // manual clock strategy in the pump phase avoids wall-clock sleeps.
    let intervals = [Duration::from_millis(200), Duration::from_millis(4)];
    harness.app.add_systems(
        First,
        (move |mut strategy: ResMut<TimeUpdateStrategy>, mut step: Local<usize>| {
            let elapsed: Duration = intervals[..=*step].iter().sum();
            *strategy = TimeUpdateStrategy::ManualInstant(start + elapsed);
            *step += 1;
        })
        .in_set(crate::ecs::FirstSet::Pump)
        .after(crate::ecs::systems::pump_events),
    );
    for interval in intervals {
        harness.app.update();
        let world = harness.world();
        assert_eq!(world.resource::<Time<Real>>().delta(), interval);
        assert_eq!(world.resource::<Time>().delta(), interval);
    }
}

#[test]
fn swipe_ignores_stale_entity_at_strip_end() {
    let config: Config = (
        MainOptions {
            swipe_gesture_fingers: Some(3),
            continuous_swipe: Some(true),
            auto_center: Some(crate::config::AutoCenter::Off),
            ..Default::default()
        },
        vec![],
    )
        .into();
    let mut harness = TestHarness::new().with_config(config).with_windows(3);
    harness.advance(Duration::from_millis(40));

    let stale = harness.world().spawn_empty().id();
    harness.world().entity_mut(stale).despawn();
    let initial_x = {
        let world = harness.world();
        let (mut strip, position) = world
            .query_filtered::<(&mut LayoutStrip, &Position), With<ActiveWorkspaceMarker>>()
            .single_mut(world)
            .expect("active strip");
        let x = position.0.x;
        strip.append(stale);
        x
    };

    let world = harness.world();
    world.write_message::<Event>(Event::TouchpadDown);
    world.write_message::<Event>(Event::Swipe {
        delta: 0.04,
        fingers: 3,
        distance_cm: 0.0,
    });
    harness.advance(Duration::from_millis(20));

    let world = harness.world();
    let position = world
        .query_filtered::<&Position, With<ActiveWorkspaceMarker>>()
        .single(world)
        .expect("active strip");
    assert!(
        position.0.x < initial_x,
        "a stale entity at the strip end must not block horizontal scrolling (initial={initial_x}, after={})",
        position.0.x
    );
}

#[test]
fn window_removal_clears_entity_from_every_strip() {
    let mut harness = TestHarness::new().with_windows(2);
    harness.advance(Duration::from_millis(40));

    let win1 = find_window_entity(1, harness.world());
    let extra_strip = {
        let world = harness.world();
        let mut strip = LayoutStrip::new(TEST_WORKSPACE_ID, 1);
        strip.append(win1);
        world.spawn(strip).id()
    };

    harness.world().entity_mut(win1).despawn();

    let world = harness.world();
    assert!(
        !world
            .get::<LayoutStrip>(extra_strip)
            .unwrap()
            .contains(win1),
        "despawning a window must remove it from every strip, not only the first match"
    );
    for strip in world.query::<&LayoutStrip>().iter(world) {
        assert!(
            !strip.contains(win1),
            "no strip may retain a despawned entity"
        );
    }
}

/// A background window rule (`dont_focus = true`, `index = 0`) that inserts to
/// the left of the focused window must keep the focused window at its exact
/// screen x — both on an unscrolled strip and on a scrolled strip — by shifting
/// the strip origin by the inserted column's width.
#[test]
fn test_left_edge_insertion_keeps_focused_window_x_unscrolled_and_scrolled() {
    for (auto_center, focused_id, expect_scrolled) in [(true, 1, false), (false, 2, true)] {
        let config = Config::try_from(
            format!(
                r#"
[options]
auto_center = {auto_center}

[bindings]

[windows.leftedge]
title = ".*"
subrole = "AXLeftEdge"
index = 0
dont_focus = true
"#
            )
            .as_str(),
        )
        .expect("config should parse");

        let commands = vec![
            Event::MenuOpened { window_id: 0 },
            Event::WindowFocused {
                window_id: focused_id,
            },
        ];

        let mut harness = TestHarness::new().with_config(config).with_windows(3);
        harness = harness
            .on_iteration(0, move |_world, state| {
                state.set_focused_window(focused_id);
            })
            .on_iteration(1, move |world, _state| {
                assert_focused!(world, focused_id);
            });
        harness.run(commands);
        harness.advance(Duration::from_millis(500));

        let (focused_x, initial_strip_origin) = {
            let world = harness.world();
            let entity = find_window_entity(focused_id, world);
            let focused_x = world.get::<Position>(entity).expect("a position").x;
            let strip_entity = active_strip_entity(world);
            let strip_origin = world
                .get::<Position>(strip_entity)
                .expect("strip position")
                .x;
            (focused_x, strip_origin)
        };
        if expect_scrolled {
            assert_ne!(
                initial_strip_origin, 0,
                "scrolled case needs a non-zero initial strip origin"
            );
        }

        harness = harness.with_window(9, |window| {
            window.subrole = "AXLeftEdge".to_string();
        });
        harness.advance(Duration::from_millis(500));

        let world = harness.world();
        assert_focused!(world, focused_id);
        let focused = find_window_entity(focused_id, world);
        assert_eq!(
            world.get::<Position>(focused).map(|position| position.x),
            Some(focused_x),
            "left-edge insertion must not move the focused window (scrolled={expect_scrolled})"
        );
        let new_entity = find_window_entity(9, world);
        let strip_entity = active_strip_entity(world);
        let strip = world
            .get::<LayoutStrip>(strip_entity)
            .expect("the active strip");
        assert_eq!(strip.len(), 4);
        assert_eq!(strip.index_of(new_entity).ok(), Some(0));
        assert_eq!(
            world
                .get::<Position>(strip_entity)
                .expect("strip position")
                .x,
            initial_strip_origin - TEST_WINDOW_WIDTH,
            "strip origin must shift left by the inserted column width"
        );
    }
}

/// Spawning both a left-of-focus background window and a right-of-focus
/// background window in the same tick must still keep the focused window's
/// screen x intact.
#[test]
fn test_same_tick_left_and_right_insertions_keep_focused_window_x() {
    let config = Config::try_from(
        r#"
[options]
auto_center = false

[bindings]

[windows.leftedge]
title = ".*"
subrole = "AXLeftEdge"
index = 0
dont_focus = true

[windows.rightside]
title = ".*"
subrole = "AXRightSide"
dont_focus = true
"#,
    )
    .expect("config should parse");

    let commands = vec![
        Event::MenuOpened { window_id: 0 },
        Event::WindowFocused { window_id: 1 },
    ];

    let mut harness = TestHarness::new().with_config(config).with_windows(3);
    harness = harness
        .on_iteration(0, |_world, state| state.set_focused_window(1))
        .on_iteration(1, |world, _state| {
            assert_focused!(world, 1);
        });
    harness.run(commands);
    harness.advance(Duration::from_millis(500));

    let focused_x = {
        let world = harness.world();
        let entity = find_window_entity(1, world);
        world.get::<Position>(entity).expect("a position").x
    };

    // Spawn left-edge and right-of-focus windows before advancing a single tick.
    harness = harness
        .with_window(9, |window| {
            window.subrole = "AXLeftEdge".to_string();
        })
        .with_window(10, |window| {
            window.subrole = "AXRightSide".to_string();
        });
    harness.advance(Duration::from_millis(500));

    let world = harness.world();
    assert_focused!(world, 1);
    let focused = find_window_entity(1, world);
    assert_eq!(
        world.get::<Position>(focused).map(|position| position.x),
        Some(focused_x),
        "a right-of-focus insertion in the same tick must not cancel the left-edge shift"
    );
}

/// A left-edge background insertion arriving while the strip is mid-animation
/// must shift the strip's in-flight `RepositionMarker` target too, so the
/// focused window still lands at its intended screen x once the slide finishes.
#[test]
fn test_left_edge_insertion_during_strip_animation_preserves_target_x() {
    let config = Config::try_from(
        r#"
[options]
auto_center = false
animation_speed = 8.0

[bindings]

[windows.leftedge]
title = ".*"
subrole = "AXLeftEdge"
index = 0
dont_focus = true
"#,
    )
    .expect("config should parse");

    let mut harness = TestHarness::new().with_config(config).with_windows(4);
    harness.run(vec![Event::MenuOpened { window_id: 0 }]);
    harness.advance(Duration::from_millis(500));

    harness.mock_state.set_focused_window(3);
    harness
        .world()
        .write_message(Event::WindowFocused { window_id: 3 });
    harness.advance(Duration::from_millis(32));

    // Strip should still be animating toward window 3.
    let expected_focused_x = {
        let world = harness.world();
        assert_focused!(world, 3);
        let strip_entity = active_strip_entity(world);
        let target_x = world
            .get::<crate::ecs::RepositionMarker>(strip_entity)
            .expect("strip must be mid-animation")
            .0
            .x;
        let focused = find_window_entity(3, world);
        let layout_x = world
            .get::<crate::ecs::LayoutPosition>(focused)
            .expect("layout position")
            .0
            .x;
        layout_x + target_x
    };

    harness = harness.with_window(9, |window| {
        window.subrole = "AXLeftEdge".to_string();
    });
    harness.advance(Duration::from_secs(2));

    let world = harness.world();
    assert_focused!(world, 3);
    let focused = find_window_entity(3, world);
    assert_eq!(
        world.get::<Position>(focused).map(|position| position.x),
        Some(expected_focused_x),
        "mid-animation left-edge insertion must preserve the focused window's landing x"
    );
}

/// A left-edge background insertion during an active swipe or settle must
/// rebase `Scrolling`'s coordinates alongside the strip so the next scroll
/// frame does not jump the focused window by the inserted width.
#[test]
fn test_left_edge_insertion_during_scrolling_rebases_scroll_state() {
    let config = Config::try_from(
        r#"
[options]
auto_center = false
animation_speed = 8.0

[bindings]

[windows.leftedge]
title = ".*"
subrole = "AXLeftEdge"
index = 0
dont_focus = true
"#,
    )
    .expect("config should parse");

    let mut harness = TestHarness::new().with_config(config).with_windows(4);
    harness.run(vec![Event::MenuOpened { window_id: 0 }]);
    harness.advance(Duration::from_millis(500));

    harness.mock_state.set_focused_window(2);
    harness
        .world()
        .write_message(Event::WindowFocused { window_id: 2 });
    harness.advance(Duration::from_millis(500));

    let (strip_entity, before_x) = {
        let world = harness.world();
        let strip_entity = active_strip_entity(world);
        let strip_x = world.get::<Position>(strip_entity).unwrap().x;
        (strip_entity, strip_x)
    };
    let last_event = harness.world().resource::<Time>().elapsed();
    harness
        .world()
        .entity_mut(strip_entity)
        .insert(crate::ecs::Scrolling {
            velocity: 0.0,
            position: f64::from(before_x),
            is_user_swiping: true,
            last_event,
            moved_at: last_event,
            input: crate::ecs::ScrollInput::Gesture,
            anchor: f64::from(before_x),
            settle: Some(f64::from(before_x - 100)),
            ease: Some(crate::ecs::SettleEase {
                from: f64::from(before_x),
                start: 0.0,
                elapsed: 0.05,
                animation_speed: 8.0,
                flick: None,
            }),
            detent: None,
            origin: f64::from(before_x),
            landing_focus: None,
            focus_at_start: None,
            start: None,
            fingers_down: true,
            lifted_at: None,
            caught: None,
            slope: 1.0,
            excess: None,
        });

    harness = harness.with_window(9, |window| {
        window.subrole = "AXLeftEdge".to_string();
    });
    harness.advance(Duration::from_millis(16));

    let world = harness.world();
    let inserted = find_window_entity(9, world);
    let inserted_width = f64::from(world.get::<crate::ecs::Bounds>(inserted).unwrap().0.x);
    let scrolling = world
        .get::<crate::ecs::Scrolling>(strip_entity)
        .expect("strip still scrolling");
    assert_eq!(scrolling.position, f64::from(before_x) - inserted_width);
    assert_eq!(scrolling.anchor, f64::from(before_x) - inserted_width);
    assert_eq!(scrolling.origin, f64::from(before_x) - inserted_width);
    assert_eq!(
        scrolling.settle,
        Some(f64::from(before_x - 100) - inserted_width)
    );
    assert_eq!(
        scrolling.ease.map(|ease| ease.from),
        Some(f64::from(before_x) - inserted_width)
    );
}

/// Inserting immediately before focused column C during a settle whose
/// `landing_focus` is column B (before the insertion) shifts C's slot but not
/// B's, so the settle target stays at B's slot and the ease retargets from the
/// compensated current position.
#[test]
fn test_insertion_before_focus_during_settle_to_earlier_column_keeps_destination_target() {
    let config = Config::try_from(
        r#"
[options]
auto_center = false
animation_speed = 8.0

[bindings]

[windows.beforec]
title = ".*"
subrole = "AXBeforeC"
index = 2
dont_focus = true
"#,
    )
    .expect("config should parse");

    let mut harness = TestHarness::new().with_config(config).with_windows(3);
    harness.run(vec![Event::MenuOpened { window_id: 0 }]);
    harness.advance(Duration::from_millis(500));

    harness.mock_state.set_focused_window(2);
    harness
        .world()
        .write_message(Event::WindowFocused { window_id: 2 });
    harness.advance(Duration::from_millis(500));

    let (strip_entity, before_x, col_b) = {
        let world = harness.world();
        let strip_entity = active_strip_entity(world);
        let strip_x = world.get::<Position>(strip_entity).unwrap().x;
        let col_b = find_window_entity(1, world);
        (strip_entity, strip_x, col_b)
    };
    let last_event = harness.world().resource::<Time>().elapsed();
    let target_b = -200.0;
    harness
        .world()
        .entity_mut(strip_entity)
        .insert(crate::ecs::Scrolling {
            velocity: 0.0,
            position: f64::from(before_x),
            is_user_swiping: false,
            last_event,
            moved_at: last_event,
            input: crate::ecs::ScrollInput::Gesture,
            anchor: f64::from(before_x),
            settle: Some(target_b),
            ease: Some(crate::ecs::SettleEase {
                from: f64::from(before_x),
                start: 0.0,
                elapsed: 0.05,
                animation_speed: 8.0,
                flick: None,
            }),
            detent: None,
            origin: f64::from(before_x),
            landing_focus: Some(col_b),
            focus_at_start: None,
            start: None,
            fingers_down: false,
            lifted_at: None,
            caught: None,
            slope: 1.0,
            excess: None,
        });

    harness = harness.with_window(9, |window| {
        window.subrole = "AXBeforeC".to_string();
    });
    harness.advance(Duration::from_millis(16));

    let world = harness.world();
    let inserted = find_window_entity(9, world);
    let inserted_width = f64::from(world.get::<crate::ecs::Bounds>(inserted).unwrap().0.x);
    let scrolling = world
        .get::<crate::ecs::Scrolling>(strip_entity)
        .expect("strip still settling toward B");
    assert_eq!(
        scrolling.settle,
        Some(target_b),
        "B's slot did not move when inserting at index 2, so the settle target must stay at B"
    );
    let ease = scrolling.ease.expect("ease must retarget toward B");
    assert!(
        ease.from <= f64::from(before_x) - inserted_width + 1.0,
        "retargeted ease must start from the compensated strip position (got {}, before_x {}, width {})",
        ease.from,
        before_x,
        inserted_width
    );

    harness.advance(Duration::from_secs(2));
    let world = harness.world();
    assert_eq!(
        world
            .get::<Position>(strip_entity)
            .map(|position| position.x),
        Some(-200),
        "strip must still land at column B's target offset"
    );
    assert_focused!(world, 1);
}

/// A background application opening a window with `index = 0` and no
/// `dont_focus` rule has its focus notification rejected, so the focused
/// window keeps focus and must stay at the same screen x.
#[test]
fn test_left_edge_insertion_from_background_app_without_dont_focus_keeps_focused_window_stationary()
{
    let config = Config::try_from(
        r#"
[options]
auto_center = false

[bindings]

[windows.leftedge]
title = ".*"
subrole = "AXLeftEdge"
index = 0
"#,
    )
    .expect("config should parse");

    let mut harness = TestHarness::new().with_config(config).with_windows(3);
    harness.run(vec![Event::MenuOpened { window_id: 0 }]);
    harness.advance(Duration::from_millis(500));

    harness.mock_state.set_focused_window(2);
    harness
        .world()
        .write_message(Event::WindowFocused { window_id: 2 });
    harness.advance(Duration::from_millis(500));

    let focused_x = {
        let world = harness.world();
        assert_focused!(world, 2);
        let focused = find_window_entity(2, world);
        world.get::<Position>(focused).unwrap().x
    };

    let bg_pid = TEST_PROCESS_ID + 1;
    harness
        .mock_state
        .spawn_app(bg_pid, "com.test.background", "Background");
    harness
        .mock_state
        .update_app(bg_pid, |app| app.is_frontmost = false);
    let bg_app = harness.mock_state.create_application(bg_pid);
    harness.world().spawn(bg_app);
    let window = harness.mock_state.spawn_window(
        bg_pid,
        TEST_WORKSPACE_ID,
        9,
        IRect::new(0, TEST_MENUBAR_HEIGHT, 400, TEST_DISPLAY_HEIGHT),
    );
    harness
        .mock_state
        .update_window(9, |window| window.subrole = "AXLeftEdge".to_string());
    harness
        .world()
        .trigger(crate::ecs::SpawnWindowTrigger(vec![window]));
    harness.advance(Duration::from_millis(500));

    let world = harness.world();
    assert_focused!(world, 2);
    let focused = find_window_entity(2, world);
    assert_eq!(
        world.get::<Position>(focused).map(|position| position.x),
        Some(focused_x),
        "a background app's left-edge window must not shift the focused window"
    );
}

/// Closing a column between the settle destination (column 1) and the focused
/// column (column 4) during an active window-landing settle leaves column 1's
/// slot unchanged, so `scrolling.settle` must stay at column 1's target rather
/// than shifting rightward by the closed column's width.
#[test]
fn test_removal_before_focus_during_settle_to_earlier_column_keeps_destination_target() {
    let config: Config = (
        MainOptions {
            auto_center: Some(crate::config::AutoCenter::Off),
            animation_speed: Some(8.0),
            ..Default::default()
        },
        vec![],
    )
        .into();

    let mut harness = TestHarness::new().with_config(config).with_windows(5);
    harness.run(vec![Event::MenuOpened { window_id: 0 }]);
    harness.advance(Duration::from_millis(500));

    harness.mock_state.set_focused_window(4);
    harness
        .world()
        .write_message(Event::WindowFocused { window_id: 4 });
    harness.advance(Duration::from_millis(500));

    let (strip_entity, before_x, col_1, col_2_width) = {
        let world = harness.world();
        let strip_entity = active_strip_entity(world);
        let strip_x = world.get::<Position>(strip_entity).unwrap().x;
        let col_1 = find_window_entity(1, world);
        let col_2 = find_window_entity(2, world);
        let col_2_width = world.get::<crate::ecs::Bounds>(col_2).unwrap().0.x;
        (strip_entity, strip_x, col_1, col_2_width)
    };
    let last_event = harness.world().resource::<Time>().elapsed();
    let target_1 = -400.0;
    harness
        .world()
        .entity_mut(strip_entity)
        .insert(crate::ecs::Scrolling {
            velocity: 0.0,
            position: f64::from(before_x),
            is_user_swiping: false,
            last_event,
            moved_at: last_event,
            input: crate::ecs::ScrollInput::Gesture,
            anchor: f64::from(before_x),
            settle: Some(target_1),
            ease: Some(crate::ecs::SettleEase {
                from: f64::from(before_x),
                start: 0.0,
                elapsed: 0.05,
                animation_speed: 8.0,
                flick: None,
            }),
            detent: None,
            origin: f64::from(before_x),
            landing_focus: Some(col_1),
            focus_at_start: None,
            start: None,
            fingers_down: false,
            lifted_at: None,
            caught: None,
            slope: 1.0,
            excess: None,
        });

    harness.world().write_message(Event::WindowDestroyed {
        window_id: 2,
        source: crate::events::DestroySource::Accessibility { element: None },
    });
    harness.advance(Duration::from_millis(16));

    let world = harness.world();
    let scrolling = world
        .get::<crate::ecs::Scrolling>(strip_entity)
        .expect("strip still settling toward column 1");
    assert_eq!(
        scrolling.settle,
        Some(target_1),
        "column 1's slot did not move when closing column 2, so the settle target must stay at {target_1}"
    );
    let min_from = f64::from((before_x + col_2_width).min(0));
    let ease = scrolling.ease.expect("ease must retarget toward column 1");
    assert!(
        ease.from >= min_from - 1.0,
        "retargeted ease must start from the compensated strip position (got {}, before_x {}, width {})",
        ease.from,
        before_x,
        col_2_width
    );

    harness.advance(Duration::from_secs(2));
    let world = harness.world();
    assert_eq!(
        world
            .get::<Position>(strip_entity)
            .map(|position| position.x),
        Some(-400),
        "strip must still land at column 1's target offset"
    );
    assert_focused!(world, 1);
}

/// A parked strip carrying `PreviousStripPosition` is ineligible for
/// `reshuffle_layout_strip` and `ensure_visible_in_strip` so background
/// activity cannot pull it into the viewport; once `PreviousStripPosition` is
/// removed, normal focus scrolling resumes.
#[test]
fn test_parked_strip_with_previous_position_skips_reshuffle_until_unparked() {
    let config: Config = (
        MainOptions {
            auto_center: Some(crate::config::AutoCenter::Off),
            ..Default::default()
        },
        vec![],
    )
        .into();

    let mut harness = TestHarness::new().with_config(config).with_windows(3);
    harness.run(vec![Event::MenuOpened { window_id: 0 }]);
    harness.advance(Duration::from_millis(500));

    // Focus window 2 so the strip is scrolled to -176, then park the strip
    // with `PreviousStripPosition` at a parked corner origin.
    harness.mock_state.set_focused_window(2);
    harness
        .world()
        .write_message(Event::WindowFocused { window_id: 2 });
    harness.advance(Duration::from_millis(500));

    let parked_origin = Origin::new(1019, 760);
    let (strip_entity, win_0) = {
        let world = harness.world();
        let strip_entity = active_strip_entity(world);
        let win_0 = find_window_entity(0, world);
        (strip_entity, win_0)
    };
    {
        let mut strip = harness.world().entity_mut(strip_entity);
        strip.get_mut::<Position>().unwrap().0 = parked_origin;
        strip.insert(crate::ecs::workspace::PreviousStripPosition {
            origin: Origin::new(-176, TEST_MENUBAR_HEIGHT),
            focus: None,
        });
    }

    // Trigger both reshuffle and ensure_visible for off-screen window 0 while
    // `PreviousStripPosition` is present: the parked strip must not move.
    harness.world().entity_mut(win_0).insert((
        crate::ecs::ReshuffleAroundMarker,
        crate::ecs::EnsureVisibleMarker { snap: false },
    ));
    harness.advance(Duration::from_millis(200));
    assert_eq!(
        harness
            .world()
            .get::<Position>(strip_entity)
            .map(|position| position.0),
        Some(parked_origin),
        "a strip carrying PreviousStripPosition must stay parked during reshuffle/ensure_visible"
    );

    // Unpark the strip (as `show_active_workspace` does) and focus window 0:
    // normal reshuffling must now scroll the strip back to 0.
    {
        let mut strip = harness.world().entity_mut(strip_entity);
        strip.remove::<crate::ecs::workspace::PreviousStripPosition>();
        strip.get_mut::<Position>().unwrap().0 = Origin::new(-176, TEST_MENUBAR_HEIGHT);
    }
    harness.mock_state.set_focused_window(0);
    harness
        .world()
        .write_message(Event::WindowFocused { window_id: 0 });
    harness.advance(Duration::from_millis(500));
    assert_eq!(
        harness
            .world()
            .get::<Position>(strip_entity)
            .map(|position| position.x),
        Some(0),
        "once PreviousStripPosition is cleared, focusing window 0 must scroll the strip back to 0"
    );
}

#[test]
fn focus_id_unminimizes_restores_and_focuses_tiled_window() {
    let mut harness = TestHarness::new().with_windows(3);
    harness.settle();
    harness.run(vec![
        focus_step(Operation::FocusId(1)),
        focus_step(Operation::FocusId(0)),
        focus_step(Operation::FocusId(2)),
    ]);
    assert_focused!(harness.world(), 2);

    // Minimize window 0; FocusPrevious must skip it.
    harness.mock_state.os_minimize_window(0, true);
    harness.settle();
    harness.run(vec![focus_step(Operation::FocusPrevious)]);
    assert_focused!(harness.world(), 1);

    // Explicit FocusId(0) unminimizes window 0, returns it to column 0, and focuses it.
    harness.run(vec![focus_step(Operation::FocusId(0))]);
    harness.settle();
    assert_focused!(harness.world(), 0);
    let strip_entity = active_strip_entity(harness.world());
    let strip_ids: Vec<i32> = harness
        .world()
        .get::<LayoutStrip>(strip_entity)
        .unwrap()
        .all_windows()
        .into_iter()
        .map(|entity| harness.world().get::<Window>(entity).unwrap().id())
        .collect();
    assert_eq!(
        strip_ids,
        vec![0, 1, 2],
        "unminimized tiled window should return to its original strip column"
    );
}

#[test]
fn focus_id_unminimizes_and_focuses_floating_window() {
    let mut harness = TestHarness::new().with_windows(2);
    harness.settle();
    harness.run(vec![
        focus_step(Operation::FocusId(1)),
        Event::Command {
            command: Command::Window(Operation::Manage),
        },
    ]);
    harness.mock_state.os_minimize_window(1, true);
    harness.settle();
    assert_focused!(harness.world(), 0);

    harness.run(vec![focus_step(Operation::FocusId(1))]);
    harness.settle();
    assert_focused!(harness.world(), 1);
    let win1 = find_window_entity(1, harness.world());
    assert!(
        matches!(
            harness.world().get::<Unmanaged>(win1),
            Some(Unmanaged::Floating)
        ),
        "minimized floating window should remain floating when focused by id"
    );
}

#[test]
fn focus_id_on_minimized_window_is_superseded_by_later_focus_command() {
    let mut harness = TestHarness::new().with_windows(3);
    harness.settle();
    harness.run(vec![focus_step(Operation::FocusId(1))]);
    assert_focused!(harness.world(), 1);

    // Put window 0 into Unmanaged::Minimized and set FocusOnDeminimize directly,
    // then issue a newer FocusId(2) before WindowDeminimized arrives.
    harness.mock_state.os_minimize_window(0, true);
    harness.settle();
    let win0 = find_window_entity(0, harness.world());
    harness.world().entity_mut(win0).insert((
        crate::ecs::FocusOnDeminimize,
        crate::ecs::Timeout::for_component::<crate::ecs::FocusOnDeminimize>(Duration::from_secs(2)),
    ));

    harness.run(vec![focus_step(Operation::FocusId(2))]);
    assert_focused!(harness.world(), 2);
    assert!(
        harness
            .world()
            .get::<crate::ecs::FocusOnDeminimize>(win0)
            .is_none(),
        "a newer focus command must clear any pending FocusOnDeminimize intent"
    );

    // Late WindowDeminimized restores window 0 to the strip without stealing focus.
    harness.mock_state.os_minimize_window(0, false);
    harness.settle();
    assert_focused!(harness.world(), 2);
}

/// `FocusId` on a minimized window waits for `WindowDeminimized` before it
/// tiles and focuses the window, even when the app fails the `AXMinimized`
/// read. Restoring on that read put the window back in its strip while it was
/// still in the Dock.
#[test]
fn focus_id_waits_for_deminimize_when_minimized_read_fails() {
    let mut harness = TestHarness::new().with_windows(3);
    harness.settle();
    harness.run(vec![focus_step(Operation::FocusId(1))]);
    harness.mock_state.os_minimize_window(0, true);
    harness.settle();

    harness
        .mock_state
        .update_window(0, |window| window.minimized_read_failures = u8::MAX);
    harness.mock_state.hold_deminimize(0);
    // A focus check left on the window would own its one `Timeout`.
    let win0 = find_window_entity(0, harness.world());
    harness.world().entity_mut(win0).insert((
        crate::ecs::VerifyFocus::default(),
        crate::ecs::Timeout::for_component::<crate::ecs::VerifyFocus>(Duration::from_secs(2)),
    ));
    harness.run(vec![focus_step(Operation::FocusId(0))]);
    harness
        .mock_state
        .update_window(0, |window| window.minimized_read_failures = 0);
    harness.settle();

    assert!(
        matches!(
            harness.world().get::<Unmanaged>(win0),
            Some(Unmanaged::Minimized)
        ),
        "the window stays minimized until macOS restores it"
    );
    let strip_entity = active_strip_entity(harness.world());
    assert!(
        !harness
            .world()
            .get::<LayoutStrip>(strip_entity)
            .unwrap()
            .contains(win0),
        "a window still in the Dock must not take a column"
    );
    assert!(
        harness
            .world()
            .get::<crate::ecs::FocusOnDeminimize>(win0)
            .is_some()
            && harness.world().get::<crate::ecs::Timeout>(win0).is_some()
            && harness
                .world()
                .get::<crate::ecs::VerifyFocus>(win0)
                .is_none(),
        "the bounded focus intent waits for the deminimize"
    );
    assert_focused!(harness.world(), 1);

    harness.mock_state.os_minimize_window(0, false);
    harness.settle();
    assert_focused!(harness.world(), 0);
}

/// Centering while the active strip is mid-vertical-slide must preserve the
/// strip's target `y` from `RepositionMarker` instead of freezing it at its
/// intermediate `Position.0.y`.
#[test]
fn test_center_mid_switch_keeps_strip_height() {
    let config: Config = (
        MainOptions {
            animation_speed: Some(4.0),
            ..Default::default()
        },
        vec![],
    )
        .into();

    let mut h = TestHarness::new().with_config(config).with_windows(3);
    h.settle();

    let (strip_entity, strip_x, strip_top) = {
        let world = h.app.world_mut();
        let mut q = world.query_filtered::<(Entity, &Position), With<ActiveWorkspaceMarker>>();
        let (entity, pos) = q.single(world).expect("active strip");
        (entity, pos.0.x, pos.0.y)
    };
    let top = {
        let world = h.app.world_mut();
        let mut q = world.query::<&Window>();
        q.iter(world)
            .find(|w| w.id() == 0)
            .expect("window 0")
            .frame()
            .min
            .y
    };

    // Displace the active strip and its windows downward with RepositionMarkers
    // targeting `strip_top` / `top` so the strip is mid-vertical-slide when
    // `Center` runs.
    {
        let world = h.app.world_mut();
        let win_entities: Vec<(Entity, Origin)> = world
            .query::<(Entity, &Position, &Window)>()
            .iter(world)
            .map(|(entity, pos, _)| (entity, pos.0))
            .collect();
        world.entity_mut(strip_entity).insert((
            Position(Origin::new(strip_x, strip_top + 180)),
            RepositionMarker(Origin::new(strip_x, strip_top)),
        ));
        for (entity, pos) in win_entities {
            world.entity_mut(entity).insert((
                Position(Origin::new(pos.x, top + 180)),
                RepositionMarker(Origin::new(pos.x, top)),
            ));
        }
    }
    h.advance(Duration::from_millis(40));

    let heights = |h: &mut TestHarness| -> Vec<(WinID, i32)> {
        let world = h.app.world_mut();
        let mut q = world.query::<&Window>();
        q.iter(world).map(|w| (w.id(), w.frame().min.y)).collect()
    };
    for (id, y) in heights(&mut h) {
        assert!(
            y > top,
            "test setup: window {id} must still be mid-slide before Center (y={y}, top={top})"
        );
    }

    h.app.world_mut().write_message::<Event>(Event::Command {
        command: Command::Window(Operation::Center),
    });
    h.advance(Duration::from_secs(2));

    for (id, y) in heights(&mut h) {
        assert_eq!(
            y, top,
            "window {id} must return to y={top} after Center, not stay stranded at {y}"
        );
    }

    let focused_frame = {
        let world = h.app.world_mut();
        let mut q = world.query_filtered::<&Window, With<FocusedMarker>>();
        q.single(world)
            .expect("focused window should exist after centering")
            .frame()
    };
    let expected_x = TEST_DISPLAY_WIDTH / 2 - focused_frame.width() / 2;
    assert_eq!(
        focused_frame.min.x, expected_x,
        "focused window must end horizontally centered (got x={}, expected {expected_x})",
        focused_frame.min.x
    );
}

/// `window snap` must only move the strip sideways. If a stacked window is
/// vertically displaced (e.g. nudged by macOS/the app), clamping its shorter
/// frame into the viewport keeps that displaced y and drags the whole strip
/// down unless `snap_strip_position` preserves the strip's target y.
#[test]
fn test_snap_keeps_strip_height_for_shorter_window() {
    let config = Config::try_from(
        "[options]\nauto_center = false\nanimation_speed = 10000.0\n\n[swipe]\ncontinuous = true\n\n[swipe.gesture]\nfingers_count = 3\ntarget = \"focused\"\n",
    )
    .expect("config parses");

    let mut h = TestHarness::new().with_config(config).with_windows(4);
    let settle = |h: &mut TestHarness, frames: usize| {
        for _ in 0..frames {
            h.app.update();
            for e in h.mock_state.drain_events() {
                h.app.world_mut().write_message::<Event>(e);
            }
        }
    };
    let send_op = |h: &mut TestHarness, op: Operation| {
        h.app.world_mut().write_message::<Event>(Event::Command {
            command: Command::Window(op),
        });
    };
    let window_frame = |h: &mut TestHarness, id: WinID| {
        let world = h.app.world_mut();
        let mut q = world.query::<&Window>();
        q.iter(world)
            .find(|w| w.id() == id)
            .expect("window should exist")
            .frame()
    };

    settle(&mut h, 8);
    let strip_top = {
        let world = h.app.world_mut();
        let mut q = world.query_filtered::<&Position, With<ActiveWorkspaceMarker>>();
        q.single(world).expect("active strip").0.y
    };
    let top = window_frame(&mut h, 0).min.y;

    // Stack windows 0 and 1, then focus the top window (id 0).
    send_op(&mut h, Operation::Focus(Direction::East));
    settle(&mut h, 8);
    send_op(&mut h, Operation::Stack(Side::West));
    settle(&mut h, 8);
    send_op(&mut h, Operation::Focus(Direction::North));
    settle(&mut h, 8);

    // Shift the active strip left so the stacked column overhangs the left edge
    // while window 0 remains focused.
    {
        let world = h.app.world_mut();
        let mut q = world.query_filtered::<&mut Position, With<ActiveWorkspaceMarker>>();
        q.single_mut(world).expect("active strip").0.x = -120;
    }
    settle(&mut h, 4);
    assert_focused!(h.world(), 0);

    let clipped = window_frame(&mut h, 0);
    assert!(
        clipped.min.x < 0,
        "test setup: window 0 must overhang the left edge before Snap (x={})",
        clipped.min.x
    );

    // Simulate a shorter stacked window displaced downward (e.g. nudged by
    // macOS/the app) right before `Operation::Snap` runs.
    let win0 = find_window_entity(0, h.world());
    h.mock_state
        .os_move_window(0, Origin::new(clipped.min.x, top + 100));
    h.world()
        .entity_mut(win0)
        .insert(Position(Origin::new(clipped.min.x, top + 100)));
    assert_eq!(
        h.world().get::<Position>(win0).expect("win0 pos").0.y,
        top + 100,
        "test setup: window 0 must be vertically displaced before Snap"
    );

    // Snap must pull the strip back horizontally without lowering its y.
    send_op(&mut h, Operation::Snap);
    settle(&mut h, 10);

    let strip_y = {
        let world = h.app.world_mut();
        let mut q = world.query_filtered::<&Position, With<ActiveWorkspaceMarker>>();
        q.single(world).expect("active strip").0.y
    };
    assert_eq!(
        strip_y, strip_top,
        "strip must keep y={strip_top} after Snap, not drop to {strip_y}"
    );
    assert_eq!(
        window_frame(&mut h, 0).min.x,
        0,
        "snapped window 0 must align with the left viewport edge"
    );
    assert_eq!(
        window_frame(&mut h, 2).min.y,
        top,
        "sibling column must remain aligned at top={top}"
    );
}

fn assert_window_moved_dedup_per_frame() {
    use std::task::Poll;

    use bevy::ecs::system::RunSystemOnce as _;

    use crate::manager::{Margins, MockWindowApi, Window};

    // Case 1: burst of `WindowMoved` events for a floating window calls
    // `poll_frame()` once and updates its ECS `Position`.
    let mut harness = TestHarness::new().with_windows(1);
    harness.run(vec![Event::MenuOpened { window_id: 0 }]);
    harness.advance(Duration::from_millis(200));

    let entity = find_window_entity(0, harness.world());
    harness
        .world()
        .entity_mut(entity)
        .insert(crate::ecs::Unmanaged::Floating);
    harness.advance(Duration::from_millis(200));

    let world = harness.world();
    assert!(
        world.get::<RepositionMarker>(entity).is_none(),
        "test setup: window 0 must have finished initial positioning"
    );
    let moved_frame = IRect::new(123, 456, 123 + TEST_WINDOW_WIDTH, 456 + TEST_WINDOW_HEIGHT);

    let mut mock_win = MockWindowApi::new();
    mock_win.expect_id().return_const(0);
    mock_win.expect_write_pending().return_const(false);
    mock_win.expect_margins().return_const(Margins::default());
    mock_win
        .expect_poll_frame()
        .times(1)
        .returning(move |_| Poll::Ready(Ok(moved_frame)));
    world
        .entity_mut(entity)
        .insert(Window::new(Box::new(mock_win)));

    for _ in 0..4 {
        world.write_message(Event::WindowMoved { window_id: 0 });
    }
    world
        .run_system_once(crate::ecs::systems::window_frame_update)
        .expect("running window_frame_update");

    assert_eq!(
        world.get::<Position>(entity).expect("window position").0,
        moved_frame.min
    );
}

fn assert_window_resized_dedup_per_frame() {
    use std::task::Poll;

    use bevy::ecs::system::RunSystemOnce as _;

    use crate::ecs::Bounds;
    use crate::manager::{Margins, MockWindowApi, Window};

    // Case 2: burst of `WindowResized` events on the bottom window of a stack
    // calls `poll_frame()` once and shrinks the window above by `diff` once.
    let mut harness = TestHarness::new().with_windows(2);
    harness.run(vec![
        Event::MenuOpened { window_id: 0 },
        Event::Command {
            command: Command::Window(Operation::Focus(Direction::East)),
        },
        Event::Command {
            command: Command::Window(Operation::Stack(Side::West)),
        },
    ]);
    harness.advance(Duration::from_millis(500));

    let world = harness.world();
    let top_entity = find_window_entity(0, world);
    let bottom_entity = find_window_entity(1, world);
    assert!(
        world
            .query::<&LayoutStrip>()
            .iter(world)
            .any(|strip| strip.above(bottom_entity) == Some(top_entity)),
        "test setup: window 1 must be stacked below window 0"
    );
    let top_height_before = world.get::<Bounds>(top_entity).expect("top bounds").0.y;
    let bottom_pos = world.get::<Position>(bottom_entity).expect("bottom pos").0;
    let bottom_bounds = world.get::<Bounds>(bottom_entity).expect("bottom bounds").0;

    // Simulate the user grabbing the bottom window's top edge and dragging
    // it up by 20 px.
    harness.world().write_message(Event::MouseDown {
        point: CGPoint {
            x: f64::from(bottom_pos.x + bottom_bounds.x / 2),
            y: f64::from(bottom_pos.y),
        },
        modifiers: Modifiers::empty(),
        button: crate::events::MouseButton::Left,
        window_id: Some(1),
        clicks: 1,
        hold: None,
    });
    harness.app.update();

    let world = harness.world();
    let diff = 20;
    let resized_frame = IRect::from_corners(
        Origin::new(bottom_pos.x, bottom_pos.y - diff),
        Origin::new(
            bottom_pos.x + bottom_bounds.x,
            bottom_pos.y + bottom_bounds.y,
        ),
    );

    let mut mock_win = MockWindowApi::new();
    mock_win.expect_id().return_const(1);
    mock_win.expect_write_pending().return_const(false);
    mock_win.expect_margins().return_const(Margins::default());
    mock_win
        .expect_poll_frame()
        .times(1)
        .returning(move |_| Poll::Ready(Ok(resized_frame)));
    world
        .entity_mut(bottom_entity)
        .insert(Window::new(Box::new(mock_win)));

    for _ in 0..4 {
        world.write_message(Event::WindowResized { window_id: 1 });
    }
    world
        .run_system_once(crate::ecs::systems::window_frame_update)
        .expect("running window_frame_update");

    assert_eq!(
        world.get::<Bounds>(bottom_entity).expect("bottom bounds").0,
        resized_frame.size()
    );
    assert_eq!(
        world.get::<Bounds>(top_entity).expect("top bounds").0.y,
        top_height_before - diff,
        "duplicate WindowResized events in one tick must adjust the above window only once"
    );
}

/// Duplicate `WindowMoved` and `WindowResized` events for the same window in
/// one tick must deduplicate so `poll_frame()` runs at most once per window
/// per frame and top-edge stacked resize adjustments are not applied twice.
#[test]
fn test_window_moved_and_resized_dedup_per_frame() {
    assert_window_moved_dedup_per_frame();
    assert_window_resized_dedup_per_frame();
}

/// `front_switched_trigger` and `window_focused_trigger` must share a single
/// focused-window AX read within the same frame, and a same-frame burst of
/// `WindowFocused` events for the same app must deduplicate via `frame_app_focus`.
#[test]
fn test_window_focused_eliminates_duplicate_focused_window_id_reads() {
    use crate::platform::ProcessSerialNumber;

    // Case 1: `ApplicationFrontSwitched` + same-frame `WindowFocused` performs
    // a single focused-window AX read across both systems.
    {
        let mut harness = TestHarness::new().with_windows(2);
        harness.run(vec![Event::MenuOpened { window_id: 0 }]);
        harness.advance(Duration::from_millis(200));

        let psn = ProcessSerialNumber {
            high: 0,
            low: TEST_PROCESS_ID.cast_unsigned(),
        };
        harness.mock_state.focus_window_unreported(1);
        let reads_before = harness.mock_state.focused_window_id_reads(TEST_PROCESS_ID);

        let world = harness.world();
        world.write_message(Event::ApplicationFrontSwitched { psn });
        world.write_message(Event::WindowFocused { window_id: 1 });
        harness.app.update();

        assert_focused!(harness.world(), 1);
        assert_eq!(
            harness.mock_state.focused_window_id_reads(TEST_PROCESS_ID) - reads_before,
            1,
            "same-frame ApplicationFrontSwitched + WindowFocused must issue only one AX focused-window read"
        );
    }

    // Case 2: Multiple same-frame `WindowFocused` events for windows of the
    // same app deduplicate their focused-window ID query via `frame_app_focus`.
    {
        let mut harness = TestHarness::new().with_windows(2);
        harness.run(vec![Event::MenuOpened { window_id: 0 }]);
        harness.advance(Duration::from_millis(200));

        harness.mock_state.focus_window_unreported(1);
        let reads_before = harness.mock_state.focused_window_id_reads(TEST_PROCESS_ID);

        let world = harness.world();
        world.write_message(Event::WindowFocused { window_id: 0 });
        world.write_message(Event::WindowFocused { window_id: 1 });
        harness.app.update();

        assert_focused!(harness.world(), 1);
        assert_eq!(
            harness.mock_state.focused_window_id_reads(TEST_PROCESS_ID) - reads_before,
            1,
            "multiple same-frame WindowFocused events for the same app must issue only one AX focused-window read"
        );
    }
}

/// AX move echoes can wake the event loop much faster than the display period.
/// Rounded per-frame feedback used to leave reposition markers stuck forever.
#[test]
fn test_focus_animation_finishes_with_one_millisecond_event_intervals() {
    let config: Config = (
        MainOptions {
            animation_speed: Some(16.0),
            ..Default::default()
        },
        vec![],
    )
        .into();
    let mut harness = TestHarness::new().with_config(config).with_windows(3);
    harness.run(vec![Event::MenuOpened { window_id: 0 }]);
    harness
        .app
        .insert_resource(bevy::time::TimeUpdateStrategy::ManualDuration(
            std::time::Duration::from_millis(1),
        ));
    harness.app.world_mut().write_message(Event::Command {
        command: Command::Window(Operation::Focus(Direction::Last)),
    });
    harness.app.update();
    assert!(
        harness
            .world()
            .query::<&RepositionMarker>()
            .iter(harness.world())
            .next()
            .is_some()
    );
    for _ in 0..1000 {
        harness.app.update();
    }
    let world = harness.world();
    assert_eq!(world.query::<&RepositionMarker>().iter(world).count(), 0);
    assert_focused!(world, 2);
}

#[test]
fn reshuffle_enforces_edge_invariant_with_stale_entity_at_strip_end() {
    use crate::ecs::{Bounds, LayoutPosition, ReshuffleAroundMarker};

    let config: Config = (
        MainOptions {
            continuous_swipe: Some(false),
            auto_center: Some(crate::config::AutoCenter::Off),
            ..Default::default()
        },
        vec![],
    )
        .into();
    let mut harness = TestHarness::new().with_config(config).with_windows(3);
    harness.advance(Duration::from_millis(40));

    let middle = find_window_entity(1, harness.world());
    let last_live = find_window_entity(2, harness.world());
    let total_live_width = {
        let world = harness.world();
        let x = world
            .get::<LayoutPosition>(last_live)
            .expect("last live layout position")
            .0
            .x;
        let width = world
            .get::<Bounds>(last_live)
            .expect("last live bounds")
            .0
            .x;
        x + width
    };
    let expected_min_x = TEST_DISPLAY_WIDTH - total_live_width;

    // Append a stale trailing entity and pull the strip further left than the
    // right-edge invariant allows, leaving an empty gap on the right.
    let stale = harness.world().spawn_empty().id();
    harness.world().entity_mut(stale).despawn();
    {
        let world = harness.world();
        let (strip_entity, mut strip, mut position) = world
            .query_filtered::<(Entity, &mut LayoutStrip, &mut Position), With<ActiveWorkspaceMarker>>()
            .single_mut(world)
            .expect("active strip");
        strip.append(stale);
        position.0.x = expected_min_x - 120;
        world.entity_mut(strip_entity).remove::<RepositionMarker>();
        // Middle window is already fully on screen at this offset, so only the
        // right-edge invariant pulls the strip back to `expected_min_x`.
        world.entity_mut(middle).insert(ReshuffleAroundMarker);
    }

    harness.advance(Duration::from_millis(200));

    let world = harness.world();
    let strip_x = world
        .query_filtered::<&Position, With<ActiveWorkspaceMarker>>()
        .single(world)
        .expect("active strip")
        .0
        .x;
    assert_eq!(
        strip_x, expected_min_x,
        "reshuffle must enforce the right-edge invariant past a trailing stale entry"
    );
}

/// Exit cleanup must leave a floating window where the user put it, while a
/// tiled window parked off-screen still comes back onto a display.
#[test]
fn test_exit_cleanup_leaves_floating_windows_in_place() {
    use bevy::app::AppExit;
    use bevy::ecs::system::RunSystemOnce as _;

    const TILED: WinID = 0;
    const FLOATING: WinID = 1;

    let mut params = crate::config::WindowParams::new("Floating", None);
    params.floating = Some(true);
    let config: Config = (MainOptions::default(), vec![params]).into();

    let floating_frame = IRect::new(37, 41, 337, 241);
    let mut harness = TestHarness::new()
        .with_config(config)
        .with_windows(1)
        .with_workspace_window(FLOATING, TEST_WORKSPACE_ID, move |w| {
            w.title = "Floating".to_string();
            w.frame = floating_frame;
        });
    harness.advance(Duration::from_secs(1));

    // Park the tiled window off-screen past the right edge of the display.
    let parked = IRect::new(
        TEST_DISPLAY_WIDTH + 200,
        TEST_MENUBAR_HEIGHT,
        TEST_DISPLAY_WIDTH + 200 + TEST_WINDOW_WIDTH,
        TEST_MENUBAR_HEIGHT + TEST_WINDOW_HEIGHT,
    );
    harness.mock_state.update_window(TILED, |w| {
        w.frame = parked;
    });
    let tiled_entity = find_window_entity(TILED, harness.world());
    let floating_entity = find_window_entity(FLOATING, harness.world());
    assert!(matches!(
        harness
            .world()
            .get::<crate::ecs::Unmanaged>(floating_entity),
        Some(crate::ecs::Unmanaged::Floating)
    ));
    harness
        .world()
        .entity_mut(tiled_entity)
        .remove::<crate::ecs::PreLaunchFrame>();
    harness
        .world()
        .get_mut::<Window>(tiled_entity)
        .expect("tiled window")
        .update_frame()
        .expect("frame read");

    let world = harness.world();
    world.write_message(AppExit::Success);
    world
        .run_system_once(crate::ecs::systems::cleanup_on_exit)
        .expect("running cleanup_on_exit");

    let frame_of = |world: &mut World, id: WinID| {
        let mut query = world.query::<&Window>();
        query
            .iter(world)
            .find(|window| window.id() == id)
            .expect("window exists")
            .frame()
    };

    assert_eq!(
        frame_of(world, FLOATING),
        floating_frame,
        "exit cleanup must not move or resize a floating window"
    );

    let display = IRect::new(0, 0, TEST_DISPLAY_WIDTH, TEST_DISPLAY_HEIGHT);
    let tiled_frame = frame_of(world, TILED);
    assert!(
        display.contains(tiled_frame.min) && display.contains(tiled_frame.max),
        "exit cleanup must bring a tiled window fully onto a display, got {tiled_frame:?}"
    );
}

/// Exit cleanup must leave a minimized window's frame alone, so it comes back
/// where it was when the user restores it.
#[test]
fn test_exit_cleanup_leaves_minimized_windows_in_place() {
    use bevy::app::AppExit;
    use bevy::ecs::system::RunSystemOnce as _;

    const MINIMIZED: WinID = 1;

    let mut harness = TestHarness::new().with_windows(2);
    harness.advance(Duration::from_secs(1));
    let state = harness.mock_state.clone();
    state.os_minimize_window(MINIMIZED, true);
    harness.advance(Duration::from_secs(1));

    let world = harness.world();
    let entity = find_window_entity(MINIMIZED, world);
    assert!(
        matches!(
            world.entity(entity).get::<crate::ecs::Unmanaged>(),
            Some(crate::ecs::Unmanaged::Minimized)
        ),
        "the window should be minimized"
    );
    let before = world
        .entity(entity)
        .get::<Window>()
        .expect("window")
        .frame();

    world.write_message(AppExit::Success);
    world
        .run_system_once(crate::ecs::systems::cleanup_on_exit)
        .expect("running cleanup_on_exit");

    let after = world
        .entity(entity)
        .get::<Window>()
        .expect("window")
        .frame();
    assert_eq!(
        after, before,
        "exit cleanup must not move or resize a minimized window"
    );
}

/// Hiding an app marks its tiled windows `Unmanaged::Hidden` while leaving
/// their tiled frames, some parked past the display edge. Exit cleanup must
/// still restore them onto the display so unhiding the app after exit does not
/// leave them stranded as slivers.
#[test]
fn test_exit_cleanup_restores_hidden_app_windows() {
    use bevy::app::AppExit;
    use bevy::ecs::system::RunSystemOnce as _;

    const WINDOWS: i32 = 5;

    let commands = vec![
        Event::Command {
            command: Command::PrintState,
        },
        Event::ApplicationHidden {
            pid: TEST_PROCESS_ID,
        },
    ];

    TestHarness::new()
        .with_windows(WINDOWS)
        .on_iteration(1, |world, _state| {
            let mut query = world.query::<(&Window, Option<&crate::ecs::Unmanaged>)>();
            let off_screen = query
                .iter(world)
                .inspect(|(window, unmanaged)| {
                    assert!(
                        matches!(unmanaged, Some(crate::ecs::Unmanaged::Hidden)),
                        "window {} should be hidden with its app",
                        window.id()
                    );
                })
                .filter(|(window, _)| window.frame().max.x > TEST_DISPLAY_WIDTH)
                .count();
            assert!(
                off_screen > 0,
                "some windows should reach past the display edge"
            );

            world.write_message(AppExit::Success);
            world
                .run_system_once(crate::ecs::systems::cleanup_on_exit)
                .expect("running cleanup_on_exit");

            let display = IRect::new(0, 0, TEST_DISPLAY_WIDTH, TEST_DISPLAY_HEIGHT);
            let mut query = world.query::<&Window>();
            let mut count = 0;
            for window in query.iter(world) {
                count += 1;
                let frame = window.frame();
                assert!(
                    display.contains(frame.min) && display.contains(frame.max),
                    "exit cleanup must bring hidden window {} fully onto the display, got {frame:?}",
                    window.id()
                );
            }
            assert_eq!(count, WINDOWS);
        })
        .run(commands);
}

#[test]
fn modifier_scroll_and_swipe_move_strip_in_the_same_direction() {
    use crate::config::swipe::SwipeGestureDirection;

    for direction in [
        SwipeGestureDirection::Natural,
        SwipeGestureDirection::Reversed,
    ] {
        let make_harness = || {
            let config: Config = (
                MainOptions {
                    swipe_gesture_fingers: Some(3),
                    swipe_gesture_direction: Some(direction.clone()),
                    continuous_swipe: Some(true),
                    auto_center: Some(crate::config::AutoCenter::Off),
                    ..Default::default()
                },
                vec![],
            )
                .into();
            let mut harness = TestHarness::new().with_config(config).with_windows(3);
            harness.advance(Duration::from_millis(100));
            harness
        };

        let strip_x = |harness: &mut TestHarness| {
            let world = harness.world();
            world
                .query_filtered::<&Position, With<ActiveWorkspaceMarker>>()
                .single(world)
                .expect("active strip")
                .0
                .x
        };

        let mut swipe_harness = make_harness();
        let swipe_start = strip_x(&mut swipe_harness);
        swipe_harness.world().write_message(Event::TouchpadDown);
        swipe_harness.world().write_message(Event::Swipe {
            delta: 0.05,
            fingers: 3,
            distance_cm: 0.0,
        });
        swipe_harness.advance(Duration::from_millis(20));
        let swipe_dx = strip_x(&mut swipe_harness) - swipe_start;

        let mut scroll_harness = make_harness();
        let scroll_start = strip_x(&mut scroll_harness);
        scroll_harness
            .world()
            .write_message(Event::Scroll { delta: 5.0 });
        scroll_harness.advance(Duration::from_millis(20));
        let scroll_dx = strip_x(&mut scroll_harness) - scroll_start;

        assert_ne!(swipe_dx, 0, "swipe should move strip ({direction:?})");
        assert_ne!(scroll_dx, 0, "scroll should move strip ({direction:?})");
        assert_eq!(
            swipe_dx.signum(),
            scroll_dx.signum(),
            "direction={direction:?}: swipe moved by {swipe_dx}px while scroll moved by {scroll_dx}px"
        );
    }
}

/// `focus_entity` triggers `FocusWindow` before inserting `FocusedMarker` so
/// `focus_without_raise` receives the previously focused window, not self.
/// (#35 / 35ffc870)
#[test]
fn focus_without_raise_receives_previously_focused_window() {
    use crate::platform::Modifiers;
    use objc2_core_foundation::CGPoint;

    let commands = vec![
        Event::MenuOpened { window_id: 0 },
        Event::Command {
            command: Command::Window(Operation::Focus(Direction::West)),
        },
        Event::MouseMoved {
            point: CGPoint { x: 500.0, y: 400.0 },
            modifiers: Modifiers::empty(),
            delta_y: 0,
            timestamp: std::time::Instant::now(),
        },
    ];

    let config: Config = (
        MainOptions {
            focus_follows_mouse: Some(true),
            ..Default::default()
        },
        vec![],
    )
        .into();

    TestHarness::new()
        .with_config(config)
        .with_windows(3)
        .on_iteration(1, |world, state| {
            assert_focused!(world, 0);
            let _ = state.take_focus_ops();
        })
        .on_iteration(2, |world, state| {
            assert_focused!(world, 1);
            assert_eq!(
                state.take_focus_ops(),
                vec![
                    MockFocusOp::Deactivate(0),
                    MockFocusOp::FocusWithoutRaise {
                        id: 1,
                        activate: true,
                    },
                ],
                "same-app focus_without_raise must deactivate previously focused window 0 before activating window 1"
            );
        })
        .run(commands);
}

#[test]
fn same_app_focus_without_raise_delays_activation_and_clamps_pump_timeout() {
    use crate::ecs::focus::PendingSameAppFocus;
    use crate::ecs::params::FrameActivity;
    use crate::events::Event;
    use crate::platform::Modifiers;
    use bevy::ecs::system::RunSystemOnce;
    use bevy::time::TimeUpdateStrategy;
    use objc2_core_foundation::CGPoint;

    let config: Config = (
        MainOptions {
            focus_follows_mouse: Some(true),
            ..Default::default()
        },
        vec![],
    )
        .into();
    let mut harness = TestHarness::new().with_config(config).with_windows(3);
    harness.advance(Duration::from_millis(200));
    harness.world().write_message(Event::Command {
        command: Command::Window(Operation::Focus(Direction::West)),
    });
    harness.advance(Duration::from_millis(200));
    assert_focused!(harness.world(), 0);
    let _ = harness.mock_state.take_focus_ops();

    // Use a 10 ms frame step so we can observe the mid-delay state (< 20 ms)
    // and completion (>= 20 ms) without real wall-clock sleeps.
    harness
        .app
        .insert_resource(TimeUpdateStrategy::ManualDuration(Duration::from_millis(
            10,
        )));

    // FFM hover onto window 1 (same app): deactivate happens immediately,
    // activation is deferred in ECS state.
    harness.world().write_message(Event::MouseMoved {
        point: CGPoint { x: 500.0, y: 400.0 },
        delta_y: 0,
        timestamp: std::time::Instant::now(),
        modifiers: Modifiers::empty(),
    });
    harness.app.update();

    assert_focused!(harness.world(), 1);
    assert_eq!(
        harness.mock_state.take_focus_ops(),
        vec![MockFocusOp::Deactivate(0)],
        "only Deactivate(0) should be sent on the initial frame"
    );
    assert!(harness.world().contains_resource::<PendingSameAppFocus>());
    let timeout = harness
        .world()
        .run_system_once(|activity: FrameActivity| activity.pending_focus_timeout_ms())
        .unwrap();
    assert_eq!(timeout, Some(20));

    // After 10 ms (< 20 ms): still waiting, remaining clamp is 10 ms.
    harness.app.update();
    assert_eq!(harness.mock_state.take_focus_ops(), vec![]);
    let timeout = harness
        .world()
        .run_system_once(|activity: FrameActivity| activity.pending_focus_timeout_ms())
        .unwrap();
    assert_eq!(timeout, Some(10));

    // After 20 ms: activation fires and PendingSameAppFocus is cleared.
    harness.app.update();
    assert_eq!(
        harness.mock_state.take_focus_ops(),
        vec![MockFocusOp::FocusWithoutRaise {
            id: 1,
            activate: true,
        }]
    );
    assert!(!harness.world().contains_resource::<PendingSameAppFocus>());
    let timeout = harness
        .world()
        .run_system_once(|activity: FrameActivity| activity.pending_focus_timeout_ms())
        .unwrap();
    assert_eq!(timeout, None);
}

#[test]
fn rapid_same_app_focus_replaces_pending_without_duplicate_deactivate() {
    use crate::ecs::SpawnCommandsExt;
    use crate::events::Event;
    use crate::platform::Modifiers;
    use bevy::time::TimeUpdateStrategy;
    use objc2_core_foundation::CGPoint;

    let config: Config = (
        MainOptions {
            focus_follows_mouse: Some(true),
            ..Default::default()
        },
        vec![],
    )
        .into();
    let mut harness = TestHarness::new().with_config(config).with_windows(3);
    harness.advance(Duration::from_millis(200));
    harness.world().write_message(Event::Command {
        command: Command::Window(Operation::Focus(Direction::West)),
    });
    harness.advance(Duration::from_millis(200));
    assert_focused!(harness.world(), 0);
    let entity_2 = harness
        .world()
        .query::<(Entity, &Window)>()
        .iter(harness.world())
        .find_map(|(entity, window)| (window.id() == 2).then_some(entity))
        .expect("window 2 exists");
    let _ = harness.mock_state.take_focus_ops();

    harness
        .app
        .insert_resource(TimeUpdateStrategy::ManualDuration(Duration::from_millis(
            10,
        )));

    // Non-raising focus onto window 1 at t = 0 -> sends Deactivate(0).
    harness.world().write_message(Event::MouseMoved {
        point: CGPoint { x: 500.0, y: 400.0 },
        delta_y: 0,
        timestamp: std::time::Instant::now(),
        modifiers: Modifiers::empty(),
    });
    harness.app.update();
    assert_focused!(harness.world(), 1);
    assert_eq!(
        harness.mock_state.take_focus_ops(),
        vec![MockFocusOp::Deactivate(0)]
    );

    // 10 ms later (before window 1 activated), another non-raising focus
    // targets window 2 of the same app (e.g. workspace switch or layer toggle)
    // -> must redirect the pending activation without posting Deactivate(1).
    harness.world().commands().focus_entity(entity_2, false);
    harness.app.update();
    assert_focused!(harness.world(), 2);
    assert_eq!(
        harness.mock_state.take_focus_ops(),
        vec![],
        "switching again within the delay must not post a deactivate for the unactivated window"
    );

    // At t = 20 ms: only window 2 is activated.
    harness.app.update();
    assert_eq!(
        harness.mock_state.take_focus_ops(),
        vec![MockFocusOp::FocusWithoutRaise {
            id: 2,
            activate: true,
        }]
    );
}

fn setup_pending_same_app_focus() -> TestHarness {
    use crate::ecs::focus::PendingSameAppFocus;
    use crate::events::Event;
    use crate::platform::Modifiers;
    use bevy::time::TimeUpdateStrategy;
    use objc2_core_foundation::CGPoint;

    let config: Config = (
        MainOptions {
            focus_follows_mouse: Some(true),
            ..Default::default()
        },
        vec![],
    )
        .into();
    let mut harness = TestHarness::new().with_config(config).with_windows(3);
    harness.advance(Duration::from_millis(200));
    harness.world().write_message(Event::Command {
        command: Command::Window(Operation::Focus(Direction::West)),
    });
    harness.advance(Duration::from_millis(200));
    assert_focused!(harness.world(), 0);
    let _ = harness.mock_state.take_focus_ops();
    harness
        .app
        .insert_resource(TimeUpdateStrategy::ManualDuration(Duration::from_millis(
            10,
        )));
    harness.world().write_message(Event::MouseMoved {
        point: CGPoint { x: 500.0, y: 400.0 },
        delta_y: 0,
        timestamp: std::time::Instant::now(),
        modifiers: Modifiers::empty(),
    });
    harness.app.update();
    assert_eq!(
        harness.mock_state.take_focus_ops(),
        vec![MockFocusOp::Deactivate(0)]
    );
    assert!(harness.world().contains_resource::<PendingSameAppFocus>());
    harness
}

#[test]
fn external_and_newer_events_cancel_pending_same_app_focus() {
    use crate::ecs::focus::PendingSameAppFocus;
    use crate::events::{DestroySource, Event, MouseButton};
    use crate::platform::{Modifiers, ProcessSerialNumber};
    use objc2_core_foundation::CGPoint;

    // 1. User click cancels pending activation.
    let mut harness = setup_pending_same_app_focus();
    harness.world().write_message(Event::MouseDown {
        point: CGPoint { x: 100.0, y: 400.0 },
        button: MouseButton::Left,
        modifiers: Modifiers::empty(),
        window_id: Some(0),
        clicks: 1,
        hold: None,
    });
    harness.app.update();
    assert!(!harness.world().contains_resource::<PendingSameAppFocus>());
    harness.app.update();
    harness.app.update();
    assert_eq!(harness.mock_state.take_focus_ops(), vec![]);

    // 2. Cmd-Tab to another app cancels pending activation.
    let mut harness = setup_pending_same_app_focus();
    harness
        .world()
        .write_message(Event::ApplicationFrontSwitched {
            psn: ProcessSerialNumber { high: 0, low: 99 },
        });
    harness.app.update();
    assert!(!harness.world().contains_resource::<PendingSameAppFocus>());
    harness.app.update();
    harness.app.update();
    assert_eq!(harness.mock_state.take_focus_ops(), vec![]);

    // 3. Newer Paneru focus_with_raise cancels pending activation.
    let mut harness = setup_pending_same_app_focus();
    harness.world().write_message(Event::Command {
        command: Command::Window(Operation::Focus(Direction::East)),
    });
    harness.app.update();
    assert!(!harness.world().contains_resource::<PendingSameAppFocus>());
    assert_eq!(
        harness.mock_state.take_focus_ops(),
        vec![MockFocusOp::FocusWithRaise(2)]
    );
    harness.app.update();
    harness.app.update();
    assert_eq!(harness.mock_state.take_focus_ops(), vec![]);

    // 4. Destroying the pending target cancels pending activation.
    let mut harness = setup_pending_same_app_focus();
    harness.world().write_message(Event::WindowDestroyed {
        window_id: 1,
        source: DestroySource::Accessibility { element: None },
    });
    harness.app.update();
    assert!(!harness.world().contains_resource::<PendingSameAppFocus>());
    harness.app.update();
    harness.app.update();
    assert!(
        !harness
            .mock_state
            .take_focus_ops()
            .contains(&MockFocusOp::FocusWithoutRaise {
                id: 1,
                activate: true,
            })
    );
}

#[test]
fn desktop_focus_cancels_pending_same_app_focus() {
    use crate::ecs::focus::PendingSameAppFocus;
    use crate::events::Event;
    use crate::platform::Modifiers;
    use bevy::time::TimeUpdateStrategy;
    use objc2_core_foundation::CGPoint;

    let config: Config = (
        MainOptions {
            focus_follows_mouse: Some(true),
            ..Default::default()
        },
        vec![],
    )
        .into();
    let mut harness = TestHarness::new()
        .with_config(config)
        .with_display(
            EXT_DISPLAY_ID,
            IRect::new(
                TEST_DISPLAY_WIDTH,
                0,
                TEST_DISPLAY_WIDTH + EXT_DISPLAY_WIDTH,
                EXT_DISPLAY_HEIGHT,
            ),
            vec![EXT_WORKSPACE_ID],
        )
        .with_windows(3);
    harness.advance(Duration::from_millis(200));
    harness.world().write_message(Event::Command {
        command: Command::Window(Operation::Focus(Direction::West)),
    });
    harness.advance(Duration::from_millis(200));
    assert_focused!(harness.world(), 0);
    let _ = harness.mock_state.take_focus_ops();
    harness
        .app
        .insert_resource(TimeUpdateStrategy::ManualDuration(Duration::from_millis(
            10,
        )));
    harness.world().write_message(Event::MouseMoved {
        point: CGPoint { x: 500.0, y: 400.0 },
        delta_y: 0,
        timestamp: std::time::Instant::now(),
        modifiers: Modifiers::empty(),
    });
    harness.app.update();
    assert!(harness.world().contains_resource::<PendingSameAppFocus>());
    let _ = harness.mock_state.take_focus_ops();
    harness.world().write_message(Event::Command {
        command: Command::Window(Operation::FocusDisplay(Direction::East)),
    });
    harness.app.update();
    assert!(!harness.world().contains_resource::<PendingSameAppFocus>());
    harness.app.update();
    harness.app.update();
    assert_eq!(harness.mock_state.take_focus_ops(), vec![]);
}

#[test]
fn window_focused_for_pending_target_preserves_activation_while_other_window_cancels() {
    use crate::ecs::focus::PendingSameAppFocus;
    use crate::events::Event;

    // WindowFocused for the pending target itself must NOT cancel the matching
    // activate (otherwise Deactivate(0) is left unpaired).
    let mut harness = setup_pending_same_app_focus();
    harness
        .world()
        .write_message(Event::WindowFocused { window_id: 1 });
    harness.app.update();
    assert!(harness.world().contains_resource::<PendingSameAppFocus>());
    harness.app.update();
    assert_eq!(
        harness.mock_state.take_focus_ops(),
        vec![MockFocusOp::FocusWithoutRaise {
            id: 1,
            activate: true,
        }]
    );

    // WindowFocused for a third window of the same app (e.g. Cmd-`) DOES
    // cancel the pending activation for window 1.
    let mut harness = setup_pending_same_app_focus();
    harness.mock_state.set_focused_window(2);
    harness
        .world()
        .write_message(Event::WindowFocused { window_id: 2 });
    harness.app.update();
    assert!(!harness.world().contains_resource::<PendingSameAppFocus>());
    harness.app.update();
    harness.app.update();
    assert_eq!(harness.mock_state.take_focus_ops(), vec![]);
}

#[test]
fn cross_app_focus_without_raise_activates_immediately() {
    use crate::ecs::focus::PendingSameAppFocus;
    use crate::events::Event;
    use crate::platform::Modifiers;
    use bevy::time::TimeUpdateStrategy;
    use objc2_core_foundation::CGPoint;

    let config: Config = (
        MainOptions {
            focus_follows_mouse: Some(true),
            ..Default::default()
        },
        vec![],
    )
        .into();
    let mut harness = TestHarness::new()
        .with_config(config)
        .with_windows(1)
        .with_app(2, "com.test.other", "Other", |_| {})
        .with_window(10, |w| {
            w.pid = 2;
        });
    harness.advance(Duration::from_millis(200));
    harness.world().write_message(Event::Command {
        command: Command::Window(Operation::Focus(Direction::West)),
    });
    harness.advance(Duration::from_millis(200));
    assert_focused!(harness.world(), 0);
    let _ = harness.mock_state.take_focus_ops();

    harness
        .app
        .insert_resource(TimeUpdateStrategy::ManualDuration(Duration::from_millis(
            10,
        )));

    // FFM hover onto window 10 (different app): activates synchronously with no delay.
    harness.world().write_message(Event::MouseMoved {
        point: CGPoint { x: 500.0, y: 400.0 },
        delta_y: 0,
        timestamp: std::time::Instant::now(),
        modifiers: Modifiers::empty(),
    });
    harness.app.update();

    assert_focused!(harness.world(), 10);
    assert!(!harness.world().contains_resource::<PendingSameAppFocus>());
    assert_eq!(
        harness.mock_state.take_focus_ops(),
        vec![MockFocusOp::FocusWithoutRaise {
            id: 10,
            activate: false,
        }]
    );
}

/// `togglefloatlayer` switches directly to the opposite tier of the focused
/// window, and clicking or manually focusing a buried float promotes
/// `FocusHistory::floating_front` back to `true`, while a non-raising FFM hover
/// leaves buried floats behind. (#37/#38/#50)
#[test]
fn toggle_floating_layer_derives_target_from_focused_tier_and_syncs_on_click_and_focus() {
    use crate::events::MouseButton;
    use crate::platform::Modifiers;
    use objc2_core_foundation::CGPoint;

    fn layer_front(world: &World) -> bool {
        world
            .resource::<FocusHistory>()
            .floating_front(TEST_WORKSPACE_ID)
    }

    let config = Config::try_from(
        r#"
[options]
focus_follows_mouse = true

[bindings]

[windows.dialogs]
title = ".*"
subrole = "AXDialog"
floating = true
"#,
    )
    .expect("config should parse");

    let float_frame = IRect::from_corners(
        IVec2::new(TEST_WINDOW_WIDTH + 100, 100),
        IVec2::new(TEST_DISPLAY_WIDTH - 50, 500),
    );
    let float_center = float_frame.center();
    let float_point = CGPoint {
        x: f64::from(float_center.x),
        y: f64::from(float_center.y),
    };

    let commands = vec![
        Event::MenuOpened { window_id: 0 },
        // First toggle from tile 0 switches straight to float 9 in one press.
        Event::Command {
            command: Command::Window(Operation::ToggleFloatingLayer),
        },
        // Second toggle from float 9 buries floats (front = false) and returns to tile 0.
        Event::Command {
            command: Command::Window(Operation::ToggleFloatingLayer),
        },
        // Non-raising FFM hover onto float 9 focuses it without promoting floating_front.
        Event::MouseMoved {
            point: float_point,
            modifiers: Modifiers::empty(),
            delta_y: 0,
            timestamp: std::time::Instant::now(),
        },
        // Click on float 9 promotes floating_front back to true.
        Event::MouseDown {
            point: float_point,
            button: MouseButton::Left,
            modifiers: Modifiers::empty(),
            clicks: 1,
            window_id: Some(9),
            hold: None,
        },
        // Single toggle from float 9 returns to tile 0 and buries floats again.
        Event::Command {
            command: Command::Window(Operation::ToggleFloatingLayer),
        },
        // External OS focus (e.g. Cmd-Tab) onto float 9 promotes floating_front back to true.
        Event::WindowFocused { window_id: 9 },
    ];

    TestHarness::new()
        .with_config(config)
        .with_windows(1)
        .with_window(9, move |window| {
            window.subrole = "AXDialog".to_string();
            window.frame = float_frame;
        })
        .on_iteration(1, |world, _state| {
            assert_focused!(world, 9);
            assert!(layer_front(world));
        })
        .on_iteration(2, |world, _state| {
            assert_focused!(world, 0);
            assert!(!layer_front(world));
        })
        .on_iteration(3, |world, _state| {
            assert_focused!(world, 9);
            assert!(
                !layer_front(world),
                "non-raising FFM hover must not promote FocusHistory::floating_front"
            );
        })
        .on_iteration(4, |world, _state| {
            assert!(
                layer_front(world),
                "clicking a floating window must promote FocusHistory::floating_front"
            );
        })
        .on_iteration(5, |world, state| {
            assert_focused!(world, 0);
            assert!(!layer_front(world));
            state.set_focused_window(9);
        })
        .on_iteration(6, |world, _state| {
            assert_focused!(world, 9);
            assert!(
                layer_front(world),
                "external OS focus onto a float must promote FocusHistory::floating_front"
            );
        })
        .run(commands);
}

/// Raising a strip projects frames from `strip_target + LayoutPosition` and
/// skips inactive members of full-height/tabbed stacks. (#36 / 0c91cbd2)
#[test]
fn raise_window_with_strip_skips_inactive_full_height_stack_members() {
    let mut harness = TestHarness::new().with_windows(3);
    harness.run(vec![
        Event::MenuOpened { window_id: 0 },
        Event::Command {
            command: Command::Window(Operation::Focus(Direction::East)),
        },
        Event::Command {
            command: Command::Window(Operation::Stack(paneru_types::types::commands::Side::West)),
        },
        Event::Command {
            command: Command::Window(Operation::ToggleTabbedDisplay),
        },
    ]);
    harness.advance(Duration::from_millis(500));

    // Focus is on window 1 (active member of the tabbed stack [0, 1]); window 2
    // is a visible sibling tile. Trigger RaiseWindow { entity: win2, with_strip: true }
    // and confirm inactive tab 0 is NOT raised while active tab 1 and win2 ARE.
    let win2 = find_window_entity(2, harness.world());
    let _ = harness.mock_state.take_raised();
    harness.world().trigger(crate::ecs::RaiseWindow {
        entity: win2,
        with_strip: true,
    });
    harness.app.update();

    let raised = harness.mock_state.take_raised();
    assert!(
        raised.contains(&1),
        "active member of tabbed stack must be raised: {raised:?}"
    );
    assert!(
        !raised.contains(&0),
        "inactive member of tabbed stack must not be raised: {raised:?}"
    );
    assert_eq!(raised.last(), Some(&2), "target window must be raised last");
}
