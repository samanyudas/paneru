//! Tests for the paneru-driven "tabbed display" toggle on `Column::Stack`
//! (one window visible at a time, sharing the full column rect, cycled with
//! the existing `Focus` North/South directions). Deliberately kept separate
//! from `src/tests/tabs.rs`, which covers the unrelated macOS-native
//! "Merge All Windows" tab detection.

use bevy::prelude::*;

use crate::assert_focused;
use crate::assert_window_size;
use crate::commands::{Command, Direction, Operation, Side};
use crate::config::Config;
use crate::ecs::layout::LayoutStrip;
use crate::events::Event;

use super::*;

fn is_tabbed_display(world: &mut World, window_id: i32) -> bool {
    let entity = find_window_entity(window_id, world);
    let mut query = world.query::<&LayoutStrip>();
    query
        .single(world)
        .expect("a single active strip")
        .is_tabbed_display(entity)
}

/// Builds a 3-window `Column::Stack` (windows 0, 1, 2) followed by a fourth,
/// separate single-window column (window 3), via the same `Operation::Stack`
/// path a real keybinding would use.
fn stack_first_three(commands: &mut Vec<Event>) {
    commands.extend([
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
        },
    ]);
}

#[test]
fn test_toggle_tabbed_display_gives_every_member_the_full_column_size() {
    let mut commands = vec![Event::MenuOpened { window_id: 0 }];
    stack_first_three(&mut commands);
    commands.push(Event::Command {
        command: Command::Window(Operation::ToggleTabbedDisplay),
    });

    TestHarness::new()
        .with_windows(4)
        .on_iteration(commands.len() - 1, |world, _state| {
            let expected_height = TEST_DISPLAY_HEIGHT - TEST_MENUBAR_HEIGHT;
            assert_window_size!(world, 0, TEST_WINDOW_WIDTH, expected_height);
            assert_window_size!(world, 1, TEST_WINDOW_WIDTH, expected_height);
            assert_window_size!(world, 2, TEST_WINDOW_WIDTH, expected_height);
        })
        .run(commands);
}

fn window_height(world: &mut World, id: i32) -> i32 {
    let mut query = world.query::<&crate::manager::Window>();
    query
        .iter(world)
        .find(|w| w.id() == id)
        .expect("window not found")
        .frame()
        .height()
}

#[test]
fn test_toggle_tabbed_display_off_restores_split_heights() {
    let mut commands = vec![Event::MenuOpened { window_id: 0 }];
    stack_first_three(&mut commands);
    commands.push(Event::Command {
        command: Command::Window(Operation::ToggleTabbedDisplay),
    });
    commands.push(Event::Command {
        command: Command::Window(Operation::ToggleTabbedDisplay),
    });

    TestHarness::new()
        .with_windows(4)
        .on_iteration(commands.len() - 1, |world, _state| {
            let heights = [
                window_height(world, 0),
                window_height(world, 1),
                window_height(world, 2),
            ];
            assert!(
                heights
                    .iter()
                    .any(|&h| h != TEST_DISPLAY_HEIGHT - TEST_MENUBAR_HEIGHT),
                "toggling off must restore a split (non-full-height) layout, got {heights:?}"
            );
        })
        .run(commands);
}

#[test]
fn test_focus_south_cycles_tabbed_stack_without_leaving_the_column() {
    let mut commands = vec![Event::MenuOpened { window_id: 0 }];
    stack_first_three(&mut commands);
    commands.push(Event::Command {
        command: Command::Window(Operation::ToggleTabbedDisplay),
    });
    // Start from a known tab. `Direction::First` returns to window 2, which
    // had focus last in the column, so step up twice to window 0.
    commands.push(Event::Command {
        command: Command::Window(Operation::Focus(Direction::First)),
    });
    for _ in 0..2 {
        commands.push(Event::Command {
            command: Command::Window(Operation::Focus(Direction::North)),
        });
    }
    let after_first = commands.len() - 1;
    commands.push(Event::Command {
        command: Command::Window(Operation::Focus(Direction::South)),
    });
    let after_second = commands.len() - 1;
    commands.push(Event::Command {
        command: Command::Window(Operation::Focus(Direction::South)),
    });
    let after_third = commands.len() - 1;
    // One more South past the last tab must not jump to window 3's column.
    commands.push(Event::Command {
        command: Command::Window(Operation::Focus(Direction::South)),
    });
    let after_fourth = commands.len() - 1;

    TestHarness::new()
        .with_windows(4)
        .on_iteration(after_first, |world, _state| assert_focused!(world, 0))
        .on_iteration(after_second, |world, _state| assert_focused!(world, 1))
        .on_iteration(after_third, |world, _state| assert_focused!(world, 2))
        .on_iteration(after_fourth, |world, _state| {
            assert_focused!(world, 2);
        })
        .run(commands);
}

