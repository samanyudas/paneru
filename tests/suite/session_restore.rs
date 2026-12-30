use std::time::Duration;

use bevy::ecs::query::Has;
use bevy::prelude::*;

use crate::commands::{Command, Operation};
use crate::config::{Config, MainOptions, WindowParams};
use crate::ecs::layout::{Column, LayoutStrip};
use crate::ecs::state::{
    PaneruState, SavedColumn, SavedDisplay, SavedRect, SavedStrip, SavedWindow, SavedWorkspace,
};
use crate::ecs::tile_overrides::TileOverrides;
use crate::ecs::workspace::PreviousStripPosition;
use crate::ecs::{RestoreWindowState, SpawnWindowTrigger, Unmanaged};
use crate::events::Event;
use crate::manager::{Display, Origin, Size};
use crate::platform::{ProcessSerialNumber, WorkspaceId};
use crate::tests::{
    EXT_DISPLAY_HEIGHT, EXT_DISPLAY_ID, EXT_DISPLAY_WIDTH, EXT_WORKSPACE_ID, MockState,
    TEST_DISPLAY_HEIGHT, TEST_DISPLAY_ID, TEST_DISPLAY_WIDTH, TEST_MENUBAR_HEIGHT, TEST_PROCESS_ID,
    TEST_WINDOW_HEIGHT, TEST_WINDOW_WIDTH, TEST_WORKSPACE_ID, TestHarness, find_window_entity,
};

#[test]
fn test_startup_focus_preserves_the_focused_window_when_restoring_a_session() {
    let harness = TestHarness::new()
        .with_windows(2)
        .with_state(state_with_strips(vec![SavedStrip {
            view: None,
            virtual_index: 0,
            columns: vec![
                SavedColumn::Single(saved_window(0)),
                SavedColumn::Single(saved_window(1)),
            ],
        }]));
    harness.mock_state.focus_window_unreported(1);

    harness
        .on_iteration(0, |world, state| {
            assert_eq!(
                state.focused_window_id(TEST_PROCESS_ID),
                Some(1),
                "restoring a session must keep the app's existing focused window"
            );
            crate::assert_focused!(world, 1);
            assert_eq!(state.raise_count(), 0, "restoring must not raise a window");
        })
        .run(vec![Event::MenuOpened { window_id: 1 }]);
}

#[test]
fn test_startup_focus_preserves_a_frontmost_floating_app_when_restoring_a_session() {
    let settings_pid = TEST_PROCESS_ID + 1;
    let settings_window_id = 2;
    let mut harness = TestHarness::new()
        .with_windows(2)
        .with_app(settings_pid, "miri.dev", "Miri Settings", |app| {
            app.focused_window_id = Some(settings_window_id);
        })
        .with_state(state_with_strips(vec![SavedStrip {
            view: None,
            virtual_index: 0,
            columns: vec![
                SavedColumn::Single(saved_window(0)),
                SavedColumn::Single(saved_window(1)),
            ],
        }]));
    harness
        .mock_state
        .update_app(TEST_PROCESS_ID, |app| app.is_frontmost = false);
    let settings_window = harness.mock_state.spawn_window(
        settings_pid,
        TEST_WORKSPACE_ID,
        settings_window_id,
        IRect::new(0, 0, TEST_WINDOW_WIDTH, TEST_WINDOW_HEIGHT),
    );
    harness
        .mock_state
        .update_window(settings_window_id, |window| window.traits.fixed_size = true);
    harness.existed_at_launch([settings_window_id]);
    harness
        .world()
        .trigger(SpawnWindowTrigger(vec![settings_window]));

    harness
        .on_iteration(0, move |world, state| {
            assert_eq!(
                state.raise_count(),
                0,
                "restoring behind a floating app must not raise any tiled window"
            );
            assert_eq!(
                state.focused_window_id(settings_pid),
                Some(settings_window_id)
            );
            assert_eq!(state.focused_window_id(TEST_PROCESS_ID), None);
            crate::assert_focused!(world, settings_window_id);
            let entity = find_window_entity(settings_window_id, world);
            assert!(world.entity(entity).contains::<Unmanaged>());
        })
        .run(vec![Event::MenuOpened {
            window_id: settings_window_id,
        }]);
}

#[test]
fn test_startup_focus_selects_the_first_window_without_a_saved_session() {
    TestHarness::new()
        .with_windows(2)
        .on_iteration(0, |world, state| {
            assert_eq!(state.focused_window_id(TEST_PROCESS_ID), Some(0));
            crate::assert_focused!(world, 0);
            assert!(state.raise_count() > 0);
        })
        .run(vec![Event::MenuOpened { window_id: 0 }]);
}

/// A Space has one strip, so a saved virtual workspace row comes back as that
/// strip (Miri #364).
#[test]
fn test_startup_restore_rebuilds_a_saved_virtual_row_as_the_spaces_strip() {
    let state = PaneruState {
        version: 2,
        timestamp: 123_456_789,
        active_display_id: Some(TEST_DISPLAY_ID),
        displays: vec![SavedDisplay {
            display_id: TEST_DISPLAY_ID,
            bounds: SavedRect {
                min_x: 0,
                min_y: TEST_MENUBAR_HEIGHT,
                max_x: TEST_DISPLAY_WIDTH,
                max_y: TEST_DISPLAY_HEIGHT,
            },
            active: true,
            workspace_ids: vec![TEST_WORKSPACE_ID],
            display_uuid: None,
        }],
        workspaces: vec![SavedWorkspace {
            workspace_id: TEST_WORKSPACE_ID,
            display_id: Some(TEST_DISPLAY_ID),
            active_virtual_index: Some(1),
            strips: vec![SavedStrip {
                view: None,
                virtual_index: 1,
                columns: vec![
                    SavedColumn::Single(saved_window(0)),
                    SavedColumn::Single(saved_window(1)),
                ],
            }],
        }],
    };

    let mut harness = TestHarness::new().with_windows(2).with_state(state);

    for _ in 0..5 {
        harness.app.update();
    }

    let world = harness.world();
    let mut query = world.query::<(&LayoutStrip, Has<crate::ecs::ActiveWorkspaceMarker>)>();
    let strips = query
        .iter(world)
        .filter(|(strip, _)| strip.id() == TEST_WORKSPACE_ID)
        .collect::<Vec<_>>();

    assert_eq!(strips.len(), 1, "the restored Space should have one strip");
    let (restored, active) = strips[0];
    assert!(active);
    assert_eq!(restored.virtual_index, 0);

    let columns = restored.columns().collect::<Vec<_>>();
    assert_eq!(columns.len(), 2);
    assert!(matches!(columns[0], Column::Single(_)));
    assert!(matches!(columns[1], Column::Single(_)));
}

#[test]
fn test_startup_restore_keeps_unmatched_windows_on_the_restored_row() {
    let mut harness = TestHarness::new().with_windows(2);

    harness.world().insert_resource(PaneruState {
        version: 2,
        timestamp: 123_456_789,
        active_display_id: Some(TEST_DISPLAY_ID),
        displays: vec![saved_display(TEST_DISPLAY_ID, true)],
        workspaces: vec![SavedWorkspace {
            workspace_id: TEST_WORKSPACE_ID,
            display_id: Some(TEST_DISPLAY_ID),
            active_virtual_index: Some(0),
            strips: vec![SavedStrip {
                view: None,
                virtual_index: 0,
                columns: vec![SavedColumn::Single(saved_window(0))],
            }],
        }],
    });

    for _ in 0..5 {
        harness.app.update();
    }

    let world = harness.world();
    let mut query = world.query::<&LayoutStrip>();
    let matching = query
        .iter(world)
        .filter(|strip| strip.id() == TEST_WORKSPACE_ID)
        .collect::<Vec<_>>();

    assert_eq!(
        matching.len(),
        1,
        "restore should keep unmatched windows on row 0 instead of creating VW2"
    );
    assert_eq!(matching[0].virtual_index, 0);

    let windows = matching[0].all_windows();
    assert_eq!(windows.len(), 2);
    assert!(
        windows.contains(&crate::tests::harness::find_window_entity(0, world)),
        "restored row should contain window 0"
    );
    assert!(
        windows.contains(&crate::tests::harness::find_window_entity(1, world)),
        "restored row should contain window 1"
    );
}

#[test]
fn test_startup_restore_keeps_fullscreen_separate_from_unmatched_windows() {
    let mut harness = TestHarness::new().with_windows(2);

    harness.world().insert_resource(PaneruState {
        version: 2,
        timestamp: 123_456_789,
        active_display_id: Some(TEST_DISPLAY_ID),
        displays: vec![saved_display(TEST_DISPLAY_ID, true)],
        workspaces: vec![SavedWorkspace {
            workspace_id: TEST_WORKSPACE_ID,
            display_id: Some(TEST_DISPLAY_ID),
            active_virtual_index: Some(0),
            strips: vec![SavedStrip {
                view: None,
                virtual_index: 0,
                columns: vec![SavedColumn::Fullscreen(saved_window(0))],
            }],
        }],
    });

    for _ in 0..5 {
        harness.app.update();
    }

    let world = harness.world();
    let restored_window = find_window_entity(0, world);
    let unmatched_window = find_window_entity(1, world);
    let mut query = world.query::<&LayoutStrip>();
    let matching = query
        .iter(world)
        .filter(|strip| strip.id() == TEST_WORKSPACE_ID)
        .collect::<Vec<_>>();

    assert_eq!(matching.len(), 2);
    let fullscreen = matching
        .iter()
        .find(|strip| strip.is_fullscreen())
        .expect("fullscreen restore should rebuild a fullscreen strip");
    assert_eq!(fullscreen.all_windows(), vec![restored_window]);
    assert!(
        matching
            .iter()
            .any(|strip| !strip.is_fullscreen() && strip.contains(unmatched_window))
    );
}

#[test]
fn test_startup_restore_prefers_existing_workspace_parent_before_saved_or_active_display() {
    let mut harness = TestHarness::new();

    let origin = Origin::new(0, 0);
    let size = Size::new(TEST_WINDOW_WIDTH, TEST_WINDOW_HEIGHT);
    harness.mock_state.spawn_window(
        TEST_PROCESS_ID,
        TEST_WORKSPACE_ID,
        200,
        IRect::from_corners(origin, origin + size),
    );
    harness.world().insert_resource(PaneruState {
        version: 2,
        timestamp: 123_456_789,
        active_display_id: Some(EXT_DISPLAY_ID),
        displays: vec![
            saved_display(EXT_DISPLAY_ID, true),
            saved_display(TEST_DISPLAY_ID, false),
        ],
        workspaces: vec![SavedWorkspace {
            workspace_id: TEST_WORKSPACE_ID,
            display_id: Some(EXT_DISPLAY_ID),
            active_virtual_index: Some(0),
            strips: vec![SavedStrip {
                view: None,
                virtual_index: 0,
                columns: vec![SavedColumn::Single(saved_window(200))],
            }],
        }],
    });

    for _ in 0..5 {
        harness.app.update();
    }

    let world = harness.world();
    let restored_window = crate::tests::harness::find_window_entity(200, world);
    let restored_entity = {
        let mut query = world.query::<(Entity, &LayoutStrip)>();
        query
            .iter(world)
            .find(|(_, strip)| {
                strip.id() == TEST_WORKSPACE_ID
                    && strip.virtual_index == 0
                    && strip.contains(restored_window)
            })
            .map(|(entity, _)| entity)
            .expect("restored strip should exist")
    };
    let parent = world
        .entity(restored_entity)
        .get::<ChildOf>()
        .expect("restored strip should have a display parent")
        .parent();
    let display = world
        .entity(parent)
        .get::<Display>()
        .expect("parent should be a display");

    assert_eq!(
        display.id(),
        TEST_DISPLAY_ID,
        "stale saved display id should fall back to the display that already owns the native workspace"
    );
}

