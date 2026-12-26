use crate::commands::{Command, Direction, MoveFocus, Operation};
use crate::config::{Config, MainOptions};
use crate::events::Event;
use crate::manager::{Origin, Window};
use crate::platform::Modifiers;
use crate::{assert_focused, assert_on_workspace};
use bevy::math::IRect;
use objc2_core_foundation::CGPoint;
use std::time::Duration;

use super::*;

#[test]
fn mouse_focus_resumes_after_slide_without_intermediate_mouse_events() {
    let config: Config = (
        MainOptions {
            auto_center: Some(crate::config::AutoCenter::Always),
            focus_follows_mouse: Some(true),
            animation_speed: Some(30.0),
            ..Default::default()
        },
        vec![],
    )
        .into();
    let commands = vec![
        Event::Command {
            command: Command::PrintState,
        },
        Event::Command {
            command: Command::Window(Operation::Focus(Direction::First)),
        },
        Event::Command {
            command: Command::PrintState,
        },
        Event::Command {
            command: Command::PrintState,
        },
    ];
    TestHarness::new()
        .with_config(config)
        .with_windows(2)
        .on_iteration(2, |world, _state| {
            assert_focused!(world, 0);
            let previous = find_window_entity(1, world);
            let center = world.get::<Window>(previous).unwrap().frame().center();
            world.write_message(Event::MouseMoved {
                point: CGPoint {
                    x: f64::from(center.x),
                    y: f64::from(center.y),
                },
                delta_y: 0,
                timestamp: std::time::Instant::now(),
                modifiers: Modifiers::empty(),
            });
        })
        .on_iteration(3, |world, _state| assert_focused!(world, 1))
        .run(commands);
}

#[test]
fn keyboard_focus_survives_mouse_movement_during_slide() {
    for (direction, start, target) in [
        (Direction::East, Direction::First, 2),
        (Direction::West, Direction::Last, 0),
    ] {
        for (same_frame, mouse_follows_focus, auto_center) in [
            (false, false, false),
            (false, true, false),
            (true, false, false),
            (true, true, false),
            (false, false, true),
            (false, true, true),
            (true, false, true),
            (true, true, true),
        ] {
            let previous = 1;
            let config: Config = (
                MainOptions {
                    auto_center: Some(auto_center.into()),
                    mouse_follows_focus: Some(mouse_follows_focus),
                    focus_follows_mouse: Some(true),
                    animation_speed: Some(12.0),
                    ..Default::default()
                },
                vec![],
            )
                .into();
            let mut harness = TestHarness::new().with_config(config).with_windows(4);
            harness.run(vec![
                Event::Command {
                    command: Command::PrintState,
                },
                Event::Command {
                    command: Command::Window(Operation::Focus(start.clone())),
                },
                Event::Command {
                    command: Command::Window(Operation::Focus(Direction::Nth(1))),
                },
            ]);
            harness.advance(Duration::from_secs(1));
            assert_focused!(harness.world(), previous);

            harness.world().write_message(Event::Command {
                command: Command::Window(Operation::Focus(direction.clone())),
            });
            if !same_frame {
                harness.advance(Duration::from_millis(20));
                assert_focused!(harness.world(), target);
                assert!(
                    harness
                        .world()
                        .query::<&crate::ecs::RepositionMarker>()
                        .iter(harness.world())
                        .next()
                        .is_some(),
                    "the mouse event must arrive during the slide"
                );
            }

            let previous_entity = find_window_entity(previous, harness.world());
            let center = harness
                .world()
                .get::<Window>(previous_entity)
                .unwrap()
                .frame()
                .center();
            harness.world().write_message(Event::MouseMoved {
                point: CGPoint {
                    x: f64::from(center.x),
                    y: f64::from(center.y),
                },
                delta_y: 0,
                timestamp: std::time::Instant::now(),
                modifiers: Modifiers::empty(),
            });
            harness.advance(Duration::from_millis(20));
            assert_focused!(harness.world(), target);
            harness.advance(Duration::from_secs(2));
            assert_focused!(harness.world(), target);

            // Mouse focus must resume once the keyboard-driven slide finishes.
            let center = harness
                .world()
                .get::<Window>(previous_entity)
                .unwrap()
                .frame()
                .center();
            harness.world().write_message(Event::MouseMoved {
                point: CGPoint {
                    x: f64::from(center.x),
                    y: f64::from(center.y),
                },
                delta_y: 0,
                timestamp: std::time::Instant::now(),
                modifiers: Modifiers::empty(),
            });
            harness.advance(Duration::from_millis(100));
            assert_focused!(harness.world(), previous);
        }
    }
}