#[test]
fn test_close_active_tab_focuses_sibling_not_other_column() {
    let mut commands = vec![Event::MenuOpened { window_id: 0 }];
    // Stack only windows 0 and 1 (leave 2 as its own, separate column).
    commands.push(Event::Command {
        command: Command::Window(Operation::Focus(Direction::East)),
    });
    commands.push(Event::Command {
        command: Command::Window(Operation::Stack(Side::West)),
    });
    commands.push(Event::Command {
        command: Command::Window(Operation::ToggleTabbedDisplay),
    });
    let toggle_iter = commands.len() - 1;
    // `os_close_window`'s destroy events are only drained on the *next*
    // iteration's update loop and observed the one after that — mirrors
    // `test_closing_window_of_live_app_closes_the_gap` in tiling.rs.
    commands.push(Event::Command {
        command: Command::PrintState,
    });
    commands.push(Event::Command {
        command: Command::PrintState,
    });

    TestHarness::new()
        .with_windows(3)
        .on_iteration(toggle_iter, |world, state| {
            // Window 1 is the active tab (it was focused when toggling).
            assert_focused!(world, 1);
            state.os_close_window(1);
        })
        .on_iteration(toggle_iter + 2, |world, _state| {
            assert!(
                !window_exists(world, 1),
                "closed window must be dropped from the world"
            );
            assert_focused!(world, 0);
        })
        .run(commands);
}

#[test]
fn test_toggle_tabbed_display_noop_on_single_window_column() {
    let commands = vec![
        Event::MenuOpened { window_id: 0 },
        Event::Command {
            command: Command::Window(Operation::ToggleTabbedDisplay),
        },
    ];

    TestHarness::new()
        .with_windows(1)
        .on_iteration(1, |world, _state| {
            assert!(
                !is_tabbed_display(world, 0),
                "toggling a lone Single column must be a no-op"
            );
        })
        .run(commands);
}

/// Regression: `toggle_tabbed_display` used to return a plain `bool`, so
/// "not applicable" (nothing to toggle) and "successfully turned tabs off"
/// were indistinguishable — both reported `false`. That made repeatedly
/// pressing the hotkey on a window that isn't actually stacked flash "Tabs
/// off" every single time, looking like a stuck toggle. The handler must
/// stay completely silent (no flash message) when the toggle isn't
/// applicable.
#[test]
fn test_toggle_tabbed_display_noop_does_not_flash_a_message() {
    let commands = vec![
        Event::MenuOpened { window_id: 0 },
        Event::Command {
            command: Command::Window(Operation::ToggleTabbedDisplay),
        },
        Event::Command {
            command: Command::Window(Operation::ToggleTabbedDisplay),
        },
        Event::Command {
            command: Command::Window(Operation::ToggleTabbedDisplay),
        },
    ];

    TestHarness::new()
        .with_windows(1)
        .on_iteration(3, |world, _state| {
            let mut query = world.query::<&crate::ecs::FlashMessage>();
            assert!(
                query.iter(world).next().is_none(),
                "toggling a non-applicable column must not flash any message, \
                 repeatedly or otherwise"
            );
        })
        .run(commands);
}

fn window_exists(world: &mut World, id: i32) -> bool {
    let mut query = world.query::<&crate::manager::Window>();
    query.iter(world).any(|window| window.id() == id)
}

