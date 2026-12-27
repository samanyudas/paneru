use std::time::Duration;

use crate::commands::{Command, Direction, Operation, ResizeDirection, Side};
use crate::config::{
    Config, InitialWindowWidth, InitialWindowWidthMode, MainOptions, WindowParams,
};
use crate::ecs::layout::LayoutStrip;
use crate::ecs::{ActiveWorkspaceMarker, SpawnWindowTrigger};
use crate::events::{DestroySource, Event};
use crate::{assert_focused, assert_window_at, assert_window_size};
use bevy::math::IRect;
use bevy::prelude::*;

use super::*;

#[test]
fn application_termination_keeps_focused_survivor_inside_viewport() {
    let options = MainOptions {
        focus_follows_mouse: Some(false),
        padding_left: Some(4),
        padding_right: Some(4),
        padding_top: Some(4),
        padding_bottom: Some(4),
        ..MainOptions::default()
    };
    let mut params = WindowParams::new(".*", None);
    params.horizontal_padding = Some(4);
    params.vertical_padding = Some(4);
    let config: Config = (options, vec![params]).into();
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

    let viewport = IRect::new(4, TEST_MENUBAR_HEIGHT + 4, TEST_DISPLAY_WIDTH - 4, 764);
    let initial = state.create_window(3).frame();
    assert!(viewport.contains(initial.min) && initial.max.cmple(viewport.max).all());
    crate::assert_focused!(harness.world(), 3);
    assert_eq!(state.focused_window_id(4), Some(3));

    for pid in 1..=3 {
        harness.run(vec![Event::ApplicationTerminated {
            psn: crate::platform::ProcessSerialNumber { high: 0, low: pid },
        }]);
        let world = harness.world();
        assert!(
            world
                .query::<&crate::manager::Window>()
                .iter(world)
                .all(|w| { w.id() != i32::try_from(pid).expect("small process ID") - 1 })
        );
        crate::assert_focused!(world, 3);
        assert_eq!(state.focused_window_id(4), Some(3));
    }

    let final_frame = state.create_window(3).frame();
    assert_eq!(
        final_frame.size(),
        initial.size(),
        "D must retain its native size"
    );
    assert!(
        final_frame.min.cmpge(viewport.min).all() && final_frame.max.cmple(viewport.max).all(),
        "focused survivor native frame {final_frame:?} must fit usable viewport {viewport:?}; initial native frame {initial:?}"
    );
}

#[test]
fn new_window_starts_at_complement_of_focused_width() {
    let mut params = WindowParams::new(".*", None);
    params.width = Some(InitialWindowWidth::Mode(
        InitialWindowWidthMode::ComplementFocused,
    ));
    let config: Config = (MainOptions::default(), vec![params]).into();

    TestHarness::new()
        .with_windows(1)
        .with_focused_window(0)
        .on_iteration(0, move |world, state| {
            world.insert_resource(config.clone());
            let frame = IRect::new(0, 0, TEST_WINDOW_WIDTH, TEST_WINDOW_HEIGHT);
            let window = state.spawn_window(TEST_PROCESS_ID, TEST_WORKSPACE_ID, 1, frame);
            world.trigger(SpawnWindowTrigger(vec![window]));
        })
        .on_iteration(1, |world, _state| {
            assert_window_size!(world, 0, TEST_WINDOW_WIDTH, 748);
            assert_window_size!(world, 1, TEST_DISPLAY_WIDTH - TEST_WINDOW_WIDTH, 748);
        })
        .run(vec![
            Event::MenuOpened { window_id: 0 },
            Event::Command {
                command: Command::PrintState,
            },
        ]);
}

#[test]
fn new_window_starts_full_width_after_full_width_focus() {
    let mut fixed = WindowParams::new(".*", None);
    fixed.width = Some(InitialWindowWidth::Ratio(1.0));
    let fixed_config: Config = (MainOptions::default(), vec![fixed]).into();

    let mut dynamic = WindowParams::new(".*", None);
    dynamic.width = Some(InitialWindowWidth::Mode(
        InitialWindowWidthMode::ComplementFocused,
    ));
    let dynamic_config: Config = (MainOptions::default(), vec![dynamic]).into();

    TestHarness::new()
        .with_config(fixed_config)
        .with_windows(1)
        .with_focused_window(0)
        .on_iteration(0, move |world, state| {
            assert_window_size!(world, 0, TEST_DISPLAY_WIDTH, 748);
            world.insert_resource(dynamic_config.clone());
            let frame = IRect::new(0, 0, TEST_WINDOW_WIDTH, TEST_WINDOW_HEIGHT);
            let window = state.spawn_window(TEST_PROCESS_ID, TEST_WORKSPACE_ID, 1, frame);
            world.trigger(SpawnWindowTrigger(vec![window]));
        })
        .on_iteration(1, |world, _state| {
            assert_window_size!(world, 1, TEST_DISPLAY_WIDTH, 748);
        })
        .run(vec![
            Event::MenuOpened { window_id: 0 },
            Event::Command {
                command: Command::PrintState,
            },
        ]);
}

/// A rule's width is a share of the tiling area inside the edge padding, as
/// the preset widths are. (miri#464)
#[test]
fn configured_width_uses_the_tiling_area_inside_edge_padding() {
    let options = MainOptions {
        padding_left: Some(20),
        padding_right: Some(30),
        ..MainOptions::default()
    };
    let mut params = WindowParams::new(".*", None);
    params.width = Some(InitialWindowWidth::Ratio(0.5));
    let config: Config = (options, vec![params]).into();

    TestHarness::new()
        .with_config(config)
        .with_windows(1)
        .on_iteration(0, |world, state| {
            let frame = IRect::new(0, 0, TEST_WINDOW_WIDTH, TEST_WINDOW_HEIGHT);
            let window = state.spawn_window(TEST_PROCESS_ID, TEST_WORKSPACE_ID, 1, frame);
            world.trigger(SpawnWindowTrigger(vec![window]));
        })
        .on_iteration(1, |world, _state| {
            assert_window_size!(world, 1, (TEST_DISPLAY_WIDTH - 50) / 2, 748);
        })
        .run(vec![
            Event::MenuOpened { window_id: 0 },
            Event::Command {
                command: Command::PrintState,
            },
        ]);
}

#[test]
fn test_window_shuffle() {
    const PADDING_LEFT: u16 = 3;
    const PADDING_RIGHT: u16 = 5;
    const PADDING_TOP: u16 = 7;
    const PADDING_BOTTOM: u16 = 9;
    const SLIVER_WIDTH: u16 = 5;

    let commands = vec![
        Event::MenuOpened { window_id: 0 }, // 0
        Event::Command {
            command: Command::PrintState,
        },
        Event::Command {
            command: Command::Window(Operation::Focus(Direction::Last)),
        }, // 2
        Event::Command {
            command: Command::Window(Operation::Focus(Direction::First)),
        }, // 3
        Event::Command {
            command: Command::Window(Operation::Focus(Direction::East)),
        }, // 4
        Event::Command {
            command: Command::Window(Operation::Stack(Side::West)),
        }, // 5
        Event::Command {
            command: Command::Window(Operation::Center),
        }, // 6
        Event::Command {
            command: Command::Window(Operation::Focus(Direction::East)),
        }, // 7
        Event::Command {
            command: Command::Window(Operation::Stack(Side::West)),
        }, // 8
        Event::Command {
            command: Command::Window(Operation::Center),
        }, // 9
        Event::Command {
            command: Command::PrintState,
        }, // 10
    ];

    // Logical width includes padding expansion on each side.
    let logical_width = TEST_WINDOW_WIDTH;
    let top_edge = TEST_MENUBAR_HEIGHT + i32::from(PADDING_TOP);
    let left_edge = i32::from(PADDING_LEFT);
    let right_edge = TEST_DISPLAY_WIDTH - i32::from(PADDING_RIGHT);
    let offscreen_right = right_edge - i32::from(SLIVER_WIDTH) + i32::from(PADDING_RIGHT);
    let offscreen_left =
        left_edge - logical_width + i32::from(SLIVER_WIDTH) - i32::from(PADDING_LEFT);
    let centered = (TEST_DISPLAY_WIDTH - logical_width) / 2;

    let mut params = WindowParams::new(".*", None);
    params.vertical_padding = Some(3);
    params.horizontal_padding = Some(2);
    let config: Config = (
        MainOptions {
            padding_left: Some(PADDING_LEFT),
            padding_right: Some(PADDING_RIGHT),
            padding_top: Some(PADDING_TOP),
            padding_bottom: Some(PADDING_BOTTOM),
            ..Default::default()
        },
        vec![params],
    )
        .into();

    TestHarness::new()
        .with_config(config)
        .with_windows(5)
        .on_iteration(2, move |world, _state| {
            assert_window_at!(world, 0, offscreen_left, top_edge);
            assert_window_at!(world, 1, offscreen_left, top_edge);
            assert_window_at!(world, 2, right_edge - 3 * logical_width, top_edge);
            assert_window_at!(world, 3, right_edge - 2 * logical_width, top_edge);
            assert_window_at!(world, 4, right_edge - logical_width, top_edge);
        })
        .on_iteration(3, move |world, _state| {
            assert_window_at!(world, 0, left_edge, top_edge);
            assert_window_at!(world, 1, left_edge + logical_width, top_edge);
            assert_window_at!(world, 2, left_edge + 2 * logical_width, top_edge);
            assert_window_at!(world, 3, offscreen_right, top_edge);
            assert_window_at!(world, 4, offscreen_right, top_edge);
        })
        .on_iteration(6, move |world, _state| {
            assert_window_at!(world, 0, centered, top_edge);
            assert_window_at!(world, 1, centered, 393);
            assert_window_at!(world, 2, centered + logical_width, top_edge);
            assert_window_at!(world, 3, offscreen_right, top_edge);
            assert_window_at!(world, 4, offscreen_right, top_edge);
        })
        .on_iteration(10, move |world, _state| {
            assert_window_at!(world, 0, centered, top_edge);
            assert_window_at!(world, 1, centered, 271);
            assert_window_at!(world, 2, centered, 515);
            assert_window_at!(world, 3, centered + logical_width, top_edge);
            assert_window_at!(world, 4, offscreen_right, top_edge);
        })
        .run(commands);
}

#[test]
fn test_window_balance() {
    let commands = vec![
        Event::MenuOpened { window_id: 0 },
        Event::Command {
            command: Command::Window(Operation::Resize(ResizeDirection::Grow)),
        },
        Event::Command {
            command: Command::Window(Operation::Balance),
        },
    ];

    TestHarness::new()
        .with_windows(3)
        .on_iteration(1, |world, _state| {
            // After grow, window 0 should be 512 (50% of 1024).
            assert_window_size!(world, 0, 512, 748);
        })
        .on_iteration(2, |world, _state| {
            // After balance, all windows should match window 0's width.
            assert_window_size!(world, 0, 512, 748);
            assert_window_size!(world, 1, 512, 748);
            assert_window_size!(world, 2, 512, 748);
        })
        .run(commands);
}

#[test]
fn test_startup_windows() {
    let commands = vec![
        Event::MenuOpened { window_id: 0 },
        Event::Command {
            command: Command::Window(Operation::Focus(Direction::East)),
        },
        Event::Command {
            command: Command::Window(Operation::Focus(Direction::East)),
        },
        Event::Command {
            command: Command::Window(Operation::Focus(Direction::First)),
        },
        Event::Command {
            command: Command::PrintState,
        },
    ];

    TestHarness::new()
        .with_windows(5)
        .on_iteration(4, |world, _state| {
            assert_window_at!(world, 0, 0, TEST_MENUBAR_HEIGHT);
            assert_window_at!(world, 1, 400, TEST_MENUBAR_HEIGHT);
            assert_window_at!(world, 2, 800, TEST_MENUBAR_HEIGHT);
        })
        .run(commands);
}

#[test]
fn test_window_resize_grow_and_shrink_cycle() {
    let commands = vec![
        Event::MenuOpened { window_id: 0 },
        Event::Command {
            command: Command::Window(Operation::Resize(ResizeDirection::Grow)),
        },
        Event::Command {
            command: Command::Window(Operation::Resize(ResizeDirection::Grow)),
        },
        Event::Command {
            command: Command::Window(Operation::Resize(ResizeDirection::Grow)),
        },
        Event::Command {
            command: Command::Window(Operation::Resize(ResizeDirection::Shrink)),
        },
    ];

    let config: Config = (
        MainOptions {
            preset_column_widths: vec![0.25, 0.5, 0.75],
            continuous_swipe: Some(false),
            ..Default::default()
        },
        vec![],
    )
        .into();

    TestHarness::new()
        .with_config(config)
        .with_windows(1)
        .on_iteration(1, |world, _state| {
            assert_window_size!(world, 0, 512, 748);
        })
        .on_iteration(2, |world, _state| {
            assert_window_size!(world, 0, 768, 748);
        })
        .on_iteration(3, |world, _state| {
            assert_window_size!(world, 0, 256, 748);
        })
        .on_iteration(4, |world, _state| {
            assert_window_size!(world, 0, 768, 748);
        })
        .run(commands);
}

/// Stacks two windows, then cycles the focused one's height through the
/// presets. The window above it — the only neighbour, since the focused one is
/// last in the stack — absorbs the whole difference, and the column keeps
/// filling the viewport.
#[test]
fn test_window_vertical_resize_grow_and_shrink_cycle() {
    // The viewport is `TEST_DISPLAY_HEIGHT - TEST_MENUBAR_HEIGHT` tall and the
    // two stacked windows split it evenly to start with.
    const VIEWPORT_HEIGHT: i32 = TEST_DISPLAY_HEIGHT - TEST_MENUBAR_HEIGHT;

    let commands = vec![
        Event::MenuOpened { window_id: 0 }, // 0
        Event::Command {
            command: Command::Window(Operation::Focus(Direction::First)),
        }, // 1
        Event::Command {
            command: Command::Window(Operation::Focus(Direction::East)),
        }, // 2
        Event::Command {
            command: Command::Window(Operation::Stack(Side::West)),
        }, // 3
        Event::Command {
            command: Command::Window(Operation::ResizeVertical(ResizeDirection::Grow)),
        }, // 4
        Event::Command {
            command: Command::Window(Operation::ResizeVertical(ResizeDirection::Grow)),
        }, // 5
        Event::Command {
            command: Command::Window(Operation::ResizeVertical(ResizeDirection::Shrink)),
        }, // 6
    ];

    let config: Config = (
        MainOptions {
            preset_stack_heights: vec![0.3, 0.5, 0.7],
            ..Default::default()
        },
        vec![],
    )
        .into();

    TestHarness::new()
        .with_config(config)
        .with_windows(2)
        .on_iteration(3, |world, _state| {
            assert_window_size!(world, 0, TEST_WINDOW_WIDTH, VIEWPORT_HEIGHT / 2);
            assert_window_size!(world, 1, TEST_WINDOW_WIDTH, VIEWPORT_HEIGHT / 2);
        })
        .on_iteration(4, |world, _state| {
            // 0.7 of the viewport, with window 0 giving up exactly the delta.
            assert_window_size!(world, 1, TEST_WINDOW_WIDTH, 524);
            assert_window_size!(world, 0, TEST_WINDOW_WIDTH, VIEWPORT_HEIGHT - 524);
        })
        .on_iteration(5, |world, _state| {
            // Past the last preset, so it cycles back to the smallest.
            assert_window_size!(world, 1, TEST_WINDOW_WIDTH, 224);
            assert_window_size!(world, 0, TEST_WINDOW_WIDTH, VIEWPORT_HEIGHT - 224);
        })
        .on_iteration(6, |world, _state| {
            // Below the smallest preset, so shrinking cycles to the largest.
            assert_window_size!(world, 1, TEST_WINDOW_WIDTH, 524);
            assert_window_size!(world, 0, TEST_WINDOW_WIDTH, VIEWPORT_HEIGHT - 524);
        })
        .run(commands);
}

/// A preset that would starve the neighbour is clamped to leave it the minimum
/// window height, rather than letting the binpacker average the column.
#[test]
fn test_window_vertical_resize_leaves_the_neighbour_its_minimum() {
    const VIEWPORT_HEIGHT: i32 = TEST_DISPLAY_HEIGHT - TEST_MENUBAR_HEIGHT;
    const MIN_WINDOW_HEIGHT: i32 = 200;

    let commands = vec![
        Event::MenuOpened { window_id: 0 },
        Event::Command {
            command: Command::Window(Operation::Focus(Direction::First)),
        },
        Event::Command {
            command: Command::Window(Operation::Focus(Direction::East)),
        },
        Event::Command {
            command: Command::Window(Operation::Stack(Side::West)),
        },
        Event::Command {
            command: Command::Window(Operation::ResizeVertical(ResizeDirection::Grow)),
        },
    ];

    let config: Config = (
        MainOptions {
            // 0.9 of the viewport would leave the neighbour 75px.
            preset_stack_heights: vec![0.5, 0.9],
            ..Default::default()
        },
        vec![],
    )
        .into();

    TestHarness::new()
        .with_config(config)
        .with_windows(2)
        .on_iteration(4, |world, _state| {
            assert_window_size!(
                world,
                1,
                TEST_WINDOW_WIDTH,
                VIEWPORT_HEIGHT - MIN_WINDOW_HEIGHT
            );
            assert_window_size!(world, 0, TEST_WINDOW_WIDTH, MIN_WINDOW_HEIGHT);
        })
        .run(commands);
}

/// Outside a stack the binpacker always stretches a column's lone member to the
/// full viewport, so the command is a no-op there.
#[test]
fn test_window_vertical_resize_is_a_noop_outside_a_stack() {
    const VIEWPORT_HEIGHT: i32 = TEST_DISPLAY_HEIGHT - TEST_MENUBAR_HEIGHT;

    let commands = vec![
        Event::MenuOpened { window_id: 0 },
        Event::Command {
            command: Command::Window(Operation::ResizeVertical(ResizeDirection::Shrink)),
        },
    ];

    let config: Config = (
        MainOptions {
            preset_stack_heights: vec![0.3, 0.5, 0.7],
            ..Default::default()
        },
        vec![],
    )
        .into();

    TestHarness::new()
        .with_config(config)
        .with_windows(2)
        .on_iteration(1, |world, _state| {
            assert_window_size!(world, 0, TEST_WINDOW_WIDTH, VIEWPORT_HEIGHT);
            assert_window_size!(world, 1, TEST_WINDOW_WIDTH, VIEWPORT_HEIGHT);
        })
        .run(commands);
}

fn step(operation: fn(ResizeDirection) -> Operation, direction: ResizeDirection) -> Event {
    Event::Command {
        command: Command::Window(operation(direction)),
    }
}

/// The width steps by `window_resize_step` of the display, stops at the full
/// display width and at one step, and never wraps around.
#[test]
fn test_window_step_resize_changes_width_by_the_step_without_wrapping() {
    use ResizeDirection::{Grow, Shrink};

    let commands = vec![
        Event::MenuOpened { window_id: 0 },
        step(Operation::ResizeStep, Grow),
        step(Operation::ResizeStep, Grow),
        step(Operation::ResizeStep, Grow),
        step(Operation::ResizeStep, Grow),
        step(Operation::ResizeStep, Shrink),
        step(Operation::ResizeStep, Shrink),
        step(Operation::ResizeStep, Shrink),
        step(Operation::ResizeStep, Shrink),
    ];

    // A quarter of the 1024px display is 256px.
    let config: Config = (
        MainOptions {
            window_resize_step: Some(0.25),
            ..Default::default()
        },
        vec![],
    )
        .into();

    let widths = [656, 912, 1024, 1024, 768, 512, 256, 256];
    let mut harness = TestHarness::new().with_config(config).with_windows(1);
    for (index, width) in widths.into_iter().enumerate() {
        harness = harness.on_iteration(index + 1, move |world, _state| {
            assert_window_size!(world, 0, width, 748);
        });
    }
    harness.run(commands);
}

/// The default step is five percentage points of the display width.
#[test]
fn test_window_step_resize_defaults_to_five_points() {
    TestHarness::new()
        .with_windows(1)
        .on_iteration(1, |world, _state| {
            // 400px is 39.0625% of 1024px, and 44.0625% is 451.2px.
            assert_window_size!(world, 0, 451, 748);
        })
        .on_iteration(2, |world, _state| {
            assert_window_size!(world, 0, 400, 748);
        })
        .run(vec![
            Event::MenuOpened { window_id: 0 },
            step(Operation::ResizeStep, ResizeDirection::Grow),
            step(Operation::ResizeStep, ResizeDirection::Shrink),
        ]);
}

#[test]
fn test_step_grow_then_shrink_keeps_a_fitting_strip_at_viewport_edges() {
    for focused in [0, 1] {
        let options = MainOptions {
            auto_center: Some(crate::config::AutoCenter::Off),
            continuous_swipe: Some(true),
            animation_speed: Some(10000.0),
            ..Default::default()
        };
        let mut params = WindowParams::new(".*", None);
        params.width = Some(InitialWindowWidth::Ratio(0.5));
        let config: Config = (options, vec![params]).into();

        TestHarness::new()
            .with_config(config)
            .with_windows(2)
            .with_focused_window(focused)
            .on_iteration(0, |world, _state| {
                assert_window_at!(world, 0, 0, TEST_MENUBAR_HEIGHT);
                assert_window_size!(world, 0, 512, 748);
            })
            .on_iteration(2, move |world, _state| {
                assert_window_size!(world, focused, 563, 748);
            })
            .on_iteration(3, |world, _state| {
                assert_window_size!(world, 0, 512, 748);
                assert_window_at!(world, 0, 0, TEST_MENUBAR_HEIGHT);
                assert_window_at!(world, 1, 512, TEST_MENUBAR_HEIGHT);
            })
            .run(vec![
                Event::MenuOpened { window_id: focused },
                Event::Command {
                    command: Command::Window(Operation::Focus(if focused == 0 {
                        Direction::First
                    } else {
                        Direction::Last
                    })),
                },
                step(Operation::ResizeStep, ResizeDirection::Grow),
                step(Operation::ResizeStep, ResizeDirection::Shrink),
            ]);
    }
}

#[test]
fn test_rapid_step_resize_keeps_the_right_edge_during_animation() {
    let options = MainOptions {
        auto_center: Some(crate::config::AutoCenter::Off),
        continuous_swipe: Some(true),
        animation_speed: Some(30.0),
        ..Default::default()
    };
    let mut params = WindowParams::new(".*", None);
    params.width = Some(InitialWindowWidth::Ratio(0.5));
    let config: Config = (options, vec![params]).into();
    let mut harness = TestHarness::new().with_config(config).with_windows(2);
    harness.run(vec![
        Event::MenuOpened { window_id: 0 },
        Event::Command {
            command: Command::Window(Operation::Focus(Direction::Last)),
        },
    ]);
    for direction in [
        ResizeDirection::Grow,
        ResizeDirection::Grow,
        ResizeDirection::Grow,
        ResizeDirection::Shrink,
        ResizeDirection::Shrink,
        ResizeDirection::Shrink,
    ] {
        harness
            .app
            .world_mut()
            .write_message(step(Operation::ResizeStep, direction));
        harness.advance(Duration::from_millis(20));
    }
    harness.advance(Duration::from_secs(3));
    assert_window_size!(harness.world(), 1, 512, 748);
    assert_window_at!(harness.world(), 0, 0, TEST_MENUBAR_HEIGHT);
    assert_window_at!(harness.world(), 1, 512, TEST_MENUBAR_HEIGHT);
}

/// In a stack, the height steps by `window_resize_step` of the display, the
/// neighbour absorbs the difference, and the neighbour keeps its minimum.
#[test]
fn test_window_vertical_step_resize_changes_height_by_the_step() {
    use ResizeDirection::{Grow, Shrink};
    const VIEWPORT_HEIGHT: i32 = TEST_DISPLAY_HEIGHT - TEST_MENUBAR_HEIGHT;

    let commands = vec![
        Event::MenuOpened { window_id: 0 },
        Event::Command {
            command: Command::Window(Operation::Focus(Direction::First)),
        },
        Event::Command {
            command: Command::Window(Operation::Focus(Direction::East)),
        },
        Event::Command {
            command: Command::Window(Operation::Stack(Side::West)),
        },
        step(Operation::ResizeVerticalStep, Grow),
        step(Operation::ResizeVerticalStep, Shrink),
        step(Operation::ResizeVerticalStep, Grow),
        step(Operation::ResizeVerticalStep, Grow),
        step(Operation::ResizeVerticalStep, Grow),
        step(Operation::ResizeVerticalStep, Grow),
    ];

    // A tenth of the 748px viewport is 74.8px.
    let config: Config = (
        MainOptions {
            window_resize_step: Some(0.1),
            ..Default::default()
        },
        vec![],
    )
        .into();

    // 548 leaves the neighbour its 200px minimum.
    let heights = [449, 374, 449, 524, 548, 548];
    let mut harness = TestHarness::new()
        .with_config(config)
        .with_windows(2)
        .on_iteration(3, |world, _state| {
            assert_window_size!(world, 1, TEST_WINDOW_WIDTH, VIEWPORT_HEIGHT / 2);
        });
    for (index, height) in heights.into_iter().enumerate() {
        harness = harness.on_iteration(index + 4, move |world, _state| {
            assert_window_size!(world, 1, TEST_WINDOW_WIDTH, height);
            assert_window_size!(world, 0, TEST_WINDOW_WIDTH, VIEWPORT_HEIGHT - height);
        });
    }
    harness.run(commands);
}