#[test]
fn test_startup_restore_preserves_saved_display_when_present() {
    let mut harness = TestHarness::new();
    harness.mock_state.add_display(
        EXT_DISPLAY_ID,
        IRect::new(0, -EXT_DISPLAY_HEIGHT, EXT_DISPLAY_WIDTH, 0),
        vec![EXT_WORKSPACE_ID],
    );

    let size = Size::new(TEST_WINDOW_WIDTH, TEST_WINDOW_HEIGHT);
    let origin = Origin::new(0, -TEST_WINDOW_WIDTH);
    harness.mock_state.spawn_window(
        TEST_PROCESS_ID,
        EXT_WORKSPACE_ID,
        300,
        IRect::from_corners(origin, origin + size),
    );

    harness.world().insert_resource(PaneruState {
        version: 2,
        timestamp: 123_456_789,
        active_display_id: Some(EXT_DISPLAY_ID),
        displays: vec![
            saved_display(EXT_DISPLAY_ID, true),
            saved_display(TEST_DISPLAY_ID, false),
        ],
        workspaces: vec![SavedWorkspace {
            workspace_id: EXT_WORKSPACE_ID,
            display_id: Some(EXT_DISPLAY_ID),
            active_virtual_index: Some(0),
            strips: vec![SavedStrip {
                view: None,
                virtual_index: 0,
                columns: vec![SavedColumn::Single(saved_window(300))],
            }],
        }],
    });

    let commands = vec![
        Event::MenuOpened { window_id: 100 },
        Event::Command {
            command: Command::PrintState,
        },
    ];

    harness
        .on_iteration(1, |world, _state| {
            let restored_window = crate::tests::harness::find_window_entity(300, world);
            let parent = restored_strip_display_parent(world, EXT_WORKSPACE_ID, 0, restored_window);
            let display = world
                .entity(parent)
                .get::<Display>()
                .expect("parent should be a display");

            assert_eq!(
                display.id(),
                EXT_DISPLAY_ID,
                "restore should keep the exact saved display when it is present"
            );
        })
        .run(commands);
}

/// After a restart with focus on another display, the restored visible row on
/// the external display shows its windows right away instead of waiting off
/// screen until that display gets focus.
#[test]
fn test_startup_restore_shows_visible_strip_on_an_unfocused_display() {
    let mut harness = TestHarness::new();
    harness.mock_state.add_display(
        EXT_DISPLAY_ID,
        IRect::new(0, -EXT_DISPLAY_HEIGHT, EXT_DISPLAY_WIDTH, 0),
        vec![EXT_WORKSPACE_ID],
    );

    let size = Size::new(TEST_WINDOW_WIDTH, TEST_WINDOW_HEIGHT);
    let origin = Origin::new(0, -TEST_WINDOW_HEIGHT);
    harness.mock_state.spawn_window(
        TEST_PROCESS_ID,
        EXT_WORKSPACE_ID,
        300,
        IRect::from_corners(origin, origin + size),
    );

    harness.world().insert_resource(PaneruState {
        version: 2,
        timestamp: 123_456_789,
        active_display_id: Some(EXT_DISPLAY_ID),
        displays: vec![
            saved_display(EXT_DISPLAY_ID, true),
            saved_display(TEST_DISPLAY_ID, false),
        ],
        workspaces: vec![SavedWorkspace {
            workspace_id: EXT_WORKSPACE_ID,
            display_id: Some(EXT_DISPLAY_ID),
            active_virtual_index: Some(0),
            strips: vec![SavedStrip {
                view: None,
                virtual_index: 0,
                columns: vec![SavedColumn::Single(saved_window(300))],
            }],
        }],
    });

    harness
        .on_iteration(0, |world, state| {
            let ext_bounds = world
                .query::<&Display>()
                .iter(world)
                .find(|display| display.id() == EXT_DISPLAY_ID)
                .expect("external display exists")
                .bounds();
            let frame = state.create_window(300).frame();
            assert!(
                ext_bounds.contains(frame.min) && ext_bounds.contains(frame.max),
                "window frame {frame:?} must be inside the external display {ext_bounds:?}"
            );
        })
        .run(vec![Event::MenuOpened { window_id: 100 }]);
}

/// The restored visible row on an unfocused display sits inside the display's
/// padding, where the layout puts every other row.
#[test]
fn test_startup_restore_pads_visible_strip_on_an_unfocused_display() {
    let mut harness = TestHarness::new().with_config(padded_config());
    harness.mock_state.add_display(
        EXT_DISPLAY_ID,
        IRect::new(0, -EXT_DISPLAY_HEIGHT, EXT_DISPLAY_WIDTH, 0),
        vec![EXT_WORKSPACE_ID],
    );

    let size = Size::new(TEST_WINDOW_WIDTH, TEST_WINDOW_HEIGHT);
    let origin = Origin::new(0, -TEST_WINDOW_HEIGHT);
    harness.mock_state.spawn_window(
        TEST_PROCESS_ID,
        EXT_WORKSPACE_ID,
        300,
        IRect::from_corners(origin, origin + size),
    );

    harness.world().insert_resource(PaneruState {
        version: 2,
        timestamp: 123_456_789,
        active_display_id: Some(EXT_DISPLAY_ID),
        displays: vec![
            saved_display(EXT_DISPLAY_ID, true),
            saved_display(TEST_DISPLAY_ID, false),
        ],
        workspaces: vec![SavedWorkspace {
            workspace_id: EXT_WORKSPACE_ID,
            display_id: Some(EXT_DISPLAY_ID),
            active_virtual_index: Some(0),
            strips: vec![SavedStrip {
                view: None,
                virtual_index: 0,
                columns: vec![SavedColumn::Single(saved_window(300))],
            }],
        }],
    });

    harness
        .on_iteration(0, |world, state| {
            let ext_bounds = world
                .query::<&Display>()
                .iter(world)
                .find(|display| display.id() == EXT_DISPLAY_ID)
                .expect("external display exists")
                .bounds();
            let frame = state.create_window(300).frame();
            assert_eq!(
                frame.min,
                ext_bounds.min + PAD,
                "window frame {frame:?} must start at the padded origin of {ext_bounds:?}"
            );
        })
        .run(vec![Event::MenuOpened { window_id: 100 }]);
}

/// A restored row wider than the display keeps its focused last column in
/// view, inside the display's padding, also when a window that turns up
/// during the grace period applies the restore again without a focus change.
#[test]
fn test_startup_restore_shows_focused_last_column_of_a_wide_strip() {
    let harness = TestHarness::new()
        .with_config(padded_config())
        .with_windows(3)
        .with_state(PaneruState {
            version: 2,
            timestamp: 123_456_789,
            active_display_id: Some(TEST_DISPLAY_ID),
            displays: vec![saved_display(TEST_DISPLAY_ID, true)],
            workspaces: vec![SavedWorkspace {
                workspace_id: TEST_WORKSPACE_ID,
                display_id: Some(TEST_DISPLAY_ID),
                active_virtual_index: Some(0),
                strips: vec![SavedStrip {
                    view: None,
                    virtual_index: 0,
                    columns: [1, 2, 0]
                        .into_iter()
                        .map(|id| SavedColumn::Single(saved_window(id)))
                        .collect(),
                }],
            }],
        });
    harness.mock_state.focus_window_unreported(0);

    let viewport = IRect::new(
        PAD,
        TEST_MENUBAR_HEIGHT + PAD,
        TEST_DISPLAY_WIDTH - PAD,
        TEST_DISPLAY_HEIGHT - PAD,
    );
    let check = move |world: &mut World, state: MockState| {
        crate::assert_focused!(world, 0);
        let focused = state.create_window(0).frame();
        assert!(
            focused.min.cmpge(viewport.min).all() && focused.max.cmple(viewport.max).all(),
            "focused window frame {focused:?} must lie inside the padded viewport {viewport:?}"
        );
        for id in 1..3 {
            let frame = state.create_window(id).frame();
            assert_eq!(
                frame.min.y, viewport.min.y,
                "window {id} frame {frame:?} must start at the padded top {}",
                viewport.min.y
            );
        }
    };
    harness
        .on_iteration(0, move |world, state| {
            check(world, state);
            world.trigger(RestoreWindowState);
        })
        .on_iteration(1, check)
        .run(vec![
            Event::MenuOpened { window_id: 0 },
            Event::MenuOpened { window_id: 0 },
        ]);
}

#[test]
fn test_startup_restore_keeps_current_native_workspace_active_across_multiple_workspaces() {
    let mut harness = TestHarness::new();
    harness.mock_state.add_display(
        EXT_DISPLAY_ID,
        IRect::new(0, -EXT_DISPLAY_HEIGHT, EXT_DISPLAY_WIDTH, 0),
        vec![EXT_WORKSPACE_ID],
    );

    let size = Size::new(TEST_WINDOW_WIDTH, TEST_WINDOW_HEIGHT);
    let origin = Origin::new(0, 0);
    let ext_origin = Origin::new(0, -TEST_WINDOW_HEIGHT);
    harness.mock_state.spawn_window(
        TEST_PROCESS_ID,
        TEST_WORKSPACE_ID,
        100,
        IRect::from_corners(origin, origin + size),
    );
    harness.mock_state.spawn_window(
        TEST_PROCESS_ID,
        EXT_WORKSPACE_ID,
        300,
        IRect::from_corners(ext_origin, ext_origin + size),
    );

    harness.world().insert_resource(PaneruState {
        version: 2,
        timestamp: 123_456_789,
        active_display_id: Some(TEST_DISPLAY_ID),
        displays: vec![
            saved_display(TEST_DISPLAY_ID, true),
            saved_display(EXT_DISPLAY_ID, false),
        ],
        workspaces: vec![
            SavedWorkspace {
                workspace_id: TEST_WORKSPACE_ID,
                display_id: Some(TEST_DISPLAY_ID),
                active_virtual_index: Some(0),
                strips: vec![SavedStrip {
                    view: None,
                    virtual_index: 0,
                    columns: vec![SavedColumn::Single(saved_window(100))],
                }],
            },
            SavedWorkspace {
                workspace_id: EXT_WORKSPACE_ID,
                display_id: Some(EXT_DISPLAY_ID),
                active_virtual_index: Some(0),
                strips: vec![SavedStrip {
                    view: None,
                    virtual_index: 0,
                    columns: vec![SavedColumn::Single(saved_window(300))],
                }],
            },
        ],
    });

    let commands = vec![
        Event::MenuOpened { window_id: 100 },
        Event::Command {
            command: Command::PrintState,
        },
    ];

    harness
        .on_iteration(1, |world, _state| {
            let mut query = world.query::<(
                &LayoutStrip,
                Has<crate::ecs::ActiveWorkspaceMarker>,
                Has<crate::ecs::SelectedVirtualMarker>,
            )>();
            let restored = query
                .iter(world)
                .filter(|(strip, _, _)| {
                    (strip.id() == TEST_WORKSPACE_ID || strip.id() == EXT_WORKSPACE_ID)
                        && strip.virtual_index == 0
                        && !strip.all_windows().is_empty()
                })
                .collect::<Vec<_>>();

            assert_eq!(
                restored.iter().filter(|(_, active, _)| *active).count(),
                1,
                "restore should keep one global active native workspace"
            );
            assert!(
                restored
                    .iter()
                    .any(|(strip, active, selected)| strip.id() == TEST_WORKSPACE_ID
                        && *active
                        && *selected)
            );
            assert!(
                restored
                    .iter()
                    .any(|(strip, active, selected)| strip.id() == EXT_WORKSPACE_ID
                        && !*active
                        && *selected)
            );
        })
        .run(commands);
}

#[test]
fn test_restore_resource_is_removed_after_grace_period() {
    let mut harness = TestHarness::new().with_windows(1);
    harness
        .app
        .world_mut()
        .insert_resource(state_with_strips(vec![SavedStrip {
            view: None,
            virtual_index: 0,
            columns: vec![SavedColumn::Single(saved_window(0))],
        }]));

    // Well inside the two-second default grace period.
    harness.advance(Duration::from_millis(500));

    assert!(
        harness
            .app
            .world()
            .contains_resource::<crate::ecs::restore::SessionRestore>()
    );

    // And comfortably past the far end of it.
    harness.advance(Duration::from_secs(3));

    assert!(
        !harness
            .app
            .world()
            .contains_resource::<crate::ecs::restore::SessionRestore>()
    );
    assert!(!harness.app.world().contains_resource::<PaneruState>());
}

#[test]
fn test_startup_restore_disabled_by_config_keeps_normal_layout() {
    let config = Config::try_from(
        r"
[options]

[restore]
enabled = false

[bindings]
",
    )
    .expect("config should parse");
    let mut harness = TestHarness::new().with_config(config).with_windows(1);
    harness
        .app
        .world_mut()
        .insert_resource(state_with_strips(vec![SavedStrip {
            view: None,
            virtual_index: 1,
            columns: vec![SavedColumn::Single(saved_window(0))],
        }]));

    for _ in 0..5 {
        harness.app.update();
    }

    assert!(
        !harness
            .app
            .world()
            .contains_resource::<crate::ecs::restore::SessionRestore>()
    );
    assert!(!harness.app.world().contains_resource::<PaneruState>());

    let world = harness.world();
    let mut query = world.query::<&LayoutStrip>();
    assert!(
        query
            .iter(world)
            .any(|strip| strip.id() == TEST_WORKSPACE_ID && strip.virtual_index == 0)
    );
    assert!(
        !query
            .iter(world)
            .any(|strip| strip.id() == TEST_WORKSPACE_ID && strip.virtual_index == 1)
    );
}