/// Stacks `count` east neighbors into the initial column one by one.
fn push_stack_west(commands: &mut Vec<Event>, count: usize) {
    for _ in 0..count {
        commands.extend([
            Event::Command {
                command: Command::Window(Operation::Focus(Direction::East)),
            },
            Event::Command {
                command: Command::Window(Operation::Stack(Side::West)),
            },
        ]);
    }
}

#[test]
fn test_full_height_stack_layout_stacks_two_three_and_five_windows_at_full_height() {
    let config =
        Config::try_from("[options]\nstack_layout = \"full_height\"\nstack_limit = \"fit\"\n")
            .expect("full_height config should parse");
    let expected_height = TEST_DISPLAY_HEIGHT - TEST_MENUBAR_HEIGHT;

    let mut commands = vec![Event::MenuOpened { window_id: 0 }];
    push_stack_west(&mut commands, 1);
    let after_two = commands.len() - 1;
    push_stack_west(&mut commands, 1);
    let after_three = commands.len() - 1;
    push_stack_west(&mut commands, 2);
    let after_five = commands.len() - 1;
    commands.extend([
        Event::Command {
            command: Command::Window(Operation::Equalize),
        },
        Event::Command {
            command: Command::Window(Operation::ResizeVerticalStep(
                crate::commands::ResizeDirection::Shrink,
            )),
        },
    ]);
    let after_noop_resize = commands.len() - 1;

    TestHarness::new()
        .with_config(config)
        .with_windows(6)
        .on_iteration(after_two, move |world, _state| {
            assert_window_size!(world, 0, TEST_WINDOW_WIDTH, expected_height);
            assert_window_size!(world, 1, TEST_WINDOW_WIDTH, expected_height);
        })
        .on_iteration(after_three, move |world, _state| {
            for id in 0..3 {
                assert_window_size!(world, id, TEST_WINDOW_WIDTH, expected_height);
            }
        })
        .on_iteration(after_five, move |world, _state| {
            for id in 0..5 {
                assert_window_size!(world, id, TEST_WINDOW_WIDTH, expected_height);
            }
            let mut query = world.query::<&LayoutStrip>();
            let strip = query.single(world).expect("active strip");
            assert_eq!(
                strip.len(),
                2,
                "windows 0..5 share col 0; window 5 is col 1"
            );
        })
        .on_iteration(after_noop_resize, move |world, _state| {
            for id in 0..5 {
                assert_window_size!(world, id, TEST_WINDOW_WIDTH, expected_height);
            }
        })
        .run(commands);
}

#[test]
fn test_full_height_stack_layout_navigation_focus_id_and_close_sibling() {
    let config =
        Config::try_from("[options]\nstack_layout = \"full_height\"\nstack_limit = \"fit\"\n")
            .expect("full_height config should parse");

    let mut commands = vec![Event::MenuOpened { window_id: 0 }];
    push_stack_west(&mut commands, 4);
    commands.extend([
        Event::Command {
            command: Command::Window(Operation::Focus(Direction::North)),
        },
        Event::Command {
            command: Command::Window(Operation::Focus(Direction::North)),
        },
    ]);
    let after_vertical_cycle = commands.len() - 1;
    // Move East to window 5 (separate column), then West back: must return to window 2.
    commands.extend([
        Event::Command {
            command: Command::Window(Operation::Focus(Direction::East)),
        },
        Event::Command {
            command: Command::Window(Operation::Focus(Direction::West)),
        },
    ]);
    let after_horizontal_roundtrip = commands.len() - 1;
    // Direct FocusId (used by Miri dock picker and vertical dock scroll), then close it.
    commands.push(Event::Command {
        command: Command::Window(Operation::FocusId(4)),
    });
    let after_focus_id = commands.len() - 1;
    commands.push(Event::Command {
        command: Command::PrintState,
    });
    commands.push(Event::Command {
        command: Command::PrintState,
    });
    let after_close = commands.len() - 1;

    TestHarness::new()
        .with_config(config)
        .with_windows(6)
        .on_iteration(after_vertical_cycle, |world, _state| {
            assert_focused!(world, 2);
        })
        .on_iteration(after_horizontal_roundtrip, |world, _state| {
            assert_focused!(world, 2);
        })
        .on_iteration(after_focus_id, |world, state| {
            assert_focused!(world, 4);
            state.os_close_window(4);
        })
        .on_iteration(after_close, |world, _state| {
            assert!(!window_exists(world, 4));
            assert_focused!(world, 3);
        })
        .run(commands);
}