#[test]
fn keyboard_focus_warps_mouse_to_centered_window() {
    for speed in [12.0, 30.0] {
        let config: Config = (
            MainOptions {
                auto_center: Some(crate::config::AutoCenter::Always),
                mouse_follows_focus: Some(true),
                focus_follows_mouse: Some(false),
                animation_speed: Some(speed),
                ..Default::default()
            },
            vec![],
        )
            .into();
        let mut harness = TestHarness::new().with_config(config).with_windows(3);
        let mut commands = vec![Event::Command {
            command: Command::PrintState,
        }];

        // Include a jump to a window initially outside the viewport. Window 0
        // has focus from the start, and starting moves no pointer (#339), so
        // every step changes focus.
        for (direction, window_id) in [
            (Direction::Last, 2),
            (Direction::West, 1),
            (Direction::East, 2),
            (Direction::First, 0),
        ] {
            commands.push(Event::Command {
                command: Command::Window(Operation::Focus(direction)),
            });
            // Allow another command interval for the slower animation to settle.
            commands.push(Event::Command {
                command: Command::PrintState,
            });
            harness = harness.on_iteration(commands.len() - 1, move |world, state| {
                assert_focused!(world, window_id);
                let window = world.query::<&Window>().iter(world)
                    .find(|window| window.id() == window_id)
                    .expect("focused window");
                let center = window.frame().center();
                assert!((center.x - TEST_DISPLAY_WIDTH / 2).abs() <= 2,
                    "window should have finished centering: {center:?}");
                let cursor = state.cursor_position();
                assert!((cursor.x - center.x).abs() <= 2 && window.frame().contains(cursor),
                    "speed {speed}: pointer {cursor:?} was left behind after window {window_id} centered at {center:?}");
            });
        }
        harness.run(commands);
    }
}

#[test]
fn keyboard_focus_warps_mouse_without_auto_center() {
    for speed in [12.0, 30.0] {
        let config: Config = (
            MainOptions {
                auto_center: Some(crate::config::AutoCenter::Off),
                mouse_follows_focus: Some(true),
                focus_follows_mouse: Some(false),
                animation_speed: Some(speed),
                ..Default::default()
            },
            vec![],
        )
            .into();
        // Window 0 has focus from the start. Only a command moves the pointer
        // (#339), so starting leaves it where it was.
        let mut harness = TestHarness::new()
            .with_config(config)
            .with_windows(4)
            .on_iteration(0, |world, state| {
                assert_focused!(world, 0);
                assert_eq!(state.cursor_position(), Origin::ZERO);
            });
        let mut commands = vec![Event::Command {
            command: Command::PrintState,
        }];

        // Include jumps to windows partially and completely outside the viewport.
        for (direction, window_id) in [
            (Direction::Last, 3),
            (Direction::West, 2),
            (Direction::East, 3),
            (Direction::First, 0),
        ] {
            commands.push(Event::Command {
                command: Command::Window(Operation::Focus(direction)),
            });
            // Allow another command interval for the slower animation to settle.
            commands.push(Event::Command {
                command: Command::PrintState,
            });
            harness = harness.on_iteration(commands.len() - 1, move |world, state| {
                assert_focused!(world, window_id);
                let window = world.query::<&Window>().iter(world)
                    .find(|window| window.id() == window_id)
                    .expect("focused window");
                let center = window.frame().center();
                let cursor = state.cursor_position();
                assert!((cursor - center).abs().max_element() <= 2,
                    "speed {speed}: pointer {cursor:?} missed focused window {window_id} at {center:?}");
            });
        }
        harness.run(commands);
    }
}

#[test]
fn keyboard_focus_does_not_warp_mouse_when_disabled() {
    let config: Config = (
        MainOptions {
            auto_center: Some(crate::config::AutoCenter::Always),
            mouse_follows_focus: Some(false),
            focus_follows_mouse: Some(false),
            animation_speed: Some(30.0),
            ..Default::default()
        },
        vec![],
    )
        .into();
    let commands = vec![
        Event::Command {
            command: Command::PrintState,
        },
        Event::Command {
            command: Command::Window(Operation::Focus(Direction::Last)),
        },
    ];
    TestHarness::new()
        .with_config(config)
        .with_windows(3)
        .on_iteration(1, |world, state| {
            assert_focused!(world, 2);
            assert_eq!(state.cursor_position(), Origin::ZERO);
        })
        .run(commands);
}