#[test]
fn test_startup_restore_uses_first_restored_row_when_active_metadata_is_missing() {
    let mut harness = TestHarness::new().with_workspace_popup().with_windows(1);
    let mut state = state_with_strips(vec![SavedStrip {
        view: None,
        virtual_index: 2,
        columns: vec![SavedColumn::Single(saved_window(0))],
    }]);
    state.workspaces[0].active_virtual_index = None;
    harness.world().insert_resource(state);

    for _ in 0..5 {
        harness.app.update();
    }

    let world = harness.world();
    let mut query = world.query::<(&LayoutStrip, Has<crate::ecs::ActiveWorkspaceMarker>)>();
    let active_strips = query
        .iter(world)
        .filter(|(strip, active)| strip.id() == TEST_WORKSPACE_ID && *active)
        .map(|(strip, _)| strip)
        .collect::<Vec<_>>();

    assert_eq!(active_strips.len(), 1);
    assert_eq!(active_strips[0].virtual_index, 0);
    let mut messages = world.query::<&crate::ecs::FlashMessage>();
    assert!(
        messages.iter(world).next().is_none(),
        "startup session restoration should not show a workspace switch popup"
    );
}

#[test]
fn test_startup_floating_rule_wins_over_saved_tiled_placement() {
    let mut params = WindowParams::new("^Window 1$", Some("test".to_string()));
    params.floating = Some(true);
    let config: Config = (MainOptions::default(), vec![params]).into();
    let mut harness = TestHarness::new().with_config(config).with_windows(2);
    harness
        .app
        .world_mut()
        .insert_resource(state_with_strips(vec![SavedStrip {
            view: None,
            virtual_index: 0,
            columns: vec![
                SavedColumn::Single(saved_window(0)),
                SavedColumn::Single(saved_window(1)),
            ],
        }]));

    for _ in 0..5 {
        harness.app.update();
    }

    let world = harness.world();
    let tiled = find_window_entity(0, world);
    let floating = find_window_entity(1, world);
    let mut query = world.query::<&LayoutStrip>();
    let strip_windows = query
        .iter(world)
        .flat_map(LayoutStrip::all_windows)
        .collect::<Vec<_>>();

    assert!(
        strip_windows.contains(&tiled),
        "a saved window without a floating rule should be restored into a strip"
    );
    assert!(
        world.entity(tiled).get::<Unmanaged>().is_none(),
        "a saved window without a floating rule should stay managed"
    );
    assert!(
        !strip_windows.contains(&floating),
        "a window matching a floating rule must not be restored into a strip"
    );
    assert!(
        matches!(
            world.entity(floating).get::<Unmanaged>(),
            Some(Unmanaged::Floating)
        ),
        "a window matching a floating rule must float even when saved as tiled"
    );
}

#[test]
fn test_late_startup_window_restores_during_grace_period() {
    let mut harness = TestHarness::new().with_workspace_popup();
    harness
        .app
        .world_mut()
        .insert_resource(state_with_strips(vec![SavedStrip {
            view: None,
            virtual_index: 1,
            columns: vec![SavedColumn::Single(saved_window(99))],
        }]));

    let commands = vec![
        Event::MenuOpened { window_id: 100 },
        Event::Command {
            command: Command::PrintState,
        },
        Event::Command {
            command: Command::PrintState,
        },
    ];

    harness
        .on_iteration(1, move |world, state| {
            assert!(world.contains_resource::<crate::ecs::restore::SessionRestore>());

            let origin = Origin::new(0, 0);
            let size = Size::new(TEST_WINDOW_WIDTH, TEST_WINDOW_HEIGHT);
            let window = state.spawn_window(
                TEST_PROCESS_ID,
                TEST_WORKSPACE_ID,
                99,
                IRect::from_corners(origin, origin + size),
            );
            world.trigger(SpawnWindowTrigger(vec![window]));
        })
        .on_iteration(2, |world, _state| {
            let restored_window = find_window_entity(99, world);
            let mut query = world.query::<(&LayoutStrip, Has<crate::ecs::ActiveWorkspaceMarker>)>();
            let restored = query
                .iter(world)
                .find(|(strip, active)| {
                    strip.id() == TEST_WORKSPACE_ID
                        && strip.virtual_index == 0
                        && *active
                        && strip.contains(restored_window)
                })
                .map(|(strip, _)| strip);

            assert!(
                restored.is_some(),
                "late startup window should restore into saved row"
            );
            let mut messages = world.query::<&crate::ecs::FlashMessage>();
            assert!(
                messages.iter(world).next().is_none(),
                "late startup restoration should not show a workspace switch popup"
            );
        })
        .run(commands);
}

/// A window that the restored session places inside the startup grace
/// period gets its saved width, and never the new-window width on the way.
#[test]
fn a_late_restored_window_gets_its_saved_width_not_the_new_window_width() {
    assert_late_window_keeps_its_saved_width(saved_window(99), false);
}

/// The same for a window that waits for its level check before it tiles,
/// because its app shows it without a full-screen button.
#[test]
fn a_late_restored_window_that_waits_for_its_level_check_gets_its_saved_width() {
    assert_late_window_keeps_its_saved_width(saved_window(99), true);
}

/// The same for a window that the restored session matches by its title,
/// because the window id it was saved with is gone.
#[test]
fn a_late_window_restored_by_its_title_gets_its_saved_width() {
    let mut saved = saved_window(50);
    saved.title = "Window 99".to_string();
    saved.identifier = "testid".to_string();
    assert_late_window_keeps_its_saved_width(saved, false);
}

/// A window that the restored session can match only by its title, and only
/// once that title arrives, tiles first as an unmatched window. A later
/// restore pass, which the next window to open starts, then matches it. It
/// keeps the width it opened with until then, and never takes the new-window
/// width on the way to its saved width.
#[test]
fn a_late_window_matched_by_a_title_that_arrives_later_gets_its_saved_width() {
    use crate::ecs::layout::ViewportShare;

    let options = MainOptions {
        new_window_width: Some(0.5),
        ..MainOptions::default()
    };
    let saved_width = 300;
    let mut saved = saved_window(50);
    saved.title = "Window 99".to_string();
    saved.identifier = "testid".to_string();
    saved.width = Some(ViewportShare::of(saved_width, TEST_DISPLAY_WIDTH));
    let mut harness = TestHarness::new()
        .with_config((options, vec![]).into())
        .with_state(state_with_strips(vec![SavedStrip {
            view: None,
            virtual_index: 0,
            columns: vec![SavedColumn::Single(saved)],
        }]));
    harness.advance(Duration::from_millis(500));

    let opened = IRect::new(100, TEST_MENUBAR_HEIGHT, 480, 700);
    let window = harness
        .mock_state
        .spawn_window(TEST_PROCESS_ID, TEST_WORKSPACE_ID, 99, opened);
    harness
        .mock_state
        .update_window(99, |window| window.title = String::new());
    harness.mock_state.focus_window(99);
    harness.world().trigger(SpawnWindowTrigger(vec![window]));
    let mut widths = Vec::new();
    for _ in 0..25 {
        harness.advance(Duration::from_millis(20));
        widths.push(harness.mock_state.ax_frame(99).width());
    }
    assert!(
        widths.iter().all(|width| *width == opened.width()),
        "the window keeps the width it opened with until restore matches it: {widths:?}"
    );

    harness
        .mock_state
        .update_window(99, |window| window.title = "Window 99".to_string());
    let next = harness.mock_state.spawn_window(
        TEST_PROCESS_ID,
        TEST_WORKSPACE_ID,
        100,
        IRect::new(200, TEST_MENUBAR_HEIGHT, 580, 700),
    );
    harness.world().trigger(SpawnWindowTrigger(vec![next]));
    for _ in 0..125 {
        harness.advance(Duration::from_millis(20));
        widths.push(harness.mock_state.ax_frame(99).width());
    }

    assert!(
        !widths.contains(&(TEST_DISPLAY_WIDTH / 2)),
        "the restored window must never take the new-window width: {widths:?}"
    );
    assert_eq!(harness.mock_state.ax_frame(99).width(), saved_width);
}

/// Opens window 99, 380 pt wide and with no title, half a second into the
/// startup grace period, with `new_window_width = 0.5` and `rules`. The only
/// saved window is window 50 of the same app, titled "Some other window", so
/// restore never matches window 99 by its title.
fn untitled_window_in_grace_period(rules: Vec<WindowParams>) -> TestHarness {
    let options = MainOptions {
        new_window_width: Some(0.5),
        ..MainOptions::default()
    };
    let mut saved = saved_window(50);
    saved.title = "Some other window".to_string();
    let mut harness = TestHarness::new()
        .with_config((options, rules).into())
        .with_state(state_with_strips(vec![SavedStrip {
            view: None,
            virtual_index: 0,
            columns: vec![SavedColumn::Single(saved)],
        }]));
    harness.advance(Duration::from_millis(500));

    let opened = IRect::new(100, TEST_MENUBAR_HEIGHT, 480, 700);
    let window = harness
        .mock_state
        .spawn_window(TEST_PROCESS_ID, TEST_WORKSPACE_ID, 99, opened);
    harness
        .mock_state
        .update_window(99, |window| window.title = String::new());
    harness.mock_state.focus_window(99);
    harness.world().trigger(SpawnWindowTrigger(vec![window]));
    harness.advance(Duration::from_millis(500));
    harness
}

/// Lets the startup grace period end, with time to spare for the layout.
fn end_grace_period(harness: &mut TestHarness) {
    for _ in 0..100 {
        harness.advance(Duration::from_millis(20));
    }
    assert!(
        !harness
            .world()
            .contains_resource::<crate::ecs::restore::SessionRestore>()
    );
}

/// A window that opens with no title in the startup grace period, while a
/// saved window of its app has one, and that restore never matches, gets the
/// new-window width when the grace period ends.
#[test]
fn an_untitled_window_restore_never_matches_gets_the_new_width_after_the_grace_period() {
    let mut harness = untitled_window_in_grace_period(vec![]);
    assert_eq!(
        harness.mock_state.ax_frame(99).width(),
        380,
        "the window waits for a match while the grace period runs"
    );

    end_grace_period(&mut harness);
    assert_eq!(
        harness.mock_state.ax_frame(99).width(),
        TEST_DISPLAY_WIDTH / 2
    );
}

/// A width the user gives such a window while it waits stands when the grace
/// period ends.
#[test]
fn a_width_the_user_sets_while_the_window_waits_for_a_title_match_stands() {
    let mut harness = untitled_window_in_grace_period(vec![]);
    harness.run(vec![Event::Command {
        command: Command::Window(Operation::SetWidth(0.75)),
    }]);
    harness.advance(Duration::from_millis(200));
    let set = harness.mock_state.ax_frame(99).width();
    assert_ne!(set, 380, "the command resizes the window");

    end_grace_period(&mut harness);
    assert_eq!(harness.mock_state.ax_frame(99).width(), set);
}

/// A waiting window that becomes a native tab before the grace period ends
/// keeps its tab group's width, as a new native tab does.
#[test]
fn a_waiting_window_that_becomes_a_native_tab_keeps_its_group_width() {
    let mut harness = untitled_window_in_grace_period(vec![]);
    let frame = harness.mock_state.ax_frame(99);
    let tab = harness
        .mock_state
        .spawn_window(TEST_PROCESS_ID, TEST_WORKSPACE_ID, 100, frame);
    harness.mock_state.window_visible(99, false);
    harness.world().trigger(SpawnWindowTrigger(vec![tab]));
    harness.advance(Duration::from_millis(500));
    let entity = find_window_entity(99, harness.world());
    let mut strips = harness.world().query::<&LayoutStrip>();
    assert!(
        strips
            .iter(harness.world())
            .any(|strip| strip.tabbed(entity)),
        "window 99 joins a native tab group"
    );
    let widths = [99, 100].map(|id| harness.mock_state.ax_frame(id).width());

    for _ in 0..100 {
        harness.advance(Duration::from_millis(20));
        assert_eq!(
            [99, 100].map(|id| harness.mock_state.ax_frame(id).width()),
            widths,
            "the tab group keeps its width when the grace period ends"
        );
    }
    assert!(
        !harness
            .world()
            .contains_resource::<crate::ecs::restore::SessionRestore>()
    );
}

/// A window whose width rule sized it does not wait for a title match, so a
/// title that arrives later and no longer matches the rule leaves its width.
#[test]
fn a_window_a_width_rule_sized_keeps_that_width_after_the_grace_period() {
    let mut rule = WindowParams::new("^$", None);
    rule.width = Some(crate::config::InitialWindowWidth::Ratio(0.25));
    let mut harness = untitled_window_in_grace_period(vec![rule]);
    let ruled = harness.mock_state.ax_frame(99).width();
    assert_ne!(ruled, 380, "the rule sizes the window");

    harness
        .mock_state
        .update_window(99, |window| window.title = "Unsaved".to_string());
    end_grace_period(&mut harness);
    assert_eq!(harness.mock_state.ax_frame(99).width(), ruled);
}