#[test]
fn test_full_height_stack_layout_respects_numeric_stack_limit_without_height_cap() {
    // Default test display height is 768 (fit count = 3 in split mode).
    // With stack_layout = "full_height" and stack_limit = 5, 5 windows must stack
    // into one column, and a 6th must remain in its own column.
    let config = Config::try_from("[options]\nstack_layout = \"full_height\"\nstack_limit = 5\n")
        .expect("config should parse");
    let mut commands = vec![Event::MenuOpened { window_id: 0 }];
    for _ in 0..5 {
        commands.extend([
            Event::Command {
                command: Command::Window(Operation::Focus(Direction::East)),
            },
            Event::Command {
                command: Command::Window(Operation::Stack(Side::West)),
            },
        ]);
    }
    let last = commands.len() - 1;
    TestHarness::new()
        .with_config(config)
        .with_windows(6)
        .on_iteration(last, |world, _state| {
            let mut query = world.query::<&LayoutStrip>();
            let strip = query.single(world).expect("active strip");
            assert_eq!(strip.len(), 2, "first 5 windows stack; 6th stays separate");
            let col0 = strip.get(0).expect("column 0");
            assert_eq!(col0.window_iter().count(), 5);
        })
        .run(commands);
}

#[test]
fn test_stack_layout_config_reload_switches_between_full_height_and_split() {
    let expected_height = TEST_DISPLAY_HEIGHT - TEST_MENUBAR_HEIGHT;
    let mut commands = vec![Event::MenuOpened { window_id: 0 }];
    stack_first_three(&mut commands);
    let after_split_stack = commands.len() - 1;
    // Extra ticks after each config reload so relayout_on_stack_layout_change + layout_strip_changed run.
    commands.push(Event::Command {
        command: Command::PrintState,
    });
    commands.push(Event::Command {
        command: Command::PrintState,
    });
    let after_full_height = commands.len() - 1;
    commands.push(Event::Command {
        command: Command::PrintState,
    });
    commands.push(Event::Command {
        command: Command::PrintState,
    });
    let after_back_to_split = commands.len() - 1;

    TestHarness::new()
        .with_windows(4)
        .on_iteration(after_split_stack, move |world, _state| {
            let heights = [
                window_height(world, 0),
                window_height(world, 1),
                window_height(world, 2),
            ];
            assert!(
                heights.iter().all(|&h| h < expected_height),
                "split mode starts with divided heights, got {heights:?}"
            );
            let next = Config::try_from("[options]\nstack_layout = \"full_height\"\n")
                .expect("full_height config");
            *world.resource_mut::<Config>() = next;
        })
        .on_iteration(after_full_height, move |world, _state| {
            for id in 0..3 {
                assert_window_size!(world, id, TEST_WINDOW_WIDTH, expected_height);
            }
            let next =
                Config::try_from("[options]\nstack_layout = \"split\"\n").expect("split config");
            *world.resource_mut::<Config>() = next;
        })
        .on_iteration(after_back_to_split, move |world, _state| {
            let heights = [
                window_height(world, 0),
                window_height(world, 1),
                window_height(world, 2),
            ];
            assert!(
                heights.iter().all(|&h| h < expected_height),
                "switching back to split must divide heights evenly, got {heights:?}"
            );
            assert_eq!(heights.iter().sum::<i32>(), expected_height);
        })
        .run(commands);
}

#[derive(Clone, Copy)]
struct StackMotionSample {
    origin: IVec2,
    size: IVec2,
    resize: Option<IVec2>,
}