#[test]
fn test_lower_stacked_window_grows_to_its_requested_native_height() {
    const VIEWPORT_HEIGHT: i32 = TEST_DISPLAY_HEIGHT - TEST_MENUBAR_HEIGHT;
    let config: Config = (
        MainOptions {
            window_resize_step: Some(0.1),
            animation_speed: Some(10000.0),
            ..Default::default()
        },
        vec![],
    )
        .into();

    for accepted_growth in [0, 20] {
        TestHarness::new()
            .with_config(config.clone())
            .with_windows(2)
            .on_iteration(3, move |world, state| {
                crate::assert_focused!(world, 1);
                let frame = state.create_window(1).frame();
                assert_eq!(frame.height(), VIEWPORT_HEIGHT / 2);
                assert_eq!(frame.max.y, TEST_DISPLAY_HEIGHT);
                state.update_window(1, |window| {
                    window.resize_bottom_limit = Some(TEST_DISPLAY_HEIGHT + accepted_growth);
                });
            })
            .on_iteration(4, |_world, state| {
                let frame = state.create_window(1).frame();
                assert_eq!(frame.height(), 449);
                assert_eq!(frame.max.y, TEST_DISPLAY_HEIGHT);
            })
            .on_iteration(5, |_world, state| {
                let frame = state.create_window(1).frame();
                assert_eq!(frame.height(), VIEWPORT_HEIGHT / 2);
                assert_eq!(frame.max.y, TEST_DISPLAY_HEIGHT);
            })
            .run(vec![
                Event::MenuOpened { window_id: 0 },
                Event::Command {
                    command: Command::Window(Operation::Focus(Direction::First)),
                },
                Event::Command {
                    command: Command::Window(Operation::Focus(Direction::East)),
                },
                Event::Command {
                    command: Command::Window(Operation::Stack(Side::West)),
                },
                step(Operation::ResizeVerticalStep, ResizeDirection::Grow),
                step(Operation::ResizeVerticalStep, ResizeDirection::Shrink),
            ]);
    }
}

fn native_height_harness(animation_speed: f64) -> TestHarness {
    let config: Config = (
        MainOptions {
            window_resize_step: Some(0.1),
            animation_speed: Some(animation_speed),
            ..Default::default()
        },
        vec![],
    )
        .into();
    let mut harness = TestHarness::new().with_config(config).with_windows(2);
    harness.run(vec![
        Event::MenuOpened { window_id: 0 },
        Event::Command {
            command: Command::Window(Operation::Focus(Direction::First)),
        },
        Event::Command {
            command: Command::Window(Operation::Focus(Direction::East)),
        },
        Event::Command {
            command: Command::Window(Operation::Stack(Side::West)),
        },
    ]);
    harness.advance(Duration::from_secs(2));
    harness.mock_state.update_window(1, |window| {
        window.resize_bottom_limit = Some(TEST_DISPLAY_HEIGHT);
    });
    harness
}

#[test]
fn test_native_height_verification_waits_for_layout_after_final_size_tick() {
    use crate::ecs::{Bounds, RepositionMarker, ResizeMarker, VerifyWindowSize};
    for accepted_growth in [0, 20] {
        let mut harness = native_height_harness(10000.0);
        harness.mock_state.update_window(1, |window| {
            window.resize_bottom_limit = Some(TEST_DISPLAY_HEIGHT + accepted_growth);
        });
        let entity = find_window_entity(1, harness.world());
        harness
            .world()
            .write_message(step(Operation::ResizeVerticalStep, ResizeDirection::Grow));
        harness.advance(Duration::from_millis(20));
        assert!(harness.world().get::<ResizeMarker>(entity).is_none());
        assert!(harness.world().get::<RepositionMarker>(entity).is_none());
        assert!(harness.world().get::<VerifyWindowSize>(entity).is_some());
        assert_eq!(harness.world().get::<Bounds>(entity).unwrap().0.y, 449);
        assert_eq!(
            harness.mock_state.create_window(1).frame().height(),
            374 + accepted_growth
        );
        harness
            .world()
            .write_message(Event::WindowResized { window_id: 1 });
        harness.advance(Duration::from_secs(2));
        assert_eq!(harness.mock_state.create_window(1).frame().height(), 449);
        assert!(harness.world().get::<VerifyWindowSize>(entity).is_none());
    }
}

#[test]
fn test_animated_native_height_growth_settles_for_both_stack_members() {
    use crate::ecs::{RepositionMarker, ResizeMarker, VerifyWindowSize};
    for window_id in [0, 1] {
        let mut harness = native_height_harness(30.0);
        harness.run(vec![Event::Command {
            command: Command::Window(Operation::Focus(if window_id == 0 {
                Direction::North
            } else {
                Direction::South
            })),
        }]);
        let entity = find_window_entity(window_id, harness.world());
        harness
            .world()
            .write_message(step(Operation::ResizeVerticalStep, ResizeDirection::Grow));
        harness.advance(Duration::from_millis(20));
        assert!(harness.world().get::<ResizeMarker>(entity).is_some());
        assert!(harness.world().get::<RepositionMarker>(entity).is_none());
        assert!(harness.world().get::<VerifyWindowSize>(entity).is_some());
        harness.advance(Duration::from_secs(3));
        assert_eq!(
            harness.mock_state.create_window(window_id).frame().height(),
            449
        );
        assert!(harness.world().get::<VerifyWindowSize>(entity).is_none());
    }
}

#[test]
fn test_native_height_growth_handles_both_animation_completion_orders() {
    use crate::ecs::{Position, RepositionMarker, ResizeMarker, VerifyWindowSize};
    for (window_id, position_finishes_first) in [(1, false), (0, true)] {
        // Slow enough that both motions are still on their way after 40 ms.
        let mut harness = native_height_harness(20.0);
        harness.run(vec![Event::Command {
            command: Command::Window(Operation::Focus(if window_id == 0 {
                Direction::North
            } else {
                Direction::South
            })),
        }]);
        let entity = find_window_entity(window_id, harness.world());
        let start = harness.mock_state.create_window(window_id).frame();
        if position_finishes_first {
            harness.world().get_mut::<Position>(entity).unwrap().0.x += 20;
            harness
                .world()
                .entity_mut(entity)
                .insert(RepositionMarker(start.min));
        }
        harness
            .world()
            .write_message(step(Operation::ResizeVerticalStep, ResizeDirection::Grow));
        harness.advance(Duration::from_millis(40));
        assert!(harness.world().get::<ResizeMarker>(entity).is_some());
        let moving_frame = harness.mock_state.create_window(window_id).frame();
        assert!(moving_frame.height() > 374 && moving_frame.height() < 449);
        assert_ne!(moving_frame.min, start.min);

        // The lower window's move follows the upper window's height a frame
        // behind, landing on each step's target within the frame, so its
        // marker does not show between frames. What counts is the tick each
        // motion last moved the window.
        let (mut last_resize, mut last_move) = (0, 0);
        let mut previous = moving_frame;
        for tick in 1..=25 {
            harness.advance(Duration::from_millis(20));
            let frame = harness.mock_state.create_window(window_id).frame();
            let resized = frame.height() != previous.height();
            let moved = frame.min != previous.min;
            previous = frame;
            if resized {
                last_resize = tick;
            }
            if moved {
                last_move = tick;
            }
            if resized || moved {
                assert!(harness.world().get::<VerifyWindowSize>(entity).is_some());
            }
        }
        // Every motion along the curve lasts the same time, so the lower
        // window's move, which follows the upper window's height, ends with
        // the resize or after it. The short move of the upper window ends
        // first.
        if position_finishes_first {
            assert!(
                last_resize > last_move,
                "window {window_id}: the resize last moved on tick {last_resize}, the move on {last_move}"
            );
        } else {
            assert!(
                last_move >= last_resize && last_resize > 0,
                "window {window_id}: the resize last moved on tick {last_resize}, the move on {last_move}"
            );
        }
        harness.advance(Duration::from_secs(3));
        let frame = harness.mock_state.create_window(window_id).frame();
        assert_eq!(frame.height(), 449);
        assert_eq!(frame.min.x, start.min.x);
        assert_eq!(frame.min.y, if window_id == 0 { 20 } else { 319 });
        assert!(harness.world().get::<ResizeMarker>(entity).is_none());
        assert!(harness.world().get::<RepositionMarker>(entity).is_none());
        assert!(harness.world().get::<VerifyWindowSize>(entity).is_none());
    }
}

#[test]
fn test_interrupted_native_height_resize_uses_the_latest_target() {
    use crate::ecs::{RepositionMarker, ResizeMarker, VerifyWindowSize};
    let mut harness = native_height_harness(30.0);
    let entity = find_window_entity(1, harness.world());
    harness
        .world()
        .write_message(step(Operation::ResizeVerticalStep, ResizeDirection::Grow));
    harness.advance(Duration::from_millis(40));
    assert!(harness.world().get::<ResizeMarker>(entity).is_some());
    let moving_frame = harness.mock_state.create_window(1).frame();
    assert!(moving_frame.height() > 374 && moving_frame.height() < 449);
    assert!(moving_frame.min.y < 394 && moving_frame.min.y > 319);
    harness
        .world()
        .write_message(step(Operation::ResizeVerticalStep, ResizeDirection::Shrink));
    harness.advance(Duration::from_millis(20));
    assert_eq!(
        harness.world().get::<ResizeMarker>(entity).unwrap().0.y,
        374
    );
    harness.advance(Duration::from_secs(3));
    let frame = harness.mock_state.create_window(1).frame();
    assert_eq!(
        frame.height(),
        (TEST_DISPLAY_HEIGHT - TEST_MENUBAR_HEIGHT) / 2
    );
    assert_eq!(frame.max.y, TEST_DISPLAY_HEIGHT);
    assert!(harness.world().get::<ResizeMarker>(entity).is_none());
    assert!(harness.world().get::<RepositionMarker>(entity).is_none());
    assert!(harness.world().get::<VerifyWindowSize>(entity).is_none());
}

#[test]
fn test_fixed_native_height_settles_without_continuing_writes() {
    use crate::ecs::{Bounds, VerifyWindowSize};
    for window_id in [0, 1] {
        let mut harness = native_height_harness(30.0);
        harness.run(vec![Event::Command {
            command: Command::Window(Operation::Focus(if window_id == 0 {
                Direction::North
            } else {
                Direction::South
            })),
        }]);
        let entity = find_window_entity(window_id, harness.world());
        let height = harness.mock_state.create_window(window_id).frame().height();
        harness.mock_state.update_window(window_id, |window| {
            window.maximum_size = Some(IVec2::new(TEST_DISPLAY_WIDTH, height));
        });
        harness.run(vec![step(
            Operation::ResizeVerticalStep,
            ResizeDirection::Grow,
        )]);
        harness.advance(Duration::from_secs(3));
        assert_eq!(
            harness.mock_state.create_window(window_id).frame().height(),
            height
        );
        if window_id == 0 {
            assert_eq!(harness.world().get::<Bounds>(entity).unwrap().0.y, height);
        }
        assert!(harness.world().get::<VerifyWindowSize>(entity).is_none());
        let mut writes = (0, 0);
        harness.mock_state.update_window(window_id, |window| {
            writes = (window.resize_writes, window.position_writes);
        });
        harness.advance(Duration::from_secs(3));
        harness.mock_state.update_window(window_id, |window| {
            assert_eq!((window.resize_writes, window.position_writes), writes);
        });
    }
}

/// Outside a stack a column's lone window always fills the viewport height.
#[test]
fn test_window_vertical_step_resize_is_a_noop_outside_a_stack() {
    const VIEWPORT_HEIGHT: i32 = TEST_DISPLAY_HEIGHT - TEST_MENUBAR_HEIGHT;

    TestHarness::new()
        .with_windows(1)
        .on_iteration(1, |world, _state| {
            assert_window_size!(world, 0, TEST_WINDOW_WIDTH, VIEWPORT_HEIGHT);
        })
        .run(vec![
            Event::MenuOpened { window_id: 0 },
            step(Operation::ResizeVerticalStep, ResizeDirection::Shrink),
        ]);
}

#[test]
fn test_window_can_resize_to_two_display_widths_and_scroll() {
    let commands = vec![
        Event::MenuOpened { window_id: 0 },
        Event::Command {
            command: Command::Window(Operation::SetWidth(2.0)),
        },
        Event::Swipe {
            delta: 0.3,
            fingers: 3,
            distance_cm: 0.0,
        },
        Event::Command {
            command: Command::Window(Operation::Snap),
        },
    ];

    let config: Config = (
        MainOptions {
            swipe_gesture_fingers: Some(3),
            animation_speed: Some(10000.0),
            ..Default::default()
        },
        vec![],
    )
        .into();

    TestHarness::new()
        .with_config(config)
        .with_windows(1)
        .on_iteration(1, |world, _state| {
            assert_window_size!(world, 0, 2048, 748);
            assert_oversized_window_is_pannable(world, 0);
        })
        .on_iteration(2, |world, _state| {
            assert_window_size!(world, 0, 2048, 748);
            assert_oversized_window_is_pannable(world, 0);
        })
        .on_iteration(3, |world, _state| {
            assert_window_size!(world, 0, 2048, 748);
            assert_oversized_window_is_pannable(world, 0);
        })
        .run(commands);
}

/// A `LayoutOp::SetWidth` handed back by a Lua handler must resize the focused
/// window just like the interactive `Operation::SetWidth` path, instead of only
/// storing a `WidthRatio` that nothing consumes and the next bounds sync
/// overwrites from the live frame.
#[test]
fn test_lua_set_width_layout_op_resizes_the_focused_window() {
    use crate::types::windowset::LayoutOp;

    const VIEWPORT_HEIGHT: i32 = TEST_DISPLAY_HEIGHT - TEST_MENUBAR_HEIGHT;

    let commands = vec![
        Event::MenuOpened { window_id: 0 },
        Event::Command {
            command: Command::Layout(vec![LayoutOp::SetWidth {
                window: 0,
                ratio: 0.5,
            }]),
        },
        Event::Command {
            command: Command::PrintState,
        },
    ];

    TestHarness::new()
        .with_windows(1)
        .on_iteration(1, |world, _state| {
            assert_window_size!(world, 0, TEST_DISPLAY_WIDTH / 2, VIEWPORT_HEIGHT);
        })
        .run(commands);
}

/// A `LayoutOp::SetWidth` names its window, so it must resize that window even
/// when another one holds the focus, and leave the focused one alone.
#[test]
fn test_lua_set_width_layout_op_resizes_an_unfocused_window() {
    use crate::types::windowset::LayoutOp;

    const VIEWPORT_HEIGHT: i32 = TEST_DISPLAY_HEIGHT - TEST_MENUBAR_HEIGHT;

    let commands = vec![
        Event::Command {
            command: Command::PrintState,
        },
        Event::Command {
            command: Command::Layout(vec![LayoutOp::SetWidth {
                window: 1,
                ratio: 0.5,
            }]),
        },
    ];

    TestHarness::new()
        .with_windows(2)
        .with_focused_window(0)
        .on_iteration(1, |world, _state| {
            assert_focused!(world, 0);
            assert_window_size!(world, 0, TEST_WINDOW_WIDTH, VIEWPORT_HEIGHT);
            assert_window_size!(world, 1, TEST_DISPLAY_WIDTH / 2, VIEWPORT_HEIGHT);
        })
        .run(commands);
}

fn assert_oversized_window_is_pannable(world: &mut World, id: i32) {
    let mut query = world.query::<&crate::manager::Window>();
    let window = query
        .iter(world)
        .find(|window| window.id() == id)
        .expect("window not found");
    let x = window.frame().min.x;
    assert!(
        (-TEST_DISPLAY_WIDTH..=0).contains(&x),
        "oversized window must stay within its pannable range, got x={x}"
    );
}

/// A floating window is out of the tiling layout, so it must not keep a slot in
/// the strip: the tiler lays columns out left to right by accumulated width, so
/// a floating member reserves space no tiled window occupies — a gap.
#[test]
fn test_floating_window_does_not_hold_a_slot_in_the_strip() {
    let commands = vec![
        Event::Command {
            command: Command::PrintState,
        }, // 0
        Event::Command {
            command: Command::Window(Operation::Manage),
        }, // 1 — float the focused window
        Event::Command {
            command: Command::PrintState,
        }, // 2
    ];

    TestHarness::new()
        .with_windows(3)
        .on_iteration(0, |world, _state| {
            // Window 0 holds the focus, so it is the one about to float.
            assert_eq!(window_x(world, 0), 0);
            assert_eq!(window_x(world, 1), TEST_WINDOW_WIDTH);
            assert_eq!(window_x(world, 2), 2 * TEST_WINDOW_WIDTH);
        })
        .on_iteration(2, |world, _state| {
            let entity = find_window_entity(0, world);
            let mut query = world.query::<&LayoutStrip>();
            assert!(
                !query.iter(world).any(|strip| strip.contains(entity)),
                "a floating window must not stay in any layout strip"
            );
            // The slot it vacated has to close up: window 1 slides to the left
            // edge rather than leaving an empty column where window 0 was.
            assert_eq!(
                window_x(world, 1),
                0,
                "the tiled windows must close the gap the floating one left"
            );
            assert_eq!(window_x(world, 2), TEST_WINDOW_WIDTH);
        })
        .run(commands);
}

fn strip_order(world: &mut World) -> Vec<Entity> {
    let mut query = world.query_filtered::<&LayoutStrip, With<crate::ecs::ActiveWorkspaceMarker>>();
    query
        .single(world)
        .expect("an active workspace")
        .all_columns()
}

#[test]
fn a_retiled_window_returns_to_its_slot() {
    retile_middle_window(Config::default());
}

/// A rule's `index` places a new window, not one that left its slot to float.
#[test]
fn a_retiled_window_returns_to_its_slot_despite_an_insertion_rule() {
    let mut params = WindowParams::new(".*", None);
    params.index = Some(0);
    retile_middle_window((MainOptions::default(), vec![params]).into());
}

fn retile_middle_window(config: Config) {
    let mut harness = TestHarness::new().with_config(config).with_windows(3);
    harness.run(vec![
        Event::MenuOpened { window_id: 0 },
        Event::Command {
            command: Command::Window(Operation::Focus(Direction::First)),
        },
        Event::Command {
            command: Command::Window(Operation::Focus(Direction::East)),
        },
    ]);
    harness.advance(Duration::from_millis(100));
    let world = harness.app.world_mut();
    let slots: Vec<Entity> = (0..3).map(|id| find_window_entity(id, world)).collect();
    assert_eq!(strip_order(world), slots);

    for _ in 0..2 {
        harness.run(vec![Event::Command {
            command: Command::Window(Operation::Manage),
        }]);
        harness.advance(Duration::from_millis(100));
    }

    assert_eq!(strip_order(harness.app.world_mut()), slots);
}

#[test]
fn test_unordered_window_releases_its_layout_space() {
    let mut harness = TestHarness::new().with_windows(3);

    // Allow initial layout to settle.
    harness.advance(Duration::from_millis(100));
    assert_eq!(window_x(harness.app.world_mut(), 0), 0);
    assert_eq!(window_x(harness.app.world_mut(), 1), TEST_WINDOW_WIDTH);
    assert_eq!(window_x(harness.app.world_mut(), 2), TEST_WINDOW_WIDTH * 2);

    // Window 1 disappears silently from the OS (unordered on WindowServer and dead in AX).
    harness.mock_state.os_vanish_window(1);

    // Step past the 5-second periodic UNORDERED_WINDOW_SWEEP_FREQ timer.
    harness.advance(Duration::from_millis(5200));

    let mut query = harness.app.world_mut().query::<&crate::manager::Window>();
    assert!(
        query
            .iter(harness.app.world())
            .all(|window| window.id() != 1),
        "unordered window 1 should be removed within periodic check"
    );
    assert_eq!(window_x(harness.app.world_mut(), 0), 0);
    assert_eq!(window_x(harness.app.world_mut(), 2), TEST_WINDOW_WIDTH);
}

/// The same invariant for a window floated by a config rule rather than by the
/// toggle. This is the path that runs while the window is being spawned, so it
/// races the strip insertion the tiling path is doing at the same time.
#[test]
fn test_rule_floated_window_does_not_hold_a_slot_in_the_strip() {
    let commands = vec![
        Event::Command {
            command: Command::PrintState,
        },
        Event::Command {
            command: Command::PrintState,
        },
    ];

    // Only window 1 floats; 0 and 2 tile as usual.
    let mut params = WindowParams::new("^Window 1$", None);
    params.floating = Some(true);
    let config: Config = (MainOptions::default(), vec![params]).into();

    TestHarness::new()
        .with_config(config)
        .with_windows(3)
        .on_iteration(1, |world, _state| {
            let entity = find_window_entity(1, world);
            let mut query = world.query::<&LayoutStrip>();
            assert!(
                !query.iter(world).any(|strip| strip.contains(entity)),
                "a rule-floated window must not stay in any layout strip"
            );
            assert_eq!(
                window_x(world, 2) - window_x(world, 0),
                TEST_WINDOW_WIDTH,
                "the tiled windows must close the gap the floating one left"
            );
        })
        .run(commands);
}

/// A window that opens wider than its display, as an app that remembers its
/// size from a larger display does, joins the strip no wider than the
/// tiling area, so focusing it shows the whole window. (miri#410)
#[test]
fn a_new_window_wider_than_the_display_fits_the_tiling_area() {
    let options = MainOptions {
        padding_left: Some(4),
        padding_right: Some(4),
        padding_top: Some(4),
        padding_bottom: Some(4),
        ..MainOptions::default()
    };
    let mut params = WindowParams::new(".*", None);
    params.horizontal_padding = Some(4);
    params.vertical_padding = Some(4);
    let config: Config = (options, vec![params]).into();
    let mut harness = TestHarness::new()
        .with_config(config)
        .with_windows(1)
        .with_focused_window(0);
    harness.advance(Duration::from_millis(500));
    let opened = IRect::new(
        0,
        TEST_MENUBAR_HEIGHT,
        EXT_DISPLAY_WIDTH,
        TEST_DISPLAY_HEIGHT,
    );
    let window = harness
        .mock_state
        .spawn_window(TEST_PROCESS_ID, TEST_WORKSPACE_ID, 1, opened);
    harness.mock_state.focus_window(1);
    harness.world().trigger(SpawnWindowTrigger(vec![window]));
    harness.advance(Duration::from_secs(2));

    let tiling = IRect::new(
        4,
        TEST_MENUBAR_HEIGHT + 4,
        TEST_DISPLAY_WIDTH - 4,
        TEST_DISPLAY_HEIGHT - 4,
    );
    let mut shown = None;
    harness
        .mock_state
        .update_window(1, |window| shown = Some(window.frame));
    let shown = shown.expect("window 1 exists");
    crate::assert_focused!(harness.world(), 1);
    assert!(
        tiling.contains(shown.min) && shown.max.cmple(tiling.max).all(),
        "window 1 at {shown:?} must lie inside the tiling area {tiling:?}"
    );
}

/// A window that opens floating takes focus like a tiled one, so the float
/// toggle acts on it. macOS reports the focus before the engine tracks it.
#[test]
fn a_new_floating_window_takes_focus() {
    let mut harness = TestHarness::new().with_windows(1).with_focused_window(0);
    harness.advance(Duration::from_millis(500));
    let frame = IRect::new(0, 0, TEST_WINDOW_WIDTH, TEST_WINDOW_HEIGHT);
    let window = harness
        .mock_state
        .spawn_window(TEST_PROCESS_ID, TEST_WORKSPACE_ID, 1, frame);
    harness
        .mock_state
        .update_window(1, |window| window.traits.fixed_size = true);
    harness.mock_state.focus_window_unreported(1);
    harness.world().trigger(SpawnWindowTrigger(vec![window]));
    harness.advance(Duration::from_millis(500));

    let world = harness.world();
    let entity = find_window_entity(1, world);
    assert!(matches!(
        world.entity(entity).get::<crate::ecs::Unmanaged>(),
        Some(crate::ecs::Unmanaged::Floating)
    ));
    crate::assert_focused!(world, 1);
}

/// Spawns window 3, which its app keeps above ordinary windows like a
/// Picture-in-Picture video, next to the tiled windows 0 to 2 with 0 focused.
/// The app does not focus it, as Chrome does not focus its video window.
fn spawned_above_ordinary_window(config: Config) -> TestHarness {
    let mut harness = TestHarness::new()
        .with_config(config)
        .with_windows(3)
        .with_focused_window(0);
    harness.advance(Duration::from_millis(500));
    let frame = IRect::new(0, 0, TEST_WINDOW_WIDTH, TEST_WINDOW_HEIGHT);
    let window = harness
        .mock_state
        .spawn_window(TEST_PROCESS_ID, TEST_WORKSPACE_ID, 3, frame);
    harness
        .mock_state
        .update_window(3, |window| window.traits.above_ordinary = true);
    harness.world().trigger(SpawnWindowTrigger(vec![window]));
    harness.advance(Duration::from_millis(500));
    harness
}