/// Opens window 99 half a second into the startup grace period, with
/// `saved` the only window of the restored session, and checks every 20 ms
/// for 3 s that window 99 never takes the new-window width, ends at its saved
/// width, and sits in exactly one strip.
fn assert_late_window_keeps_its_saved_width(mut saved: SavedWindow, waits_for_level_check: bool) {
    use crate::ecs::layout::ViewportShare;

    let options = MainOptions {
        new_window_width: Some(0.5),
        ..MainOptions::default()
    };
    let saved_width = 300;
    saved.width = Some(ViewportShare::of(saved_width, TEST_DISPLAY_WIDTH));
    let mut harness = TestHarness::new()
        .with_config((options, vec![]).into())
        .with_state(state_with_strips(vec![SavedStrip {
            view: None,
            virtual_index: 0,
            columns: vec![SavedColumn::Single(saved)],
        }]));
    harness.advance(Duration::from_millis(500));
    assert!(
        harness
            .world()
            .contains_resource::<crate::ecs::restore::SessionRestore>()
    );

    let opened = IRect::new(100, TEST_MENUBAR_HEIGHT, 480, 700);
    let window = harness
        .mock_state
        .spawn_window(TEST_PROCESS_ID, TEST_WORKSPACE_ID, 99, opened);
    if waits_for_level_check {
        harness
            .mock_state
            .update_window(99, |window| window.traits.no_full_screen_button = true);
    }
    harness.mock_state.focus_window(99);
    harness.world().trigger(SpawnWindowTrigger(vec![window]));
    for _ in 0..150 {
        harness.advance(Duration::from_millis(20));
        let width = harness.mock_state.ax_frame(99).width();
        assert_ne!(
            width,
            TEST_DISPLAY_WIDTH / 2,
            "the restored window must never take the new-window width"
        );
    }
    assert_eq!(harness.mock_state.ax_frame(99).width(), saved_width);

    let entity = find_window_entity(99, harness.world());
    let mut strips = harness.world().query::<&LayoutStrip>();
    let holding = strips
        .iter(harness.world())
        .filter(|strip| strip.contains(entity))
        .count();
    assert_eq!(holding, 1, "the restored window sits in exactly one strip");
}

#[test]
fn test_late_startup_window_with_floating_rule_is_not_restored() {
    let mut params = WindowParams::new("^Window 99$", Some("test".to_string()));
    params.floating = Some(true);
    let config: Config = (MainOptions::default(), vec![params]).into();
    let mut harness = TestHarness::new().with_config(config);
    harness
        .app
        .world_mut()
        .insert_resource(state_with_strips(vec![SavedStrip {
            view: None,
            virtual_index: 1,
            columns: vec![SavedColumn::Single(saved_window(99))],
        }]));

    let commands = vec![
        Event::MenuOpened { window_id: 100 },
        Event::Command {
            command: Command::PrintState,
        },
        Event::Command {
            command: Command::PrintState,
        },
    ];

    harness
        .on_iteration(1, move |world, state| {
            assert!(world.contains_resource::<crate::ecs::restore::SessionRestore>());

            let origin = Origin::new(0, 0);
            let size = Size::new(TEST_WINDOW_WIDTH, TEST_WINDOW_HEIGHT);
            let window = state.spawn_window(
                TEST_PROCESS_ID,
                TEST_WORKSPACE_ID,
                99,
                IRect::from_corners(origin, origin + size),
            );
            world.trigger(SpawnWindowTrigger(vec![window]));
        })
        .on_iteration(2, |world, _state| {
            let window = find_window_entity(99, world);
            let mut query = world.query::<&LayoutStrip>();
            assert!(
                !query.iter(world).any(|strip| strip.contains(window)),
                "a late window matching a floating rule must not be restored into a strip"
            );
            assert!(
                !query
                    .iter(world)
                    .any(|strip| strip.id() == TEST_WORKSPACE_ID && strip.virtual_index == 1),
                "restore must not create a saved row that only held a floating window"
            );
            assert!(
                matches!(
                    world.entity(window).get::<Unmanaged>(),
                    Some(Unmanaged::Floating)
                ),
                "a late window matching a floating rule must float even when saved as tiled"
            );
        })
        .run(commands);
}

/// A saved session can hold a second strip for a Space, a virtual workspace
/// row from an older engine. Its windows join the Space's one strip after the
/// windows of the first, and none is parked off screen (Miri #364).
#[test]
fn test_startup_restore_merges_a_second_saved_row_into_the_first() {
    let mut harness = TestHarness::new().with_windows(3);
    harness.world().insert_resource(PaneruState {
        version: 2,
        timestamp: 123_456_789,
        active_display_id: Some(TEST_DISPLAY_ID),
        displays: vec![saved_display(TEST_DISPLAY_ID, true)],
        workspaces: vec![SavedWorkspace {
            workspace_id: TEST_WORKSPACE_ID,
            display_id: Some(TEST_DISPLAY_ID),
            active_virtual_index: Some(1),
            strips: vec![
                SavedStrip {
                    view: None,
                    virtual_index: 0,
                    columns: vec![SavedColumn::Single(saved_window(2))],
                },
                SavedStrip {
                    view: None,
                    virtual_index: 1,
                    columns: vec![
                        SavedColumn::Single(saved_window(1)),
                        SavedColumn::Single(saved_window(0)),
                    ],
                },
            ],
        }],
    });
    harness.advance(Duration::from_secs(1));

    let world = harness.world();
    let order = [2, 1, 0].map(|id| find_window_entity(id, world));
    let mut query = world.query::<(
        &LayoutStrip,
        Has<crate::ecs::ActiveWorkspaceMarker>,
        Option<&PreviousStripPosition>,
    )>();
    let strips = query
        .iter(world)
        .filter(|(strip, _, _)| strip.id() == TEST_WORKSPACE_ID)
        .map(|(strip, active, previous)| {
            (
                strip.virtual_index,
                strip.all_windows(),
                active,
                previous.is_some(),
            )
        })
        .collect::<Vec<_>>();
    assert_eq!(strips, vec![(0, order.to_vec(), true, false)]);

    let display = IRect::new(0, 0, TEST_DISPLAY_WIDTH, TEST_DISPLAY_HEIGHT);
    let parked = IVec2::new(
        TEST_DISPLAY_WIDTH - crate::ecs::layout::PARKED_STRIP_SLIVER,
        TEST_DISPLAY_HEIGHT - crate::ecs::layout::PARKED_STRIP_SLIVER,
    );
    for id in [2, 1, 0] {
        let frame = harness.mock_state.ax_frame(id);
        assert_ne!(frame.min, parked, "window {id} must not be parked");
        assert!(
            display.contains(frame.min),
            "window {id} must start on the display, not off screen: {frame:?}"
        );
    }
}

/// Restore consumes the windows of the strip the Space starts with, which
/// empties it. The saved row then fills that strip instead of standing beside
/// it.
#[test]
fn test_startup_restore_refills_the_emptied_baseline_row() {
    let mut harness = TestHarness::new().with_windows(2);
    harness.world().insert_resource(PaneruState {
        version: 2,
        timestamp: 123_456_789,
        active_display_id: Some(TEST_DISPLAY_ID),
        displays: vec![saved_display(TEST_DISPLAY_ID, true)],
        workspaces: vec![SavedWorkspace {
            workspace_id: TEST_WORKSPACE_ID,
            display_id: Some(TEST_DISPLAY_ID),
            active_virtual_index: Some(1),
            strips: vec![SavedStrip {
                view: None,
                virtual_index: 1,
                columns: vec![
                    SavedColumn::Single(saved_window(0)),
                    SavedColumn::Single(saved_window(1)),
                ],
            }],
        }],
    });

    for _ in 0..5 {
        harness.app.update();
    }

    let world = harness.world();
    let mut query = world.query::<(&LayoutStrip, Has<crate::ecs::ActiveWorkspaceMarker>)>();
    let mut rows = query
        .iter(world)
        .filter(|(strip, _)| strip.id() == TEST_WORKSPACE_ID)
        .map(|(strip, active)| (strip.virtual_index, strip.all_windows().len(), active))
        .collect::<Vec<_>>();
    rows.sort_unstable();

    assert_eq!(
        rows,
        vec![(0, 2, true)],
        "the saved row should fill the Space's one strip"
    );
}

/// Restoring a saved stack rebuilds it without changing who is in it, so the
/// windows keep the heights they have instead of splitting evenly.
#[test]
fn test_startup_restore_keeps_stack_heights() {
    use crate::ecs::state::SavedStackItem;
    use crate::manager::Window;

    let state = state_with_strips(vec![SavedStrip {
        view: None,
        virtual_index: 0,
        columns: vec![SavedColumn::Stack(vec![
            SavedStackItem::Single(saved_window(0)),
            SavedStackItem::Single(saved_window(1)),
        ])],
    }]);
    let top = TEST_MENUBAR_HEIGHT;
    let mut harness = TestHarness::new()
        .with_window(0, move |window| {
            window.frame = IRect::new(0, top, TEST_WINDOW_WIDTH, top + 450);
        })
        .with_window(1, move |window| {
            window.frame = IRect::new(0, top + 450, TEST_WINDOW_WIDTH, TEST_DISPLAY_HEIGHT);
        })
        .with_state(state);
    harness.advance(Duration::from_secs(2));

    let world = harness.world();
    let heights = [0, 1].map(|id| {
        world
            .query::<&Window>()
            .iter(world)
            .find(|window| window.id() == id)
            .expect("window exists")
            .frame()
            .height()
    });
    assert_eq!(heights, [450, TEST_DISPLAY_HEIGHT - top - 450]);
}

/// Exit cleanup returns each window to its frame from before the engine
/// started, so the next engine finds the windows at those widths. The session
/// saved at exit gives each column its width back.
#[test]
fn a_restart_keeps_column_widths() {
    use bevy::app::AppExit;
    use bevy::ecs::system::RunSystemOnce;

    let os_width = |harness: &TestHarness, id| {
        let mut width = 0;
        harness
            .mock_state
            .update_window(id, |window| width = window.frame.width());
        width
    };

    let mut harness = TestHarness::new().with_windows(2);
    harness.run(vec![Event::MenuOpened { window_id: 0 }]);
    for _ in 0..2 {
        harness.run(vec![Event::Command {
            command: Command::Window(Operation::SetWidth(0.25)),
        }]);
        harness.advance(Duration::from_secs(2));
        harness.run(vec![Event::Command {
            command: Command::Window(Operation::Focus(crate::commands::Direction::East)),
        }]);
        harness.advance(Duration::from_secs(1));
    }
    let widths = [0, 1].map(|id| os_width(&harness, id));

    let path =
        std::env::temp_dir().join(format!("paneru-column-widths-{}.json", std::process::id()));
    harness
        .world()
        .insert_resource(crate::ecs::state::StateFile(path.clone()));
    harness.world().write_message(AppExit::Success);
    harness
        .world()
        .run_system_once(crate::ecs::state::cleanup_on_exit)
        .expect("running the exit save");
    let state = PaneruState::load_from_file(&path).expect("a saved session");
    _ = std::fs::remove_file(&path);

    let top = TEST_MENUBAR_HEIGHT;
    let full_width = IRect::new(0, top, TEST_DISPLAY_WIDTH, TEST_DISPLAY_HEIGHT);
    assert!(
        widths.iter().all(|width| *width < full_width.width()),
        "the windows were narrowed before the restart: {widths:?}"
    );
    let mut restarted = TestHarness::new()
        .with_window(0, move |window| window.frame = full_width)
        .with_window(1, move |window| window.frame = full_width)
        .with_state(state);
    restarted.advance(Duration::from_secs(2));

    assert_eq!([0, 1].map(|id| os_width(&restarted, id)), widths);
}

const PADDING: u16 = 4;
const PAD: i32 = PADDING as i32;

fn padded_config() -> Config {
    let options = MainOptions {
        padding_top: Some(PADDING),
        padding_right: Some(PADDING),
        padding_bottom: Some(PADDING),
        padding_left: Some(PADDING),
        ..MainOptions::default()
    };
    (options, vec![]).into()
}