fn read_stack_motion_pair(world: &mut World) -> (StackMotionSample, StackMotionSample) {
    use crate::ecs::{Bounds, Position, ResizeMarker};

    let mut query = world.query::<(
        &crate::manager::Window,
        &Position,
        &Bounds,
        Option<&ResizeMarker>,
    )>();
    let mut frames = std::collections::HashMap::new();
    for (win, pos, bounds, resize) in query.iter(world) {
        frames.insert(
            win.id(),
            StackMotionSample {
                origin: pos.0,
                size: bounds.0,
                resize: resize.map(|r| r.0),
            },
        );
    }
    (frames[&0], frames[&1])
}

#[test]
fn test_stack_layout_change_animates_heights_in_lockstep_and_retargets_mid_flight() {
    use std::time::Duration;

    let viewport_top = TEST_MENUBAR_HEIGHT;
    let expected_height = TEST_DISPLAY_HEIGHT - TEST_MENUBAR_HEIGHT;
    let viewport_bottom = TEST_DISPLAY_HEIGHT;

    let animated_split =
        Config::try_from("[options]\nanimation_speed = 14\nstack_layout = \"split\"\n")
            .expect("animated split config");
    let animated_full =
        Config::try_from("[options]\nanimation_speed = 14\nstack_layout = \"full_height\"\n")
            .expect("animated full_height config");

    let mut harness = TestHarness::new()
        .with_windows(3)
        .with_config(animated_split.clone());
    harness.run(vec![
        Event::MenuOpened { window_id: 0 },
        Event::Command {
            command: Command::Window(Operation::Focus(Direction::East)),
        },
        Event::Command {
            command: Command::Window(Operation::Stack(Side::West)),
        },
    ]);
    harness.advance(Duration::from_secs(1));

    let split_h0 = window_height(harness.world(), 0);
    let split_h1 = window_height(harness.world(), 1);
    assert_eq!(split_h0 + split_h1, expected_height);

    // Switch to full_height and advance into the middle of the 237 ms spring.
    *harness.world().resource_mut::<Config>() = animated_full;
    harness.advance(Duration::from_millis(48));

    let (top, bottom) = read_stack_motion_pair(harness.world());
    assert_eq!(
        top.resize,
        Some(IVec2::new(TEST_WINDOW_WIDTH, expected_height)),
        "top stacked window should carry a full-height ResizeMarker mid-morph"
    );
    assert_eq!(
        bottom.resize,
        Some(IVec2::new(TEST_WINDOW_WIDTH, expected_height)),
        "bottom stacked window should carry a full-height ResizeMarker mid-morph"
    );
    assert!(
        top.size.y > split_h0 && top.size.y < expected_height,
        "expected top window mid-morph height between {split_h0} and {expected_height}, got {}",
        top.size.y
    );
    assert!(
        bottom.size.y > split_h1 && bottom.size.y < expected_height,
        "expected bottom window mid-morph height between {split_h1} and {expected_height}, got {}",
        bottom.size.y
    );
    assert_eq!(top.origin.y, viewport_top);
    assert!(
        (bottom.origin.y + bottom.size.y - viewport_bottom).abs() <= 2,
        "lower window bottom edge drifted from viewport bottom mid-morph: y={}, h={}, bottom={viewport_bottom}",
        bottom.origin.y,
        bottom.size.y
    );

    // Reverse back to split mid-flight while the full-height morph is still running.
    *harness.world().resource_mut::<Config>() = animated_split;
    harness.advance(Duration::from_millis(48));
    let (reversed_top, reversed_bottom) = read_stack_motion_pair(harness.world());
    assert!(
        reversed_top.resize.is_some() && reversed_bottom.resize.is_some(),
        "mid-flight reversal should retarget ResizeMarkers: {:?}, {:?}",
        reversed_top.resize,
        reversed_bottom.resize
    );
    assert!(
        reversed_top.size.y < expected_height && reversed_bottom.size.y < expected_height,
        "reversed heights should stay below full height: {}, {}",
        reversed_top.size.y,
        reversed_bottom.size.y
    );
    assert!(
        (reversed_bottom.origin.y + reversed_bottom.size.y - viewport_bottom).abs() <= 4,
        "lower window bottom edge drifted during mid-flight reversal: y={}, h={}, bottom={viewport_bottom}",
        reversed_bottom.origin.y,
        reversed_bottom.size.y
    );

    // Let the spring settle completely and verify exact even split with no leftover markers.
    harness.advance(Duration::from_secs(1));
    let (settled_top, settled_bottom) = read_stack_motion_pair(harness.world());
    assert!(settled_top.resize.is_none() && settled_bottom.resize.is_none());
    assert_eq!(settled_top.size.y, expected_height / 2);
    assert_eq!(settled_bottom.size.y, expected_height - settled_top.size.y);
}