/// Focuses window 0 by command, then lets macOS focus window 1 the way a click
/// or Cmd-Tab does, with the pointer resting at a spot `rest` picks. With
/// `mouse_follows_focus` on, the pointer must stay at that spot (#339).
fn assert_outside_focus_keeps_pointer(click: bool, rest: fn(&Window, &Window) -> Origin) {
    let config: Config = (
        MainOptions {
            auto_center: Some(crate::config::AutoCenter::Always),
            mouse_follows_focus: Some(true),
            focus_follows_mouse: Some(false),
            animation_speed: Some(30.0),
            ..Default::default()
        },
        vec![],
    )
        .into();
    let commands = vec![
        Event::Command {
            command: Command::PrintState,
        },
        Event::Command {
            command: Command::Window(Operation::Focus(Direction::First)),
        },
        Event::Command {
            command: Command::PrintState,
        },
        Event::Command {
            command: Command::PrintState,
        },
    ];
    let resting = std::rc::Rc::new(std::cell::Cell::new(Origin::ZERO));
    let set = resting.clone();
    TestHarness::new()
        .with_config(config)
        .with_windows(2)
        .on_iteration(1, move |world, state| {
            assert_focused!(world, 0);
            let first = find_window_entity(0, world);
            let second = find_window_entity(1, world);
            let point = rest(
                world.get::<Window>(first).unwrap(),
                world.get::<Window>(second).unwrap(),
            );
            set.set(point);
            state.set_cursor_position(point);
            if click {
                state.simulate_click(point);
            }
            state.focus_window(1);
        })
        .on_iteration(3, move |world, state| {
            assert_focused!(world, 1);
            assert_eq!(
                state.cursor_position(),
                resting.get(),
                "click {click}: the pointer moved after an outside focus change"
            );
        })
        .run(commands);
}

#[test]
fn clicking_a_window_leaves_the_pointer_where_it_clicked() {
    // Near the top-left corner of the visible part of window 1, away from
    // the centre that a warp would pick.
    assert_outside_focus_keeps_pointer(true, |_, second| {
        let display = IRect::new(0, 0, TEST_DISPLAY_WIDTH, TEST_DISPLAY_HEIGHT);
        let visible = display.intersect(second.frame());
        assert!(
            visible.width() > 40,
            "window 1 must be visible: {visible:?}"
        );
        visible.min + Origin::new(20, 20)
    });
}

#[test]
fn an_app_focusing_its_window_leaves_the_pointer_in_place() {
    // Cmd-Tab, or an app that brings its own window forward, while the
    // pointer rests on window 0.
    // Away from the screen centre, where a warp to the newly centred window 1
    // would land.
    assert_outside_focus_keeps_pointer(false, |first, _| {
        let display = IRect::new(0, 0, TEST_DISPLAY_WIDTH, TEST_DISPLAY_HEIGHT);
        display.intersect(first.frame()).min + Origin::new(20, 20)
    });
}

/// `window center` warps the pointer to the display's centre only when the
/// pointer follows focus: with it off the pointer stays where the user left it.
#[test]
fn window_center_warps_mouse_only_when_it_follows_focus() {
    for follows in [false, true] {
        let config: Config = (
            MainOptions {
                auto_center: Some(crate::config::AutoCenter::Off),
                mouse_follows_focus: Some(follows),
                focus_follows_mouse: Some(false),
                animation_speed: Some(30.0),
                ..Default::default()
            },
            vec![],
        )
            .into();
        let commands = vec![
            Event::Command {
                command: Command::PrintState,
            },
            Event::Command {
                command: Command::Window(Operation::Center),
            },
        ];
        TestHarness::new()
            .with_config(config)
            .with_windows(2)
            .on_iteration(1, move |_, state| {
                if follows {
                    assert_ne!(state.cursor_position(), Origin::ZERO);
                } else {
                    assert_eq!(state.cursor_position(), Origin::ZERO);
                }
            })
            .run(commands);
    }
}

/// Moving a window to the next display warps the pointer to that display only
/// when the pointer follows focus: with it off the pointer stays where it was.
#[test]
fn to_next_display_warps_mouse_only_when_it_follows_focus() {
    let ext_bounds = IRect::new(0, -EXT_DISPLAY_HEIGHT, EXT_DISPLAY_WIDTH, 0);
    for follows in [false, true] {
        let config: Config = (
            MainOptions {
                mouse_follows_focus: Some(follows),
                focus_follows_mouse: Some(false),
                ..Default::default()
            },
            vec![],
        )
            .into();
        let commands = vec![
            Event::Command {
                command: Command::PrintState,
            },
            Event::Command {
                command: Command::Window(Operation::ToNextDisplay(MoveFocus::Follow)),
            },
        ];
        TestHarness::new()
            .with_config(config)
            .with_windows(1)
            .with_display(EXT_DISPLAY_ID, ext_bounds, vec![EXT_WORKSPACE_ID])
            .on_iteration(1, move |world, state| {
                assert_on_workspace!(world, 0, EXT_WORKSPACE_ID);
                if follows {
                    assert!(ext_bounds.contains(state.cursor_position()));
                } else {
                    assert_eq!(state.cursor_position(), Origin::ZERO);
                }
            })
            .run(commands);
    }
}