/// A saved window that currently lives on another Space must stay there:
/// restore must not pull it into the strip of the Space it was saved under.
#[test]
fn test_startup_restore_keeps_window_on_its_current_space() {
    let mut display = saved_display(TEST_DISPLAY_ID, true);
    display.workspace_ids = vec![TEST_WORKSPACE_ID, 200];

    let mut harness = TestHarness::new()
        .with_display(
            TEST_DISPLAY_ID,
            bevy::math::IRect::new(0, 0, TEST_DISPLAY_WIDTH, TEST_DISPLAY_HEIGHT),
            vec![TEST_WORKSPACE_ID, 200],
        )
        .with_workspace_window(0, TEST_WORKSPACE_ID, |_| {})
        .with_workspace_window(1, TEST_WORKSPACE_ID, |_| {})
        .with_workspace_window(2, 200, |_| {});
    harness.world().insert_resource(PaneruState {
        version: 2,
        timestamp: 123_456_789,
        active_display_id: Some(TEST_DISPLAY_ID),
        displays: vec![display],
        workspaces: vec![SavedWorkspace {
            workspace_id: TEST_WORKSPACE_ID,
            display_id: Some(TEST_DISPLAY_ID),
            active_virtual_index: Some(1),
            strips: vec![SavedStrip {
                virtual_index: 1,
                view: None,
                columns: vec![
                    SavedColumn::Single(saved_window(0)),
                    SavedColumn::Single(saved_window(2)),
                    SavedColumn::Single(saved_window(1)),
                ],
            }],
        }],
    });

    for _ in 0..5 {
        harness.app.update();
    }

    let world = harness.world();
    let win0 = find_window_entity(0, world);
    let win1 = find_window_entity(1, world);
    let win2 = find_window_entity(2, world);
    let mut query = world.query::<&LayoutStrip>();
    let strips = query.iter(world).collect::<Vec<_>>();

    let strip_of_win2 = strips
        .iter()
        .find(|strip| strip.contains(win2))
        .expect("window 2 must still be in a strip");
    assert_eq!(strip_of_win2.id(), 200, "window 2 must stay on its Space");

    let row0 = strips
        .iter()
        .find(|strip| strip.id() == 200 && strip.virtual_index == 0)
        .expect("row 0 of the window's Space must still exist");
    assert!(row0.contains(win2));

    let restored = strips
        .iter()
        .find(|strip| strip.id() == TEST_WORKSPACE_ID && strip.virtual_index == 0)
        .expect("saved row 1 must be restored");
    assert_eq!(restored.all_windows(), vec![win0, win1]);
}

fn saved_display(display_id: u32, active: bool) -> SavedDisplay {
    SavedDisplay {
        display_id,
        bounds: SavedRect {
            min_x: 0,
            min_y: TEST_MENUBAR_HEIGHT,
            max_x: TEST_DISPLAY_WIDTH,
            max_y: TEST_DISPLAY_HEIGHT,
        },
        active,
        workspace_ids: vec![TEST_WORKSPACE_ID],
        display_uuid: None,
    }
}

fn state_with_strips(strips: Vec<SavedStrip>) -> PaneruState {
    PaneruState {
        version: 2,
        timestamp: 123_456_789,
        active_display_id: Some(TEST_DISPLAY_ID),
        displays: vec![saved_display(TEST_DISPLAY_ID, true)],
        workspaces: vec![SavedWorkspace {
            workspace_id: TEST_WORKSPACE_ID,
            display_id: Some(TEST_DISPLAY_ID),
            active_virtual_index: Some(0),
            strips,
        }],
    }
}

fn restored_strip_display_parent(
    world: &mut World,
    workspace_id: WorkspaceId,
    virtual_index: u32,
    window: Entity,
) -> Entity {
    let mut query = world.query::<(Entity, &LayoutStrip)>();
    let restored_entity = query
        .iter(world)
        .find(|(_, strip)| {
            strip.id() == workspace_id
                && strip.virtual_index == virtual_index
                && strip.contains(window)
        })
        .map(|(entity, _)| entity)
        .expect("restored strip should exist");
    world
        .entity(restored_entity)
        .get::<ChildOf>()
        .expect("restored strip should have a display parent")
        .parent()
}

fn saved_window(window_id: i32) -> SavedWindow {
    SavedWindow {
        window_id,
        pid: TEST_PROCESS_ID,
        psn: ProcessSerialNumber { high: 1, low: 2 },
        bundle_id: "test".to_string(),
        title: String::new(),
        identifier: String::new(),
        role: "AXWindow".to_string(),
        subrole: "AXStandardWindow".to_string(),
        maximized: None,
        width: None,
    }
}

/// A harness whose floating rule matches window 1, with both windows saved as
/// tiled, as an engine restart finds them.
fn restarted_with_floating_rule(overrides: TileOverrides) -> TestHarness {
    restarted_with_window_one(Some(true), false, overrides)
}

/// A harness whose window 1 cannot be resized, with both windows saved as
/// tiled. `rule` is what a rule for window 1 says about floating, if any.
fn restarted_with_fixed_size_window(rule: Option<bool>, overrides: TileOverrides) -> TestHarness {
    restarted_with_window_one(rule, true, overrides)
}

fn restarted_with_window_one(
    floating: Option<bool>,
    fixed_size: bool,
    overrides: TileOverrides,
) -> TestHarness {
    restarted_with(floating, fixed_size, false, overrides)
}

fn restarted_with(
    floating: Option<bool>,
    fixed_size: bool,
    minimized: bool,
    overrides: TileOverrides,
) -> TestHarness {
    let mut params = WindowParams::new("^Window 1$", Some("test".to_string()));
    params.floating = floating;
    let config: Config = (MainOptions::default(), vec![params]).into();
    let mut harness = TestHarness::new()
        .with_config(config)
        .with_windows(1)
        .with_window(1, |window| {
            window.traits.fixed_size = fixed_size;
            window.minimized = minimized;
        });
    let world = harness.app.world_mut();
    world.insert_resource(overrides);
    world.insert_resource(state_with_strips(vec![SavedStrip {
        view: None,
        virtual_index: 0,
        columns: vec![
            SavedColumn::Single(saved_window(0)),
            SavedColumn::Single(saved_window(1)),
        ],
    }]));
    for _ in 0..5 {
        harness.app.update();
    }
    harness
}

fn floats(harness: &mut TestHarness, id: crate::platform::WinID) -> bool {
    let world = harness.world();
    let entity = find_window_entity(id, world);
    matches!(
        world.entity(entity).get::<Unmanaged>(),
        Some(Unmanaged::Floating)
    )
}

/// Focuses window `id` and toggles it between floating and tiled.
fn toggle(harness: &mut TestHarness, id: crate::platform::WinID) {
    harness.mock_state.focus_window(id);
    harness.advance(Duration::from_millis(500));
    harness.run(vec![Event::Command {
        command: Command::Window(Operation::Manage),
    }]);
    harness.advance(Duration::from_millis(500));
}

/// Toggles window 1 between floating and tiled, then returns the overrides an
/// engine restart would load.
fn toggle_window_one(harness: &mut TestHarness, times: usize) -> TileOverrides {
    for _ in 0..times {
        toggle(harness, 1);
    }
    harness
        .world()
        .remove_resource::<TileOverrides>()
        .expect("overrides")
}

/// Tiling a window against its floating rule lasts across an engine restart
/// while the window stays open.
#[test]
fn a_window_tiled_against_its_floating_rule_stays_tiled_after_a_restart() {
    let mut harness = restarted_with_floating_rule(TileOverrides::default());
    assert!(floats(&mut harness, 1));
    let overrides = toggle_window_one(&mut harness, 1);
    assert!(!floats(&mut harness, 1), "the toggle tiles the window");

    let mut restarted = restarted_with_floating_rule(overrides);
    assert!(!floats(&mut restarted, 1));
    let world = restarted.world();
    let entity = find_window_entity(1, world);
    let mut strips = world.query::<&LayoutStrip>();
    assert!(strips.iter(world).any(|strip| strip.contains(entity)));
}

/// Floating the window again ends the override, so the rule applies at the
/// next restart.
#[test]
fn floating_a_window_again_ends_its_override() {
    let mut harness = restarted_with_floating_rule(TileOverrides::default());
    let overrides = toggle_window_one(&mut harness, 2);
    assert!(floats(&mut harness, 1), "the second toggle floats it again");

    let mut restarted = restarted_with_floating_rule(overrides);
    assert!(floats(&mut restarted, 1));
}

/// Closing the window ends the override, so a window that later gets the
/// same number does not inherit it.
#[test]
fn closing_a_window_ends_its_override() {
    let mut harness = restarted_with_floating_rule(TileOverrides::default());
    toggle(&mut harness, 1);
    assert!(!floats(&mut harness, 1));
    harness.mock_state.os_close_window(1);
    harness.advance(Duration::from_secs(1));
    let overrides = harness
        .world()
        .remove_resource::<TileOverrides>()
        .expect("overrides");

    let mut restarted = restarted_with_floating_rule(overrides);
    assert!(floats(&mut restarted, 1));
}

/// A window that cannot be resized floats, even where a saved session placed
/// it in the strip.
#[test]
fn a_fixed_size_window_floats() {
    let mut harness = restarted_with_fixed_size_window(None, TileOverrides::default());
    assert!(floats(&mut harness, 1));
    assert!(!floats(&mut harness, 0));
}

/// A rule that says a window does not float wins over its fixed size.
#[test]
fn a_rule_can_tile_a_fixed_size_window() {
    let mut harness = restarted_with_fixed_size_window(Some(false), TileOverrides::default());
    assert!(!floats(&mut harness, 1));
}

/// Tiling a fixed-size window with the toggle lasts across an engine restart
/// while the window stays open.
#[test]
fn a_fixed_size_window_tiled_by_the_user_stays_tiled_after_a_restart() {
    let mut harness = restarted_with_fixed_size_window(None, TileOverrides::default());
    let overrides = toggle_window_one(&mut harness, 1);
    assert!(!floats(&mut harness, 1), "the toggle tiles the window");

    let mut restarted = restarted_with_fixed_size_window(None, overrides);
    assert!(!floats(&mut restarted, 1));
}

/// Minimizing and restoring a floating window keeps it floating.
#[test]
fn a_fixed_size_window_floats_after_it_is_minimized_and_restored() {
    let mut harness = restarted_with_fixed_size_window(None, TileOverrides::default());
    assert!(floats(&mut harness, 1));
    harness.mock_state.os_minimize_window(1, true);
    harness.advance(Duration::from_millis(500));
    let world = harness.world();
    let entity = find_window_entity(1, world);
    assert!(matches!(
        world.entity(entity).get::<Unmanaged>(),
        Some(Unmanaged::Minimized)
    ));
    harness.mock_state.os_minimize_window(1, false);
    harness.advance(Duration::from_millis(500));

    assert!(floats(&mut harness, 1));
    let world = harness.world();
    let entity = find_window_entity(1, world);
    let mut strips = world.query::<&LayoutStrip>();
    assert!(!strips.iter(world).any(|strip| strip.contains(entity)));
}

/// A floating window that was minimized when the engine started counts as
/// minimized, and floats once it is restored.
#[test]
fn a_fixed_size_window_minimized_at_start_floats_when_restored() {
    let mut harness = restarted_with(None, true, true, TileOverrides::default());
    let world = harness.world();
    let entity = find_window_entity(1, world);
    assert!(matches!(
        world.entity(entity).get::<Unmanaged>(),
        Some(Unmanaged::Minimized)
    ));
    harness.mock_state.os_minimize_window(1, false);
    harness.advance(Duration::from_millis(500));

    assert!(floats(&mut harness, 1));
    let world = harness.world();
    let mut strips = world.query::<&LayoutStrip>();
    assert!(!strips.iter(world).any(|strip| strip.contains(entity)));
}

/// Quitting the app ends the override of its windows, as closing them does.
#[test]
fn quitting_the_app_ends_its_overrides() {
    let mut harness = restarted_with_floating_rule(TileOverrides::default());
    toggle(&mut harness, 1);
    assert!(!floats(&mut harness, 1));
    harness.run(vec![Event::ApplicationTerminated {
        psn: ProcessSerialNumber {
            high: 0,
            low: TEST_PROCESS_ID.cast_unsigned(),
        },
    }]);
    let overrides = harness
        .world()
        .remove_resource::<TileOverrides>()
        .expect("overrides");
    assert!(overrides.is_empty());
}

/// A window that opened floating gets the padding of a tiled window once the
/// user tiles it.
#[test]
fn a_window_tiled_from_floating_gets_its_padding() {
    let mut floating = WindowParams::new("^Window 1$", Some("test".to_string()));
    floating.floating = Some(true);
    let mut padded = WindowParams::new(".*", None);
    padded.horizontal_padding = Some(4);
    padded.vertical_padding = Some(4);
    let config: Config = (MainOptions::default(), vec![floating, padded]).into();
    let mut harness = TestHarness::new().with_config(config).with_windows(2);
    harness.advance(Duration::from_millis(500));
    assert!(floats(&mut harness, 1));

    toggle(&mut harness, 1);
    assert!(!floats(&mut harness, 1));
    let mut set = (None, None);
    harness
        .mock_state
        .update_window(1, |window| set = window.padding_set);
    assert_eq!(set, (Some(4), Some(4)));
}