/// A tall stack on a display without focus morphs like the focused one: the
/// heights ease, and the bottom row, which moves by most of the display, eases
/// with them instead of jumping to the top.
#[test]
fn test_stack_layout_change_animates_a_tall_stack_on_an_unfocused_display() {
    use std::time::Duration;

    use crate::ecs::{Bounds, Position};

    const ROWS: i32 = 6;
    let ext = IRect::new(
        TEST_DISPLAY_WIDTH,
        0,
        TEST_DISPLAY_WIDTH + EXT_DISPLAY_WIDTH,
        1440,
    );
    let config = |layout: &str| {
        Config::try_from(
            format!("[options]\nanimation_speed = 14\nstack_limit = \"fit\"\nstack_layout = \"{layout}\"\n").as_str(),
        )
        .expect("animated config")
    };
    let mut harness = TestHarness::new()
        .with_config(config("full_height"))
        .with_display(EXT_DISPLAY_ID, ext, vec![EXT_WORKSPACE_ID])
        .with_windows(1);
    for row in 0..ROWS {
        harness = harness.with_workspace_window(100 + row, EXT_WORKSPACE_ID, |window| {
            window.frame = IRect::new(ext.min.x + 400 * row, 20, ext.min.x + 400 * (row + 1), 1440);
        });
    }
    harness.run(vec![Event::MenuOpened { window_id: 0 }]);
    harness.advance(Duration::from_secs(1));
    harness.mock_state.focus_window(100);
    harness.advance(Duration::from_secs(1));
    harness.run(vec![Event::Command {
        command: Command::Window(Operation::Focus(Direction::First)),
    }]);
    harness.advance(Duration::from_secs(1));
    for _ in 1..ROWS {
        harness.run(vec![
            Event::Command {
                command: Command::Window(Operation::Focus(Direction::East)),
            },
            Event::Command {
                command: Command::Window(Operation::Stack(Side::West)),
            },
        ]);
        harness.advance(Duration::from_secs(1));
    }
    harness.mock_state.focus_window(0);
    harness.advance(Duration::from_secs(1));
    assert_focused!(harness.world(), 0);
    *harness.world().resource_mut::<Config>() = config("split");
    harness.advance(Duration::from_secs(1));

    let low = (100..100 + ROWS)
        .max_by_key(|id| window_frame(harness.world(), *id).min.y)
        .expect("a stacked window");
    let bottom_row = |harness: &mut TestHarness| {
        let entity = find_window_entity(low, harness.world());
        let world = harness.world();
        (
            world.get::<Position>(entity).expect("a position").0.y,
            world.get::<Bounds>(entity).expect("bounds").0.y,
        )
    };
    let (split_y, split_height) = bottom_row(&mut harness);
    assert!(
        split_height < 300,
        "six rows share the column: {split_height}"
    );

    *harness.world().resource_mut::<Config>() = config("full_height");
    harness.advance(Duration::from_millis(48));
    let (y, height) = bottom_row(&mut harness);
    harness.advance(Duration::from_secs(1));
    let (full_y, full_height) = bottom_row(&mut harness);

    assert!(split_y - full_y > full_height * 8 / 10);
    assert!(
        height > split_height && height < full_height,
        "the height eases: {split_height} -> {height} -> {full_height}"
    );
    assert!(
        y < split_y && y > full_y,
        "the bottom row slides up with its height: {split_y} -> {y} -> {full_y}"
    );
}