#[test]
fn clicking_already_focused_window_does_not_recenter_strip() {
    use crate::ecs::layout::LayoutStrip;
    use crate::ecs::{ActiveWorkspaceMarker, Position, RepositionMarker};
    use crate::events::MouseButton;
    use bevy::ecs::entity::Entity;
    use bevy::ecs::query::With;

    let config: Config = (
        MainOptions {
            auto_center: Some(crate::config::AutoCenter::Always),
            focus_follows_mouse: Some(true),
            ..Default::default()
        },
        vec![],
    )
        .into();
    let commands = vec![
        Event::MenuOpened { window_id: 0 },
        Event::Command {
            command: Command::PrintState,
        },
        Event::Command {
            command: Command::PrintState,
        },
    ];

    TestHarness::new()
        .with_config(config)
        .with_windows(2)
        .on_iteration(0, |world, _state| {
            assert_focused!(world, 0);
            // Simulate the user swiping the active strip slightly off-center (x = 80).
            let strip_entity = world
                .query_filtered::<Entity, (With<LayoutStrip>, With<ActiveWorkspaceMarker>)>()
                .single(world)
                .expect("active strip");
            world.entity_mut(strip_entity).remove::<RepositionMarker>();
            world.get_mut::<Position>(strip_entity).unwrap().0.x = 80;
            let focused = find_window_entity(0, world);
            world.entity_mut(focused).remove::<RepositionMarker>();
            world.get_mut::<Position>(focused).unwrap().0.x = 80;
            world
                .get_mut::<Window>(focused)
                .unwrap()
                .reposition(Origin::new(80, 0));

            let point = CGPoint { x: 100.0, y: 100.0 };
            world.write_message(Event::MouseDown {
                point,
                modifiers: Modifiers::empty(),
                button: MouseButton::Left,
                window_id: Some(0),
                clicks: 1,
                hold: None,
            });
            world.write_message(Event::MouseUp {
                point,
                modifiers: Modifiers::empty(),
                button: MouseButton::Left,
            });
        })
        .on_iteration(2, |world, _state| {
            assert_focused!(world, 0);
            let strip_entity = world
                .query_filtered::<Entity, (With<LayoutStrip>, With<ActiveWorkspaceMarker>)>()
                .single(world)
                .expect("active strip");
            assert_eq!(
                world.get::<Position>(strip_entity).unwrap().0.x,
                80,
                "clicking inside an already-focused window must not snap the strip back to center"
            );
            assert!(
                world.get::<RepositionMarker>(strip_entity).is_none(),
                "clicking inside an already-focused window must not schedule a strip reposition"
            );
        })
        .run(commands);
}

#[test]
fn clicking_partially_offscreen_focused_window_brings_it_into_view() {
    use crate::ecs::layout::LayoutStrip;
    use crate::ecs::{ActiveWorkspaceMarker, Position, RepositionMarker};
    use crate::events::MouseButton;
    use bevy::ecs::entity::Entity;
    use bevy::ecs::query::With;

    let config: Config = (
        MainOptions {
            auto_center: Some(crate::config::AutoCenter::Off),
            window_hidden_ratio: Some(0.1),
            ..Default::default()
        },
        vec![],
    )
        .into();
    let commands = vec![
        Event::MenuOpened { window_id: 0 },
        Event::Command {
            command: Command::PrintState,
        },
        Event::Command {
            command: Command::PrintState,
        },
    ];

    TestHarness::new()
        .with_config(config)
        .with_windows(2)
        .on_iteration(0, |world, _state| {
            assert_focused!(world, 0);
            // Move the active strip to x = -150 so 150px of the 500px window (30% > 10%) is off-screen.
            let strip_entity = world
                .query_filtered::<Entity, (With<LayoutStrip>, With<ActiveWorkspaceMarker>)>()
                .single(world)
                .expect("active strip");
            world.entity_mut(strip_entity).remove::<RepositionMarker>();
            world.get_mut::<Position>(strip_entity).unwrap().0.x = -150;
            let focused = find_window_entity(0, world);
            world.entity_mut(focused).remove::<RepositionMarker>();
            world.get_mut::<Position>(focused).unwrap().0.x = -150;
            world
                .get_mut::<Window>(focused)
                .unwrap()
                .reposition(Origin::new(-150, 0));

            let point = CGPoint { x: 100.0, y: 100.0 };
            world.write_message(Event::MouseDown {
                point,
                modifiers: Modifiers::empty(),
                button: MouseButton::Left,
                window_id: Some(0),
                clicks: 1,
                hold: None,
            });
            world.write_message(Event::MouseUp {
                point,
                modifiers: Modifiers::empty(),
                button: MouseButton::Left,
            });
        })
        .on_iteration(2, |world, _state| {
            let strip_entity = world
                .query_filtered::<Entity, (With<LayoutStrip>, With<ActiveWorkspaceMarker>)>()
                .single(world)
                .expect("active strip");
            let strip_target = world.get::<RepositionMarker>(strip_entity).map_or_else(
                || world.get::<Position>(strip_entity).unwrap().0.x,
                |r| r.0.x,
            );
            assert_eq!(
                strip_target, 0,
                "clicking a partially off-screen focused window must bring it fully into view"
            );
        })
        .run(commands);
}