/// Floating a window with the toggle lasts across an engine restart while the
/// window stays open, even if the saved session still places it in a strip.
#[test]
fn a_window_floated_by_the_user_stays_floating_after_a_restart() {
    let mut harness = restarted_with_window_one(None, false, TileOverrides::default());
    assert!(!floats(&mut harness, 1));
    let overrides = toggle_window_one(&mut harness, 1);
    assert!(floats(&mut harness, 1), "the toggle floats the window");

    let mut restarted = restarted_with_window_one(None, false, overrides);
    assert!(
        floats(&mut restarted, 1),
        "manually floated window must stay floating across an engine restart"
    );
    assert!(!floats(&mut restarted, 0));
    let world = restarted.world();
    let entity = find_window_entity(1, world);
    let mut strips = world.query::<&LayoutStrip>();
    assert!(
        !strips.iter(world).any(|strip| strip.contains(entity)),
        "manually floated window must not be restored into a strip"
    );
    let state = {
        let mut system_state: bevy::ecs::system::SystemState<crate::ecs::state::QueryStateParams> =
            bevy::ecs::system::SystemState::new(restarted.world());
        system_state
            .get(restarted.world())
            .expect("QueryStateParams available")
            .extract()
    };
    let win1 = state
        .virtual_workspaces
        .iter()
        .flat_map(|vw| &vw.windows)
        .find(|w| w.window_id == 1)
        .expect("window 1 present in query state");
    assert!(win1.floating);
    assert_eq!(win1.manual_override, Some(true));
}

/// Floating a window via `FloatId` (as Find a Window does) also lasts across
/// an engine restart.
#[test]
fn a_window_floated_by_id_stays_floating_after_a_restart() {
    let mut harness = restarted_with_window_one(None, false, TileOverrides::default());
    assert!(!floats(&mut harness, 1));
    harness.run(vec![Event::Command {
        command: Command::Window(Operation::FloatId(1)),
    }]);
    harness.advance(Duration::from_millis(500));
    assert!(floats(&mut harness, 1));
    let overrides = harness
        .world()
        .remove_resource::<TileOverrides>()
        .expect("overrides");

    let mut restarted = restarted_with_window_one(None, false, overrides);
    assert!(floats(&mut restarted, 1));
    let world = restarted.world();
    let entity = find_window_entity(1, world);
    let mut strips = world.query::<&LayoutStrip>();
    assert!(!strips.iter(world).any(|strip| strip.contains(entity)));
}

/// Tiling a manually floated window again ends its float override, so it
/// comes back tiled on the next restart.
#[test]
fn tiling_a_manually_floated_window_ends_its_float_override() {
    let mut harness = restarted_with_window_one(None, false, TileOverrides::default());
    let overrides = toggle_window_one(&mut harness, 1);
    assert!(floats(&mut harness, 1));

    let mut restarted = restarted_with_window_one(None, false, overrides);
    assert!(floats(&mut restarted, 1));
    let overrides = toggle_window_one(&mut restarted, 1);
    assert!(!floats(&mut restarted, 1), "second toggle tiles it again");

    let mut restarted_again = restarted_with_window_one(None, false, overrides);
    assert!(!floats(&mut restarted_again, 1));
}

/// Closing a manually floated window or quitting its app ends the float
/// override so a later window with the same id does not inherit it.
#[test]
fn closing_or_quitting_ends_a_float_override() {
    let mut harness = restarted_with_window_one(None, false, TileOverrides::default());
    toggle(&mut harness, 1);
    assert!(floats(&mut harness, 1));
    assert!(
        !harness.world().resource::<TileOverrides>().is_empty(),
        "manual float must record an override before close"
    );
    harness.mock_state.os_close_window(1);
    harness.advance(Duration::from_secs(1));
    let overrides = harness
        .world()
        .remove_resource::<TileOverrides>()
        .expect("overrides");
    assert!(overrides.is_empty());

    let mut restarted = restarted_with_window_one(None, false, overrides);
    assert!(!floats(&mut restarted, 1));

    toggle(&mut restarted, 1);
    assert!(floats(&mut restarted, 1));
    assert!(
        !restarted.world().resource::<TileOverrides>().is_empty(),
        "manual float must record an override before app quit"
    );
    restarted.run(vec![Event::ApplicationTerminated {
        psn: ProcessSerialNumber {
            high: 0,
            low: TEST_PROCESS_ID.cast_unsigned(),
        },
    }]);
    let overrides = restarted
        .world()
        .remove_resource::<TileOverrides>()
        .expect("overrides");
    assert!(overrides.is_empty());
}

/// A manually floated window that is minimized when the engine restarts stays
/// minimized until deminimized, and then returns to floating rather than tiling.
#[test]
fn a_manually_floated_window_minimized_at_restart_floats_when_restored() {
    let mut harness = restarted_with_window_one(None, false, TileOverrides::default());
    let overrides = toggle_window_one(&mut harness, 1);
    assert!(floats(&mut harness, 1));

    let mut restarted = restarted_with(None, false, true, overrides);
    let world = restarted.world();
    let entity = find_window_entity(1, world);
    assert!(matches!(
        world.entity(entity).get::<Unmanaged>(),
        Some(Unmanaged::Minimized)
    ));
    restarted.mock_state.os_minimize_window(1, false);
    restarted.advance(Duration::from_millis(500));

    assert!(floats(&mut restarted, 1));
    let world = restarted.world();
    let entity = find_window_entity(1, world);
    let mut strips = world.query::<&LayoutStrip>();
    assert!(!strips.iter(world).any(|strip| strip.contains(entity)));
}

/// A manually floated window receives no tiling padding across an engine
/// restart, and still resists a live config reload with `floating = false`.
#[test]
fn a_manually_floated_window_keeps_no_padding_and_survives_config_reload_after_restart() {
    let mut harness = restarted_with_window_one(None, false, TileOverrides::default());
    let overrides = toggle_window_one(&mut harness, 1);
    assert!(floats(&mut harness, 1));

    let mut padded = WindowParams::new(".*", None);
    padded.horizontal_padding = Some(4);
    padded.vertical_padding = Some(4);
    let config: Config = (MainOptions::default(), vec![padded]).into();
    let mut restarted = TestHarness::new().with_config(config).with_windows(2);
    restarted.app.world_mut().insert_resource(overrides);
    for _ in 0..5 {
        restarted.app.update();
    }
    assert!(floats(&mut restarted, 1));
    let mut set = (None, None);
    restarted
        .mock_state
        .update_window(1, |window| set = window.padding_set);
    assert_eq!(
        set,
        (None, None),
        "floating window must not get tiling padding"
    );

    let path = std::env::temp_dir().join(format!(
        "paneru-float-override-reload-{}.toml",
        std::process::id()
    ));
    std::fs::write(
        &path,
        r#"
[windows.keep_tiled]
title = "^Window 1$"
bundle_id = "test"
floating = false
"#,
    )
    .expect("writing temp config");
    let reload_result = restarted
        .app
        .world_mut()
        .resource_mut::<Config>()
        .reload_config(&path);
    let _ = std::fs::remove_file(&path);
    reload_result.expect("reloading temp config");
    restarted.advance(Duration::from_millis(200));
    assert!(
        floats(&mut restarted, 1),
        "persisted manual float override must survive config reload after restart"
    );
}

/// Gives the harness a session file holding `saved`, runs `exit`, then the
/// exit save, and returns what the file holds afterwards.
fn session_after_exit(
    harness: &mut TestHarness,
    name: &str,
    saved: &str,
    exit: impl FnOnce(&mut World),
) -> String {
    use bevy::ecs::system::RunSystemOnce;

    let path = std::env::temp_dir().join(format!("paneru-exit-{name}-{}.json", std::process::id()));
    std::fs::write(&path, saved).expect("writing the saved session");
    harness
        .world()
        .insert_resource(crate::ecs::state::StateFile(path.clone()));
    exit(harness.world());
    harness
        .world()
        .run_system_once(crate::ecs::state::cleanup_on_exit)
        .expect("running the exit save");
    let after = std::fs::read_to_string(&path).expect("reading the session");
    _ = std::fs::remove_file(&path);
    after
}

/// An exit while startup gathers processes leaves an empty or partial
/// layout. Saving it would replace the session that the next start restores.
#[test]
fn an_exit_during_startup_keeps_the_saved_session() {
    use bevy::ecs::system::RunSystemOnce;

    let mut harness = TestHarness::new().with_windows(1);
    let after = session_after_exit(&mut harness, "startup", "previous session", |world| {
        let (sender, receiver) = std::sync::mpsc::channel();
        sender.send(Event::Exit).expect("send exit");
        world.insert_non_send(receiver);
        world
            .run_system_once(crate::ecs::systems::gather_initial_processes)
            .expect("gathering the initial processes");
    });

    assert_eq!(after, "previous session");
}

/// Startup can still be discovering windows after it has gathered every
/// process. An exit then must not save the half-built layout either.
#[test]
fn an_exit_before_startup_finishes_keeps_the_saved_session() {
    let mut harness = TestHarness::new().with_windows(1);
    let after = session_after_exit(&mut harness, "discovering", "previous session", |world| {
        world.write_message(AppExit::Success);
    });

    assert_eq!(after, "previous session");
}

#[test]
fn an_exit_after_startup_saves_the_session() {
    let mut harness = TestHarness::new().with_windows(1);
    harness.run(vec![Event::MenuOpened { window_id: 0 }]);

    let after = session_after_exit(&mut harness, "running", "previous session", |world| {
        world.write_message(AppExit::Success);
    });

    assert_ne!(after, "previous session");
}

/// macOS switches Spaces with Control-Arrow on the display under the pointer,
/// which need not be the display with focus. A restored Space that appears there
/// must show its windows on that display, not leave them parked in its corner,
/// where Mission Control lists them but the desktop does not show them (#85).
#[test]
fn test_space_switch_on_display_without_focus_shows_restored_strip() {
    let hidden_space = EXT_WORKSPACE_ID + 1;
    let ext_bounds = IRect::new(
        TEST_DISPLAY_WIDTH,
        0,
        TEST_DISPLAY_WIDTH + EXT_DISPLAY_WIDTH,
        EXT_DISPLAY_HEIGHT,
    );
    let mut harness = TestHarness::new();
    harness.mock_state.add_display(
        EXT_DISPLAY_ID,
        ext_bounds,
        vec![EXT_WORKSPACE_ID, hidden_space],
    );
    let frame = IRect::from_corners(
        ext_bounds.min,
        ext_bounds.min + Size::new(TEST_WINDOW_WIDTH, TEST_WINDOW_HEIGHT),
    );
    harness
        .mock_state
        .spawn_window(TEST_PROCESS_ID, EXT_WORKSPACE_ID, 100, frame);
    harness
        .mock_state
        .spawn_window(TEST_PROCESS_ID, hidden_space, 200, frame);
    let saved_workspace = |workspace_id, window_id| SavedWorkspace {
        workspace_id,
        display_id: Some(EXT_DISPLAY_ID),
        active_virtual_index: Some(0),
        strips: vec![SavedStrip {
            view: None,
            virtual_index: 0,
            columns: vec![SavedColumn::Single(saved_window(window_id))],
        }],
    };
    harness.world().insert_resource(PaneruState {
        version: 2,
        timestamp: 123_456_789,
        active_display_id: Some(TEST_DISPLAY_ID),
        displays: vec![
            saved_display(TEST_DISPLAY_ID, true),
            saved_display(EXT_DISPLAY_ID, false),
        ],
        workspaces: vec![
            saved_workspace(EXT_WORKSPACE_ID, 100),
            saved_workspace(hidden_space, 200),
        ],
    });
    harness.run(vec![Event::MenuOpened { window_id: 0 }]);
    harness.advance(Duration::from_secs(1));
    assert_eq!(harness.mock_state.active_display(), TEST_DISPLAY_ID);

    harness
        .mock_state
        .activate_workspace(EXT_DISPLAY_ID, hidden_space, false);
    harness.world().write_message::<Event>(Event::SpaceChanged);
    harness.advance(Duration::from_secs(1));

    let frame = harness.mock_state.ax_frame(200);
    assert_eq!(
        frame.intersect(ext_bounds),
        frame,
        "the window of the Space now shown on its display must lie inside that display"
    );
}