/// A window its app keeps above ordinary windows, such as Picture-in-Picture,
/// floats without a shortcut, takes focus once, and leaves the layout alone.
#[test]
fn a_window_above_ordinary_windows_floats_and_takes_focus() {
    let mut harness = spawned_above_ordinary_window(Config::default());

    let world = harness.world();
    let entity = find_window_entity(3, world);
    assert!(matches!(
        world.entity(entity).get::<crate::ecs::Unmanaged>(),
        Some(crate::ecs::Unmanaged::Floating)
    ));
    let mut query = world.query::<&LayoutStrip>();
    assert!(
        !query.iter(world).any(|strip| strip.contains(entity)),
        "a window above ordinary windows must not join a column"
    );
    crate::assert_focused!(world, 3);
    assert_eq!(window_x(world, 0), 0);
    assert_eq!(window_x(world, 1), TEST_WINDOW_WIDTH);
    assert_eq!(window_x(world, 2), TEST_WINDOW_WIDTH * 2);

    // The user focuses another window, and the floating one does not take
    // focus back.
    harness.mock_state.focus_window(1);
    harness.advance(Duration::from_secs(3));
    crate::assert_focused!(harness.world(), 1);

    // Closing the floating window leaves the tiled windows where they were.
    harness.mock_state.os_close_window(3);
    harness.advance(Duration::from_secs(2));
    let world = harness.world();
    let mut query = world.query::<&crate::manager::Window>();
    assert!(query.iter(world).all(|window| window.id() != 3));
    assert_eq!(window_x(world, 0), 0);
    assert_eq!(window_x(world, 1), TEST_WINDOW_WIDTH);
    assert_eq!(window_x(world, 2), TEST_WINDOW_WIDTH * 2);
}

/// A rule can still tile a window its app keeps above ordinary windows, and
/// it still takes focus once.
#[test]
fn a_rule_can_tile_a_window_above_ordinary_windows() {
    let mut params = WindowParams::new("^Window 3$", None);
    params.floating = Some(false);
    let mut harness = spawned_above_ordinary_window((MainOptions::default(), vec![params]).into());

    let world = harness.world();
    let entity = find_window_entity(3, world);
    assert!(
        world
            .entity(entity)
            .get::<crate::ecs::Unmanaged>()
            .is_none()
    );
    let mut query = world.query::<&LayoutStrip>();
    assert!(query.iter(world).any(|strip| strip.contains(entity)));
    crate::assert_focused!(world, 3);
}

/// The user drags a corner of floating window 3, so its size changes and,
/// for a left or top corner, its origin too. Its app reports only the
/// resize. The engine must leave the window at the frame the user made and
/// write nothing to it, because a write lands after the drag has moved on.
fn assert_corner_resize_holds(min_shift: IVec2, max_shift: IVec2) {
    let mut harness = TestHarness::new().with_windows(3).with_focused_window(0);
    harness.advance(Duration::from_millis(500));
    // The engine's own writer skips a frame the window already has, as it
    // does for a real app.
    harness.mock_state.queue_writes(TEST_PROCESS_ID);
    let window = harness.mock_state.spawn_window(
        TEST_PROCESS_ID,
        TEST_WORKSPACE_ID,
        3,
        IRect::new(600, 300, 1150, 1340),
    );
    harness
        .mock_state
        .update_window(3, |window| window.traits.above_ordinary = true);
    harness.world().trigger(SpawnWindowTrigger(vec![window]));
    harness.advance(Duration::from_millis(500));
    assert!(harness.mock_state.flush_writes(Duration::from_secs(1)));
    let start = harness.mock_state.ax_frame(3);
    let before = frame_writes(&harness, 3);

    let resized = IRect::from_corners(start.min + min_shift, start.max + max_shift);
    harness
        .mock_state
        .update_window(3, |window| window.frame = resized);
    harness
        .world()
        .write_message(Event::WindowResized { window_id: 3 });
    harness.advance(Duration::from_millis(100));
    assert!(harness.mock_state.flush_writes(Duration::from_secs(1)));

    assert_eq!(harness.mock_state.ax_frame(3), resized);
    assert_eq!(
        frame_writes(&harness, 3),
        before,
        "the engine wrote to the window"
    );
}

/// How many position and size writes window `id` received.
fn frame_writes(harness: &TestHarness, id: i32) -> (usize, usize) {
    let mut writes = (0, 0);
    harness.mock_state.update_window(id, |window| {
        writes = (window.position_writes, window.resize_writes);
    });
    writes
}

#[test]
fn a_floating_window_keeps_a_bottom_left_resize() {
    assert_corner_resize_holds(IVec2::new(-150, 0), IVec2::new(0, 40));
}

#[test]
fn a_floating_window_keeps_a_top_left_resize() {
    assert_corner_resize_holds(IVec2::new(-150, -40), IVec2::ZERO);
}

#[test]
fn a_floating_window_keeps_a_bottom_right_resize() {
    assert_corner_resize_holds(IVec2::ZERO, IVec2::new(-150, -20));
}

/// Spawns window 3 at an ordinary level next to the tiled windows 0 to 2 with
/// 0 focused, as Chrome shows a Picture-in-Picture window before it raises
/// it. Returns the frame the window opened with.
fn spawned_ordinary_window(harness: &mut TestHarness) -> IRect {
    spawned_ordinary_window_with(harness, |_| {})
}

/// As [`spawned_ordinary_window`], with `setup` applied to window 3 before
/// the engine sees it.
fn spawned_ordinary_window_with(
    harness: &mut TestHarness,
    setup: impl FnOnce(&mut crate::tests::mocks::MockWindowData),
) -> IRect {
    harness.advance(Duration::from_millis(500));
    let frame = IRect::new(1000, 500, 400, 225);
    let window = harness
        .mock_state
        .spawn_window(TEST_PROCESS_ID, TEST_WORKSPACE_ID, 3, frame);
    harness.mock_state.update_window(3, setup);
    harness.world().trigger(SpawnWindowTrigger(vec![window]));
    harness.advance(Duration::from_millis(40));
    frame
}

/// Chrome raises its Picture-in-Picture window a few tens of milliseconds
/// after it shows it. The engine still floats the window, gives back the
/// frame it opened with, focuses it once, and closes the gap in the strip.
#[test]
fn a_window_raised_just_after_it_opens_floats_and_takes_focus() {
    let mut harness = TestHarness::new().with_windows(3).with_focused_window(0);
    let opened = spawned_ordinary_window(&mut harness);
    harness
        .mock_state
        .update_window(3, |window| window.traits.above_ordinary = true);
    harness.advance(Duration::from_millis(500));

    let world = harness.world();
    let entity = find_window_entity(3, world);
    assert!(matches!(
        world.entity(entity).get::<crate::ecs::Unmanaged>(),
        Some(crate::ecs::Unmanaged::Floating)
    ));
    let mut query = world.query::<&LayoutStrip>();
    assert!(
        !query.iter(world).any(|strip| strip.contains(entity)),
        "a window raised above ordinary windows must leave its column"
    );
    crate::assert_focused!(world, 3);
    let mut query = world.query::<&crate::manager::Window>();
    let frame = query
        .iter(world)
        .find(|window| window.id() == 3)
        .map(|window| window.frame());
    assert_eq!(frame, Some(opened));
    assert_eq!(window_x(world, 0), 0);
    assert_eq!(window_x(world, 1), TEST_WINDOW_WIDTH);
    assert_eq!(window_x(world, 2), TEST_WINDOW_WIDTH * 2);
}

/// The app behind the window that a background app opens above ordinary
/// windows.
const BACKGROUND_PID: i32 = TEST_PROCESS_ID + 1;

/// Tiled windows 0 to 2 of the frontmost app with 0 focused, and an app in
/// the background that has not opened a window yet.
fn harness_with_background_app() -> TestHarness {
    let mut harness = TestHarness::new()
        .with_windows(3)
        .with_focused_window(0)
        .with_app(BACKGROUND_PID, "background.app", "BackgroundApp", |app| {
            app.is_frontmost = false;
        });
    harness.advance(Duration::from_millis(500));
    harness
}

/// Asserts that window 3 floats and that window 0 keeps the focus.
fn assert_floats_and_focus_stays_on_0(harness: &mut TestHarness) {
    let world = harness.world();
    let entity = find_window_entity(3, world);
    assert!(matches!(
        world.entity(entity).get::<crate::ecs::Unmanaged>(),
        Some(crate::ecs::Unmanaged::Floating)
    ));
    crate::assert_focused!(world, 0);
}

/// A window that a background app opens above ordinary windows, such as a
/// floating panel, floats but leaves the focus with the app in front.
#[test]
fn a_background_app_window_above_ordinary_windows_does_not_take_focus() {
    let mut harness = harness_with_background_app();
    let frame = IRect::new(0, 0, TEST_WINDOW_WIDTH, TEST_WINDOW_HEIGHT);
    let window = harness
        .mock_state
        .spawn_window(BACKGROUND_PID, TEST_WORKSPACE_ID, 3, frame);
    harness
        .mock_state
        .update_window(3, |window| window.traits.above_ordinary = true);
    harness.world().trigger(SpawnWindowTrigger(vec![window]));
    harness.advance(Duration::from_millis(500));

    assert_floats_and_focus_stays_on_0(&mut harness);
}

/// A background app that raises its window just after it opens, as Chrome
/// does with Picture-in-Picture started while another app is in front, gets
/// the window floated but leaves the focus with the app in front.
#[test]
fn a_background_app_window_raised_after_it_opens_does_not_take_focus() {
    let mut harness = harness_with_background_app();
    let window = harness.mock_state.spawn_window(
        BACKGROUND_PID,
        TEST_WORKSPACE_ID,
        3,
        IRect::new(1000, 500, 400, 225),
    );
    harness.world().trigger(SpawnWindowTrigger(vec![window]));
    harness.advance(Duration::from_millis(40));
    harness
        .mock_state
        .update_window(3, |window| window.traits.above_ordinary = true);
    harness.advance(Duration::from_millis(500));

    assert_floats_and_focus_stays_on_0(&mut harness);
}

/// A window that stays at the ordinary level stays tiled, and the engine
/// stops reading its level once the check ends.
#[test]
fn a_window_that_stays_ordinary_stays_tiled() {
    let mut harness = TestHarness::new().with_windows(3).with_focused_window(0);
    spawned_ordinary_window(&mut harness);
    harness.advance(Duration::from_secs(2));

    let world = harness.world();
    let entity = find_window_entity(3, world);
    assert!(
        world
            .entity(entity)
            .get::<crate::ecs::Unmanaged>()
            .is_none()
    );
    assert!(
        world
            .entity(entity)
            .get::<crate::ecs::AboveOrdinaryCheck>()
            .is_none()
    );

    // A raise after the check ends no longer floats the window.
    harness
        .mock_state
        .update_window(3, |window| window.traits.above_ordinary = true);
    harness.advance(Duration::from_millis(500));
    let world = harness.world();
    let entity = find_window_entity(3, world);
    let mut query = world.query::<&LayoutStrip>();
    assert!(query.iter(world).any(|strip| strip.contains(entity)));
}

/// A Picture-in-Picture window has no full-screen button, so it waits for its
/// level before it tiles. When its app raises it, it floats at the frame it
/// opened with and gets no write, because any write makes Chrome's own resize
/// of the window fall behind the pointer.
#[test]
fn a_window_without_a_full_screen_button_floats_untouched_when_raised() {
    let mut harness = TestHarness::new().with_windows(3).with_focused_window(0);
    harness.mock_state.queue_writes(TEST_PROCESS_ID);
    let opened = spawned_ordinary_window_with(&mut harness, |window| {
        window.traits.no_full_screen_button = true;
    });
    assert!(!in_a_strip(harness.world(), 3));

    harness
        .mock_state
        .update_window(3, |window| window.traits.above_ordinary = true);
    harness.advance(Duration::from_millis(500));
    assert!(harness.mock_state.flush_writes(Duration::from_secs(1)));

    let world = harness.world();
    let entity = find_window_entity(3, world);
    assert!(matches!(
        world.entity(entity).get::<crate::ecs::Unmanaged>(),
        Some(crate::ecs::Unmanaged::Floating)
    ));
    assert!(!in_a_strip(world, 3));
    crate::assert_focused!(world, 3);
    assert_eq!(harness.mock_state.ax_frame(3), opened);
    assert_eq!(frame_writes(&harness, 3), (0, 0));
}

/// A window without a full-screen button that stays at the ordinary level
/// tiles once the check ends.
#[test]
fn a_window_without_a_full_screen_button_tiles_when_it_stays_ordinary() {
    let mut harness = TestHarness::new().with_windows(3).with_focused_window(0);
    spawned_ordinary_window_with(&mut harness, |window| {
        window.traits.no_full_screen_button = true;
    });
    harness.advance(Duration::from_secs(2));

    let world = harness.world();
    let entity = find_window_entity(3, world);
    assert!(
        world
            .entity(entity)
            .get::<crate::ecs::Unmanaged>()
            .is_none()
    );
    assert!(in_a_strip(world, 3));
}

/// Spawns window 3 without a size next to the tiled windows 0 to 2 with 0
/// focused, as an app may show a window before it sizes and raises it.
fn spawned_window_without_size(harness: &mut TestHarness) {
    harness.advance(Duration::from_millis(500));
    let empty = IRect::new(1000, 500, 1000, 500);
    let window = harness
        .mock_state
        .spawn_window(TEST_PROCESS_ID, TEST_WORKSPACE_ID, 3, empty);
    harness.world().trigger(SpawnWindowTrigger(vec![window]));
    harness.advance(Duration::from_millis(40));
}

fn in_a_strip(world: &mut World, id: i32) -> bool {
    let entity = find_window_entity(id, world);
    let mut query = world.query::<&LayoutStrip>();
    query.iter(world).any(|strip| strip.contains(entity))
}

/// A window shown without a size waits for its level before it tiles. When
/// its app then sizes and raises it, it floats at the frame the app gave it.
#[test]
fn a_window_shown_without_a_size_floats_at_the_frame_its_app_gives_it() {
    let mut harness = TestHarness::new().with_windows(3).with_focused_window(0);
    spawned_window_without_size(&mut harness);
    assert!(!in_a_strip(harness.world(), 3));

    harness
        .mock_state
        .os_resize_window(3, bevy::math::IVec2::new(400, 225));
    harness
        .mock_state
        .update_window(3, |window| window.traits.above_ordinary = true);
    harness.advance(Duration::from_millis(500));

    let world = harness.world();
    let entity = find_window_entity(3, world);
    assert!(matches!(
        world.entity(entity).get::<crate::ecs::Unmanaged>(),
        Some(crate::ecs::Unmanaged::Floating)
    ));
    assert!(!in_a_strip(world, 3));
    crate::assert_focused!(world, 3);
    let mut query = world.query::<&crate::manager::Window>();
    let frame = query
        .iter(world)
        .find(|window| window.id() == 3)
        .map(|window| window.frame());
    assert_eq!(frame, Some(IRect::new(1000, 500, 1400, 725)));
    assert_eq!(window_x(world, 0), 0);
    assert_eq!(window_x(world, 1), TEST_WINDOW_WIDTH);
    assert_eq!(window_x(world, 2), TEST_WINDOW_WIDTH * 2);
}

/// A window shown without a size that stays at the ordinary level tiles once
/// the check ends.
#[test]
fn a_window_shown_without_a_size_tiles_when_it_stays_ordinary() {
    let mut harness = TestHarness::new().with_windows(3).with_focused_window(0);
    spawned_window_without_size(&mut harness);
    harness
        .mock_state
        .os_resize_window(3, bevy::math::IVec2::new(400, 225));
    harness.advance(Duration::from_secs(2));

    let world = harness.world();
    let entity = find_window_entity(3, world);
    assert!(
        world
            .entity(entity)
            .get::<crate::ecs::Unmanaged>()
            .is_none()
    );
    assert!(in_a_strip(world, 3));
}

/// A rule that tiles a window keeps it tiled when its app raises it just
/// after it opens.
#[test]
fn a_rule_keeps_a_window_raised_after_it_opens_tiled() {
    let mut params = WindowParams::new("^Window 3$", None);
    params.floating = Some(false);
    let mut harness = TestHarness::new()
        .with_config((MainOptions::default(), vec![params]).into())
        .with_windows(3)
        .with_focused_window(0);
    spawned_ordinary_window(&mut harness);
    harness
        .mock_state
        .update_window(3, |window| window.traits.above_ordinary = true);
    harness.advance(Duration::from_millis(500));

    let world = harness.world();
    let entity = find_window_entity(3, world);
    assert!(
        world
            .entity(entity)
            .get::<crate::ecs::Unmanaged>()
            .is_none()
    );
    let mut query = world.query::<&LayoutStrip>();
    assert!(query.iter(world).any(|strip| strip.contains(entity)));
}

/// Closing a window while its application stays alive must free its slot in
/// the strip. The AX element of such a window often keeps answering queries
/// after the window is gone, which used to make `window_destroyed_trigger`
/// mistake the destroy event for a space change and leave a gap where the
/// window had been.
#[test]
fn test_closing_window_of_live_app_closes_the_gap() {
    let commands = vec![
        Event::Command {
            command: Command::PrintState,
        }, // 0
        Event::Command {
            command: Command::PrintState,
        }, // 1
        Event::Command {
            command: Command::PrintState,
        }, // 2
    ];

    TestHarness::new()
        .with_windows(3)
        .on_iteration(0, |world, state| {
            let left = window_x(world, 0);
            assert_eq!(
                window_x(world, 2) - left,
                2 * TEST_WINDOW_WIDTH,
                "three windows should tile side by side before the close"
            );
            state.os_close_window(1);
        })
        .on_iteration(2, |world, _state| {
            assert!(
                !window_exists(world, 1),
                "closed window must be dropped from the world"
            );
            assert_eq!(
                window_x(world, 2) - window_x(world, 0),
                TEST_WINDOW_WIDTH,
                "surviving windows must close the gap left by window 1"
            );
        })
        .run(commands);
}

/// Closing the focused window focuses its right neighbour, wherever the strip
/// is scrolled; at the right edge, its left one.
#[test]
fn test_closing_focused_window_focuses_its_right_neighbour() {
    let commands = vec![
        Event::MenuOpened { window_id: 0 },
        Event::Command {
            command: Command::Window(Operation::Focus(Direction::Last)),
        },
        Event::Command {
            command: Command::Window(Operation::Focus(Direction::West)),
        }, // 2
        Event::Command {
            command: Command::PrintState,
        },
        Event::Command {
            command: Command::PrintState,
        }, // 4
        Event::Command {
            command: Command::PrintState,
        },
        Event::Command {
            command: Command::PrintState,
        }, // 6
    ];

    let config: Config = (
        MainOptions {
            focus_on_close: Some(crate::config::FocusOnClose::Right),
            ..Default::default()
        },
        vec![],
    )
        .into();
    TestHarness::new()
        .with_config(config)
        .with_windows(5)
        .on_iteration(2, |world, state| {
            assert_focused!(world, 3);
            state.os_close_window(3);
        })
        .on_iteration(4, |world, state| {
            assert!(!window_exists(world, 3), "closed window must be dropped");
            assert_focused!(world, 4);
            state.os_close_window(4);
        })
        .on_iteration(6, |world, _state| {
            assert!(!window_exists(world, 4), "closed window must be dropped");
            assert_focused!(world, 2);
        })
        .run(commands);
}

/// Closing the focused window of a stack focuses the one below it, and the
/// stack's bottom one the one above, so focus stays in the column.
#[test]
fn test_closing_focused_window_in_a_stack_stays_in_the_stack() {
    let commands = vec![
        Event::MenuOpened { window_id: 0 },
        Event::Command {
            command: Command::Window(Operation::Focus(Direction::East)),
        },
        Event::Command {
            command: Command::Window(Operation::Stack(Side::West)),
        },
        Event::Command {
            command: Command::Window(Operation::Focus(Direction::East)),
        },
        Event::Command {
            command: Command::Window(Operation::Stack(Side::West)),
        }, // 4: 0, 1 and 2 stacked, 2 focused
        Event::Command {
            command: Command::Window(Operation::Focus(Direction::North)),
        }, // 5
        Event::Command {
            command: Command::PrintState,
        },
        Event::Command {
            command: Command::PrintState,
        }, // 7
        Event::Command {
            command: Command::PrintState,
        },
        Event::Command {
            command: Command::PrintState,
        }, // 9
    ];

    TestHarness::new()
        .with_windows(4)
        .on_iteration(5, |world, state| {
            assert_focused!(world, 1);
            state.os_close_window(1);
        })
        .on_iteration(7, |world, state| {
            assert!(!window_exists(world, 1), "closed window must be dropped");
            assert_focused!(world, 2);
            state.os_close_window(2);
        })
        .on_iteration(9, |world, _state| {
            assert!(!window_exists(world, 2), "closed window must be dropped");
            assert_focused!(world, 0);
        })
        .run(commands);
}

/// A space notification for a window whose AX element is gone is a real close,
/// not a space change. It must be recognised on its own, without waiting for
/// the periodic unordered-window sweep, even though `role()` is cached.
#[test]
fn test_space_notification_for_dead_window_removes_it() {
    let mut harness = TestHarness::new().with_windows(3);
    harness.advance(Duration::from_millis(100));

    harness.mock_state.os_vanish_window(1);
    harness
        .app
        .world_mut()
        .write_message::<Event>(Event::WindowDestroyed {
            window_id: 1,
            source: DestroySource::SpaceNotification,
        });
    // Well short of the 1-second CLOSED_WINDOW_CHECK_FREQ sweep, so only the
    // destroy event can remove the window.
    harness.advance(Duration::from_millis(60));

    assert!(
        !window_exists(harness.app.world_mut(), 1),
        "a space notification for a dead window must remove it"
    );
}

/// Regression for S3: if the cached `screen_locked()` still returns `false`
/// from before sleep (because `Instant` pauses during sleep) when the periodic
/// unordered-window sweep runs on wake, `cleanup_unordered_windows` must query
/// `screen_locked_fresh()` before emitting `WindowDestroyed`.
#[test]
fn test_cleanup_unordered_windows_rechecks_screen_lock_fresh_before_removing_window() {
    use crate::manager::{MockWindowManagerApi, WindowManager};

    let mut harness = TestHarness::new().with_windows(2);
    harness.advance(Duration::from_millis(100));

    harness.mock_state.os_vanish_window(1);

    let mut wm = MockWindowManagerApi::new();
    wm.expect_window_ordered_in().returning(|id| Ok(id != 1));
    wm.expect_screen_locked().return_const(false);
    wm.expect_screen_locked_fresh()
        .times(1..)
        .return_const(true);
    wm.expect_displays_unsettled().return_const(false);
    wm.expect_active_display_space()
        .returning(|_| Ok(TEST_WORKSPACE_ID));
    wm.expect_present_displays().returning(Vec::new);
    wm.expect_windows_on_screen().returning(|| Some(vec![0]));
    harness
        .app
        .world_mut()
        .insert_resource(WindowManager(Box::new(wm)));

    harness.advance(Duration::from_millis(5200));

    assert!(
        window_exists(harness.app.world_mut(), 1),
        "fresh screen-lock check must protect locked windows from removal when cached state is stale"
    );
}

/// Regression for S3: `confirm_space_departures` must use `screen_locked_fresh()`
/// so a stale cached `false` on wake does not confirm departure of a locked window.
#[test]
fn test_space_notification_rechecks_screen_lock_fresh_before_confirming_departure() {
    use crate::manager::{MockWindowManagerApi, WindowManager};

    let mut harness = TestHarness::new().with_windows(2);
    harness.advance(Duration::from_millis(100));

    harness.mock_state.os_vanish_window(1);

    let mut wm = MockWindowManagerApi::new();
    wm.expect_window_ordered_in().returning(|id| Ok(id != 1));
    wm.expect_screen_locked().return_const(false);
    wm.expect_screen_locked_fresh()
        .times(1..)
        .return_const(true);
    wm.expect_displays_unsettled().return_const(false);
    wm.expect_present_displays().returning(Vec::new);
    harness
        .app
        .world_mut()
        .insert_resource(WindowManager(Box::new(wm)));

    harness
        .app
        .world_mut()
        .write_message::<Event>(Event::WindowDestroyed {
            window_id: 1,
            source: DestroySource::SpaceNotification,
        });
    harness.advance(Duration::from_millis(60));

    assert!(
        window_exists(harness.app.world_mut(), 1),
        "fresh screen-lock check must keep a locked window awaiting handle recovery"
    );
}

/// Closing a floating window despawns it, which removes its `Unmanaged` marker.
/// That removal must not put the dying window back into the layout strip.
#[test]
fn test_closing_floating_window_does_not_reinsert_it_into_the_strip() {
    let commands = vec![
        Event::Command {
            command: Command::PrintState,
        },
        Event::Command {
            command: Command::PrintState,
        },
    ];

    let mut params = WindowParams::new("^Window 1$", None);
    params.floating = Some(true);
    let config: Config = (MainOptions::default(), vec![params]).into();

    TestHarness::new()
        .with_config(config)
        .with_windows(3)
        .on_iteration(0, |_world, state| state.os_close_window(1))
        .on_iteration(1, |world, _state| {
            assert!(!window_exists(world, 1), "closed window must be despawned");
            let mut strips = world.query::<&LayoutStrip>();
            let entities = strips
                .iter(world)
                .flat_map(LayoutStrip::all_windows)
                .collect::<Vec<_>>();
            for entity in entities {
                assert!(
                    world.get::<crate::manager::Window>(entity).is_some(),
                    "strip holds {entity}, which is no longer a window"
                );
            }
        })
        .run(commands);
}