#[test]
fn focus_follows_mouse_uses_final_sample_of_a_move_burst() {
    let config: Config = (
        MainOptions {
            focus_follows_mouse: Some(true),
            auto_center: Some(crate::config::AutoCenter::Off),
            ..Default::default()
        },
        vec![],
    )
        .into();
    let mut harness = TestHarness::new().with_config(config).with_windows(3);
    harness.run(vec![Event::MenuOpened { window_id: 0 }]);
    harness.advance(Duration::from_millis(200));
    assert_focused!(harness.world(), 0);

    let (center_1, center_2) = {
        let world = harness.world();
        let e1 = find_window_entity(1, world);
        let e2 = find_window_entity(2, world);
        (
            world.get::<Window>(e1).unwrap().frame().center(),
            world.get::<Window>(e2).unwrap().frame().center(),
        )
    };

    // Two consecutive MouseMoved samples in one pump coalesce to the final
    // sample, so focus-follows-mouse focuses window 2 (not window 1).
    let mut pumped = Vec::new();
    let mut motion = Vec::new();
    let mut pending_mouse = None;
    for (center, delta_y) in [(center_1, 4), (center_2, 0)] {
        crate::ecs::systems::push_pumped_event(
            Event::MouseMoved {
                point: CGPoint {
                    x: f64::from(center.x),
                    y: f64::from(center.y),
                },
                delta_y,
                timestamp: std::time::Instant::now(),
                modifiers: Modifiers::empty(),
            },
            &mut pending_mouse,
            &mut pumped,
            &mut motion,
        );
    }
    pumped.extend(pending_mouse.take());
    assert_eq!(pumped.len(), 1);
    assert_eq!(motion.len(), 2);

    harness.world().write_message_batch(pumped);
    harness.advance(Duration::from_millis(100));
    assert_focused!(harness.world(), 2);
}

#[test]
fn pump_flushes_mouse_move_before_non_input_window_resized() {
    let mut pumped = Vec::new();
    let mut motion = Vec::new();
    let mut pending_mouse = None;
    let raw = vec![
        Event::MouseMoved {
            point: CGPoint { x: 100.0, y: 100.0 },
            delta_y: 0,
            timestamp: std::time::Instant::now(),
            modifiers: Modifiers::empty(),
        },
        Event::WindowResized { window_id: 0 },
        Event::MouseMoved {
            point: CGPoint { x: 500.0, y: 100.0 },
            delta_y: 0,
            timestamp: std::time::Instant::now(),
            modifiers: Modifiers::LALT,
        },
    ];
    for event in raw {
        crate::ecs::systems::push_pumped_event(event, &mut pending_mouse, &mut pumped, &mut motion);
    }
    pumped.extend(pending_mouse.take());
    assert_eq!(
        pumped.len(),
        3,
        "a non-input WindowResized event must flush the earlier MouseMoved so modifier releases are not dropped"
    );
    assert!(matches!(
        pumped[0],
        Event::MouseMoved { modifiers, .. } if modifiers.is_empty()
    ));
    assert!(matches!(pumped[1], Event::WindowResized { window_id: 0 }));
    assert!(matches!(
        pumped[2],
        Event::MouseMoved { modifiers, .. } if modifiers == Modifiers::LALT
    ));
}