/// macOS can give a Space a new ID while every window stays where it is. A
/// restored strip must follow its windows to the Space macOS now reports, not
/// rebuild the Space that no longer exists, where its windows are parked out of
/// sight (#85).
#[test]
fn test_startup_restore_follows_windows_to_their_renumbered_space() {
    let gone_space = EXT_WORKSPACE_ID + 997;
    let ext_bounds = IRect::new(
        TEST_DISPLAY_WIDTH,
        0,
        TEST_DISPLAY_WIDTH + EXT_DISPLAY_WIDTH,
        EXT_DISPLAY_HEIGHT,
    );
    let mut harness = TestHarness::new();
    harness
        .mock_state
        .add_display(EXT_DISPLAY_ID, ext_bounds, vec![EXT_WORKSPACE_ID]);
    let frame = IRect::from_corners(
        ext_bounds.min,
        ext_bounds.min + Size::new(TEST_WINDOW_WIDTH, TEST_WINDOW_HEIGHT),
    );
    for id in [300, 301] {
        harness
            .mock_state
            .spawn_window(TEST_PROCESS_ID, EXT_WORKSPACE_ID, id, frame);
    }
    let mut ext_display = saved_display(EXT_DISPLAY_ID, false);
    ext_display.workspace_ids = vec![gone_space];
    harness.world().insert_resource(PaneruState {
        version: 2,
        timestamp: 123_456_789,
        active_display_id: Some(TEST_DISPLAY_ID),
        displays: vec![saved_display(TEST_DISPLAY_ID, true), ext_display],
        workspaces: vec![SavedWorkspace {
            workspace_id: gone_space,
            display_id: Some(EXT_DISPLAY_ID),
            active_virtual_index: Some(0),
            strips: vec![SavedStrip {
                view: None,
                virtual_index: 0,
                columns: vec![
                    SavedColumn::Single(saved_window(301)),
                    SavedColumn::Single(saved_window(300)),
                ],
            }],
        }],
    });
    harness.run(vec![Event::MenuOpened { window_id: 0 }]);
    harness.advance(Duration::from_secs(1));
    assert_eq!(harness.mock_state.active_display(), TEST_DISPLAY_ID);

    let world = harness.world();
    let order = vec![
        find_window_entity(301, world),
        find_window_entity(300, world),
    ];
    let restored: Vec<(WorkspaceId, Vec<Entity>)> = world
        .query::<&LayoutStrip>()
        .iter(world)
        .filter(|strip| strip.all_windows().contains(&order[1]))
        .map(|strip| (strip.id(), strip.all_windows()))
        .collect();
    assert_eq!(
        restored,
        vec![(EXT_WORKSPACE_ID, order)],
        "the saved order must be rebuilt on the Space that holds the windows"
    );
    let shown = harness.mock_state.ax_frame(301);
    assert_eq!(
        shown.intersect(ext_bounds),
        shown,
        "the first restored window must show on its display, not sit parked"
    );
}

/// A saved Space can follow its window to a Space that another saved Space
/// also restores, which remaps it to that Space's display. Both saved Spaces
/// then fill one strip, in saved order, and no window is parked in a second
/// strip (Miri #364).
#[test]
fn test_startup_restore_remapped_onto_a_restored_space_keeps_one_strip() {
    let ext_bounds = IRect::new(
        TEST_DISPLAY_WIDTH,
        0,
        TEST_DISPLAY_WIDTH + EXT_DISPLAY_WIDTH,
        EXT_DISPLAY_HEIGHT,
    );
    let mut harness = TestHarness::new();
    harness
        .mock_state
        .add_display(EXT_DISPLAY_ID, ext_bounds, vec![EXT_WORKSPACE_ID]);
    let frame = IRect::from_corners(
        ext_bounds.min,
        ext_bounds.min + Size::new(TEST_WINDOW_WIDTH, TEST_WINDOW_HEIGHT),
    );
    for id in [300, 301, 400] {
        harness
            .mock_state
            .spawn_window(TEST_PROCESS_ID, EXT_WORKSPACE_ID, id, frame);
    }
    let mut ext_display = saved_display(EXT_DISPLAY_ID, false);
    ext_display.workspace_ids = vec![EXT_WORKSPACE_ID];
    let saved_workspace = |workspace_id, display_id, window_ids: &[i32]| SavedWorkspace {
        workspace_id,
        display_id: Some(display_id),
        active_virtual_index: Some(0),
        strips: vec![SavedStrip {
            view: None,
            virtual_index: 0,
            columns: window_ids
                .iter()
                .map(|id| SavedColumn::Single(saved_window(*id)))
                .collect(),
        }],
    };
    harness.world().insert_resource(PaneruState {
        version: 2,
        timestamp: 123_456_789,
        active_display_id: Some(TEST_DISPLAY_ID),
        displays: vec![saved_display(TEST_DISPLAY_ID, true), ext_display],
        workspaces: vec![
            saved_workspace(EXT_WORKSPACE_ID, EXT_DISPLAY_ID, &[300, 301]),
            saved_workspace(TEST_WORKSPACE_ID, TEST_DISPLAY_ID, &[400]),
        ],
    });
    harness.run(vec![Event::MenuOpened { window_id: 0 }]);
    harness.advance(Duration::from_secs(1));

    let world = harness.world();
    let order = [300, 301, 400].map(|id| find_window_entity(id, world));
    let strips: Vec<(u32, Vec<Entity>)> = world
        .query::<&LayoutStrip>()
        .iter(world)
        .filter(|strip| strip.id() == EXT_WORKSPACE_ID)
        .map(|strip| (strip.virtual_index, strip.all_windows()))
        .collect();
    assert_eq!(
        strips,
        vec![(0, order.to_vec())],
        "both saved Spaces must restore into the one strip of the Space that holds their windows"
    );
    for id in [300, 301, 400] {
        let shown = harness.mock_state.ax_frame(id);
        assert_eq!(
            shown.intersect(ext_bounds),
            shown,
            "window {id} must show on its display, not sit parked"
        );
    }
}

/// The main display holds a row of three windows `width` wide, wider than the
/// display, and the external display one window, 300, as macOS lists them to
/// an engine that starts.
fn row_beside_a_focused_display(width: i32) -> TestHarness {
    let ext_bounds = IRect::new(
        TEST_DISPLAY_WIDTH,
        0,
        TEST_DISPLAY_WIDTH + EXT_DISPLAY_WIDTH,
        EXT_DISPLAY_HEIGHT,
    );
    let mut harness = TestHarness::new();
    harness
        .mock_state
        .add_display(EXT_DISPLAY_ID, ext_bounds, vec![EXT_WORKSPACE_ID]);
    let size = Size::new(width, TEST_WINDOW_HEIGHT);
    for id in 0..3 {
        harness.mock_state.spawn_window(
            TEST_PROCESS_ID,
            TEST_WORKSPACE_ID,
            id,
            IRect::from_corners(Origin::ZERO, size),
        );
    }
    harness.mock_state.spawn_window(
        TEST_PROCESS_ID,
        EXT_WORKSPACE_ID,
        300,
        IRect::from_corners(ext_bounds.min, ext_bounds.min + size),
    );
    harness
}

/// After a restart, a row comes back scrolled where the user left it, also
/// when focus is on another display and so cannot scroll the row (Miri #69).
#[test]
fn a_restart_keeps_where_a_row_was_scrolled() {
    restart_keeps_where_a_row_was_scrolled(TEST_WINDOW_WIDTH);
}

/// Exit cleanup gives each window back its width from before the engine
/// started, and the restore then resizes the columns to their saved widths.
/// The row must be scrolled for the saved widths, not the returned ones.
#[test]
fn a_restart_keeps_where_a_row_was_scrolled_when_widths_come_back() {
    restart_keeps_where_a_row_was_scrolled(TEST_WINDOW_WIDTH + 200);
}

/// Scrolls a row of `TEST_WINDOW_WIDTH` columns to its last column, restarts
/// with the windows `returned_width` wide, and checks the last column.
fn restart_keeps_where_a_row_was_scrolled(returned_width: i32) {
    let mut before = row_beside_a_focused_display(TEST_WINDOW_WIDTH);
    before.run(vec![Event::MenuOpened { window_id: 0 }]);
    before.advance(Duration::from_secs(1));
    let world = before.world();
    let row = world
        .query::<&LayoutStrip>()
        .iter(world)
        .find(|strip| strip.id() == TEST_WORKSPACE_ID && !strip.all_windows().is_empty())
        .expect("the main display has a row");
    let last = row
        .columns()
        .filter_map(Column::top)
        .next_back()
        .expect("the row has columns");
    let last = world
        .entity(last)
        .get::<crate::manager::Window>()
        .expect("the last column holds a window")
        .id();
    before.mock_state.focus_window(last);
    before.advance(Duration::from_secs(1));
    before.mock_state.focus_window(300);
    before.advance(Duration::from_secs(1));
    let scrolled = before.mock_state.ax_frame(last);
    assert!(
        scrolled.max.x <= TEST_DISPLAY_WIDTH && scrolled.min.x > 0,
        "the row must be scrolled to its last column {scrolled:?} before the restart"
    );
    let name = format!("scrolled-{returned_width}");
    let saved = session_after_exit(&mut before, &name, "", |world| {
        world.write_message(AppExit::Success);
    });

    let mut after = row_beside_a_focused_display(returned_width)
        .with_state(serde_json::from_str(&saved).expect("the saved session parses"));
    after.mock_state.activate_display(EXT_DISPLAY_ID);
    after.mock_state.focus_window(300);
    after.run(vec![Event::MenuOpened { window_id: 300 }]);
    after.advance(Duration::from_secs(1));

    assert_eq!(
        after.mock_state.ax_frame(last),
        scrolled,
        "the last column must be where it was before the restart"
    );
}

/// Builds a 5-window stack at `saved_width` on a 1332-pt tall display (like
/// the built-in display in Miri #517), saves its session on exit, and restores
/// it with `configure_after` applied to the restored mock windows.
fn save_and_restore_five_window_stack(
    name: &str,
    saved_width: i32,
    configure_after: impl Fn(&MockState),
) -> TestHarness {
    let display_bounds = IRect::new(0, 0, 2048, 1332);
    let mut before = TestHarness::new();
    before
        .mock_state
        .add_display(EXT_DISPLAY_ID, display_bounds, vec![EXT_WORKSPACE_ID]);
    before.mock_state.activate_display(EXT_DISPLAY_ID);
    let initial_size = Size::new(saved_width, 308);
    for id in 0..5 {
        before.mock_state.spawn_window(
            TEST_PROCESS_ID,
            EXT_WORKSPACE_ID,
            id,
            IRect::from_corners(display_bounds.min, display_bounds.min + initial_size),
        );
    }
    before.mock_state.focus_window_unreported(0);
    before.run(vec![
        Event::MenuOpened { window_id: 0 },
        Event::Command {
            command: Command::Window(Operation::Focus(crate::commands::Direction::East)),
        },
        Event::Command {
            command: Command::Window(Operation::Stack(crate::types::commands::Side::West)),
        },
        Event::Command {
            command: Command::Window(Operation::Focus(crate::commands::Direction::East)),
        },
        Event::Command {
            command: Command::Window(Operation::Stack(crate::types::commands::Side::West)),
        },
        Event::Command {
            command: Command::Window(Operation::Focus(crate::commands::Direction::East)),
        },
        Event::Command {
            command: Command::Window(Operation::Stack(crate::types::commands::Side::West)),
        },
        Event::Command {
            command: Command::Window(Operation::Focus(crate::commands::Direction::East)),
        },
        Event::Command {
            command: Command::Window(Operation::Stack(crate::types::commands::Side::West)),
        },
    ]);
    before.advance(Duration::from_secs(2));
    {
        let world = before.world();
        let stack_len = world
            .query::<&LayoutStrip>()
            .iter(world)
            .find(|strip| strip.id() == EXT_WORKSPACE_ID)
            .and_then(|strip| strip.columns().next())
            .map_or(0, |col| col.window_iter().count());
        assert_eq!(stack_len, 5, "all 5 windows must be stacked before exit");
    }
    let saved = session_after_exit(&mut before, name, "", |world| {
        world.write_message(AppExit::Success);
    });

    let mut after = TestHarness::new()
        .with_state(serde_json::from_str(&saved).expect("the saved session parses"));
    after
        .mock_state
        .add_display(EXT_DISPLAY_ID, display_bounds, vec![EXT_WORKSPACE_ID]);
    after.mock_state.activate_display(EXT_DISPLAY_ID);
    // Simulate exit cleanup returning windows to a wider pre-Miri frame.
    let pre_miri_size = Size::new(display_bounds.width(), display_bounds.height() - 46);
    for id in 0..5 {
        after.mock_state.spawn_window(
            TEST_PROCESS_ID,
            EXT_WORKSPACE_ID,
            id,
            IRect::from_corners(display_bounds.min, display_bounds.min + pre_miri_size),
        );
    }
    configure_after(&after.mock_state);
    after.mock_state.focus_window_unreported(0);
    after.run(vec![Event::MenuOpened { window_id: 0 }]);
    after.advance(Duration::from_secs(5));
    after
}