// 2026-10-26: A captured Emacs popup disappeared just before focus jumped to
// the other half-screen tile. Closing an unfocused popup must preserve focus.
#[test]
fn test_closing_unfocused_popup_preserves_editor_focus() {
    let mut tiled = WindowParams::new(".*", None);
    tiled.width = Some(InitialWindowWidth::Ratio(0.5));
    let mut popup = WindowParams::new("^Window 2$", None);
    popup.floating = Some(true);
    popup.dont_focus = Some(true);
    let config: Config = (MainOptions::default(), vec![tiled, popup]).into();

    TestHarness::new()
        .with_config(config)
        .with_windows(3)
        .on_iteration(0, |_world, state| state.focus_window(1))
        .on_iteration(1, |world, state| {
            assert_focused!(world, 1);
            state.os_close_window(2);
        })
        .on_iteration(2, |world, _state| {
            assert!(!window_exists(world, 2), "closed popup must be removed");
            assert_focused!(world, 1);
        })
        .run(vec![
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

fn window_x(world: &mut World, id: i32) -> i32 {
    let mut query = world.query::<&crate::manager::Window>();
    query
        .iter(world)
        .find(|window| window.id() == id)
        .unwrap_or_else(|| panic!("window {id} not found"))
        .frame()
        .min
        .x
}

fn window_exists(world: &mut World, id: i32) -> bool {
    let mut query = world.query::<&crate::manager::Window>();
    query.iter(world).any(|window| window.id() == id)
}

/// A last column that ends short of the display edge grows past it at 75% and
/// is clamped onto it. When the preset cycle wraps to 25%, the column must
/// return around its original center instead of staying pinned to the edge.
#[test]
fn test_preset_cycle_returns_a_clamped_last_column_to_its_center() {
    let options = MainOptions {
        auto_center: Some(crate::config::AutoCenter::Off),
        preset_column_widths: vec![0.25, 0.5, 0.75],
        ..Default::default()
    };
    let mut params = WindowParams::new(".*", None);
    params.width = Some(InitialWindowWidth::Ratio(0.45));
    let config: Config = (options, vec![params]).into();
    let mut harness = TestHarness::new().with_config(config).with_windows(2);
    harness.run(vec![
        Event::MenuOpened { window_id: 0 },
        Event::Command {
            command: Command::Window(Operation::Focus(Direction::Last)),
        },
    ]);
    harness.advance(Duration::from_secs(1));
    assert_window_at!(harness.world(), 1, 461, TEST_MENUBAR_HEIGHT);
    for _ in 0..2 {
        harness.app.world_mut().write_message(Event::Command {
            command: Command::Window(Operation::Resize(ResizeDirection::Grow)),
        });
        harness.advance(Duration::from_secs(1));
    }
    assert_window_size!(harness.world(), 1, 256, 748);
    assert_window_at!(harness.world(), 1, 563, TEST_MENUBAR_HEIGHT);
}

fn clamped_last_column_harness(animation_speed: Option<f64>) -> TestHarness {
    let options = MainOptions {
        auto_center: Some(crate::config::AutoCenter::Off),
        preset_column_widths: vec![0.25, 0.5, 0.75],
        animation_speed,
        ..Default::default()
    };
    let mut params = WindowParams::new(".*", None);
    params.width = Some(InitialWindowWidth::Ratio(0.45));
    let config: Config = (options, vec![params]).into();
    TestHarness::new().with_config(config).with_windows(2)
}

fn grow_width(harness: &mut TestHarness, wait: Duration) {
    harness.app.world_mut().write_message(Event::Command {
        command: Command::Window(Operation::Resize(ResizeDirection::Grow)),
    });
    harness.advance(wait);
}

/// Focusing another column and coming back ends the width run, so the next
/// change anchors where the column now stands: flush on the right edge.
#[test]
fn test_a_focus_change_ends_the_width_run() {
    let mut harness = clamped_last_column_harness(None);
    harness.run(vec![
        Event::MenuOpened { window_id: 0 },
        Event::Command {
            command: Command::Window(Operation::Focus(Direction::Last)),
        },
    ]);
    harness.advance(Duration::from_secs(1));
    grow_width(&mut harness, Duration::from_secs(1));
    assert_window_at!(harness.world(), 1, 256, TEST_MENUBAR_HEIGHT);
    for direction in [Direction::First, Direction::Last] {
        harness.app.world_mut().write_message(Event::Command {
            command: Command::Window(Operation::Focus(direction)),
        });
        harness.advance(Duration::from_secs(1));
    }
    grow_width(&mut harness, Duration::from_secs(1));
    assert_window_size!(harness.world(), 1, 256, 748);
    assert_window_at!(harness.world(), 1, 768, TEST_MENUBAR_HEIGHT);
}

/// Width changes pressed while the previous one still animates keep the run's
/// center instead of reading an intermediate frame.
#[test]
fn test_rapid_animated_width_changes_keep_the_run_center() {
    let mut harness = clamped_last_column_harness(Some(30.0));
    harness.run(vec![
        Event::MenuOpened { window_id: 0 },
        Event::Command {
            command: Command::Window(Operation::Focus(Direction::Last)),
        },
    ]);
    harness.advance(Duration::from_secs(2));
    grow_width(&mut harness, Duration::from_millis(20));
    grow_width(&mut harness, Duration::from_secs(3));
    assert_window_size!(harness.world(), 1, 256, 748);
    assert_window_at!(harness.world(), 1, 563, TEST_MENUBAR_HEIGHT);
}

/// An app that refuses the requested width does not end the run, so cycling
/// back still returns the column around its original center.
#[test]
fn test_a_refused_width_keeps_the_run_center() {
    let mut harness = clamped_last_column_harness(None);
    harness.mock_state.update_window(1, |window| {
        window.maximum_size = Some(crate::manager::Size::new(750, 1312));
    });
    harness.run(vec![
        Event::MenuOpened { window_id: 0 },
        Event::Command {
            command: Command::Window(Operation::Focus(Direction::Last)),
        },
    ]);
    harness.advance(Duration::from_secs(1));
    grow_width(&mut harness, Duration::from_secs(2));
    grow_width(&mut harness, Duration::from_secs(2));
    assert_window_size!(harness.world(), 1, 256, 748);
    assert_window_at!(harness.world(), 1, 563, TEST_MENUBAR_HEIGHT);
}

/// Moving the pointer with the mouse resize modifier ends the width run, so the
/// next change anchors where the column now stands.
#[test]
fn test_a_mouse_resize_gesture_ends_the_width_run() {
    let options = MainOptions {
        auto_center: Some(crate::config::AutoCenter::Off),
        preset_column_widths: vec![0.25, 0.5, 0.75],
        mouse_resize_modifier: Some(crate::platform::Modifiers::ALT),
        ..Default::default()
    };
    let mut params = WindowParams::new(".*", None);
    params.width = Some(InitialWindowWidth::Ratio(0.45));
    let config: Config = (options, vec![params]).into();
    let mut harness = TestHarness::new().with_config(config).with_windows(2);
    harness.run(vec![
        Event::MenuOpened { window_id: 0 },
        Event::Command {
            command: Command::Window(Operation::Focus(Direction::Last)),
        },
    ]);
    harness.advance(Duration::from_secs(1));
    grow_width(&mut harness, Duration::from_secs(1));
    assert_window_at!(harness.world(), 1, 256, TEST_MENUBAR_HEIGHT);
    for x in [5.0, 6.0] {
        harness
            .app
            .world_mut()
            .write_message(crate::events::InputEvent(Event::MouseMoved {
                point: objc2_core_foundation::CGPoint::new(x, 5.0),
                delta_y: 0,
                timestamp: std::time::Instant::now(),
                modifiers: crate::platform::Modifiers::LALT,
            }));
        harness.advance(Duration::from_millis(20));
    }
    grow_width(&mut harness, Duration::from_secs(1));
    assert_window_size!(harness.world(), 1, 256, 748);
    assert_window_at!(harness.world(), 1, 768, TEST_MENUBAR_HEIGHT);
}

#[test]
fn test_refused_width_settles_left_right_and_center() {
    for (initial_width, focus, grow, accepted, expected_x) in [
        (0.5, Direction::First, true, 600, 0),
        (0.5, Direction::First, false, 400, 0),
        (0.5, Direction::Last, true, 600, 424),
        (0.5, Direction::Last, false, 400, 624),
        (0.45, Direction::Last, true, 750, 274),
        (0.45, Direction::Last, false, 400, 491),
    ] {
        let options = MainOptions {
            auto_center: Some(crate::config::AutoCenter::Off),
            ..Default::default()
        };
        let mut params = WindowParams::new(".*", None);
        params.width = Some(InitialWindowWidth::Ratio(initial_width));
        let config: Config = (options, vec![params]).into();
        let mut harness = TestHarness::new().with_config(config).with_windows(2);
        harness.run(vec![
            Event::MenuOpened { window_id: 0 },
            Event::Command {
                command: Command::Window(Operation::Focus(focus.clone())),
            },
        ]);
        harness.advance(Duration::from_secs(1));
        let id = i32::from(focus != Direction::First);
        harness.mock_state.update_window(id, |window| {
            if grow {
                window.maximum_size = Some(crate::manager::Size::new(accepted, 748));
            } else {
                window.minimum_size = Some(crate::manager::Size::new(accepted, 0));
            }
        });
        harness.app.world_mut().write_message(Event::Command {
            command: Command::Window(Operation::SetWidth(if grow { 0.75 } else { 0.25 })),
        });
        harness.advance(Duration::from_secs(3));
        assert_window_size!(harness.world(), id, accepted, 748);
        assert_window_at!(harness.world(), id, expected_x, TEST_MENUBAR_HEIGHT);
    }
}

fn refused_center_harness(animation_speed: Option<f64>) -> TestHarness {
    let mut harness = clamped_last_column_harness(animation_speed);
    harness.run(vec![
        Event::MenuOpened { window_id: 0 },
        Event::Command {
            command: Command::Window(Operation::Focus(Direction::Last)),
        },
    ]);
    harness.advance(Duration::from_secs(3));
    harness.mock_state.update_window(1, |window| {
        window.maximum_size = Some(crate::manager::Size::new(750, 748));
    });
    harness
}

fn set_width(harness: &mut TestHarness, ratio: f64) {
    harness.app.world_mut().write_message(Event::Command {
        command: Command::Window(Operation::SetWidth(ratio)),
    });
}

fn assert_width_settlement_idle(harness: &mut TestHarness) {
    use bevy::ecs::system::RunSystemOnce;
    assert!(
        harness
            .world()
            .query::<&crate::ecs::PendingWidthSettlement>()
            .iter(harness.world())
            .next()
            .is_none()
    );
    assert!(
        !harness
            .world()
            .run_system_once(|activity: crate::ecs::params::FrameActivity| activity.mid_frame())
            .unwrap()
    );
}

#[test]
fn test_width_settlement_repeated_refusal_and_idle() {
    let mut harness = refused_center_harness(None);
    set_width(&mut harness, 0.75);
    harness.advance(Duration::from_millis(400));
    set_width(&mut harness, 0.75);
    harness.advance(Duration::from_secs(3));
    assert_window_at!(harness.world(), 1, 274, TEST_MENUBAR_HEIGHT);
    assert_width_settlement_idle(&mut harness);
    set_width(&mut harness, 0.75);
    harness.advance(Duration::from_secs(3));
    assert_window_at!(harness.world(), 1, 274, TEST_MENUBAR_HEIGHT);
    assert_width_settlement_idle(&mut harness);
}

#[test]
fn test_width_settlement_honors_400ms_late_apply_with_and_without_notification() {
    for notify in [false, true] {
        for accepted in [768, 650] {
            let mut harness = refused_center_harness(None);
            set_width(&mut harness, 0.75);
            harness.advance(Duration::from_millis(400));
            harness.mock_state.update_window(1, |window| {
                window.maximum_size = None;
                window.frame.max.x = window.frame.min.x + accepted;
            });
            if notify {
                harness
                    .app
                    .world_mut()
                    .write_message(Event::WindowResized { window_id: 1 });
            }
            harness.advance(Duration::from_secs(3));
            let expected_x = if accepted == 768 { 256 } else { 366 };
            assert_window_size!(harness.world(), 1, accepted, 748);
            assert_window_at!(harness.world(), 1, expected_x, TEST_MENUBAR_HEIGHT);
            assert_width_settlement_idle(&mut harness);
        }
    }
}

#[test]
fn test_width_settlement_center_cancels_during_animation_and_grace() {
    for (speed, wait) in [(Some(8.0), 100), (None, 400)] {
        let mut harness = refused_center_harness(speed);
        set_width(&mut harness, 0.75);
        harness.advance(Duration::from_millis(wait));
        let owner = find_window_entity(1, harness.world());
        let center_destination = 512
            - harness
                .world()
                .get::<crate::ecs::Bounds>(owner)
                .unwrap()
                .0
                .x
                / 2;
        harness.app.world_mut().write_message(Event::Command {
            command: Command::Window(Operation::Center),
        });
        harness.advance(Duration::from_secs(4));
        let after_center = window_x(harness.world(), 1);
        assert_eq!(after_center, center_destination);
        harness.advance(Duration::from_secs(2));
        assert_eq!(window_x(harness.world(), 1), after_center);
        assert_ne!(after_center, 274, "Center must replace the old anchor");
        assert_width_settlement_idle(&mut harness);
    }
}

fn delayed_middle_resize_harness() -> TestHarness {
    let config: Config = (
        MainOptions {
            auto_center: Some(crate::config::AutoCenter::Off),
            preset_column_widths: vec![0.25, 0.5, 0.75],
            ..Default::default()
        },
        vec![],
    )
        .into();
    let mut harness = TestHarness::new().with_config(config).with_windows(3);
    harness.run(vec![
        Event::MenuOpened { window_id: 0 },
        Event::Command {
            command: Command::Window(Operation::Focus(Direction::East)),
        },
    ]);
    harness.advance(Duration::from_secs(1));
    harness.mock_state.update_window(1, |window| {
        window.minimum_size = Some(crate::manager::Size::new(400, 0));
    });
    harness
}

/// When a slow app settles asynchronously to a different width without emitting
/// `WindowResized`, and the strip moved during the grace period, settlement
/// still reads back the settled width and updates column bounds and neighbor
/// positions without recentering the strip back to the old anchor.
#[test]
fn test_width_settlement_reconciles_bounds_after_strip_moves_without_recentering() {
    let mut harness = delayed_middle_resize_harness();
    set_width(&mut harness, 0.25);
    harness.advance(Duration::from_millis(200));

    // Shift the strip during the settlement wait so its x differs from its settled target.
    let moved_x = {
        let world = harness.world();
        let owner = find_window_entity(1, world);
        assert!(
            world
                .get::<crate::ecs::PendingWidthSettlement>(owner)
                .is_some(),
            "test setup: window 1 should have PendingWidthSettlement while awaiting delayed resize"
        );
        let mut strip_pos = world
            .query_filtered::<&mut crate::ecs::Position, With<LayoutStrip>>()
            .single_mut(world)
            .expect("one strip");
        strip_pos.0.x -= 60;
        strip_pos.0.x + TEST_WINDOW_WIDTH
    };
    harness.advance(Duration::from_millis(50));

    // Slow app settles asynchronously to 320 px without emitting `WindowResized`.
    harness.mock_state.update_window(1, |window| {
        window.minimum_size = None;
        window.frame.max.x = window.frame.min.x + 320;
    });

    // Advance past `LATE_RESIZE_GRACE` and the 1-second grace period.
    harness.advance(Duration::from_secs(3));

    let world = harness.world();
    let owner = find_window_entity(1, world);
    assert_eq!(
        world.get::<crate::ecs::Bounds>(owner).expect("bounds").0.x,
        320
    );
    assert_window_size!(world, 1, 320, 748);
    assert_window_at!(world, 1, moved_x, TEST_MENUBAR_HEIGHT);
    assert_window_at!(world, 2, moved_x + 320, TEST_MENUBAR_HEIGHT);
    assert_width_settlement_idle(&mut harness);
}

/// Even when a user command (`Operation::Center`) ends `WidthRun` during the
/// grace period, a slow app that settles asynchronously without emitting
/// `WindowResized` still gets its column width and neighbor layout reconciled
/// without being yanked back to the pre-Center anchor.
#[test]
fn test_width_settlement_reconciles_bounds_after_width_run_cancelled_without_recentering() {
    let mut harness = delayed_middle_resize_harness();
    set_width(&mut harness, 0.25);
    harness.advance(Duration::from_millis(600));

    let owner = find_window_entity(1, harness.world());
    let center_x = 512
        - harness
            .world()
            .get::<crate::ecs::Bounds>(owner)
            .expect("bounds")
            .0
            .x
            / 2;
    harness.app.world_mut().write_message(Event::Command {
        command: Command::Window(Operation::Center),
    });
    harness.advance(Duration::from_millis(100));
    assert!(
        harness.world().get::<crate::ecs::WidthRun>(owner).is_none(),
        "test setup: Center should end WidthRun"
    );
    assert_eq!(window_x(harness.world(), 1), center_x);

    // Slow app settles asynchronously to 320 px without emitting `WindowResized`.
    harness.mock_state.update_window(1, |window| {
        window.minimum_size = None;
        window.frame.max.x = window.frame.min.x + 320;
    });

    // Advance past the 1-second grace period.
    harness.advance(Duration::from_secs(2));

    let world = harness.world();
    assert_eq!(
        world.get::<crate::ecs::Bounds>(owner).expect("bounds").0.x,
        320
    );
    assert_window_size!(world, 1, 320, 748);
    assert_window_at!(world, 1, center_x, TEST_MENUBAR_HEIGHT);
    assert_window_at!(world, 2, center_x + 320, TEST_MENUBAR_HEIGHT);
    assert_width_settlement_idle(&mut harness);
}

/// When a focused window refuses a shrink width and `adopt_refused_size` shifts
/// the strip via `EnsureVisibleMarker` to keep the wider window on screen, a
/// later delayed settle during `Grace` still re-anchors the column to its run
/// anchor instead of treating the engine's own visibility shift as user scroll.
#[test]
fn test_width_settlement_keeps_reanchoring_after_refusal_ensure_visible_shift() {
    let config: Config = (
        MainOptions {
            auto_center: Some(crate::config::AutoCenter::Off),
            preset_column_widths: vec![0.25, 0.5, 0.75],
            ..Default::default()
        },
        vec![],
    )
        .into();
    let mut harness = TestHarness::new().with_config(config).with_windows(3);
    harness.run(vec![
        Event::MenuOpened { window_id: 0 },
        Event::Command {
            command: Command::Window(Operation::Focus(Direction::Last)),
        },
    ]);
    harness.advance(Duration::from_secs(1));
    assert_focused!(harness.world(), 2);

    // Rightmost column refuses 0.25 (256 px) at 500 px so `adopt_refused_size`
    // overflows the right viewport edge and triggers `EnsureVisibleMarker`.
    harness.mock_state.update_window(2, |window| {
        window.minimum_size = Some(crate::manager::Size::new(500, 0));
    });
    set_width(&mut harness, 0.25);
    harness.advance(Duration::from_millis(700));

    // App later settles asynchronously to 320 px during `Grace`.
    harness.mock_state.update_window(2, |window| {
        window.minimum_size = None;
        window.frame.max.x = window.frame.min.x + 320;
    });
    harness.advance(Duration::from_secs(2));

    let world = harness.world();
    let owner = find_window_entity(2, world);
    assert_eq!(
        world.get::<crate::ecs::Bounds>(owner).expect("bounds").0.x,
        320
    );
    assert_window_size!(world, 2, 320, 748);
    assert_window_at!(world, 2, TEST_DISPLAY_WIDTH - 320, TEST_MENUBAR_HEIGHT);
    assert_width_settlement_idle(&mut harness);
}

#[test]
fn test_width_settlement_mixed_batches_give_interruption_precedence() {
    for width_first in [false, true] {
        let mut harness = refused_center_harness(None);
        let center = Event::Command {
            command: Command::Window(Operation::Center),
        };
        if width_first {
            set_width(&mut harness, 0.75);
            harness.app.world_mut().write_message(center);
        } else {
            harness.app.world_mut().write_message(center);
            set_width(&mut harness, 0.75);
        }
        harness.advance(Duration::from_secs(3));
        assert_width_settlement_idle(&mut harness);
        let owner = find_window_entity(1, harness.world());
        assert!(harness.world().get::<crate::ecs::WidthRun>(owner).is_none());
        set_width(&mut harness, 0.5);
        harness.advance(Duration::from_secs(3));
        assert!(harness.world().get::<crate::ecs::WidthRun>(owner).is_some());
        assert_width_settlement_idle(&mut harness);
    }
}

#[test]
fn test_width_settlement_final_read_failures_end_without_correction() {
    let mut harness = refused_center_harness(None);
    set_width(&mut harness, 0.75);
    harness.advance(Duration::from_millis(400));
    harness
        .mock_state
        .update_window(1, |window| window.frame_read_failures = u8::MAX);
    harness.advance(Duration::from_secs(3));
    assert_window_at!(harness.world(), 1, 256, TEST_MENUBAR_HEIGHT);
    let mut failures = 0;
    harness
        .mock_state
        .update_window(1, |window| failures = window.frame_read_failures);
    assert_eq!(failures, u8::MAX - 3);
    assert_width_settlement_idle(&mut harness);
}

#[test]
fn test_width_settlement_perpetual_geometry_changes_expire() {
    let mut harness = refused_center_harness(None);
    let stop_changing = harness.world().resource::<Time>().elapsed() + Duration::from_secs(11);
    harness.app.add_systems(
        Update,
        move |time: Res<Time>,
              mut bounds: Query<&mut crate::ecs::Bounds, With<crate::ecs::FocusedMarker>>| {
            if time.elapsed() < stop_changing {
                for mut bounds in &mut bounds {
                    bounds.set_changed();
                }
            }
        },
    );
    set_width(&mut harness, 0.75);
    harness.advance(Duration::from_millis(10_100));
    assert!(
        harness
            .world()
            .query::<&crate::ecs::PendingWidthSettlement>()
            .iter(harness.world())
            .next()
            .is_none()
    );
    harness.advance(Duration::from_secs(4));
    assert_width_settlement_idle(&mut harness);
}

#[cfg(feature = "lua")]
#[test]
fn test_width_settlement_lua_width_batches_preserve_the_run() {
    use crate::types::windowset::LayoutOp;
    for script_first in [false, true] {
        let mut harness = refused_center_harness(None);
        if script_first {
            harness.app.world_mut().write_message(Event::Command {
                command: Command::Layout(vec![LayoutOp::SetWidth {
                    window: 1,
                    ratio: 0.75,
                }]),
            });
        } else {
            set_width(&mut harness, 0.75);
        }
        harness.advance(Duration::from_millis(500));
        harness.app.world_mut().write_message(Event::Command {
            command: Command::PrintState,
        });
        harness.app.world_mut().write_message(Event::Command {
            command: Command::Lua(0),
        });
        harness.app.world_mut().write_message(Event::Command {
            command: Command::Layout(vec![LayoutOp::SetWidth {
                window: 1,
                ratio: 0.25,
            }]),
        });
        harness.advance(Duration::from_secs(3));
        assert_window_at!(harness.world(), 1, 563, TEST_MENUBAR_HEIGHT);
        assert_width_settlement_idle(&mut harness);
    }
}

/// A `subrole` window rule applies its effects only to windows reporting that
/// subrole: an app's dialog floats while its standard window stays tiled.
#[test]
fn test_subrole_window_rule_floats_only_matching_windows() {
    let config = Config::try_from(
        r#"
[options]

[bindings]

[windows.dialogs]
title = ".*"
subrole = "AXDialog"
floating = true
"#,
    )
    .expect("config should parse");

    let commands = vec![Event::Command {
        command: Command::PrintState,
    }];

    TestHarness::new()
        .with_config(config)
        .with_windows(1)
        .with_window(1, |window| window.subrole = "AXDialog".to_string())
        // Iterations are 0-indexed: this is the only command's iteration.
        .on_iteration(0, |world, _state| {
            let is_floating = |world: &mut World, id| {
                let entity = find_window_entity(id, world);
                matches!(
                    world.entity(entity).get::<crate::ecs::Unmanaged>(),
                    Some(crate::ecs::Unmanaged::Floating)
                )
            };
            assert!(!is_floating(world, 0), "standard window must stay tiled");
            assert!(is_floating(world, 1), "dialog must float");
        })
        .run(commands);
}

/// Regression test: during startup (`Initializing`), `apply_window_defaults` and
/// `apply_window_positions` must classify floating windows as `Unmanaged::Floating`
/// *before* `finish_setup` populates the workspace strip and selects the initial
/// focused window. Otherwise, a floating window that appears first in the
/// workspace window list is treated as managed by `finish_setup` and steals
/// `FocusedMarker` from the first tiled window, or `finish_setup` removes
/// `Initializing` before `apply_window_positions` runs and causes startup
/// windows to be treated as runtime spawns.
#[test]
fn test_startup_floating_window_does_not_steal_initial_focus_or_enter_strip() {
    let mut params = WindowParams::new("^Window 0$", None);
    params.floating = Some(true);
    let config: Config = (MainOptions::default(), vec![params]).into();

    let commands = vec![Event::Command {
        command: Command::PrintState,
    }];

    TestHarness::new()
        .with_config(config)
        .with_windows(3)
        .on_iteration(0, |world, _state| {
            let win0 = find_window_entity(0, world);
            let win1 = find_window_entity(1, world);
            let win2 = find_window_entity(2, world);

            assert!(
                matches!(
                    world.entity(win0).get::<crate::ecs::Unmanaged>(),
                    Some(crate::ecs::Unmanaged::Floating)
                ),
                "window 0 must be marked Unmanaged::Floating during startup"
            );
            assert!(
                world
                    .entity(win0)
                    .get::<crate::ecs::FocusedMarker>()
                    .is_none(),
                "floating window 0 must not receive initial FocusedMarker"
            );
            assert!(
                world
                    .entity(win1)
                    .get::<crate::ecs::FocusedMarker>()
                    .is_some(),
                "first tiled window (1) must receive initial FocusedMarker"
            );

            let mut strips = world.query::<&LayoutStrip>();
            let strip = strips.single(world).expect("single active strip");
            assert_eq!(
                strip.all_windows(),
                vec![win1, win2],
                "strip must contain only tiled windows in workspace order without holes"
            );
            assert_window_at!(world, 1, 0, TEST_MENUBAR_HEIGHT);
            assert_window_at!(world, 2, TEST_WINDOW_WIDTH, TEST_MENUBAR_HEIGHT);
        })
        .run(commands);
}

/// Regression test: stacking an already-focused window (`Operation::Stack(Side::West)`)
/// when `auto_center = false` and `continuous_swipe = false` must compute the
/// strip offset from the window's new layout slot (`layout_position.0 + strip_target`)
/// and clamp the strip to `display_bounds.min.x` (`0`) when the stacked strip fits
/// inside the viewport, rather than anchoring the strip to the window's pre-stack
/// `moving_frame` X coordinate (`400`).
#[test]
fn test_stacking_focused_window_pins_strip_to_left_edge_when_strip_fits_viewport() {
    let commands = vec![
        Event::MenuOpened { window_id: 0 },
        Event::Command {
            command: Command::Window(Operation::Focus(Direction::Last)),
        },
        Event::Command {
            command: Command::Window(Operation::Stack(Side::West)),
        },
    ];

    TestHarness::new()
        .with_windows(2)
        .on_iteration(1, |world, _state| {
            assert_window_at!(world, 0, 0, TEST_MENUBAR_HEIGHT);
            assert_window_at!(world, 1, TEST_WINDOW_WIDTH, TEST_MENUBAR_HEIGHT);
        })
        .on_iteration(2, |world, _state| {
            let mut query = world
                .query_filtered::<&crate::ecs::Position, With<crate::ecs::ActiveWorkspaceMarker>>();
            let strip_pos = query.single(world).expect("active strip").0;
            assert_eq!(
                strip_pos.x, 0,
                "single-column stacked strip that fits the display must stay pinned at x = 0"
            );
            assert_window_at!(world, 0, 0, TEST_MENUBAR_HEIGHT);
            assert_window_at!(world, 1, 0, 394);
        })
        .run(commands);
}

#[test]
fn test_window_resize_moves_subsequent_windows_in_strip() {
    let commands = vec![
        Event::MenuOpened { window_id: 0 },
        Event::Command {
            command: Command::Window(Operation::Resize(ResizeDirection::Grow)),
        },
        Event::Command {
            command: Command::Window(Operation::Resize(ResizeDirection::Shrink)),
        },
    ];

    let config: Config = (
        MainOptions {
            preset_column_widths: vec![0.25, 0.5, 0.75],
            continuous_swipe: Some(false),
            ..Default::default()
        },
        vec![],
    )
        .into();

    TestHarness::new()
        .with_config(config)
        .with_windows(3)
        .on_iteration(0, |world, _state| {
            assert_window_at!(world, 0, 0, TEST_MENUBAR_HEIGHT);
            assert_window_at!(world, 1, 400, TEST_MENUBAR_HEIGHT);
            assert_window_at!(world, 2, 800, TEST_MENUBAR_HEIGHT);
        })
        .on_iteration(1, |world, _state| {
            // Window 0 grows from 400 -> 512; windows 1 and 2 must shift right.
            assert_window_size!(world, 0, 512, 748);
            assert_window_at!(world, 0, 0, TEST_MENUBAR_HEIGHT);
            assert_window_at!(world, 1, 512, TEST_MENUBAR_HEIGHT);
            assert_window_at!(world, 2, 912, TEST_MENUBAR_HEIGHT);
        })
        .on_iteration(2, |world, _state| {
            // Window 0 shrinks from 512 -> 256; windows 1 and 2 must shift left.
            assert_window_size!(world, 0, 256, 748);
            assert_window_at!(world, 0, 0, TEST_MENUBAR_HEIGHT);
            assert_window_at!(world, 1, 256, TEST_MENUBAR_HEIGHT);
            assert_window_at!(world, 2, 656, TEST_MENUBAR_HEIGHT);
        })
        .run(commands);
}

#[test]
fn test_window_resize_middle_column_centers_around_window_and_shifts_strip() {
    let commands = vec![
        Event::MenuOpened { window_id: 0 },
        Event::Command {
            command: Command::Window(Operation::Focus(Direction::East)),
        },
        Event::Command {
            command: Command::Window(Operation::Resize(ResizeDirection::Shrink)),
        },
    ];

    let config: Config = (
        MainOptions {
            preset_column_widths: vec![0.25, 0.5, 0.75],
            continuous_swipe: Some(true),
            ..Default::default()
        },
        vec![],
    )
        .into();

    TestHarness::new()
        .with_config(config)
        .with_windows(3)
        .on_iteration(1, |world, _state| {
            assert_window_at!(world, 0, 0, TEST_MENUBAR_HEIGHT);
            assert_window_at!(world, 1, 400, TEST_MENUBAR_HEIGHT);
            assert_window_at!(world, 2, 800, TEST_MENUBAR_HEIGHT);
        })
        .on_iteration(2, |world, _state| {
            // Window 1 shrinks from 400 -> 256 around its center (600):
            // its new screen x is 600 - 128 = 472, so the strip shifts right
            // by +72: window 0 moves to 72, window 1 to 472, and window 2 to 728.
            assert_window_size!(world, 1, 256, 748);
            assert_window_at!(world, 0, 72, TEST_MENUBAR_HEIGHT);
            assert_window_at!(world, 1, 472, TEST_MENUBAR_HEIGHT);
            assert_window_at!(world, 2, 728, TEST_MENUBAR_HEIGHT);
        })
        .run(commands);
}

/// Even when `window_hidden_ratio` lets a window stay partly off screen,
/// maximize brings it fully on screen, and restore puts it back in place.
#[test]
fn test_maximize_fills_the_display_when_window_was_partially_offscreen() {
    let config: Config = (
        MainOptions {
            window_hidden_ratio: Some(0.5),
            continuous_swipe: Some(true),
            ..Default::default()
        },
        vec![],
    )
        .into();
    let window_command = |operation| Event::Command {
        command: Command::Window(operation),
    };
    let settle = Duration::from_secs(2);
    let mut harness = TestHarness::new().with_config(config).with_windows(2);
    harness.run(vec![
        Event::MenuOpened { window_id: 0 },
        window_command(Operation::Center),
    ]);
    harness.advance(settle);
    // Window 0 (width 400) is centered at x = 312.
    assert_window_at!(harness.world(), 0, 312, TEST_MENUBAR_HEIGHT);

    harness.run(vec![window_command(Operation::Maximize)]);
    harness.advance(settle);
    assert_window_size!(harness.world(), 0, 1024, 748);
    assert_window_at!(harness.world(), 0, 0, TEST_MENUBAR_HEIGHT);

    harness.run(vec![window_command(Operation::Maximize)]);
    harness.advance(settle);
    assert_window_size!(harness.world(), 0, 400, 748);
    assert_window_at!(harness.world(), 0, 312, TEST_MENUBAR_HEIGHT);
}

/// macOS can focus a window the engine does not manage yet, while the engine
/// still marks the window that had focus. The float command must not float
/// that window, which the user is no longer looking at.
#[test]
fn floating_waits_for_the_window_macos_has_focused() {
    let mut harness = TestHarness::new().with_windows(2);
    harness.settle();
    let state = harness.mock_state.clone();
    let frame = IRect::new(0, 0, TEST_WINDOW_WIDTH, TEST_WINDOW_HEIGHT);
    state.spawn_window(TEST_PROCESS_ID, TEST_WORKSPACE_ID, 9, frame);
    state.set_focused_window(9);
    let manage = Event::Command {
        command: Command::Window(Operation::Manage),
    };
    let floating = |harness: &mut TestHarness| {
        let entity = find_window_entity(0, harness.world());
        harness
            .world()
            .get::<crate::ecs::Unmanaged>(entity)
            .is_some()
    };

    harness.run(vec![manage.clone()]);
    assert!(!floating(&mut harness), "the unfocused window stays tiled");

    state.set_focused_window(0);
    harness.run(vec![manage]);
    assert!(floating(&mut harness), "the focused window floats");
}

fn slot_near_the_screen_bottom() -> (TestHarness, IRect) {
    let config = Config::try_from(
        r#"
[padding]
top = 4
right = 4
bottom = 4
left = 4

[windows.gaps]
title = ".*"
horizontal_padding = 4
vertical_padding = 4
"#,
    )
    .expect("config parses");
    let mut harness = TestHarness::new().with_config(config).with_windows(3);
    harness.settle();
    harness.advance(Duration::from_secs(2));
    let slot = os_frame(&harness);
    (harness, slot)
}

fn os_frame(harness: &TestHarness) -> IRect {
    let mut frame = None;
    harness
        .mock_state
        .update_window(1, |window| frame = Some(window.frame));
    frame.expect("window 1")
}

fn stick_to_the_screen_bottom(harness: &TestHarness) {
    harness.mock_state.update_window(1, |window| {
        window.sticky_bottom = Some(TEST_DISPLAY_HEIGHT);
    });
}

fn macos_tile(harness: &TestHarness, frame: IRect) {
    harness.mock_state.os_move_window(1, frame.min);
    harness.mock_state.os_resize_window(1, frame.size());
}

const FILL: IRect = IRect {
    min: IVec2::new(0, TEST_MENUBAR_HEIGHT),
    max: IVec2::new(TEST_DISPLAY_WIDTH, TEST_DISPLAY_HEIGHT),
};

#[test]
fn macos_fill_returns_a_tiled_window_to_its_slot_near_the_screen_bottom() {
    let (mut harness, slot) = slot_near_the_screen_bottom();
    stick_to_the_screen_bottom(&harness);

    macos_tile(&harness, FILL);
    harness.advance(Duration::from_secs(3));

    assert_eq!(os_frame(&harness), slot);
}

#[test]
fn macos_right_half_tile_returns_a_window_to_its_slot_near_the_screen_bottom() {
    let (mut harness, slot) = slot_near_the_screen_bottom();
    stick_to_the_screen_bottom(&harness);

    macos_tile(
        &harness,
        IRect::new(
            TEST_DISPLAY_WIDTH / 2,
            TEST_MENUBAR_HEIGHT,
            TEST_DISPLAY_WIDTH,
            TEST_DISPLAY_HEIGHT,
        ),
    );
    harness.advance(Duration::from_secs(3));

    assert_eq!(os_frame(&harness), slot);
}

#[test]
fn a_late_lowering_after_a_tile_still_returns_the_window_to_its_slot() {
    let (mut harness, slot) = slot_near_the_screen_bottom();
    stick_to_the_screen_bottom(&harness);
    harness.mock_state.update_window(1, |window| {
        window.late_height = Some(slot.height() - crate::ecs::maximize::EDGE_RELEASE);
    });

    macos_tile(&harness, FILL);
    let mut delayed = false;
    for _ in 0..200 {
        harness.advance(Duration::from_millis(16));
        harness
            .mock_state
            .update_window(1, |window| delayed = !window.late_resizes.is_empty());
        if delayed {
            break;
        }
    }
    assert!(delayed, "the lowering is delayed");
    harness.advance(Duration::from_millis(1200));
    harness.mock_state.os_apply_late_resizes(1);
    harness.advance(Duration::from_secs(3));

    assert_eq!(os_frame(&harness), slot);
    let world = harness.world();
    let entity = find_window_entity(1, world);
    assert!(
        !world.entity(entity).contains::<crate::ecs::MinimumHeight>(),
        "the late lowering is not kept as the app's minimum height"
    );
}

#[test]
fn macos_fill_again_after_the_slot_returns_the_window_to_its_slot_again() {
    let (mut harness, slot) = slot_near_the_screen_bottom();
    stick_to_the_screen_bottom(&harness);

    macos_tile(&harness, FILL);
    let mut reached = false;
    for _ in 0..60 {
        harness.advance(Duration::from_millis(16));
        reached = os_frame(&harness) == slot && restore_reached(&mut harness);
        if reached {
            break;
        }
    }
    assert!(reached, "the window returns to its slot within the hold");
    macos_tile(&harness, FILL);
    harness.advance(Duration::from_secs(3));

    assert_eq!(os_frame(&harness), slot);
}

fn restore_reached(harness: &mut TestHarness) -> bool {
    let world = harness.world();
    let entity = find_window_entity(1, world);
    world
        .get::<crate::ecs::drag::NativeResizeStart>(entity)
        .is_some_and(crate::ecs::drag::NativeResizeStart::reached)
}

#[test]
fn a_minimum_height_taller_than_the_slot_is_kept_after_a_tile() {
    let (mut harness, slot) = slot_near_the_screen_bottom();
    let minimum = slot.height() + 4;
    harness.mock_state.update_window(1, |window| {
        window.minimum_size = Some(crate::manager::Size::new(0, minimum));
    });

    macos_tile(&harness, FILL);
    harness.advance(Duration::from_secs(3));

    assert_eq!(
        os_frame(&harness),
        IRect::new(slot.min.x, slot.min.y, slot.max.x, slot.min.y + minimum)
    );
    let resize_writes = |harness: &TestHarness| {
        let mut writes = 0;
        harness
            .mock_state
            .update_window(1, |window| writes = window.resize_writes);
        writes
    };
    let settled = resize_writes(&harness);
    harness.advance(Duration::from_secs(2));
    assert_eq!(
        resize_writes(&harness),
        settled,
        "no size writes after settling"
    );
}

const FINDER_PID: crate::platform::Pid = TEST_PROCESS_ID + 50;

fn spawned_finder_window(config: Config, mounted_disk_image: bool, frame: IRect) -> TestHarness {
    let mut harness = TestHarness::new()
        .with_config(config)
        .with_windows(2)
        .with_focused_window(0)
        .with_app(FINDER_PID, "com.apple.finder", "Finder", |_| {});
    harness.advance(Duration::from_millis(500));
    let window = harness
        .mock_state
        .spawn_window(FINDER_PID, TEST_WORKSPACE_ID, 2, frame);
    harness.mock_state.update_window(2, |window| {
        window.title = "MiriDMGBranded".to_string();
        window.quirks.mounted_disk_image = mounted_disk_image;
    });
    harness.world().trigger(SpawnWindowTrigger(vec![window]));
    harness.advance(Duration::from_millis(500));
    harness
}

#[test]
fn a_mounted_disk_image_finder_window_floats_and_keeps_its_frame() {
    let branded = IRect::new(200, 200, 740, 580);
    let mut harness = spawned_finder_window(Config::default(), true, branded);

    let world = harness.world();
    let entity = find_window_entity(2, world);
    assert!(matches!(
        world.entity(entity).get::<crate::ecs::Unmanaged>(),
        Some(crate::ecs::Unmanaged::Floating)
    ));
    let mut query = world.query::<&LayoutStrip>();
    assert!(
        !query.iter(world).any(|strip| strip.contains(entity)),
        "a mounted DMG installer window must not join a tiled column"
    );
    crate::assert_focused!(world, 2);
    let mut actual_frame = IRect::default();
    harness
        .mock_state
        .update_window(2, |window| actual_frame = window.frame);
    assert_eq!(actual_frame, branded);
}

#[test]
fn a_regular_finder_window_stays_tiled() {
    let frame = IRect::new(200, 200, 740, 580);
    let mut harness = spawned_finder_window(Config::default(), false, frame);

    let world = harness.world();
    let entity = find_window_entity(2, world);
    assert!(
        world
            .entity(entity)
            .get::<crate::ecs::Unmanaged>()
            .is_none()
    );
    let mut query = world.query::<&LayoutStrip>();
    assert!(query.iter(world).any(|strip| strip.contains(entity)));
}

#[test]
fn a_non_finder_window_is_not_treated_as_mounted_disk_image() {
    let mut harness = TestHarness::new().with_windows(2).with_focused_window(0);
    harness.advance(Duration::from_millis(500));
    let frame = IRect::new(200, 200, 740, 580);
    let window = harness
        .mock_state
        .spawn_window(TEST_PROCESS_ID, TEST_WORKSPACE_ID, 2, frame);
    harness
        .mock_state
        .update_window(2, |window| window.quirks.mounted_disk_image = true);
    harness.world().trigger(SpawnWindowTrigger(vec![window]));
    harness.advance(Duration::from_millis(500));

    let world = harness.world();
    let entity = find_window_entity(2, world);
    assert!(
        world
            .entity(entity)
            .get::<crate::ecs::Unmanaged>()
            .is_none()
    );
    let mut query = world.query::<&LayoutStrip>();
    assert!(query.iter(world).any(|strip| strip.contains(entity)));
}

#[test]
fn toggling_float_on_a_mounted_disk_image_window_tiles_it() {
    let branded = IRect::new(200, 200, 740, 580);
    let mut harness = spawned_finder_window(Config::default(), true, branded);
    harness.mock_state.focus_window(2);
    harness.run(vec![Event::Command {
        command: Command::Window(Operation::Manage),
    }]);
    harness.advance(Duration::from_millis(500));

    let world = harness.world();
    let entity = find_window_entity(2, world);
    assert!(
        world
            .entity(entity)
            .get::<crate::ecs::Unmanaged>()
            .is_none()
    );
    let mut query = world.query::<&LayoutStrip>();
    assert!(query.iter(world).any(|strip| strip.contains(entity)));
}

#[test]
fn new_window_on_inactive_space_joins_that_space_strip() {
    const OTHER_WORKSPACE_ID: WorkspaceId = 3;

    TestHarness::new()
        .with_display(
            TEST_DISPLAY_ID,
            IRect::new(0, 0, TEST_DISPLAY_WIDTH, TEST_DISPLAY_HEIGHT),
            vec![TEST_WORKSPACE_ID, OTHER_WORKSPACE_ID],
        )
        .with_windows(1)
        .on_iteration(0, |world, state| {
            let frame = IRect::new(0, 0, TEST_WINDOW_WIDTH, TEST_WINDOW_HEIGHT);
            let window = state.spawn_window(TEST_PROCESS_ID, OTHER_WORKSPACE_ID, 1, frame);
            world.trigger(SpawnWindowTrigger(vec![window]));
        })
        .on_iteration(1, |world, _state| {
            let mut strips = world.query::<(&LayoutStrip, Has<ActiveWorkspaceMarker>)>();
            let new_window = find_window_entity(1, world);
            let mut active_ids = vec![];
            for (strip, active) in strips.iter(world) {
                if active {
                    active_ids.push(strip.id());
                }
                assert_eq!(
                    strip.contains(new_window),
                    strip.id() == OTHER_WORKSPACE_ID,
                    "window 1 must only be in the strip of its own Space (strip {})",
                    strip.id()
                );
            }
            assert_eq!(active_ids, vec![TEST_WORKSPACE_ID]);
        })
        .run(vec![
            Event::MenuOpened { window_id: 0 },
            Event::Command {
                command: Command::PrintState,
            },
        ]);
}

#[test]
fn new_window_on_active_space_keeps_after_focus_placement() {
    TestHarness::new()
        .with_windows(2)
        .with_focused_window(0)
        .on_iteration(0, |world, state| {
            let frame = IRect::new(0, 0, TEST_WINDOW_WIDTH, TEST_WINDOW_HEIGHT);
            let window = state.spawn_window(TEST_PROCESS_ID, TEST_WORKSPACE_ID, 2, frame);
            world.trigger(SpawnWindowTrigger(vec![window]));
        })
        .on_iteration(1, |world, _state| {
            let new_window = find_window_entity(2, world);
            let mut strips = world.query::<(&LayoutStrip, Has<ActiveWorkspaceMarker>)>();
            let (strip, _) = strips
                .iter(world)
                .find(|(_, active)| *active)
                .expect("active strip");
            assert_eq!(strip.index_of(new_window).ok(), Some(1));
        })
        .run(vec![
            Event::MenuOpened { window_id: 0 },
            Event::Command {
                command: Command::PrintState,
            },
        ]);
}

/// A harness with `count` windows and `auto_center` as given, settled.
fn balance_harness(count: i32, auto_center: bool) -> TestHarness {
    balance_harness_with(
        count,
        MainOptions {
            auto_center: Some(auto_center.into()),
            ..Default::default()
        },
    )
}

fn balance_harness_with(count: i32, options: MainOptions) -> TestHarness {
    let config: Config = (options, vec![]).into();
    let mut h = TestHarness::new().with_config(config).with_windows(count);
    balance_pump(&mut h, Command::PrintState);
    h
}

/// A second of simulated time: long enough for any resize or slide to land.
fn balance_settle(h: &mut TestHarness) {
    h.advance(Duration::from_secs(1));
}

fn balance_pump(h: &mut TestHarness, command: Command) {
    h.app
        .world_mut()
        .write_message::<Event>(Event::Command { command });
    balance_settle(h);
}

fn balance_focus(h: &mut TestHarness, id: crate::platform::WinID) {
    h.mock_state.focus_window(id);
    balance_settle(h);
}

/// Window `id`'s frame as it was last placed.
fn balance_frame(h: &mut TestHarness, id: crate::platform::WinID) -> IRect {
    let world = h.app.world_mut();
    let mut query = world.query::<&crate::manager::Window>();
    query
        .iter(world)
        .find(|w| w.id() == id)
        .expect("window not found")
        .frame()
}

/// Gives each window its width, focuses `focused`, balances, and checks the
/// focused window kept its place on screen while the others took its width.
fn assert_balance_keeps_focused_in_place(
    h: &mut TestHarness,
    widths: &[(crate::platform::WinID, f64)],
    focused: crate::platform::WinID,
    ids: &[crate::platform::WinID],
) {
    for &(id, ratio) in widths {
        balance_focus(h, id);
        balance_pump(h, Command::Window(Operation::SetWidth(ratio)));
    }
    balance_focus(h, focused);
    let before = balance_frame(h, focused);

    balance_pump(h, Command::Window(Operation::Balance));

    let after = balance_frame(h, focused);
    assert_eq!(
        after.min.x, before.min.x,
        "focused window moved: {before:?} -> {after:?}"
    );
    for &id in ids {
        assert_eq!(
            balance_frame(h, id).width(),
            before.width(),
            "window {id} width"
        );
    }
}

#[test]
fn balance_keeps_focused_in_place_when_others_were_wider() {
    for auto_center in [true, false] {
        let mut h = balance_harness(4, auto_center);
        assert_balance_keeps_focused_in_place(&mut h, &[(2, 0.25)], 2, &[0, 1, 2, 3]);
    }
}

#[test]
fn balance_keeps_focused_in_place_when_others_were_narrower() {
    for auto_center in [true, false] {
        let mut h = balance_harness(4, auto_center);
        assert_balance_keeps_focused_in_place(
            &mut h,
            &[(0, 0.25), (1, 0.25), (3, 0.25), (2, 0.5)],
            2,
            &[0, 1, 2, 3],
        );
    }
}

#[test]
fn balance_of_first_column_leaves_it_in_place() {
    for auto_center in [true, false] {
        let mut h = balance_harness(4, auto_center);
        assert_balance_keeps_focused_in_place(&mut h, &[(0, 0.25)], 0, &[0, 1, 2, 3]);
    }
}

#[test]
fn balance_keeps_focused_in_place_after_a_stack() {
    for auto_center in [true, false] {
        let mut h = balance_harness(5, auto_center);
        // Window 1 onto window 0's column: a stack left of the focused window.
        balance_focus(&mut h, 1);
        balance_pump(&mut h, Command::Window(Operation::Stack(Side::West)));
        assert_balance_keeps_focused_in_place(&mut h, &[(3, 0.25)], 3, &[0, 2, 3, 4]);
    }
}

/// With `auto_center` and continuous swipes off, a strip that fits after
/// balancing is pinned to the left edge, measured by its new width rather
/// than the old.
#[test]
fn balance_pins_a_strip_that_now_fits_to_the_left_edge() {
    let mut h = balance_harness_with(
        3,
        MainOptions {
            auto_center: Some(crate::config::AutoCenter::Off),
            continuous_swipe: Some(false),
            ..Default::default()
        },
    );
    balance_focus(&mut h, 2);
    balance_pump(&mut h, Command::Window(Operation::SetWidth(0.25)));
    balance_pump(&mut h, Command::Window(Operation::Balance));

    let first = balance_frame(&mut h, 0);
    let last = balance_frame(&mut h, 2);
    assert_eq!(first.width(), last.width());
    assert_eq!(first.min.x, 0, "first window off the left edge: {first:?}");
    assert!(
        last.max.x <= TEST_DISPLAY_WIDTH,
        "strip overflows: {last:?}"
    );
}

fn padding_set(state: &MockState, id: i32) -> (Option<i32>, Option<i32>) {
    let mut set = (None, None);
    state.update_window(id, |window| set = window.padding_set);
    set
}

fn geometry_changed_since(
    harness: &mut TestHarness,
    id: i32,
    before: bevy::ecs::change_detection::Tick,
    after: bevy::ecs::change_detection::Tick,
) -> (bool, bool) {
    use crate::ecs::{Bounds, Position};
    use bevy::ecs::change_detection::DetectChanges as _;

    let entity = find_window_entity(id, harness.world());
    let entity_ref = harness.app.world().entity(entity);
    let pos = entity_ref
        .get_ref::<Position>()
        .unwrap()
        .last_changed()
        .is_newer_than(before, after);
    let bounds = entity_ref
        .get_ref::<Bounds>()
        .unwrap()
        .last_changed()
        .is_newer_than(before, after);
    (pos, bounds)
}

/// Reloading config with new per-window `horizontal_padding` / `vertical_padding`
/// updates already-open tiled windows and marks their geometry dirty so the new
/// AX inset is committed immediately, while leaving floating and minimized
/// windows untouched.
#[test]
fn test_config_reload_updates_padding_on_open_tiled_windows() {
    fn config_with_padding(h: i32, v: i32) -> Config {
        let mut floating = WindowParams::new("^Window 2$", Some("test".to_string()));
        floating.floating = Some(true);
        let mut padded = WindowParams::new(".*", None);
        padded.horizontal_padding = Some(h);
        padded.vertical_padding = Some(v);
        (MainOptions::default(), vec![floating, padded]).into()
    }

    let mut harness = TestHarness::new()
        .with_config(config_with_padding(4, 4))
        .with_windows(4);
    harness.run(vec![Event::Command {
        command: Command::PrintState,
    }]);

    // Minimize window 3 so we cover tiled (0, 1), floating (2), and minimized (3).
    harness.mock_state.os_minimize_window(3, true);
    harness.advance(std::time::Duration::from_millis(100));

    // Sync mock readback fields to the initial padding so change detection reflects reality.
    for id in [0, 1] {
        harness.mock_state.update_window(id, |w| {
            w.horizontal_padding = 4;
            w.vertical_padding = 4;
        });
    }
    assert_eq!(padding_set(&harness.mock_state, 0), (Some(4), Some(4)));
    assert_eq!(padding_set(&harness.mock_state, 1), (Some(4), Some(4)));
    assert_eq!(padding_set(&harness.mock_state, 2), (None, None));
    assert_eq!(padding_set(&harness.mock_state, 3), (Some(4), Some(4)));

    // 1. Reload with larger padding (4 -> 12): tiled windows update and mark Position/Bounds changed.
    harness
        .app
        .world_mut()
        .insert_resource(config_with_padding(12, 12));
    let before_tick = harness.app.world().read_change_tick();
    harness.app.update();
    let after_tick = harness.app.world().read_change_tick();

    assert_eq!(padding_set(&harness.mock_state, 0), (Some(12), Some(12)));
    assert_eq!(padding_set(&harness.mock_state, 1), (Some(12), Some(12)));
    assert_eq!(
        padding_set(&harness.mock_state, 2),
        (None, None),
        "floating window must stay unpadded on config reload"
    );
    assert_eq!(
        padding_set(&harness.mock_state, 3),
        (Some(4), Some(4)),
        "minimized window must not be touched while minimized"
    );
    for id in [0, 1] {
        assert_eq!(
            geometry_changed_since(&mut harness, id, before_tick, after_tick),
            (true, true),
            "window {id} must mark Position and Bounds changed so AX commits the new inset"
        );
    }

    // 2. Reload with unchanged padding: Position/Bounds must not be spuriously marked changed.
    for id in [0, 1] {
        harness.mock_state.update_window(id, |w| {
            w.horizontal_padding = 12;
            w.vertical_padding = 12;
        });
    }
    harness.app.update();
    harness
        .app
        .world_mut()
        .insert_resource(config_with_padding(12, 12));
    let before_noop = harness.app.world().read_change_tick();
    harness.app.update();
    let after_noop = harness.app.world().read_change_tick();
    for id in [0, 1] {
        assert_eq!(
            geometry_changed_since(&mut harness, id, before_noop, after_noop),
            (false, false),
            "unchanged padding must not mark Position/Bounds changed on window {id}"
        );
    }

    // 3. Removing the padding rule resets existing tiled windows back to 0.
    let no_padding: Config = (MainOptions::default(), vec![]).into();
    harness.app.world_mut().insert_resource(no_padding);
    harness.app.update();
    assert_eq!(padding_set(&harness.mock_state, 0), (Some(0), Some(0)));
    assert_eq!(padding_set(&harness.mock_state, 1), (Some(0), Some(0)));
}

/// A native fullscreen window updates its stored padding on config reload so it
/// has the right inset if it leaves fullscreen later, without marking `Position`
/// or `Bounds` changed while fullscreen.
#[test]
fn test_config_reload_updates_fullscreen_padding_without_moving_it() {
    let mut initial = WindowParams::new(".*", None);
    initial.horizontal_padding = Some(4);
    initial.vertical_padding = Some(4);
    let mut updated = WindowParams::new(".*", None);
    updated.horizontal_padding = Some(12);
    updated.vertical_padding = Some(12);

    let mut harness = TestHarness::new()
        .with_config((MainOptions::default(), vec![initial]).into())
        .with_window(0, |w| {
            w.is_full_screen = true;
            w.horizontal_padding = 4;
            w.vertical_padding = 4;
        });
    harness.run(vec![Event::Command {
        command: Command::PrintState,
    }]);

    harness
        .app
        .world_mut()
        .insert_resource::<Config>((MainOptions::default(), vec![updated]).into());
    let before_tick = harness.app.world().read_change_tick();
    harness.app.update();
    let after_tick = harness.app.world().read_change_tick();

    assert_eq!(
        padding_set(&harness.mock_state, 0),
        (Some(12), Some(12)),
        "stored padding must still update for fullscreen windows"
    );
    assert_eq!(
        geometry_changed_since(&mut harness, 0, before_tick, after_tick),
        (false, false),
        "fullscreen window must not mark Position/Bounds changed on padding reload"
    );
}

/// Closing a column left of focus shifts the strip origin right so the focused
/// window stays at the same screen x while off-screen left columns slide in;
/// once nothing remains left to fill the gap in standard edge-invariant mode,
/// the origin clamps at the left edge so no blank gap opens.
#[test]
fn test_closing_window_left_of_focus_keeps_focused_window_stationary() {
    let mut half = WindowParams::new(".*", None);
    half.width = Some(InitialWindowWidth::Ratio(0.5));
    let config: Config = (MainOptions::default(), vec![half]).into();

    let commands = vec![
        Event::MenuOpened { window_id: 0 },
        Event::Command {
            command: Command::Window(Operation::Focus(Direction::Nth(2))),
        }, // 1: focus window 2 (1 at 0..512, 2 at 512..1024, 0 off-screen left)
        Event::Command {
            command: Command::PrintState,
        }, // 2: after closing window 1
        Event::Command {
            command: Command::PrintState,
        }, // 3: after closing leftmost window 0
    ];

    TestHarness::new()
        .with_config(config)
        .with_windows(4)
        .on_iteration(1, |world, state| {
            assert_focused!(world, 2);
            assert_eq!(window_x(world, 1), 0);
            assert_eq!(window_x(world, 2), TEST_DISPLAY_WIDTH / 2);
            state.os_close_window(1);
        })
        .on_iteration(2, |world, state| {
            assert!(!window_exists(world, 1));
            assert_focused!(world, 2);
            assert_eq!(
                window_x(world, 2),
                TEST_DISPLAY_WIDTH / 2,
                "focused window must stay stationary while off-screen left column fills the gap"
            );
            assert_eq!(
                window_x(world, 0),
                0,
                "off-screen column left of the closed window must slide in to fill the gap"
            );
            state.os_close_window(0);
        })
        .on_iteration(3, |world, _state| {
            assert!(!window_exists(world, 0));
            assert_focused!(world, 2);
            assert_eq!(
                window_x(world, 2),
                0,
                "closing the leftmost column in edge-invariant mode must clamp at the left edge"
            );
        })
        .run(commands);
}

/// With `auto_center = true`, closing the column to the left of a centered
/// focused window must not clamp the strip origin to `viewport.min.x` and pull
/// the focused window off-center.
#[test]
fn test_closing_window_left_of_focus_preserves_auto_center() {
    let mut half = WindowParams::new(".*", None);
    half.width = Some(InitialWindowWidth::Ratio(0.5));
    let options = MainOptions {
        auto_center: Some(crate::config::AutoCenter::Always),
        ..MainOptions::default()
    };
    let config: Config = (options, vec![half]).into();
    let centered_x = (TEST_DISPLAY_WIDTH - TEST_DISPLAY_WIDTH / 2) / 2;

    let commands = vec![
        Event::MenuOpened { window_id: 0 },
        Event::Command {
            command: Command::Window(Operation::Focus(Direction::Last)),
        }, // 1: focus window 1 (centered)
        Event::Command {
            command: Command::PrintState,
        }, // 2: after closing window 0
    ];

    TestHarness::new()
        .with_config(config)
        .with_windows(2)
        .on_iteration(1, move |world, state| {
            assert_focused!(world, 1);
            assert_eq!(window_x(world, 1), centered_x);
            state.os_close_window(0);
        })
        .on_iteration(2, move |world, _state| {
            assert!(!window_exists(world, 0));
            assert_focused!(world, 1);
            assert_eq!(
                window_x(world, 1),
                centered_x,
                "auto_center focused window must remain centered when its left neighbour closes"
            );
        })
        .run(commands);
}

/// When the user explicitly centered the focused window (`ManualStripOffset`),
/// closing the column to its left must leave it centered instead of clamping to
/// the left viewport edge.
#[test]
fn test_closing_window_left_of_focus_preserves_manual_center() {
    let mut half = WindowParams::new(".*", None);
    half.width = Some(InitialWindowWidth::Ratio(0.5));
    let config: Config = (MainOptions::default(), vec![half]).into();
    let centered_x = (TEST_DISPLAY_WIDTH - TEST_DISPLAY_WIDTH / 2) / 2;

    let commands = vec![
        Event::MenuOpened { window_id: 0 },
        Event::Command {
            command: Command::Window(Operation::Focus(Direction::Last)),
        }, // 1: focus window 1
        Event::Command {
            command: Command::Window(Operation::Center),
        }, // 2: manually center window 1
        Event::Command {
            command: Command::PrintState,
        }, // 3: after closing window 0
    ];

    TestHarness::new()
        .with_config(config)
        .with_windows(2)
        .on_iteration(2, move |world, state| {
            assert_focused!(world, 1);
            assert_eq!(window_x(world, 1), centered_x);
            state.os_close_window(0);
        })
        .on_iteration(3, move |world, _state| {
            assert!(!window_exists(world, 0));
            assert_focused!(world, 1);
            assert_eq!(
                window_x(world, 1),
                centered_x,
                "manually centered window must stay centered when its left neighbour closes"
            );
        })
        .run(commands);
}

/// Closing one member of a multi-window stack left of focus leaves the column
/// intact, so the strip origin must not shift rightward.
#[test]
fn test_closing_stack_member_left_of_focus_does_not_shift_strip() {
    let mut half = WindowParams::new(".*", None);
    half.width = Some(InitialWindowWidth::Ratio(0.5));
    let config: Config = (MainOptions::default(), vec![half]).into();

    let commands = vec![
        Event::MenuOpened { window_id: 0 },
        Event::Command {
            command: Command::Window(Operation::Focus(Direction::Nth(2))),
        }, // 1: focus window 2
        Event::Command {
            command: Command::Window(Operation::Stack(Side::West)),
        }, // 2: stack window 2 onto window 1 -> [0, Stack(1, 2), 3]
        Event::Command {
            command: Command::Window(Operation::Focus(Direction::Last)),
        }, // 3: focus window 3 -> Stack(1, 2) at 0..512, 3 at 512..1024, 0 off-screen left
        Event::Command {
            command: Command::PrintState,
        }, // 4: after closing window 2 (stack still survives with window 1)
    ];

    TestHarness::new()
        .with_config(config)
        .with_windows(4)
        .on_iteration(3, |world, state| {
            assert_focused!(world, 3);
            assert_eq!(window_x(world, 1), 0);
            assert_eq!(window_x(world, 3), TEST_DISPLAY_WIDTH / 2);
            state.os_close_window(2);
        })
        .on_iteration(4, |world, _state| {
            assert!(!window_exists(world, 2));
            assert_focused!(world, 3);
            assert_eq!(
                window_x(world, 1),
                0,
                "surviving stack member must stay in place when its sibling closes"
            );
            assert_eq!(
                window_x(world, 3),
                TEST_DISPLAY_WIDTH / 2,
                "focused window must not shift when a stack left of it survives"
            );
        })
        .run(commands);
}

/// Floating or minimizing an unfocused column left of focus must keep the
/// focused window at the same screen x.
#[test]
fn test_float_and_minimize_left_of_focus_keep_focused_stationary() {
    use crate::types::windowset::LayoutOp;

    let mut half = WindowParams::new(".*", None);
    half.width = Some(InitialWindowWidth::Ratio(0.5));
    let config: Config = (MainOptions::default(), vec![half]).into();

    let commands = vec![
        Event::MenuOpened { window_id: 0 },
        Event::Command {
            command: Command::Window(Operation::Focus(Direction::Last)),
        }, // 1: focus window 3 (2 at 0..512, 3 at 512..1024, 0..=1 off-screen left)
        Event::Command {
            command: Command::Layout(vec![LayoutOp::SetFloating {
                window: 2,
                floating: true,
            }]),
        }, // 2: float unfocused window 2
        Event::Command {
            command: Command::PrintState,
        }, // 3: after minimizing unfocused window 1
    ];

    TestHarness::new()
        .with_config(config)
        .with_windows(4)
        .on_iteration(1, |world, _state| {
            assert_focused!(world, 3);
            assert_eq!(window_x(world, 2), 0);
            assert_eq!(window_x(world, 3), TEST_DISPLAY_WIDTH / 2);
        })
        .on_iteration(2, |world, state| {
            assert_focused!(world, 3);
            assert_eq!(
                window_x(world, 3),
                TEST_DISPLAY_WIDTH / 2,
                "floating an unfocused column left of focus must keep focused window stationary"
            );
            assert_eq!(window_x(world, 1), 0);
            state.os_minimize_window(1, true);
        })
        .on_iteration(3, |world, _state| {
            assert_focused!(world, 3);
            assert_eq!(
                window_x(world, 3),
                TEST_DISPLAY_WIDTH / 2,
                "minimizing an unfocused column left of focus must keep focused window stationary"
            );
            assert_eq!(window_x(world, 0), 0);
        })
        .run(commands);
}

/// If the user scrolled away from the focused window so it is currently off-screen,
/// closing another window must not yank the viewport back to the focused window.
#[test]
fn test_closing_window_while_scrolled_away_does_not_yank_viewport_to_focused() {
    use crate::ecs::Position;

    let mut half = WindowParams::new(".*", None);
    half.width = Some(InitialWindowWidth::Ratio(0.5));
    let config: Config = (MainOptions::default(), vec![half]).into();

    let commands = vec![
        Event::MenuOpened { window_id: 0 },
        Event::Command {
            command: Command::Window(Operation::Focus(Direction::Last)),
        }, // 1: focus window 3
        Event::Command {
            command: Command::PrintState,
        }, // 2: settle after scrolling strip back to x=0
        Event::Command {
            command: Command::PrintState,
        }, // 3: after closing window 1 while scrolled at x=0
    ];

    TestHarness::new()
        .with_config(config)
        .with_windows(4)
        .on_iteration(1, |world, _state| {
            assert_focused!(world, 3);
            let mut query = world
                .query_filtered::<&mut Position, (With<LayoutStrip>, With<ActiveWorkspaceMarker>)>(
                );
            let mut strip_pos = query.single_mut(world).expect("active strip position");
            strip_pos.0.x = 0;
        })
        .on_iteration(2, |world, state| {
            assert_focused!(world, 3);
            assert_eq!(window_x(world, 0), 0);
            assert_eq!(window_x(world, 1), TEST_DISPLAY_WIDTH / 2);
            state.os_close_window(1);
        })
        .on_iteration(3, |world, _state| {
            assert!(!window_exists(world, 1));
            assert_focused!(world, 3);
            assert_eq!(
                window_x(world, 0),
                0,
                "closing a window while scrolled away must not yank the viewport back to focused"
            );
        })
        .run(commands);
}

/// On a secondary display whose viewport origin is non-zero, clamping after
/// closing the leftmost column must clamp to that display's `min.x`, not `0`.
#[test]
fn test_closing_window_left_of_focus_clamps_to_secondary_display_origin() {
    const EXT_DISPLAY_ID: u32 = 2;
    const EXT_WORKSPACE_ID: u64 = 200;
    const EXT_MIN_X: i32 = 1024;
    const EXT_WIDTH: i32 = 1024;

    let mut half = WindowParams::new(".*", None);
    half.width = Some(InitialWindowWidth::Ratio(0.5));
    let config: Config = (MainOptions::default(), vec![half]).into();

    let commands = vec![
        Event::MenuOpened { window_id: 0 },
        Event::Command {
            command: Command::PrintState,
        }, // 1: after focusing window 201 on secondary display
        Event::Command {
            command: Command::PrintState,
        }, // 2: after closing window 200 on secondary display
    ];

    let ext_bounds = IRect::new(EXT_MIN_X, 0, EXT_MIN_X + EXT_WIDTH, TEST_DISPLAY_HEIGHT);
    TestHarness::new()
        .with_config(config)
        .with_display(EXT_DISPLAY_ID, ext_bounds, vec![EXT_WORKSPACE_ID])
        .with_windows(1)
        .with_workspace_window(200, EXT_WORKSPACE_ID, |w| {
            w.frame = IRect::new(EXT_MIN_X, 0, EXT_MIN_X + EXT_WIDTH / 2, TEST_DISPLAY_HEIGHT);
        })
        .with_workspace_window(201, EXT_WORKSPACE_ID, |w| {
            w.frame = IRect::new(
                EXT_MIN_X + EXT_WIDTH / 2,
                0,
                EXT_MIN_X + EXT_WIDTH,
                TEST_DISPLAY_HEIGHT,
            );
        })
        .on_iteration(0, |_world, state| {
            state.focus_window(201);
        })
        .on_iteration(1, |world, state| {
            assert_focused!(world, 201);
            assert_eq!(window_x(world, 200), EXT_MIN_X);
            assert_eq!(window_x(world, 201), EXT_MIN_X + EXT_WIDTH / 2);
            state.os_close_window(200);
        })
        .on_iteration(2, |world, _state| {
            assert!(!window_exists(world, 200));
            assert_focused!(world, 201);
            assert_eq!(
                window_x(world, 201),
                EXT_MIN_X,
                "closing leftmost column on secondary display must clamp to its viewport min.x"
            );
        })
        .run(commands);
}

fn reload_toml_config(world: &mut World, toml: &str) {
    let test = std::thread::current()
        .name()
        .unwrap_or_default()
        .replace("::", "-");
    let path = std::env::temp_dir().join(format!(
        "paneru-window-rules-{}-{test}.toml",
        std::process::id(),
    ));
    std::fs::write(&path, toml).expect("writing temp config");
    let reloaded = world.resource_mut::<Config>().reload_config(&path);
    std::fs::remove_file(&path).expect("removing temp config");
    reloaded.expect("reloading temp config");
}

fn is_floating(world: &mut World, id: crate::platform::WinID) -> bool {
    let mut query = world.query::<(&Window, Option<&crate::ecs::Unmanaged>)>();
    query
        .iter(world)
        .find(|(w, _)| w.id() == id)
        .is_some_and(|(_, u)| matches!(u, Some(crate::ecs::Unmanaged::Floating)))
}

/// Adding, editing, and removing window rules updates already-open matching
/// windows immediately using the remaining rules and normal defaults.
#[test]
fn test_config_reload_updates_open_windows_on_rule_add_edit_remove() {
    let commands = vec![
        Event::Command {
            command: Command::PrintState,
        }, // 0: initial tiled state
        Event::Command {
            command: Command::PrintState,
        }, // 1: after adding floating rule for preview identifier
        Event::Command {
            command: Command::PrintState,
        }, // 2: after editing rule to floating = false
        Event::Command {
            command: Command::PrintState,
        }, // 3: after floating again
        Event::Command {
            command: Command::PrintState,
        }, // 4: after removing rule (returns to normal tiled default)
    ];

    TestHarness::new()
        .with_window(0, |w| {
            w.title = "Preview A".into();
            w.identifier = "editor-preview".into();
        })
        .with_window(1, |w| {
            w.title = "Preview B".into();
            w.identifier = "editor-preview".into();
        })
        .with_window(2, |w| {
            w.title = "Document".into();
            w.identifier = "editor-doc".into();
        })
        .on_iteration(0, |world, _state| {
            assert!(!is_floating(world, 0));
            assert!(!is_floating(world, 1));
            assert!(!is_floating(world, 2));
            reload_toml_config(
                world,
                r#"
[windows.previews]
title = ".*"
identifier = "editor-preview"
floating = true
"#,
            );
        })
        .on_iteration(1, |world, _state| {
            assert!(is_floating(world, 0), "preview 0 should float on rule add");
            assert!(is_floating(world, 1), "preview 1 should float on rule add");
            assert!(!is_floating(world, 2), "document should stay tiled");
            reload_toml_config(
                world,
                r#"
[windows.previews]
title = ".*"
identifier = "editor-preview"
floating = false
"#,
            );
        })
        .on_iteration(2, |world, _state| {
            assert!(!is_floating(world, 0), "preview 0 should tile on rule edit");
            assert!(!is_floating(world, 1), "preview 1 should tile on rule edit");
            assert!(!is_floating(world, 2));
            reload_toml_config(
                world,
                r#"
[windows.previews]
title = ".*"
identifier = "editor-preview"
floating = true
"#,
            );
        })
        .on_iteration(3, |world, _state| {
            assert!(is_floating(world, 0));
            assert!(is_floating(world, 1));
            reload_toml_config(world, "[options]\n");
        })
        .on_iteration(4, |world, _state| {
            assert!(
                !is_floating(world, 0),
                "preview 0 should tile on rule removal"
            );
            assert!(
                !is_floating(world, 1),
                "preview 1 should tile on rule removal"
            );
            assert!(!is_floating(world, 2));
        })
        .run(commands);
}

/// Manual Float and manual Tile choices take priority over rule edits and
/// removals for that open window until the user cancels the override.
#[test]
fn test_config_reload_respects_manual_float_and_tile_overrides() {
    let initial = Config::try_from(
        r#"
[windows.previews]
title = ".*"
identifier = "editor-preview"
floating = true
"#,
    )
    .expect("initial config parses");

    let mut harness = TestHarness::new()
        .with_config(initial)
        .with_window(0, |w| {
            w.title = "Preview".into();
            w.identifier = "editor-preview".into();
        })
        .with_window(1, |w| {
            w.title = "Document".into();
            w.identifier = "editor-doc".into();
        });
    harness.run(vec![]);
    harness.advance(Duration::from_millis(200));

    assert!(is_floating(harness.world(), 0));
    assert!(!is_floating(harness.world(), 1));

    // Manually tile window 0 against its floating rule.
    harness.mock_state.focus_window(0);
    harness.advance(Duration::from_millis(200));
    harness.run(vec![Event::Command {
        command: Command::Window(Operation::Manage),
    }]);
    harness.advance(Duration::from_millis(200));
    assert!(!is_floating(harness.world(), 0), "window 0 manually tiled");

    // Manually float window 1 against tiled default.
    harness.mock_state.focus_window(1);
    harness.advance(Duration::from_millis(200));
    harness.run(vec![Event::Command {
        command: Command::Window(Operation::Manage),
    }]);
    harness.advance(Duration::from_millis(200));
    assert!(is_floating(harness.world(), 1), "window 1 manually floated");

    // Reload config with rules contradicting both manual overrides.
    reload_toml_config(
        harness.world(),
        r#"
[windows.previews]
title = ".*"
identifier = "editor-preview"
floating = true

[windows.docs]
title = ".*"
identifier = "editor-doc"
floating = false
"#,
    );
    harness.advance(Duration::from_millis(200));
    assert!(
        !is_floating(harness.world(), 0),
        "manual Tile override must survive config reload"
    );
    assert!(
        is_floating(harness.world(), 1),
        "manual Float override must survive config reload"
    );

    // Cancel manual Float on window 1 by tiling it again.
    harness.mock_state.focus_window(1);
    harness.advance(Duration::from_millis(200));
    harness.run(vec![Event::Command {
        command: Command::Window(Operation::Manage),
    }]);
    harness.advance(Duration::from_millis(200));
    assert!(
        !is_floating(harness.world(), 1),
        "manual Float override cancelled"
    );

    // Reload with a floating rule for window 1: now it follows the rule.
    reload_toml_config(
        harness.world(),
        r#"
[windows.previews]
title = ".*"
identifier = "editor-preview"
floating = true

[windows.docs]
title = ".*"
identifier = "editor-doc"
floating = true
"#,
    );
    harness.advance(Duration::from_millis(200));
    assert!(
        !is_floating(harness.world(), 0),
        "manual Tile override still holds for window 0"
    );
    assert!(
        is_floating(harness.world(), 1),
        "window 1 follows new rule after manual Float override was cancelled"
    );
}

/// Removing a floating rule while a window is minimized clears its
/// `FloatsWhenRestored` marker so deminimizing tiles it under the current rules.
#[test]
fn test_config_reload_updates_minimized_window_restore_state() {
    let initial = Config::try_from(
        r#"
[windows.previews]
title = ".*"
identifier = "editor-preview"
floating = true
"#,
    )
    .expect("initial config parses");

    let mut harness = TestHarness::new()
        .with_config(initial)
        .with_window(0, |w| {
            w.title = "Preview".into();
            w.identifier = "editor-preview".into();
        })
        .with_window(1, |w| {
            w.title = "Document".into();
            w.identifier = "editor-doc".into();
        });
    harness.run(vec![]);
    harness.advance(Duration::from_millis(200));
    assert!(is_floating(harness.world(), 0));

    // Minimize the floating preview window.
    harness.run(vec![Event::WindowMinimized { window_id: 0 }]);
    harness.advance(Duration::from_millis(200));

    // Remove the floating rule while window 0 is minimized.
    reload_toml_config(harness.world(), "[options]\n");
    harness.advance(Duration::from_millis(200));

    // Deminimize window 0: it should tile instead of restoring as floating.
    harness.run(vec![Event::WindowDeminimized { window_id: 0 }]);
    harness.advance(Duration::from_millis(200));
    assert!(
        !is_floating(harness.world(), 0),
        "deminimized window should follow the removed floating rule and tile"
    );
}

/// `Operation::FloatId` floats only the named window regardless of which window
/// has focus, is idempotent on already-floating windows, and ignores unknown IDs.
#[test]
fn test_float_id_floats_only_target_window_regardless_of_focus() {
    let mut harness = TestHarness::new()
        .with_window(0, |w| w.title = "Target".into())
        .with_window(1, |w| w.title = "Focused".into());
    harness.run(vec![]);
    harness.advance(Duration::from_millis(200));

    harness.mock_state.focus_window(1);
    harness.advance(Duration::from_millis(200));
    assert_focused!(harness.world(), 1);
    assert!(!is_floating(harness.world(), 0));
    assert!(!is_floating(harness.world(), 1));

    // Float window 0 by ID while window 1 holds focus.
    harness.run(vec![Event::Command {
        command: Command::Window(Operation::FloatId(0)),
    }]);
    harness.advance(Duration::from_millis(200));
    assert!(is_floating(harness.world(), 0), "target window 0 floats");
    assert!(
        !is_floating(harness.world(), 1),
        "focused window 1 stays tiled"
    );

    // Repeating FloatId on an already-floating window is idempotent (does not re-tile).
    harness.run(vec![Event::Command {
        command: Command::Window(Operation::FloatId(0)),
    }]);
    harness.advance(Duration::from_millis(200));
    assert!(is_floating(harness.world(), 0), "second FloatId is a no-op");

    // Unknown window ID is a clean no-op.
    harness.run(vec![Event::Command {
        command: Command::Window(Operation::FloatId(9999)),
    }]);
    harness.advance(Duration::from_millis(200));
    assert!(!is_floating(harness.world(), 1));
}

/// If macOS minimizes a window in the same frame that `Operation::FloatId`
/// arrives, `FloatId` (running in `PreUpdate`) must not float it before
/// `WindowMinimized` (applied in `Update`) runs.
#[test]
fn test_float_id_ignores_window_minimized_in_same_frame() {
    let mut harness = TestHarness::new()
        .with_window(0, |w| w.title = "Target".into())
        .with_window(1, |w| w.title = "Other".into());
    harness.run(vec![]);
    harness.advance(Duration::from_millis(200));
    assert!(!is_floating(harness.world(), 0));

    // macOS has already marked window 0 minimized; both notifications arrive in
    // the same frame.
    harness.mock_state.update_window(0, |w| w.minimized = true);
    harness.run(vec![
        Event::WindowMinimized { window_id: 0 },
        Event::Command {
            command: Command::Window(Operation::FloatId(0)),
        },
    ]);
    harness.advance(Duration::from_millis(200));

    // Deminimizing window 0 must restore it as tiled, not floating.
    harness.mock_state.update_window(0, |w| w.minimized = false);
    harness.run(vec![Event::WindowDeminimized { window_id: 0 }]);
    harness.advance(Duration::from_millis(200));
    assert!(
        !is_floating(harness.world(), 0),
        "window minimized in the same frame as FloatId must stay tiled on restore"
    );
}

fn spawn_rule_window(
    harness: &TestHarness,
    pid: crate::platform::Pid,
    id: crate::platform::WinID,
    size: (i32, i32),
    configure: impl FnOnce(&mut MockWindowData),
) -> Window {
    let window = harness.mock_state.spawn_window(
        pid,
        TEST_WORKSPACE_ID,
        id,
        IRect::new(0, 0, size.0, size.1),
    );
    harness.mock_state.update_window(id, configure);
    window
}

#[test]
fn wildcard_keep_tiled_rule_auto_floats_helper_windows_and_tiles_standard_window() {
    const NOTION_PID: crate::platform::Pid = TEST_PROCESS_ID + 51;
    let config = Config::try_from(
        r#"
[windows.notion_keep_tiled]
bundle_id = "notion.id"
title = ".*"
floating = false

[windows.finder_keep_tiled]
bundle_id = "com.apple.finder"
title = ".*"
floating = false
"#,
    )
    .expect("config should parse");

    let mut harness = TestHarness::new()
        .with_config(config)
        .with_app(NOTION_PID, "notion.id", "Notion", |_| {})
        .with_app(FINDER_PID, "com.apple.finder", "Finder", |_| {});
    harness.advance(Duration::from_millis(500));

    let windows = vec![
        spawn_rule_window(&harness, NOTION_PID, 100, (960, 514), |w| {
            w.title = "Workspace".to_string();
        }),
        spawn_rule_window(&harness, NOTION_PID, 101, (64, 64), |w| {
            w.title = String::new();
            w.traits.fixed_size = true;
        }),
        spawn_rule_window(&harness, NOTION_PID, 102, (64, 64), |w| {
            w.title = String::new();
            w.traits.above_ordinary = true;
        }),
        spawn_rule_window(&harness, FINDER_PID, 103, (800, 600), |w| {
            w.title = "Applications".to_string();
        }),
        spawn_rule_window(&harness, FINDER_PID, 104, (540, 380), |w| {
            w.title = "MiriDMGBranded".to_string();
            w.quirks.mounted_disk_image = true;
        }),
    ];
    harness.world().trigger(SpawnWindowTrigger(windows));
    harness.advance(Duration::from_millis(500));

    let world = harness.world();
    assert!(
        !is_floating(world, 100) && in_a_strip(world, 100),
        "standard Notion window must tile"
    );
    assert!(
        !is_floating(world, 103) && in_a_strip(world, 103),
        "regular Finder window must tile"
    );
    assert!(
        is_floating(world, 101) && !in_a_strip(world, 101),
        "non-resizable Notion helper must auto-float instead of tiling as ghost column"
    );
    assert!(
        is_floating(world, 102) && !in_a_strip(world, 102),
        "above-ordinary Notion helper must auto-float instead of tiling as ghost column"
    );
    assert!(
        is_floating(world, 104) && !in_a_strip(world, 104),
        "mounted-DMG Finder window must auto-float instead of tiling under wildcard Keep tiled"
    );

    let total_columns: usize = world
        .query::<&LayoutStrip>()
        .iter(world)
        .map(LayoutStrip::len)
        .sum();
    assert_eq!(
        total_columns, 2,
        "only the two standard windows may occupy strip columns"
    );
}

#[test]
fn wildcard_keep_tiled_rule_overrides_global_float_without_tiling_helpers() {
    const NOTION_PID: crate::platform::Pid = TEST_PROCESS_ID + 52;
    const OTHER_PID: crate::platform::Pid = TEST_PROCESS_ID + 53;

    let config = Config::try_from(
        r#"
[windows.global_float]
title = ".*"
floating = true

[windows.notion_keep_tiled]
bundle_id = "notion.id"
title = ".*"
floating = false
"#,
    )
    .expect("config should parse");

    let mut harness = TestHarness::new()
        .with_config(config)
        .with_app(NOTION_PID, "notion.id", "Notion", |_| {})
        .with_app(OTHER_PID, "com.example.other", "Other", |_| {});
    harness.advance(Duration::from_millis(500));

    let windows = vec![
        spawn_rule_window(&harness, OTHER_PID, 110, (800, 600), |w| {
            w.title = "Other Main".to_string();
        }),
        spawn_rule_window(&harness, NOTION_PID, 111, (960, 514), |w| {
            w.title = "Workspace".to_string();
        }),
        spawn_rule_window(&harness, NOTION_PID, 112, (64, 64), |w| {
            w.title = String::new();
            w.traits.fixed_size = true;
        }),
        spawn_rule_window(&harness, NOTION_PID, 113, (64, 64), |w| {
            w.title = String::new();
            w.traits.above_ordinary = true;
        }),
    ];
    harness.world().trigger(SpawnWindowTrigger(windows));
    harness.advance(Duration::from_millis(500));

    let world = harness.world();
    assert!(is_floating(world, 110) && !in_a_strip(world, 110));
    assert!(!is_floating(world, 111) && in_a_strip(world, 111));
    assert!(is_floating(world, 112) && !in_a_strip(world, 112));
    assert!(is_floating(world, 113) && !in_a_strip(world, 113));

    let total_columns: usize = world
        .query::<&LayoutStrip>()
        .iter(world)
        .map(LayoutStrip::len)
        .sum();
    assert_eq!(total_columns, 1);
}

#[test]
fn live_reload_wildcard_keep_tiled_keeps_helper_windows_floating() {
    const NOTION_PID: crate::platform::Pid = TEST_PROCESS_ID + 54;

    let initial = Config::try_from(
        r#"
[windows.global_float]
title = ".*"
floating = true
"#,
    )
    .expect("initial config parses");

    let mut harness = TestHarness::new()
        .with_config(initial)
        .with_app(NOTION_PID, "notion.id", "Notion", |_| {})
        .with_app(FINDER_PID, "com.apple.finder", "Finder", |_| {});
    harness.advance(Duration::from_millis(500));

    let windows = vec![
        spawn_rule_window(&harness, NOTION_PID, 120, (960, 514), |w| {
            w.title = "Workspace".to_string();
        }),
        spawn_rule_window(&harness, NOTION_PID, 121, (64, 64), |w| {
            w.title = String::new();
            w.traits.fixed_size = true;
        }),
        spawn_rule_window(&harness, NOTION_PID, 122, (64, 64), |w| {
            w.title = String::new();
            w.traits.above_ordinary = true;
        }),
        spawn_rule_window(&harness, FINDER_PID, 123, (540, 380), |w| {
            w.title = "MiriDMGBranded".to_string();
            w.quirks.mounted_disk_image = true;
        }),
    ];
    harness.world().trigger(SpawnWindowTrigger(windows));
    harness.advance(Duration::from_millis(500));

    for id in [120, 121, 122, 123] {
        assert!(is_floating(harness.world(), id));
    }

    reload_toml_config(
        harness.world(),
        r#"
[windows.global_float]
title = ".*"
floating = true

[windows.notion_keep_tiled]
bundle_id = "notion.id"
title = ".*"
floating = false

[windows.finder_keep_tiled]
bundle_id = "com.apple.finder"
title = ".*"
floating = false
"#,
    );
    harness.advance(Duration::from_millis(200));

    let world = harness.world();
    assert!(!is_floating(world, 120) && in_a_strip(world, 120));
    assert!(is_floating(world, 121) && !in_a_strip(world, 121));
    assert!(is_floating(world, 122) && !in_a_strip(world, 122));
    assert!(is_floating(world, 123) && !in_a_strip(world, 123));

    let total_columns: usize = world
        .query::<&LayoutStrip>()
        .iter(world)
        .map(LayoutStrip::len)
        .sum();
    assert_eq!(total_columns, 1);
}

#[test]
fn kind_specific_keep_tiled_rule_tiles_fixed_size_and_mounted_dmg_windows() {
    const TOOLS_PID: crate::platform::Pid = TEST_PROCESS_ID + 55;
    const ROLE_TOOLS_PID: crate::platform::Pid = TEST_PROCESS_ID + 56;

    let config = Config::try_from(
        r#"
[windows.tools_wildcard]
bundle_id = "com.example.tools"
title = ".*"
floating = false

[windows.tools_identifier]
bundle_id = "com.example.tools"
identifier = "fixed-panel"
title = ".*"
floating = false

[windows.tools_subrole]
bundle_id = "com.example.tools"
subrole = "AXFloatingWindow"
title = ".*"
floating = false

[windows.role_tools]
bundle_id = "com.example.roletools"
role = "AXWindow"
title = ".*"
floating = false

[windows.tools_title]
bundle_id = "com.example.tools"
title = "^Fixed Tool$"
floating = false

[windows.finder_dmg_title]
bundle_id = "com.apple.finder"
title = "^MiriDMGBranded$"
floating = false
"#,
    )
    .expect("config should parse");

    let mut harness = TestHarness::new()
        .with_config(config)
        .with_app(TOOLS_PID, "com.example.tools", "Tools", |_| {})
        .with_app(ROLE_TOOLS_PID, "com.example.roletools", "RoleTools", |_| {})
        .with_app(FINDER_PID, "com.apple.finder", "Finder", |_| {});
    harness.advance(Duration::from_millis(500));

    let windows = vec![
        spawn_rule_window(&harness, TOOLS_PID, 130, (300, 400), |w| {
            w.title = "Panel".to_string();
            w.identifier = "fixed-panel".to_string();
            w.traits.fixed_size = true;
        }),
        spawn_rule_window(&harness, TOOLS_PID, 131, (300, 400), |w| {
            w.title = "Palette".to_string();
            w.subrole = "AXFloatingWindow".to_string();
            w.traits.fixed_size = true;
        }),
        spawn_rule_window(&harness, ROLE_TOOLS_PID, 132, (300, 400), |w| {
            w.title = "RoleFixed".to_string();
            w.role = "AXWindow".to_string();
            w.traits.fixed_size = true;
        }),
        spawn_rule_window(&harness, TOOLS_PID, 133, (300, 400), |w| {
            w.title = "Fixed Tool".to_string();
            w.traits.fixed_size = true;
        }),
        spawn_rule_window(&harness, FINDER_PID, 134, (540, 380), |w| {
            w.title = "MiriDMGBranded".to_string();
            w.quirks.mounted_disk_image = true;
        }),
        spawn_rule_window(&harness, TOOLS_PID, 135, (64, 64), |w| {
            w.title = "Unmatched Helper".to_string();
            w.identifier = "other-id".to_string();
            w.traits.fixed_size = true;
        }),
    ];
    harness.world().trigger(SpawnWindowTrigger(windows));
    harness.advance(Duration::from_millis(500));

    let world = harness.world();
    for id in [130, 131, 132, 133, 134] {
        assert!(
            !is_floating(world, id) && in_a_strip(world, id),
            "kind-targeted window {id} must force-tile"
        );
    }
    assert!(
        is_floating(world, 135) && !in_a_strip(world, 135),
        "control fixed-size helper matching only wildcard keep-tiled must stay floating"
    );

    let total_columns: usize = world
        .query::<&LayoutStrip>()
        .iter(world)
        .map(LayoutStrip::len)
        .sum();
    assert_eq!(total_columns, 5);
}

/// A window already wider than its display's tiling area when the engine starts
/// (for example a 2042-pt window from a 2048-pt display landing on a 1920-pt
/// display with 3-pt padding) must clamp to the display's tiling width.
#[test]
fn a_window_wider_than_its_display_at_startup_fits_the_tiling_area() {
    let options = MainOptions {
        padding_left: Some(3),
        padding_right: Some(3),
        ..MainOptions::default()
    };
    let config: Config = (options, vec![]).into();
    let mut harness = TestHarness::new().with_config(config).with_window(0, |w| {
        w.frame = IRect::new(0, TEST_MENUBAR_HEIGHT, TEST_DISPLAY_WIDTH + 128, 700);
    });
    harness.advance(Duration::from_secs(2));

    let expected_width = TEST_DISPLAY_WIDTH - 6;
    assert_eq!(
        harness.mock_state.ax_frame(0).width(),
        expected_width,
        "startup tiled window must not exceed display tiling width {expected_width}"
    );
}

/// A tiled window whose app widens it past the display's tiling area via a
/// native resize must be clamped back to the display's tiling width.
#[test]
fn an_app_widening_a_tiled_window_past_the_display_is_clamped_back() {
    let options = MainOptions {
        padding_left: Some(3),
        padding_right: Some(3),
        ..MainOptions::default()
    };
    let config: Config = (options, vec![]).into();
    let mut harness = TestHarness::new()
        .with_config(config)
        .with_windows(1)
        .with_focused_window(0);
    harness.advance(Duration::from_secs(2));

    let expected_width = TEST_DISPLAY_WIDTH - 6;
    harness.mock_state.update_window(0, |window| {
        window.frame = IRect::new(3, TEST_MENUBAR_HEIGHT, 3 + TEST_DISPLAY_WIDTH + 128, 700);
    });
    harness.run(vec![Event::WindowResized { window_id: 0 }]);
    harness.advance(Duration::from_secs(2));

    assert_eq!(
        harness.mock_state.ax_frame(0).width(),
        expected_width,
        "app-driven widen past the tiling area must clamp back to {expected_width}"
    );
}

/// A window whose own minimum width exceeds the display's tiling area records
/// `WidthLimits.min` after refusing the viewport clamp and settles without
/// looping.
#[test]
fn a_window_refusing_to_shrink_below_viewport_width_settles_without_looping() {
    let min_width = TEST_DISPLAY_WIDTH + 100;
    let options = MainOptions {
        padding_left: Some(3),
        padding_right: Some(3),
        ..MainOptions::default()
    };
    let config: Config = (options, vec![]).into();
    let mut harness = TestHarness::new().with_config(config).with_window(0, |w| {
        w.frame = IRect::new(0, TEST_MENUBAR_HEIGHT, min_width, 700);
        w.minimum_size = Some(crate::manager::Size::new(min_width, 300));
    });
    harness.advance(Duration::from_secs(3));

    let entity = find_window_entity(0, harness.world());
    assert_eq!(
        harness.mock_state.ax_frame(0).width(),
        min_width,
        "window must keep its app-enforced minimum width"
    );
    assert_eq!(
        harness
            .world()
            .get::<crate::ecs::WidthLimits>(entity)
            .and_then(|limits| limits.min),
        Some(min_width),
        "refused viewport clamp must record WidthLimits.min"
    );
    assert!(
        harness
            .world()
            .get::<crate::ecs::VerifyWindowSize>(entity)
            .is_none(),
        "size verification must settle instead of retrying forever"
    );
}

/// A window opening on an inactive narrower display while a wider display is
/// active must be clamped to the narrower display's tiling width, not the
/// active display's.
#[test]
fn a_new_window_opening_on_an_inactive_narrower_display_fits_that_display() {
    const WIDE_WIDTH: i32 = 2048;
    const NARROW_WIDTH: i32 = 1920;
    const NARROW_DISPLAY_ID: u32 = 2;
    const NARROW_SPACE_ID: u64 = 200;

    let options = MainOptions {
        padding_left: Some(3),
        padding_right: Some(3),
        ..MainOptions::default()
    };
    let config: Config = (options, vec![]).into();
    let mut harness = TestHarness::new()
        .with_config(config)
        .with_display(
            TEST_DISPLAY_ID,
            IRect::new(0, 0, WIDE_WIDTH, 1286),
            vec![TEST_WORKSPACE_ID],
        )
        .with_display(
            NARROW_DISPLAY_ID,
            IRect::new(-NARROW_WIDTH, 0, 0, 1050),
            vec![NARROW_SPACE_ID],
        )
        .with_windows(1)
        .with_focused_window(0);
    harness.advance(Duration::from_secs(2));

    let opened = IRect::new(
        -NARROW_WIDTH,
        TEST_MENUBAR_HEIGHT,
        -NARROW_WIDTH + (WIDE_WIDTH - 6),
        700,
    );
    let window = harness
        .mock_state
        .spawn_window(TEST_PROCESS_ID, NARROW_SPACE_ID, 1, opened);
    harness.world().trigger(SpawnWindowTrigger(vec![window]));
    harness.advance(Duration::from_secs(2));

    let expected_width = NARROW_WIDTH - 6;
    assert_eq!(
        harness.mock_state.ax_frame(1).width(),
        expected_width,
        "window on inactive narrower display must clamp to {expected_width}, not the active display's {}",
        WIDE_WIDTH - 6
    );
}

/// Sol R1 S1: a settled `SetWidth(>1.0)` keeps its oversized exemption through
/// height-only changes, but an unsolicited native width resize clears the
/// exemption and clamps the column back to the display's tiling width.
#[test]
fn an_app_widening_after_explicit_oversized_width_is_clamped_back() {
    let options = MainOptions {
        padding_left: Some(3),
        padding_right: Some(3),
        animation_speed: Some(10000.0),
        ..MainOptions::default()
    };
    let config: Config = (options, vec![]).into();
    let tiling_width = TEST_DISPLAY_WIDTH - 6;
    let mut harness = TestHarness::new()
        .with_config(config)
        .with_windows(1)
        .with_focused_window(0);
    harness.run(vec![
        Event::MenuOpened { window_id: 0 },
        Event::Command {
            command: Command::Window(Operation::SetWidth(1.25)),
        },
    ]);
    harness.advance(Duration::from_secs(2));
    let settled = harness.mock_state.ax_frame(0);
    assert!(
        settled.width() > tiling_width,
        "explicit SetWidth(1.25) should settle wider than {tiling_width}, got {}",
        settled.width()
    );

    // An app-driven native width widening must clear OversizedWidth and clamp.
    harness.mock_state.update_window(0, |window| {
        window.frame = IRect::new(
            settled.min.x,
            settled.min.y,
            settled.min.x + settled.width() + 256,
            settled.max.y,
        );
    });
    harness.run(vec![Event::WindowResized { window_id: 0 }]);
    harness.advance(Duration::from_secs(2));

    assert_eq!(
        harness.mock_state.ax_frame(0).width(),
        tiling_width,
        "native width resize after SetWidth(1.25) must clear OversizedWidth and clamp to {tiling_width}"
    );
}

/// Sol R1 S2: a new window with a fixed width rule opening on an inactive
/// narrower display gets that ratio of the target display's tiling width, not
/// the active display's.
#[test]
fn a_width_rule_on_an_inactive_narrower_display_uses_that_displays_width() {
    const WIDE_WIDTH: i32 = 2048;
    const NARROW_WIDTH: i32 = 1920;
    const NARROW_DISPLAY_ID: u32 = 2;
    const NARROW_SPACE_ID: u64 = 200;

    let options = MainOptions {
        padding_left: Some(3),
        padding_right: Some(3),
        ..MainOptions::default()
    };
    let mut rule = WindowParams::new("^Window 1$", None);
    rule.width = Some(InitialWindowWidth::Ratio(0.5));
    let config: Config = (options, vec![rule]).into();
    let mut harness = TestHarness::new()
        .with_config(config)
        .with_display(
            TEST_DISPLAY_ID,
            IRect::new(0, 0, WIDE_WIDTH, 1286),
            vec![TEST_WORKSPACE_ID],
        )
        .with_display(
            NARROW_DISPLAY_ID,
            IRect::new(-NARROW_WIDTH, 0, 0, 1050),
            vec![NARROW_SPACE_ID],
        )
        .with_windows(1)
        .with_focused_window(0);
    harness.advance(Duration::from_secs(2));

    let opened = IRect::new(-NARROW_WIDTH, TEST_MENUBAR_HEIGHT, -NARROW_WIDTH + 600, 700);
    let window = harness
        .mock_state
        .spawn_window(TEST_PROCESS_ID, NARROW_SPACE_ID, 1, opened);
    harness.world().trigger(SpawnWindowTrigger(vec![window]));
    harness.advance(Duration::from_secs(2));

    assert_eq!(
        harness.mock_state.ax_frame(1).width(),
        (NARROW_WIDTH - 6) / 2,
        "width = 0.5 rule on inactive 1914-pt display must yield 957 pt, not 1021 pt"
    );
}

/// Sol R1 S3: widening a viewport-wide tiled window from its left edge must not
/// leave the strip shifted left after layout clamps the width back to the
/// viewport.
#[test]
fn dragging_the_left_edge_past_the_viewport_keeps_the_right_edge_anchored() {
    let options = MainOptions {
        padding_left: Some(3),
        padding_right: Some(3),
        animation_speed: Some(10000.0),
        ..MainOptions::default()
    };
    let config: Config = (options, vec![]).into();
    let tiling_width = TEST_DISPLAY_WIDTH - 6;
    let mut harness = TestHarness::new()
        .with_config(config)
        .with_window(0, |w| {
            w.frame = IRect::new(3, TEST_MENUBAR_HEIGHT, 3 + tiling_width, 700);
        })
        .with_focused_window(0);
    harness.advance(Duration::from_secs(2));
    let before = harness.mock_state.ax_frame(0);
    assert_eq!(before.min.x, 3);
    assert_eq!(before.width(), tiling_width);

    // Move left edge 128 pt outward while keeping the right edge fixed.
    harness.mock_state.update_window(0, |window| {
        window.frame = IRect::new(before.min.x - 128, before.min.y, before.max.x, before.max.y);
    });
    harness.run(vec![Event::WindowResized { window_id: 0 }]);
    harness.advance(Duration::from_secs(2));

    let after = harness.mock_state.ax_frame(0);
    assert_eq!(after.width(), tiling_width);
    assert_eq!(
        after.min.x, before.min.x,
        "left edge must stay at {} instead of shifting left to {}",
        before.min.x, after.min.x
    );
    assert_eq!(after.max.x, before.max.x);

    // Lower row in a stack widened past the viewport from its left edge must
    // also keep its right edge anchored when layout restores it to the top
    // row's narrower column width (Sol R2 S3).
    let options = MainOptions {
        padding_left: Some(3),
        padding_right: Some(3),
        animation_speed: Some(10000.0),
        ..MainOptions::default()
    };
    let stack_width = 600;
    let mut stack_harness = TestHarness::new()
        .with_config((options, vec![]).into())
        .with_window(0, |w| {
            w.frame = IRect::new(3, TEST_MENUBAR_HEIGHT, 3 + stack_width, 700);
        })
        .with_window(1, |w| {
            w.frame = IRect::new(
                3 + stack_width,
                TEST_MENUBAR_HEIGHT,
                3 + 2 * stack_width,
                700,
            );
        });
    stack_harness.settle();
    stack_harness.mock_state.focus_window(1);
    stack_harness.settle();
    stack_harness.run(vec![Event::Command {
        command: Command::Window(Operation::Stack(Side::West)),
    }]);
    stack_harness.advance(Duration::from_secs(2));
    let before_upper = stack_harness.mock_state.ax_frame(0);
    let before_lower = stack_harness.mock_state.ax_frame(1);
    assert!(
        before_lower.min.y > before_upper.min.y,
        "window 1 must be the lower row in the stack ({before_upper:?} vs {before_lower:?})"
    );
    assert_eq!(before_lower.width(), stack_width);

    stack_harness.mock_state.update_window(1, |window| {
        window.frame = IRect::new(
            before_lower.max.x - (tiling_width + 128),
            before_lower.min.y,
            before_lower.max.x,
            before_lower.max.y,
        );
    });
    stack_harness.run(vec![Event::WindowResized { window_id: 1 }]);
    stack_harness.advance(Duration::from_secs(2));

    let after_lower = stack_harness.mock_state.ax_frame(1);
    assert_eq!(after_lower.width(), stack_width);
    assert_eq!(
        after_lower.max.x, before_lower.max.x,
        "lower stack row right edge must stay at {} instead of shifting left to {}",
        before_lower.max.x, after_lower.max.x
    );
}

/// A new window that opens floating and focused takes focus in Paneru, so
/// `window_manage` acts on it, not on the window focused before it. macOS does
/// not report the focus change here, as when the app was not tracked yet.
#[test]
fn test_new_floating_window_takes_focus() {
    let mut params = WindowParams::new("^Window 1$", None);
    params.floating = Some(true);
    let config: Config = (MainOptions::default(), vec![params]).into();

    let floating = |world: &mut World, id| {
        let entity = find_window_entity(id, world);
        matches!(
            world.entity(entity).get::<crate::ecs::Unmanaged>(),
            Some(crate::ecs::Unmanaged::Floating)
        )
    };

    TestHarness::new()
        .with_config(config)
        .with_windows(1)
        .with_focused_window(0)
        .on_iteration(0, |world, state| {
            let frame = IRect::new(100, 100, 500, 400);
            let window = state.spawn_window(TEST_PROCESS_ID, TEST_WORKSPACE_ID, 1, frame);
            state.set_focused_window(1);
            world.trigger(SpawnWindowTrigger(vec![window]));
        })
        .on_iteration(2, move |world, _state| {
            assert!(floating(world, 1), "the rule floats window 1");
        })
        .on_iteration(4, move |world, _state| {
            assert!(
                !floating(world, 0),
                "window_manage must not float the previously focused window"
            );
            assert!(
                !floating(world, 1),
                "window_manage must tile the new window"
            );
            assert_focused!(world, 1);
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
                command: Command::Window(Operation::Manage),
            },
            Event::Command {
                command: Command::PrintState,
            },
        ]);
}

/// A new floating window with a `dont_focus` rule leaves focus where it was.
#[test]
fn test_new_floating_window_with_dont_focus_leaves_focus() {
    let mut params = WindowParams::new("^Window 1$", None);
    params.floating = Some(true);
    params.dont_focus = Some(true);
    let config: Config = (MainOptions::default(), vec![params]).into();

    TestHarness::new()
        .with_config(config)
        .with_windows(1)
        .with_focused_window(0)
        .on_iteration(0, |world, state| {
            let frame = IRect::new(100, 100, 500, 400);
            let window = state.spawn_window(TEST_PROCESS_ID, TEST_WORKSPACE_ID, 1, frame);
            state.set_focused_window(1);
            world.trigger(SpawnWindowTrigger(vec![window]));
        })
        .on_iteration(2, |world, _state| {
            assert_focused!(world, 0);
        })
        .run(vec![
            Event::MenuOpened { window_id: 0 },
            Event::Command {
                command: Command::PrintState,
            },
            Event::Command {
                command: Command::PrintState,
            },
        ]);
}

/// Floats window `id` with the `float` event after a warm-up step, minimizes
/// it, restores it, and checks that it floats outside the strip again.
fn assert_floats_after_minimize_and_restore(harness: TestHarness, float: Event, id: i32) {
    let print_state = || Event::Command {
        command: Command::PrintState,
    };
    let commands = vec![
        print_state(),
        float,
        print_state(),
        print_state(),
        print_state(),
    ];

    let in_strip = move |world: &mut World| {
        let entity = find_window_entity(id, world);
        let mut strips = world.query::<&LayoutStrip>();
        strips.iter(world).any(|strip| strip.contains(entity))
    };
    let floating = move |world: &mut World| {
        let entity = find_window_entity(id, world);
        matches!(
            world.entity(entity).get::<crate::ecs::Unmanaged>(),
            Some(crate::ecs::Unmanaged::Floating)
        )
    };

    harness
        .on_iteration(2, move |world, state| {
            assert!(floating(world) && !in_strip(world), "window {id} floats");
            state.os_minimize_window(id, true);
        })
        .on_iteration(3, move |world, state| {
            let entity = find_window_entity(id, world);
            assert!(matches!(
                world.entity(entity).get::<crate::ecs::Unmanaged>(),
                Some(crate::ecs::Unmanaged::Minimized)
            ));
            state.os_minimize_window(id, false);
        })
        .on_iteration(4, move |world, _state| {
            assert!(
                !in_strip(world),
                "the restored window must not take a column"
            );
            assert!(floating(world), "the restored window must float");
        })
        .run(commands);
}

/// A window a rule floats stays floating after it is minimized and restored.
#[test]
fn test_rule_floated_window_stays_floating_after_minimize_and_restore() {
    let mut params = WindowParams::new("^Window 1$", None);
    params.floating = Some(true);
    let config: Config = (MainOptions::default(), vec![params]).into();
    let harness = TestHarness::new().with_config(config).with_windows(2);
    let print_state = Event::Command {
        command: Command::PrintState,
    };
    assert_floats_after_minimize_and_restore(harness, print_state, 1);
}

/// A window the user floated with `window_manage` stays floating after it is
/// minimized and restored.
#[test]
fn test_user_floated_window_stays_floating_after_minimize_and_restore() {
    let float = Event::Command {
        command: Command::Window(Operation::Manage),
    };
    assert_floats_after_minimize_and_restore(TestHarness::new().with_windows(2), float, 0);
}

/// A tiled window that is minimized and restored takes a column again.
#[test]
fn test_tiled_window_is_tiled_again_after_minimize_and_restore() {
    let print_state = || Event::Command {
        command: Command::PrintState,
    };
    let in_strip = |world: &mut World| {
        let entity = find_window_entity(1, world);
        let mut strips = world.query::<&LayoutStrip>();
        strips.iter(world).any(|strip| strip.contains(entity))
    };

    TestHarness::new()
        .with_windows(2)
        .on_iteration(1, move |world, state| {
            assert!(in_strip(world));
            state.os_minimize_window(1, true);
        })
        .on_iteration(2, move |world, state| {
            assert!(!in_strip(world), "a minimized window leaves the strip");
            state.os_minimize_window(1, false);
        })
        .on_iteration(3, move |world, _state| {
            assert!(in_strip(world), "the restored window takes a column again");
            let entity = find_window_entity(1, world);
            assert!(
                world
                    .entity(entity)
                    .get::<crate::ecs::Unmanaged>()
                    .is_none()
            );
        })
        .run(vec![
            print_state(),
            print_state(),
            print_state(),
            print_state(),
        ]);
}

/// A minimized floating window that another path, such as Lua or session
/// restore, tiles must not keep the marker that floats it on restore.
#[test]
fn test_tiling_a_minimized_floating_window_clears_floats_when_restored() {
    let print_state = || Event::Command {
        command: Command::PrintState,
    };
    let float = Event::Command {
        command: Command::Window(Operation::Manage),
    };

    TestHarness::new()
        .with_windows(2)
        .on_iteration(2, |_world, state| {
            state.os_minimize_window(0, true);
        })
        .on_iteration(3, |world, _state| {
            let entity = find_window_entity(0, world);
            assert!(
                world
                    .entity(entity)
                    .contains::<crate::ecs::FloatsWhenRestored>(),
                "minimizing a floating window marks it to float on restore"
            );
            world.entity_mut(entity).remove::<crate::ecs::Unmanaged>();
        })
        .on_iteration(4, |world, _state| {
            let entity = find_window_entity(0, world);
            assert!(
                !world
                    .entity(entity)
                    .contains::<crate::ecs::FloatsWhenRestored>(),
                "a tiled window must not keep FloatsWhenRestored"
            );
        })
        .run(vec![
            print_state(),
            float,
            print_state(),
            print_state(),
            print_state(),
        ]);
}

/// Even with a large `window_resize_step`, shrinking a stacked window still
/// reaches `MIN_WINDOW_HEIGHT` rather than getting stranded at one step.
#[test]
fn test_window_vertical_step_shrink_reaches_minimum_height_with_large_step() {
    const VIEWPORT_HEIGHT: i32 = TEST_DISPLAY_HEIGHT - TEST_MENUBAR_HEIGHT;
    const MIN_HEIGHT: i32 = 200;

    let config: Config = (
        MainOptions {
            window_resize_step: Some(0.5),
            ..Default::default()
        },
        vec![],
    )
        .into();

    let commands = vec![
        Event::MenuOpened { window_id: 0 },
        Event::Command {
            command: Command::Window(Operation::Focus(Direction::First)),
        },
        Event::Command {
            command: Command::Window(Operation::Focus(Direction::East)),
        },
        Event::Command {
            command: Command::Window(Operation::Stack(Side::West)),
        },
        step(Operation::ResizeVerticalStep, ResizeDirection::Shrink),
    ];

    TestHarness::new()
        .with_config(config)
        .with_windows(2)
        .on_iteration(3, |world, _state| {
            assert_window_size!(world, 1, TEST_WINDOW_WIDTH, VIEWPORT_HEIGHT / 2);
        })
        .on_iteration(4, |world, _state| {
            assert_window_size!(world, 1, TEST_WINDOW_WIDTH, MIN_HEIGHT);
            assert_window_size!(world, 0, TEST_WINDOW_WIDTH, VIEWPORT_HEIGHT - MIN_HEIGHT);
        })
        .run(commands);
}

#[test]
fn test_window_step_resize_pressed_again_while_refused_leaves_the_strip_in_place() {
    let config: Config = (
        MainOptions {
            preset_column_widths: vec![0.25, 0.5, 0.75],
            continuous_swipe: Some(true),
            auto_center: Some(crate::config::AutoCenter::Off),
            ..Default::default()
        },
        vec![],
    )
        .into();
    let mut harness = TestHarness::new()
        .with_config(config)
        .with_window(0, |_| {})
        .with_window(1, |window| {
            window.minimum_size = Some(crate::manager::Size::new(400, 0));
        })
        .with_window(2, |_| {});
    harness.run(vec![
        Event::MenuOpened { window_id: 0 },
        Event::Command {
            command: Command::Window(Operation::Focus(Direction::East)),
        },
    ]);

    harness.run(vec![step(Operation::ResizeStep, ResizeDirection::Shrink)]);
    harness.advance(Duration::from_millis(300));
    harness.run(vec![step(Operation::ResizeStep, ResizeDirection::Shrink)]);
    harness.advance(Duration::from_secs(2));

    let world = harness.world();
    assert_window_size!(world, 1, 400, 748);
    assert_window_at!(world, 0, 0, TEST_MENUBAR_HEIGHT);
    assert_window_at!(world, 1, 400, TEST_MENUBAR_HEIGHT);
    assert_window_at!(world, 2, 800, TEST_MENUBAR_HEIGHT);
}

/// Native fullscreen temporarily makes `AXSize` non-settable on macOS;
/// discovering a fullscreen window must not classify it as `Unmanaged::Floating`.
#[test]
fn test_native_fullscreen_window_reporting_fixed_size_does_not_float() {
    TestHarness::new()
        .with_windows(1)
        .with_focused_window(0)
        .on_iteration(0, |world, state| {
            let window = state.spawn_window(
                TEST_PROCESS_ID,
                TEST_WORKSPACE_ID,
                1,
                IRect::new(0, 0, TEST_DISPLAY_WIDTH, TEST_DISPLAY_HEIGHT),
            );
            state.update_window(1, |window| {
                window.traits.fixed_size = true;
                window.is_full_screen = true;
            });
            world.trigger(SpawnWindowTrigger(vec![window]));
        })
        .on_iteration(1, |world, _state| {
            let entity = find_window_entity(1, world);
            assert!(
                world
                    .entity(entity)
                    .get::<crate::ecs::Unmanaged>()
                    .is_none(),
                "a native fullscreen window must not be floated when AXSize is unsettable"
            );
        })
        .run(vec![
            Event::MenuOpened { window_id: 0 },
            Event::Command {
                command: Command::PrintState,
            },
        ]);
}

/// Closing a floating window while Accessibility still reports `is_alive() == true`
/// must not let `On<Remove<Unmanaged>>` re-insert the despawning entity as a
/// phantom tile into the `LayoutStrip`.
#[test]
fn test_closing_floating_window_while_ax_still_reports_alive_leaves_no_phantom_in_strip() {
    let commands = vec![
        Event::Command {
            command: Command::PrintState,
        },
        Event::WindowDestroyed {
            window_id: 1,
            source: DestroySource::Accessibility { element: None },
        },
        Event::Command {
            command: Command::PrintState,
        },
    ];

    let mut params = WindowParams::new("^Window 1$", None);
    params.floating = Some(true);
    let config: Config = (MainOptions::default(), vec![params]).into();

    TestHarness::new()
        .with_config(config)
        .with_windows(3)
        .on_iteration(2, |world, _state| {
            assert!(!window_exists(world, 1), "closed window must be despawned");
            let mut strips = world.query::<&LayoutStrip>();
            let entities = strips
                .iter(world)
                .flat_map(LayoutStrip::all_windows)
                .collect::<Vec<_>>();
            for entity in entities {
                assert!(
                    world.get::<crate::manager::Window>(entity).is_some(),
                    "strip holds despawned phantom entity {entity}"
                );
            }
        })
        .run(commands);
}

/// Terminating an application recursively despawns its child `Window` entities.
/// When a child window was floating (`Unmanaged::Floating`) and AX still
/// reports `is_alive() == true`, `On<Remove<Unmanaged>>` must not re-insert the
/// despawning child into a `LayoutStrip`.
#[test]
fn test_terminating_app_with_floating_window_while_ax_still_reports_alive_leaves_no_phantom_in_strip()
 {
    let float_pid = TEST_PROCESS_ID + 1;
    let float_psn = crate::platform::ProcessSerialNumber {
        high: 0,
        low: float_pid.cast_unsigned(),
    };

    let mut params = WindowParams::new("^FloatApp$", None);
    params.floating = Some(true);
    let config: Config = (MainOptions::default(), vec![params]).into();

    let mut harness = TestHarness::new().with_config(config).with_windows(2);
    harness
        .mock_state
        .spawn_app(float_pid, "com.test.float", "FloatApp");
    let float_proc = harness.mock_state.create_process(float_pid);
    let float_app = harness.mock_state.create_application(float_pid);
    let float_win = harness.mock_state.spawn_window(
        float_pid,
        TEST_WORKSPACE_ID,
        99,
        IRect::new(50, 50, 450, 450),
    );
    harness
        .mock_state
        .update_window(99, |w| w.title = "FloatApp".to_string());
    {
        let world = harness.world();
        let proc_entity = world.spawn(crate::ecs::BProcess(Box::new(float_proc))).id();
        world.spawn((crate::ecs::ExistingMarker, ChildOf(proc_entity), float_app));
        world.trigger(crate::ecs::SpawnWindowTrigger(vec![float_win]));
    }

    let commands = vec![
        Event::Command {
            command: Command::PrintState,
        },
        Event::ApplicationTerminated { psn: float_psn },
        Event::Command {
            command: Command::PrintState,
        },
    ];

    harness
        .on_iteration(0, |world, _state| {
            let e99 = find_window_entity(99, world);
            assert!(
                matches!(
                    world.get::<crate::ecs::Unmanaged>(e99),
                    Some(crate::ecs::Unmanaged::Floating)
                ),
                "window 99 must start floating"
            );
        })
        .on_iteration(2, |world, _state| {
            assert!(
                !window_exists(world, 99),
                "terminated app's floating window must be despawned"
            );
            let mut strips = world.query::<&LayoutStrip>();
            let entities = strips
                .iter(world)
                .flat_map(LayoutStrip::all_windows)
                .collect::<Vec<_>>();
            assert_eq!(entities.len(), 2, "only the 2 tiled windows must remain");
            for entity in entities {
                assert!(
                    world.get::<crate::manager::Window>(entity).is_some(),
                    "strip holds despawned phantom entity {entity}"
                );
            }
        })
        .run(commands);
}

/// The float key acts on the window the engine marks focused. When the user
/// has switched to a window the engine does not manage, such as one from an
/// accessory app, that mark still sits on the last managed window. Floating it
/// would change a window the user is not looking at.
#[test]
fn test_float_ignores_window_macos_no_longer_focuses() {
    const ACCESSORY: i32 = TEST_PROCESS_ID + 1;
    let manage = || Event::Command {
        command: Command::Window(Operation::Manage),
    };
    let commands = vec![
        Event::Command {
            command: Command::PrintState,
        }, // 0
        Event::Command {
            command: Command::PrintState,
        }, // 1
        manage(), // 2
        Event::Command {
            command: Command::PrintState,
        }, // 3
        manage(), // 4
    ];
    let floating = |world: &mut World, id| {
        let entity = find_window_entity(id, world);
        world.get::<crate::ecs::Unmanaged>(entity).is_some()
    };

    TestHarness::new()
        .with_windows(2)
        .with_focused_window(0)
        .on_iteration(0, |_world, state| {
            state.spawn_app(ACCESSORY, "com.example.accessory", "Accessory");
            let frame = IRect::new(0, 0, TEST_WINDOW_WIDTH, TEST_WINDOW_HEIGHT);
            state.spawn_window(ACCESSORY, TEST_WORKSPACE_ID, 9, frame);
            state.update_app(TEST_PROCESS_ID, |app| app.is_frontmost = false);
            state.focus_window(9);
        })
        .on_iteration(1, |world, _state| {
            assert_focused!(world, 0);
        })
        .on_iteration(2, move |world, state| {
            assert!(
                !floating(world, 0),
                "window 0 must stay tiled while macOS focuses another app"
            );
            state.update_app(ACCESSORY, |app| app.is_frontmost = false);
            state.update_app(TEST_PROCESS_ID, |app| app.is_frontmost = true);
            state.focus_window(0);
        })
        .on_iteration(4, move |world, _state| {
            assert!(
                floating(world, 0),
                "window 0 must float once macOS focuses it again"
            );
        })
        .run(commands);
}

/// An app too busy to answer the focused-window query must not block the
/// float key, so only a different answer from macOS skips the toggle.
#[test]
fn test_float_proceeds_when_the_app_cannot_report_focus() {
    let commands = vec![
        Event::Command {
            command: Command::PrintState,
        }, // 0
        Event::Command {
            command: Command::Window(Operation::Manage),
        }, // 1
    ];

    TestHarness::new()
        .with_windows(2)
        .with_focused_window(0)
        .on_iteration(0, |_world, state| {
            state.update_app(TEST_PROCESS_ID, |app| app.focused_window_id = None);
        })
        .on_iteration(1, |world, _state| {
            let entity = find_window_entity(0, world);
            assert!(
                world.get::<crate::ecs::Unmanaged>(entity).is_some(),
                "window 0 must float when its app cannot report focus"
            );
        })
        .run(commands);
}

/// macOS can focus another window of the same app before its focus event
/// reaches the engine. The float key must not float the window the user left.
#[test]
fn test_float_ignores_window_before_its_app_reports_new_focus() {
    let commands = vec![
        Event::Command {
            command: Command::PrintState,
        }, // 0
        Event::Command {
            command: Command::Window(Operation::Manage),
        }, // 1
    ];

    TestHarness::new()
        .with_windows(2)
        .with_focused_window(0)
        .on_iteration(0, |_world, state| {
            state.set_focused_window(1);
        })
        .on_iteration(1, |world, _state| {
            assert_focused!(world, 0);
            for id in [0, 1] {
                let entity = find_window_entity(id, world);
                assert!(
                    world.get::<crate::ecs::Unmanaged>(entity).is_none(),
                    "window {id} must stay tiled"
                );
            }
        })
        .run(commands);
}

/// A resize keeps the window's center. Pressed while Center is still sliding
/// the strip, it must keep the center the window is sliding to, so the result
/// matches a resize pressed after the strip settles. (#28 / 17d73444)
#[test]
fn test_resize_during_center_animation_keeps_the_centered_position() {
    for center_duration in [Duration::from_secs(3), Duration::from_millis(40)] {
        let config: Config = (
            MainOptions {
                preset_column_widths: vec![0.25, 0.5, 0.75],
                animation_speed: Some(8.0),
                ..Default::default()
            },
            vec![],
        )
            .into();
        let mut harness = TestHarness::new().with_config(config).with_windows(3);
        harness.run(vec![
            Event::MenuOpened { window_id: 0 },
            Event::Command {
                command: Command::Window(Operation::Focus(Direction::First)),
            },
        ]);
        harness.world().write_message(Event::Command {
            command: Command::Window(Operation::Center),
        });
        harness.advance(center_duration);
        harness.world().write_message(Event::Command {
            command: Command::Window(Operation::Resize(ResizeDirection::Grow)),
        });
        harness.advance(Duration::from_secs(3));

        let frame = harness.mock_state.create_window(0).frame();
        assert_eq!(
            (frame.min.x, frame.max.x),
            (256, 768),
            "resize {center_duration:?} into the Center animation"
        );
    }
}

/// Spawning with `complement_focused` while the focused window has an in-flight
/// `ResizeMarker` complements its target width rather than its mid-animation frame.
#[test]
fn complement_focused_uses_in_flight_resize_target() {
    use crate::ecs::ResizeMarker;

    let mut params = WindowParams::new(".*", None);
    params.width = Some(InitialWindowWidth::Mode(
        InitialWindowWidthMode::ComplementFocused,
    ));
    let options = MainOptions {
        padding_left: Some(25),
        padding_right: Some(25),
        ..MainOptions::default()
    };
    let config: Config = (options, vec![params]).into();
    let target_width = 600;

    TestHarness::new()
        .with_windows(1)
        .with_focused_window(0)
        .on_iteration(0, move |world, state| {
            world.insert_resource(config.clone());
            let focused = find_window_entity(0, world);
            world
                .entity_mut(focused)
                .insert(ResizeMarker(crate::manager::Size::new(target_width, 748)));
            let frame = IRect::new(0, 0, TEST_WINDOW_WIDTH, TEST_WINDOW_HEIGHT);
            let window = state.spawn_window(TEST_PROCESS_ID, TEST_WORKSPACE_ID, 1, frame);
            world.trigger(SpawnWindowTrigger(vec![window]));
        })
        .on_iteration(1, move |world, _state| {
            assert_window_size!(world, 1, TEST_DISPLAY_WIDTH - 50 - target_width, 748);
        })
        .run(vec![
            Event::MenuOpened { window_id: 0 },
            Event::Command {
                command: Command::PrintState,
            },
        ]);
}