#[test]
fn dragging_from_partially_offscreen_window_into_neighbor_does_not_scroll_on_release() {
    use crate::ecs::layout::LayoutStrip;
    use crate::ecs::{ActiveWorkspaceMarker, Position, RepositionMarker};
    use crate::events::MouseButton;
    use bevy::ecs::entity::Entity;
    use bevy::ecs::query::With;

    let config: Config = (
        MainOptions {
            auto_center: Some(crate::config::AutoCenter::Off),
            window_hidden_ratio: Some(0.1),
            ..Default::default()
        },
        vec![],
    )
        .into();
    let commands = vec![
        Event::MenuOpened { window_id: 0 },
        Event::Command {
            command: Command::PrintState,
        },
        Event::Command {
            command: Command::PrintState,
        },
    ];

    TestHarness::new()
        .with_config(config)
        .with_windows(2)
        .on_iteration(0, |world, _state| {
            // Position strip at x = -150 so window 0 (width 500) is 30% off-screen left
            // while window 1 (x = 350..850) sits beside it on screen.
            let strip_entity = world
                .query_filtered::<Entity, (With<LayoutStrip>, With<ActiveWorkspaceMarker>)>()
                .single(world)
                .expect("active strip");
            world.entity_mut(strip_entity).remove::<RepositionMarker>();
            world.get_mut::<Position>(strip_entity).unwrap().0.x = -150;

            let win0 = find_window_entity(0, world);
            world.entity_mut(win0).remove::<RepositionMarker>();
            world.get_mut::<Position>(win0).unwrap().0.x = -150;
            world
                .get_mut::<Window>(win0)
                .unwrap()
                .reposition(Origin::new(-150, 0));

            let win1 = find_window_entity(1, world);
            world.entity_mut(win1).remove::<RepositionMarker>();
            world.get_mut::<Position>(win1).unwrap().0.x = 350;
            world
                .get_mut::<Window>(win1)
                .unwrap()
                .reposition(Origin::new(350, 0));

            // Press inside window 0's visible content area, drag across into window 1, and release.
            world.write_message(Event::MouseDown {
                point: CGPoint { x: 100.0, y: 100.0 },
                modifiers: Modifiers::empty(),
                button: MouseButton::Left,
                window_id: Some(0),
                clicks: 1,
                hold: None,
            });
            world.write_message(Event::MouseDragged {
                point: CGPoint { x: 500.0, y: 100.0 },
                delta_y: 0,
                timestamp: std::time::Instant::now(),
                modifiers: Modifiers::empty(),
                button: MouseButton::Left,
            });
            world.write_message(Event::MouseUp {
                point: CGPoint { x: 500.0, y: 100.0 },
                modifiers: Modifiers::empty(),
                button: MouseButton::Left,
            });
        })
        .on_iteration(2, |world, _state| {
            let strip_entity = world
                .query_filtered::<Entity, (With<LayoutStrip>, With<ActiveWorkspaceMarker>)>()
                .single(world)
                .expect("active strip");
            assert_eq!(
                world.get::<Position>(strip_entity).unwrap().0.x,
                -150,
                "releasing a drag outside the pressed window must not scroll the strip back to it"
            );
            assert!(
                world.get::<RepositionMarker>(strip_entity).is_none(),
                "releasing a drag outside the pressed window must not schedule a strip reposition"
            );
        })
        .run(commands);
}

#[test]
fn dragging_out_of_partially_offscreen_window_suppresses_trailing_focus_scroll() {
    use crate::ecs::layout::LayoutStrip;
    use crate::ecs::{ActiveWorkspaceMarker, Position, RepositionMarker};
    use crate::events::MouseButton;
    use bevy::ecs::entity::Entity;
    use bevy::ecs::query::With;

    let config: Config = (
        MainOptions {
            auto_center: Some(crate::config::AutoCenter::Off),
            window_hidden_ratio: Some(0.1),
            ..Default::default()
        },
        vec![],
    )
        .into();

    let mut harness = TestHarness::new().with_config(config).with_windows(2);
    harness.run(vec![
        Event::MenuOpened { window_id: 0 },
        Event::Command {
            command: Command::Window(Operation::Focus(Direction::East)),
        },
    ]);
    harness.advance(Duration::from_millis(200));
    assert_focused!(harness.world(), 1);

    // Position strip at x = -150 so window 0 is 30% off-screen left while window 1 is focused.
    {
        let world = harness.world();
        let strip_entity = world
            .query_filtered::<Entity, (With<LayoutStrip>, With<ActiveWorkspaceMarker>)>()
            .single(world)
            .expect("active strip");
        world.entity_mut(strip_entity).remove::<RepositionMarker>();
        world.get_mut::<Position>(strip_entity).unwrap().0.x = -150;

        let win0 = find_window_entity(0, world);
        world.entity_mut(win0).remove::<RepositionMarker>();
        world.get_mut::<Position>(win0).unwrap().0.x = -150;
        world
            .get_mut::<Window>(win0)
            .unwrap()
            .reposition(Origin::new(-150, 0));

        let win1 = find_window_entity(1, world);
        world.entity_mut(win1).remove::<RepositionMarker>();
        world.get_mut::<Position>(win1).unwrap().0.x = 350;
        world
            .get_mut::<Window>(win1)
            .unwrap()
            .reposition(Origin::new(350, 0));
    }

    // Press inside unfocused window 0, drag into focused window 1, and release.
    harness.world().write_message(Event::MouseDown {
        point: CGPoint { x: 100.0, y: 100.0 },
        modifiers: Modifiers::empty(),
        button: MouseButton::Left,
        window_id: Some(0),
        clicks: 1,
        hold: None,
    });
    harness.advance(Duration::from_millis(20));
    harness.world().write_message(Event::MouseDragged {
        point: CGPoint { x: 500.0, y: 100.0 },
        delta_y: 0,
        timestamp: std::time::Instant::now(),
        modifiers: Modifiers::empty(),
        button: MouseButton::Left,
    });
    harness.world().write_message(Event::MouseUp {
        point: CGPoint { x: 500.0, y: 100.0 },
        modifiers: Modifiers::empty(),
        button: MouseButton::Left,
    });
    harness.advance(Duration::from_millis(20));

    // macOS activates window 0 on mouse-up right after MouseUp arrives, and
    // app activation can deliver a duplicate WindowFocused alongside AX.
    harness.mock_state.focus_window(0);
    harness
        .world()
        .write_message(Event::WindowFocused { window_id: 0 });
    harness.advance(Duration::from_millis(20));
    harness
        .world()
        .write_message(Event::WindowFocused { window_id: 0 });
    harness.advance(Duration::from_millis(50));

    assert_focused!(harness.world(), 0);
    let world = harness.world();
    let strip_entity = world
        .query_filtered::<Entity, (With<LayoutStrip>, With<ActiveWorkspaceMarker>)>()
        .single(world)
        .expect("active strip");
    assert_eq!(
        world.get::<Position>(strip_entity).unwrap().0.x,
        -150,
        "trailing focus-on-mouse-up after a cross-window drag must not scroll the strip"
    );
    assert!(
        world.get::<RepositionMarker>(strip_entity).is_none(),
        "trailing focus-on-mouse-up after a cross-window drag must not schedule a strip reposition"
    );
}