/// Saving and restoring a 5-window stack keeps the column's width within 2 pt
/// even when a window adds 19 pt to its width while refusing a too-short
/// height (Miri #517).
#[test]
fn a_restart_keeps_a_five_window_stack_width_when_height_refusal_widens() {
    let saved_width = 500;
    let after = save_and_restore_five_window_stack("stack-517-widen", saved_width, |state| {
        for id in 0..5 {
            state.update_window(id, |window| {
                window.minimum_size = Some(Size::new(0, 308));
            });
        }
        state.update_window(0, |window| {
            window.widen_on_short_height = 19;
        });
    });

    for id in 0..5 {
        let width = after.mock_state.ax_frame(id).width();
        assert!(
            (width - saved_width).abs() <= 2,
            "window {id} came back {width} pt wide, expected within 2 pt of {saved_width} pt"
        );
    }
}

/// A stacked window that genuinely refuses both the column's width and its
/// height still records its minimum width and widens its stack siblings.
#[test]
fn a_window_that_refuses_both_width_and_height_still_widens_its_stack() {
    let saved_width = 500;
    let min_width = saved_width + 40;
    let after = save_and_restore_five_window_stack("stack-517-min-width", saved_width, |state| {
        for id in 0..5 {
            state.update_window(id, |window| {
                window.minimum_size = Some(Size::new(0, 308));
            });
        }
        state.update_window(0, |window| {
            window.minimum_size = Some(Size::new(min_width, 308));
        });
    });

    for id in 0..5 {
        let width = after.mock_state.ax_frame(id).width();
        assert_eq!(
            width, min_width,
            "window {id} must widen to its sibling's true minimum width {min_width}"
        );
    }
}

#[test]
fn test_startup_waits_for_the_screen_to_be_unlocked() {
    let (_sender, receiver) = crate::events::EventSender::new();
    let polls = std::cell::Cell::new(0);
    let locked = || {
        polls.set(polls.get() + 1);
        polls.get() <= 3
    };
    assert!(crate::wait_for_unlock(
        &receiver,
        locked,
        Duration::from_millis(1)
    ));
    assert_eq!(polls.get(), 4, "it looks again until the lock is gone");
}

#[test]
fn test_startup_goes_on_at_once_when_the_screen_is_unlocked() {
    let (_sender, receiver) = crate::events::EventSender::new();
    assert!(crate::wait_for_unlock(
        &receiver,
        || false,
        Duration::from_secs(60)
    ));
}

#[test]
fn test_startup_waiting_for_the_unlock_quits_when_asked() {
    let (sender, receiver) = crate::events::EventSender::new();
    sender.send(crate::events::Event::Exit).unwrap();
    assert!(!crate::wait_for_unlock(
        &receiver,
        || true,
        Duration::from_millis(1)
    ));
}

/// #598 (Sol R1 S1): Restoring a saved view anchored to a column right of a
/// stack whose top member has a `WidthLimits` max cap must measure the stack
/// width with those live limits instead of shifting the next column right.
#[test]
fn test_startup_restore_respects_stack_width_limits_for_view_offset() {
    use crate::ecs::WidthLimits;
    use crate::ecs::layout::ViewportShare;
    use crate::ecs::state::{SavedStackItem, SavedView};

    let mut harness = TestHarness::new()
        .with_window(0, |window| {
            window.frame = IRect::new(0, TEST_MENUBAR_HEIGHT, 300, 390);
            window.maximum_size = Some(Size::new(300, 1000));
        })
        .with_window(1, |window| {
            window.frame = IRect::new(0, 390, 512, TEST_DISPLAY_HEIGHT);
        })
        .with_window(2, |window| {
            window.frame = IRect::new(512, TEST_MENUBAR_HEIGHT, 912, TEST_DISPLAY_HEIGHT);
        })
        .with_window(3, |window| {
            window.frame = IRect::new(912, TEST_MENUBAR_HEIGHT, 1312, TEST_DISPLAY_HEIGHT);
        });
    harness.settle();
    harness.run(vec![Event::Command {
        command: Command::Window(Operation::FocusId(2)),
    }]);
    harness.settle();

    let e0 = find_window_entity(0, harness.world());
    harness.world().entity_mut(e0).insert(WidthLimits {
        min: None,
        max: Some(300),
    });

    let with_width = |id, px| SavedWindow {
        width: Some(ViewportShare::of(px, TEST_DISPLAY_WIDTH)),
        ..saved_window(id)
    };
    let state = state_with_strips(vec![SavedStrip {
        view: Some(SavedView {
            window_id: 2,
            x: 400,
        }),
        virtual_index: 0,
        columns: vec![
            SavedColumn::Stack(vec![
                SavedStackItem::Single(with_width(0, 300)),
                SavedStackItem::Single(with_width(1, 512)),
            ]),
            SavedColumn::Single(with_width(2, 400)),
            SavedColumn::Single(with_width(3, 400)),
        ],
    }]);
    harness.world().insert_resource(state);
    harness.world().trigger(RestoreWindowState);
    harness.settle();

    let w2_frame = harness.mock_state.create_window(2).frame();
    assert_eq!(
        w2_frame.min.x, 400,
        "restored column after capped/uncapped stack must keep saved view x=400 instead of measuring the stack at 300px"
    );
}

/// Restoring a session whose saved width share exceeds 1.0 (for example from a
/// wider display or prior un-clamped save) must clamp the restored column to
/// the target display's tiling width instead of resizing it past the display.
#[test]
fn restoring_an_oversized_saved_width_clamps_to_the_display_tiling_width() {
    use crate::ecs::layout::ViewportShare;

    let options = MainOptions {
        padding_left: Some(3),
        padding_right: Some(3),
        ..MainOptions::default()
    };
    let config: Config = (options, vec![]).into();
    let expected_width = TEST_DISPLAY_WIDTH - 6;
    let mut harness = TestHarness::new().with_config(config).with_window(0, |w| {
        w.frame = IRect::new(0, TEST_MENUBAR_HEIGHT, 600, 700);
    });
    harness.settle();

    let state = state_with_strips(vec![SavedStrip {
        view: None,
        virtual_index: 0,
        columns: vec![SavedColumn::Single(SavedWindow {
            width: Some(ViewportShare::of(2042, 1914)),
            ..saved_window(0)
        })],
    }]);
    harness.world().insert_resource(state);
    harness.world().trigger(RestoreWindowState);
    harness.advance(Duration::from_secs(2));

    assert_eq!(
        harness.mock_state.ax_frame(0).width(),
        expected_width,
        "restored window must clamp saved >1.0 share to display tiling width {expected_width}"
    );
}

/// Regression (f098df42 Part 1): restoring a `SavedColumn::Tabs([w0, w1, w2])`
/// must preserve the exact saved tab order `[w0, w1, w2]` instead of reversing
/// it via repeated `convert_to_tabs` prepends.
#[test]
fn test_restore_preserves_saved_native_tab_group_order() {
    let mut harness = TestHarness::new().with_windows(3);
    harness.settle();

    let state = state_with_strips(vec![SavedStrip {
        view: None,
        virtual_index: 0,
        columns: vec![SavedColumn::Tabs(vec![
            saved_window(0),
            saved_window(1),
            saved_window(2),
        ])],
    }]);
    harness.world().insert_resource(state);
    harness.world().trigger(RestoreWindowState);
    harness.settle();

    let expected = [0, 1, 2].map(|id| find_window_entity(id, harness.world()));
    let strip = harness
        .world()
        .query::<&LayoutStrip>()
        .single(harness.world())
        .expect("one strip");
    assert_eq!(
        strip.len(),
        1,
        "all three tabs must restore into one column"
    );
    assert_eq!(
        strip.get(0).expect("first column"),
        &Column::Tabs(expected.to_vec()),
        "restored native tab group must preserve saved order [0, 1, 2]"
    );
}

/// Spawning a new window during the post-startup restore grace period must not
/// re-match already-restored windows and undo swaps the user made after startup.
/// (#21 / b7e415fc)
#[test]
fn new_window_during_grace_does_not_undo_user_swap_of_restored_windows() {
    let state = state_with_strips(vec![SavedStrip {
        view: None,
        virtual_index: 0,
        columns: vec![
            SavedColumn::Single(saved_window(0)),
            SavedColumn::Single(saved_window(1)),
        ],
    }]);

    let mut harness = TestHarness::new().with_windows(2).with_state(state);
    harness.advance(Duration::from_millis(300));
    assert!(
        harness
            .world()
            .contains_resource::<crate::ecs::restore::SessionRestore>(),
        "still inside startup grace period"
    );

    // User swaps window 0 east -> order is now [1, 0].
    harness.mock_state.focus_window(0);
    harness.advance(Duration::from_millis(100));
    harness.world().write_message(Event::Command {
        command: Command::Window(Operation::Swap(crate::commands::Direction::East)),
    });
    harness.advance(Duration::from_millis(200));

    // A brand new window 2 opens during the grace period.
    let w2 = harness.mock_state.spawn_window(
        TEST_PROCESS_ID,
        TEST_WORKSPACE_ID,
        2,
        IRect::new(0, 0, TEST_WINDOW_WIDTH, TEST_WINDOW_HEIGHT),
    );
    harness.world().trigger(SpawnWindowTrigger(vec![w2]));
    harness.advance(Duration::from_millis(200));

    let e0 = find_window_entity(0, harness.world());
    let e1 = find_window_entity(1, harness.world());
    let strip = harness
        .world()
        .query::<&LayoutStrip>()
        .single(harness.world())
        .expect("one strip");
    assert!(
        strip.index_of(e1).expect("e1") < strip.index_of(e0).expect("e0"),
        "user swap [1, 0] must not be reverted when a new window opens during grace"
    );
}

/// Startup restore on an unfocused external display respects both asymmetric
/// edge padding and a left-side Dock. (#30 / 0191559d)
#[test]
fn startup_restore_unfocused_display_respects_asymmetric_padding_and_left_dock() {
    use crate::manager::DockFrame;

    const PAD_TOP: u16 = 6;
    const PAD_LEFT: u16 = 14;
    const LEFT_DOCK_LIST_MAX_X: i32 = 76;
    const LEFT_DOCK_WIDTH: i32 = 72;

    let ext_bounds = IRect::new(0, -EXT_DISPLAY_HEIGHT, EXT_DISPLAY_WIDTH, 0);
    let config: Config = (
        MainOptions {
            padding_top: Some(PAD_TOP),
            padding_right: Some(8),
            padding_bottom: Some(10),
            padding_left: Some(PAD_LEFT),
            ..MainOptions::default()
        },
        vec![],
    )
        .into();

    let mut harness = TestHarness::new()
        .with_config(config)
        .with_display(EXT_DISPLAY_ID, ext_bounds, vec![EXT_WORKSPACE_ID])
        .with_workspace_window(0, TEST_WORKSPACE_ID, |_| {})
        .with_workspace_window(300, EXT_WORKSPACE_ID, |_| {})
        .with_state(PaneruState {
            version: 1,
            timestamp: 0,
            active_display_id: Some(TEST_DISPLAY_ID),
            displays: vec![
                saved_display(TEST_DISPLAY_ID, true),
                SavedDisplay {
                    display_id: EXT_DISPLAY_ID,
                    bounds: crate::ecs::state::SavedRect {
                        min_x: ext_bounds.min.x,
                        min_y: ext_bounds.min.y,
                        max_x: ext_bounds.max.x,
                        max_y: ext_bounds.max.y,
                    },
                    active: false,
                    workspace_ids: vec![EXT_WORKSPACE_ID],
                    display_uuid: None,
                },
            ],
            workspaces: vec![
                SavedWorkspace {
                    workspace_id: TEST_WORKSPACE_ID,
                    display_id: Some(TEST_DISPLAY_ID),
                    active_virtual_index: Some(0),
                    strips: vec![SavedStrip {
                        view: None,
                        virtual_index: 0,
                        columns: vec![SavedColumn::Single(saved_window(0))],
                    }],
                },
                SavedWorkspace {
                    workspace_id: EXT_WORKSPACE_ID,
                    display_id: Some(EXT_DISPLAY_ID),
                    active_virtual_index: Some(0),
                    strips: vec![SavedStrip {
                        view: None,
                        virtual_index: 0,
                        columns: vec![SavedColumn::Single(saved_window(300))],
                    }],
                },
            ],
        });
    harness
        .mock_state
        .os_set_dock_frame(Some(DockFrame::Shown(IRect::new(
            ext_bounds.min.x,
            ext_bounds.min.y,
            ext_bounds.min.x + LEFT_DOCK_LIST_MAX_X,
            ext_bounds.max.y,
        ))));
    harness.advance(Duration::from_secs(1));

    let expected_origin = Origin::new(
        ext_bounds.min.x + i32::from(PAD_LEFT) + LEFT_DOCK_WIDTH,
        ext_bounds.min.y + TEST_MENUBAR_HEIGHT + i32::from(PAD_TOP),
    );
    assert_eq!(
        harness.mock_state.create_window(300).frame().min,
        expected_origin,
        "restored unfocused display row must start inside asymmetric padding + left Dock"
    );
}