/// Regression (2515378a): a delayed `WindowResized` notification reporting a
/// shifted `min.y` on a lower member of a tabbed or `full_height` stacked
/// column must not shrink or distort the sibling above it via
/// `LayoutStrip::above`.
#[test]
fn test_delayed_window_resized_for_stacked_member_does_not_shrink_tabbed_stack() {
    use crate::ecs::Bounds;

    let full_height = TEST_DISPLAY_HEIGHT - TEST_MENUBAR_HEIGHT;

    for use_full_height_config in [false, true] {
        let mut commands = vec![Event::MenuOpened { window_id: 0 }];
        stack_first_three(&mut commands);
        if !use_full_height_config {
            commands.push(Event::Command {
                command: Command::Window(Operation::ToggleTabbedDisplay),
            });
        }

        let mut h = if use_full_height_config {
            let config =
                Config::try_from("[options]\nstack_layout = \"full_height\"\n").expect("config");
            TestHarness::new().with_config(config).with_windows(4)
        } else {
            TestHarness::new().with_windows(4)
        };
        h.run(commands);

        // Simulate a delayed OS notification where window 1 reports a lower
        // pre-tabbed stacked `min.y` and reduced height (so old_frame.min.y !=
        // new_frame.min.y, exercising the `strip.above(entity)` path).
        h.mock_state.update_window(1, |window| {
            window.frame = IRect::new(
                0,
                TEST_MENUBAR_HEIGHT + 250,
                TEST_WINDOW_WIDTH,
                TEST_MENUBAR_HEIGHT + 500,
            );
        });
        h.world()
            .write_message::<Event>(Event::WindowResized { window_id: 1 });
        for _ in 0..4 {
            h.app.update();
        }

        let entity0 = find_window_entity(0, h.world());
        let entity2 = find_window_entity(2, h.world());
        for (id, entity) in [(0, entity0), (2, entity2)] {
            let bounds = h.world().get::<Bounds>(entity).unwrap().0;
            assert_eq!(
                bounds.y, full_height,
                "sibling {id}'s Bounds must remain at full column height ({full_height}) when full_height_config={use_full_height_config}, got {}",
                bounds.y
            );
        }
    }
}

/// Regression: an in-flight `ResizeMarker` (e.g. from `Equalize` or a stack
/// resize) must not block `ToggleTabbedDisplay` from expanding every member of
/// the column to the full viewport height.
#[test]
fn test_toggle_tabbed_display_overrides_inflight_stack_resize_marker() {
    let config: Config = (
        crate::config::MainOptions {
            animation_speed: Some(3.0),
            ..Default::default()
        },
        vec![],
    )
        .into();

    let mut h = TestHarness::new().with_config(config).with_windows(3);
    h.run(vec![
        Event::MenuOpened { window_id: 0 },
        Event::Command {
            command: Command::Window(Operation::Focus(Direction::East)),
        },
        Event::Command {
            command: Command::Window(Operation::Stack(Side::West)),
        },
    ]);

    let full_height = TEST_DISPLAY_HEIGHT - TEST_MENUBAR_HEIGHT;
    let entity0 = find_window_entity(0, h.world());
    let entity1 = find_window_entity(1, h.world());
    let half_height = full_height / 2;
    h.world()
        .entity_mut(entity0)
        .insert(crate::ecs::ResizeMarker(crate::manager::Size::new(
            TEST_WINDOW_WIDTH,
            half_height,
        )));
    h.world()
        .entity_mut(entity1)
        .insert(crate::ecs::ResizeMarker(crate::manager::Size::new(
            TEST_WINDOW_WIDTH,
            half_height,
        )));

    h.app.world_mut().write_message::<Event>(Event::Command {
        command: Command::Window(Operation::ToggleTabbedDisplay),
    });
    h.advance(std::time::Duration::from_secs(2));

    assert_window_size!(h.world(), 0, TEST_WINDOW_WIDTH, full_height);
    assert_window_size!(h.world(), 1, TEST_WINDOW_WIDTH, full_height);
}