#[test]
fn releasing_drag_in_window_padding_does_not_scroll_back() {
    use crate::ecs::layout::LayoutStrip;
    use crate::ecs::{ActiveWorkspaceMarker, Position, RepositionMarker};
    use crate::events::MouseButton;
    use bevy::ecs::entity::Entity;
    use bevy::ecs::query::With;

    let config: Config = (
        MainOptions {
            auto_center: Some(crate::config::AutoCenter::Off),
            window_hidden_ratio: Some(0.1),
            ..Default::default()
        },
        vec![],
    )
        .into();
    let commands = vec![
        Event::MenuOpened { window_id: 0 },
        Event::Command {
            command: Command::PrintState,
        },
        Event::Command {
            command: Command::PrintState,
        },
    ];

    TestHarness::new()
        .with_config(config)
        .with_windows(2)
        .on_iteration(0, |world, state| {
            let strip_entity = world
                .query_filtered::<Entity, (With<LayoutStrip>, With<ActiveWorkspaceMarker>)>()
                .single(world)
                .expect("active strip");
            world.entity_mut(strip_entity).remove::<RepositionMarker>();
            world.get_mut::<Position>(strip_entity).unwrap().0.x = -150;

            let win0 = find_window_entity(0, world);
            world.entity_mut(win0).remove::<RepositionMarker>();
            world.get_mut::<Position>(win0).unwrap().0.x = -150;
            world
                .get_mut::<Window>(win0)
                .unwrap()
                .reposition(Origin::new(-150, 0));

            let padded_frame = world.get::<Window>(win0).unwrap().frame();
            let shown_right = padded_frame.max.x - 20;
            // Shrink the OS/WindowServer shown frame by 20px of padding on the right
            // while keeping the engine's tracked frame padded.
            state.update_window(0, |window| {
                window.frame = IRect::new(
                    padded_frame.min.x + 20,
                    padded_frame.min.y,
                    shown_right,
                    padded_frame.max.y,
                );
            });
            let release_pt = Origin::new(shown_right + 5, 100);
            assert!(
                padded_frame.contains(release_pt),
                "release point must lie inside the padded frame"
            );
            // Press inside window 0, release in its right padding outside its shown bounds.
            world.write_message(Event::MouseDown {
                point: CGPoint { x: 100.0, y: 100.0 },
                modifiers: Modifiers::empty(),
                button: MouseButton::Left,
                window_id: Some(0),
                clicks: 1,
                hold: None,
            });
            world.write_message(Event::MouseUp {
                point: CGPoint {
                    x: f64::from(release_pt.x),
                    y: f64::from(release_pt.y),
                },
                modifiers: Modifiers::empty(),
                button: MouseButton::Left,
            });
        })
        .on_iteration(2, |world, _state| {
            let strip_entity = world
                .query_filtered::<Entity, (With<LayoutStrip>, With<ActiveWorkspaceMarker>)>()
                .single(world)
                .expect("active strip");
            assert_eq!(
                world.get::<Position>(strip_entity).unwrap().0.x,
                -150,
                "releasing in window padding outside shown bounds must not scroll back"
            );
            assert!(
                world.get::<RepositionMarker>(strip_entity).is_none(),
                "releasing in window padding must not schedule a strip reposition"
            );
        })
        .run(commands);
}

/// Hovering a window that belongs to a hidden (non-active, non-selected)
/// workspace must not yank focus to it, whether the hidden window is
/// stationary or sliding with a `RepositionMarker`. Visible workspaces on
/// secondary displays (`SelectedVirtualMarker`) and floating windows (in no
/// strip) must remain focusable on hover.
fn send_mouse_hover(harness: &mut TestHarness, point: Origin) {
    harness.advance(Duration::from_millis(100));
    harness.world().write_message(Event::MouseMoved {
        point: CGPoint {
            x: f64::from(point.x),
            y: f64::from(point.y),
        },
        delta_y: 0,
        timestamp: std::time::Instant::now(),
        modifiers: Modifiers::empty(),
    });
    harness.advance(Duration::from_millis(50));
}

#[test]
fn mouse_focus_ignores_windows_in_hidden_workspace() {
    use crate::config::WindowParams;
    use crate::ecs::layout::LayoutStrip;
    use crate::ecs::{ActiveWorkspaceMarker, RepositionMarker, SelectedVirtualMarker};
    use bevy::ecs::hierarchy::ChildOf;
    use bevy::ecs::query::With;

    let mut floating_rule = WindowParams::new("float", None);
    floating_rule.floating = Some(true);
    let config: Config = (
        MainOptions {
            focus_follows_mouse: Some(true),
            mouse_follows_focus: Some(false),
            ..Default::default()
        },
        vec![floating_rule],
    )
        .into();

    let ext_bounds = IRect::new(
        TEST_DISPLAY_WIDTH,
        0,
        TEST_DISPLAY_WIDTH + EXT_DISPLAY_WIDTH,
        EXT_DISPLAY_HEIGHT,
    );
    let mut harness = TestHarness::new()
        .with_config(config)
        .with_display(EXT_DISPLAY_ID, ext_bounds, vec![EXT_WORKSPACE_ID])
        .with_windows(2)
        .with_workspace_window(2, EXT_WORKSPACE_ID, |window| {
            window.frame = IRect::new(
                TEST_DISPLAY_WIDTH + 50,
                TEST_MENUBAR_HEIGHT,
                TEST_DISPLAY_WIDTH + 450,
                TEST_MENUBAR_HEIGHT + 400,
            );
        })
        .with_workspace_window(3, TEST_WORKSPACE_ID, |window| {
            window.title = "float".to_string();
            window.frame = IRect::new(750, 100, 980, 350);
        });
    harness.settle();
    assert_focused!(harness.world(), 0);

    // Move window 1 out of the active strip into a hidden strip (neither
    // ActiveWorkspaceMarker nor SelectedVirtualMarker) on an inactive space.
    let hidden_entity = find_window_entity(1, harness.world());
    let primary_display = harness
        .world()
        .query_filtered::<&ChildOf, (With<LayoutStrip>, With<ActiveWorkspaceMarker>)>()
        .single(harness.world())
        .expect("active strip parent")
        .parent();
    harness
        .world()
        .query_filtered::<&mut LayoutStrip, With<ActiveWorkspaceMarker>>()
        .single_mut(harness.world())
        .expect("active strip")
        .remove(hidden_entity);
    let mut hidden_strip = LayoutStrip::new(99, 0);
    hidden_strip.append(hidden_entity);
    let hidden_strip_entity = harness
        .world()
        .spawn((hidden_strip, ChildOf(primary_display)))
        .id();
    assert!(
        harness
            .world()
            .get::<ActiveWorkspaceMarker>(hidden_strip_entity)
            .is_none()
            && harness
                .world()
                .get::<SelectedVirtualMarker>(hidden_strip_entity)
                .is_none(),
        "hidden strip must lack both ActiveWorkspaceMarker and SelectedVirtualMarker"
    );

    // Place hidden window 1 in an uncovered region of the primary display,
    // disjoint from window 0 (0..400) and floating window 3 (750..980).
    let hidden_rect = IRect::new(450, 100, 700, 350);
    harness.mock_state.update_window(1, |w| {
        w.frame = hidden_rect;
    });
    harness.world().entity_mut(hidden_entity).insert((
        crate::ecs::Position(hidden_rect.min),
        crate::ecs::Bounds(hidden_rect.size()),
    ));
    harness.advance(Duration::from_millis(100));

    // 1. Stationary hidden-workspace window must not steal focus on hover.
    send_mouse_hover(&mut harness, hidden_rect.center());
    assert_focused!(harness.world(), 0);

    // 2. Sliding hidden-workspace window (with RepositionMarker) must not steal focus either.
    harness
        .world()
        .entity_mut(hidden_entity)
        .insert(RepositionMarker(Origin::new(450, 120)));
    send_mouse_hover(&mut harness, hidden_rect.center());
    assert_focused!(harness.world(), 0);

    // 3. Visible secondary-display window (SelectedVirtualMarker) still focuses on hover.
    let ext_center = Origin::new(TEST_DISPLAY_WIDTH + 200, TEST_MENUBAR_HEIGHT + 200);
    send_mouse_hover(&mut harness, ext_center);
    assert_focused!(harness.world(), 2);

    // 4. Floating window (in no strip) still focuses on hover.
    send_mouse_hover(&mut harness, Origin::new(865, 225));
    assert_focused!(harness.world(), 3);
}
