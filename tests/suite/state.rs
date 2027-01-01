use bevy::prelude::*;

use crate::config::Config;
use crate::ecs::layout::{LayoutStrip, ViewportAnchor, ViewportShare};
use crate::ecs::params::Windows;
use crate::ecs::restore::CurrentWindowIdentity;
use crate::ecs::state::{
    PaneruQueryState, PaneruState, SavedColumn, SavedDisplay, SavedMaximize, SavedRect,
    SavedStackHome, SavedStackItem, SavedStop, SavedStrip, SavedStripKey, SavedWindow,
    SavedWorkspace,
};
use crate::ecs::state::{QueryStateParams, SessionDisplays, SessionStrips};
use crate::ecs::{ActiveDisplayMarker, ActiveWorkspaceMarker, DockPosition, SelectedVirtualMarker};
use crate::events::Event;
use crate::manager::Application;
use crate::platform::{Pid, ProcessSerialNumber, WinID};
use crate::tests::{
    TEST_DISPLAY_HEIGHT, TEST_DISPLAY_ID, TEST_DISPLAY_WIDTH, TEST_MENUBAR_HEIGHT,
    TEST_WORKSPACE_ID, TestHarness, apply_reply_channel, find_window_entity, test_saved_state,
    test_saved_window_for, window_command,
};
use bevy::ecs::system::SystemState;

type StateExtractionState<'w, 's> = SystemState<(
    SessionStrips<'w, 's>,
    SessionDisplays<'w, 's>,
    Query<'w, 's, &'static DockPosition>,
    Res<'w, Config>,
    Windows<'w, 's>,
    Query<'w, 's, &'static Application>,
)>;

fn extract_query_state(world: &mut World) -> crate::errors::Result<PaneruQueryState> {
    let mut system_state: SystemState<QueryStateParams> = SystemState::new(world);
    let params = system_state.get(world)?;
    Ok(params.extract())
}

#[test]
fn test_state_serialization() {
    let window = SavedWindow {
        window_id: 1,
        pid: 123,
        psn: ProcessSerialNumber { high: 0, low: 1 },
        bundle_id: "com.apple.Finder".to_string(),
        title: "Finder".to_string(),
        identifier: "finder-main".to_string(),
        role: "AXWindow".to_string(),
        subrole: "AXStandardWindow".to_string(),
        maximized: None,
        width: None,
    };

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
            row: Vec::new(),
        }],
        workspaces: vec![SavedWorkspace {
            workspace_id: TEST_WORKSPACE_ID,
            display_id: Some(TEST_DISPLAY_ID),
            active_virtual_index: Some(0),
            strips: vec![SavedStrip {
                view: None,
                virtual_index: 0,
                columns: vec![SavedColumn::Single(window)],
            }],
        }],
    };

    let json = serde_json::to_string(&state).expect("Failed to serialize");
    let deserialized: PaneruState = serde_json::from_str(&json).expect("Failed to deserialize");

    assert_eq!(state, deserialized);
}

#[test]
fn test_state_serialization_covers_all_variants() {
    use crate::ecs::state::SavedView;

    let mut maximized_window = saved_window(1, 10, "com.example.max", "Maximized");
    maximized_window.maximized = Some(SavedMaximize {
        width: ViewportShare::of(480, 1024),
        height: ViewportShare::of(600, 1024),
        anchor: ViewportAnchor::Center(ViewportShare::of(512, 1024)),
        stack: Some(SavedStackHome {
            mates: vec![2, 3],
            slot: 1,
        }),
    });
    let mut maximized_left = saved_window(8, 14, "com.example.left", "Maximized Left");
    maximized_left.maximized = Some(SavedMaximize {
        width: ViewportShare::of(512, 1024),
        height: ViewportShare::of(768, 1024),
        anchor: ViewportAnchor::Left,
        stack: None,
    });
    let mut maximized_right = saved_window(9, 15, "com.example.right", "Maximized Right");
    maximized_right.maximized = Some(SavedMaximize {
        width: ViewportShare::of(384, 1024),
        height: ViewportShare::of(768, 1024),
        anchor: ViewportAnchor::Right,
        stack: None,
    });
    let mut sized_window = saved_window(2, 10, "com.example.sized", "Sized");
    sized_window.width = Some(ViewportShare::of(640, 1024));

    let state = PaneruState {
        version: 2,
        timestamp: 1_700_000_001,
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
            display_uuid: Some("UUID-DISPLAY-1".to_string()),
            row: Vec::new(),
        }],
        workspaces: vec![SavedWorkspace {
            workspace_id: TEST_WORKSPACE_ID,
            display_id: Some(TEST_DISPLAY_ID),
            active_virtual_index: Some(0),
            strips: vec![SavedStrip {
                virtual_index: 0,
                view: Some(SavedView {
                    window_id: 1,
                    x: -120,
                    unseen: false,
                }),
                columns: vec![
                    SavedColumn::Single(maximized_window),
                    SavedColumn::Single(maximized_left),
                    SavedColumn::Single(maximized_right),
                    SavedColumn::Stack(vec![
                        SavedStackItem::Single(sized_window),
                        SavedStackItem::Tabs(vec![
                            saved_window(3, 11, "com.example.tabs", "Tab A"),
                            saved_window(4, 11, "com.example.tabs", "Tab B"),
                        ]),
                    ]),
                    SavedColumn::Tabs(vec![
                        saved_window(5, 12, "com.example.tabs2", "Tab C"),
                        saved_window(6, 12, "com.example.tabs2", "Tab D"),
                    ]),
                    SavedColumn::Fullscreen(saved_window(7, 13, "com.example.fs", "Fullscreen")),
                ],
            }],
        }],
    };

    let json = serde_json::to_string(&state).expect("Failed to serialize");
    let decoded: PaneruState = serde_json::from_str(&json).expect("Failed to deserialize");
    assert_eq!(decoded, state);
}

#[test]
fn test_state_restoration() {
    let window = SavedWindow {
        window_id: 1,
        pid: 123,
        psn: ProcessSerialNumber { high: 0, low: 1 },
        bundle_id: "com.apple.Finder".to_string(),
        title: "Finder".to_string(),
        identifier: "finder-main".to_string(),
        role: "AXWindow".to_string(),
        subrole: "AXStandardWindow".to_string(),
        maximized: None,
        width: None,
    };

    let state = PaneruState {
        version: 2,
        timestamp: 123_456_789,
        active_display_id: None,
        displays: Vec::new(),
        workspaces: vec![SavedWorkspace {
            workspace_id: TEST_WORKSPACE_ID,
            display_id: None,
            active_virtual_index: Some(1),
            strips: vec![SavedStrip {
                view: None,
                virtual_index: 1,
                columns: vec![SavedColumn::Single(window)],
            }],
        }],
    };

    let matched = state.find_match(1, 123, "com.apple.Finder");

    assert!(matched.is_some());
    let (ws_id, virt_idx, col_idx, _) = matched.unwrap();
    assert_eq!(ws_id, TEST_WORKSPACE_ID);
    assert_eq!(virt_idx, 1);
    assert_eq!(col_idx, 0);
}

#[test]
fn test_state_extraction() {
    use crate::ecs::state::SavedColumn;
    use crate::tests::harness::TestHarness;

    let mut harness = TestHarness::new().with_windows(1);

    // Initial world run to setup windows
    harness.app.update();

    let world = harness.world();
    let mut system_state: StateExtractionState<'_, '_> = SystemState::new(world);
    let (workspaces, displays, docks, config, windows, apps) =
        system_state.get(world).expect("failed to get world state");

    let state = PaneruState::extract(&workspaces, &displays, &docks, &config, &windows, &apps);

    assert_eq!(state.workspaces.len(), 1);
    assert_eq!(state.active_display_id, Some(TEST_DISPLAY_ID));
    assert_eq!(state.displays.len(), 1);
    assert_eq!(state.displays[0].display_id, TEST_DISPLAY_ID);
    assert_eq!(state.displays[0].workspace_ids, vec![TEST_WORKSPACE_ID]);
    assert!(state.displays[0].active);
    assert_eq!(state.workspaces[0].display_id, Some(TEST_DISPLAY_ID));
    assert_eq!(state.workspaces[0].active_virtual_index, Some(0));
    assert_eq!(state.workspaces[0].strips.len(), 1);
    assert_eq!(state.workspaces[0].strips[0].columns.len(), 1);

    if let SavedColumn::Single(ref win) = state.workspaces[0].strips[0].columns[0] {
        assert_eq!(win.window_id, 0); // MockWindow::new(i, ...)
        assert_eq!(win.bundle_id, "test");
    } else {
        panic!("Expected SavedColumn::Single");
    }
}

#[test]
fn test_state_serializes_display_and_active_virtual_workspace() {
    use crate::tests::harness::TestHarness;

    let mut harness = TestHarness::new().with_windows(1);

    harness.app.update();

    let world = harness.world();
    let mut active_display_query =
        world.query_filtered::<Entity, With<crate::ecs::ActiveDisplayMarker>>();
    let display_entity = active_display_query
        .single(world)
        .expect("active display should exist");
    world.spawn((
        LayoutStrip::new(TEST_WORKSPACE_ID, 2),
        ChildOf(display_entity),
    ));

    let mut system_state: StateExtractionState<'_, '_> = SystemState::new(world);
    let (workspaces, displays, docks, config, windows, apps) =
        system_state.get(world).expect("failed to get world state");

    let state = PaneruState::extract(&workspaces, &displays, &docks, &config, &windows, &apps);

    assert_eq!(state.version, 2);
    assert_eq!(state.active_display_id, Some(TEST_DISPLAY_ID));
    assert_eq!(
        state.displays,
        vec![SavedDisplay {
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
            row: vec![SavedStop {
                strip: SavedStripKey {
                    workspace_id: TEST_WORKSPACE_ID,
                    virtual_index: 0,
                },
                shown: false,
                came_from: None,
            }],
        }]
    );
    assert_eq!(state.workspaces.len(), 1);
    assert_eq!(state.workspaces[0].display_id, Some(TEST_DISPLAY_ID));
    assert_eq!(state.workspaces[0].active_virtual_index, Some(0));
    assert_eq!(state.workspaces[0].strips.len(), 2);

    let json = serde_json::to_value(&state).expect("state should serialize");
    assert_eq!(json["active_display_id"], TEST_DISPLAY_ID);
    assert_eq!(json["displays"][0]["display_id"], TEST_DISPLAY_ID);
    assert_eq!(
        json["displays"][0]["workspace_ids"],
        serde_json::json!([TEST_WORKSPACE_ID])
    );
    assert_eq!(json["workspaces"][0]["display_id"], TEST_DISPLAY_ID);
    assert_eq!(json["workspaces"][0]["active_virtual_index"], 0);
}

#[test]
fn test_state_extraction_includes_parentless_layout_strips() {
    use crate::tests::harness::TestHarness;

    let mut harness = TestHarness::new().with_windows(0);

    harness.app.update();

    let world = harness.world();
    let parentless_workspace_id = TEST_WORKSPACE_ID + 1;
    world.spawn(LayoutStrip::new(parentless_workspace_id, 0));

    let mut system_state: StateExtractionState<'_, '_> = SystemState::new(world);
    let (workspaces, displays, docks, config, windows, apps) =
        system_state.get(world).expect("failed to get world state");

    let state = PaneruState::extract(&workspaces, &displays, &docks, &config, &windows, &apps);

    let parentless_workspace = state
        .workspaces
        .iter()
        .find(|workspace| workspace.workspace_id == parentless_workspace_id)
        .expect("parentless layout strip should be saved");
    assert_eq!(parentless_workspace.display_id, None);
    assert_eq!(parentless_workspace.active_virtual_index, None);
    assert_eq!(parentless_workspace.strips.len(), 1);
    assert_eq!(parentless_workspace.strips[0].virtual_index, 0);

    assert!(
        state
            .displays
            .iter()
            .all(|display| !display.workspace_ids.contains(&parentless_workspace_id)),
        "parentless layout strip should not be associated with any display"
    );
}

#[test]
fn test_state_load_rejects_unsupported_version() {
    let path = unique_state_path("unsupported-version");
    std::fs::write(
        &path,
        r#"{"version":1,"timestamp":123456789,"workspaces":[]}"#,
    )
    .expect("state fixture should write");

    assert!(PaneruState::load_from_file(&path).is_none());

    let _ = std::fs::remove_file(path);
}

#[test]
fn test_state_save_is_loadable_from_path() {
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
            row: Vec::new(),
        }],
        workspaces: vec![SavedWorkspace {
            workspace_id: TEST_WORKSPACE_ID,
            display_id: Some(TEST_DISPLAY_ID),
            active_virtual_index: Some(0),
            strips: Vec::new(),
        }],
    };
    let path = unique_state_path("save-load");

    state
        .save_to_file(&path)
        .expect("state should save to requested path");

    let loaded = PaneruState::load_from_file(&path).expect("state should load from saved path");
    assert_eq!(loaded, state);

    let _ = std::fs::remove_file(path);
}

/// A file an engine without maximize in its session wrote still loads, and
/// a window that is not maximized is saved as before, so such an engine
/// loads the files this one writes too.
#[test]
fn a_v2_file_without_maximized_loads() {
    let path = unique_state_path("v2-without-maximized");
    std::fs::write(
        &path,
        r#"{"version":2,"timestamp":123456789,"active_display_id":1,"workspaces":[
            {"workspace_id":2,"display_id":1,"active_virtual_index":0,"strips":[
                {"virtual_index":0,"columns":[{"Single":{"window_id":1,"pid":123,
                "psn":{"high":0,"low":1},"bundle_id":"com.apple.Finder","title":"Finder",
                "identifier":"main","role":"AXWindow","subrole":"AXStandardWindow"}}]}]}]}"#,
    )
    .expect("state fixture should write");

    let state = PaneruState::load_from_file(&path);
    let _ = std::fs::remove_file(path);

    let state = state.expect("a version 2 file without maximize loads");
    let SavedColumn::Single(window) = &state.workspaces[0].strips[0].columns[0] else {
        panic!("expected a single window");
    };
    assert_eq!(window.maximized, None);
    let json = serde_json::to_string(&state).expect("state serializes");
    assert!(
        !json.contains("maximized"),
        "a window that is not maximized writes no maximize field: {json}"
    );
}

/// A maximized window's earlier size, place, and stack survive a save and a
/// load.
#[test]
fn saved_maximize_round_trips() {
    let mut window = saved_window(1, 123, "com.apple.Finder", "Finder");
    window.maximized = Some(SavedMaximize {
        width: ViewportShare::of(3, 5),
        height: ViewportShare::of(1, 2),
        anchor: ViewportAnchor::Center(ViewportShare::of(1, 4)),
        stack: Some(SavedStackHome {
            mates: vec![2, 3],
            slot: 1,
        }),
    });
    let state = restore_state(vec![SavedWorkspace {
        workspace_id: TEST_WORKSPACE_ID,
        display_id: Some(TEST_DISPLAY_ID),
        active_virtual_index: Some(0),
        strips: vec![SavedStrip {
            view: None,
            virtual_index: 0,
            columns: vec![SavedColumn::Single(window)],
        }],
    }]);
    let path = unique_state_path("saved-maximize");

    state.save_to_file(&path).expect("state saves");
    let loaded = PaneruState::load_from_file(&path);
    let _ = std::fs::remove_file(path);

    assert_eq!(loaded, Some(state));
}

#[test]
fn exit_save_uses_the_layout_state_file_for_its_world() {
    use bevy::app::AppExit;
    use bevy::ecs::system::RunSystemOnce;

    use crate::ecs::state::{StateFile, cleanup_on_exit};

    struct RemoveOnDrop(std::path::PathBuf);
    impl Drop for RemoveOnDrop {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }

    let mut harness = TestHarness::new().with_windows(1);
    harness.advance(std::time::Duration::from_secs(1));
    let path = unique_state_path("exit-save");
    let _cleanup = RemoveOnDrop(path.clone());
    let world = harness.world();
    assert!(!world.contains_resource::<StateFile>());
    world.insert_resource(StateFile(path.clone()));
    world.write_message(AppExit::Success);
    world
        .run_system_once(cleanup_on_exit)
        .expect("save on exit");

    let saved = PaneruState::load_from_file(&path).expect("layout saved to the world's path");
    assert!(
        saved
            .workspaces
            .iter()
            .any(|space| space.workspace_id == TEST_WORKSPACE_ID)
    );
}

fn unique_state_path(name: &str) -> std::path::PathBuf {
    std::env::temp_dir().join(format!(
        "paneru-{name}-{}-{}.json",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("system clock should be after unix epoch")
            .as_nanos()
    ))
}

#[test]
fn restore_plan_compacts_missing_windows_and_preserves_active_virtual_row() {
    use crate::ecs::restore::{PlannedColumn, RestorePlanner};

    let mut world = World::new();
    let present_tab = world.spawn_empty().id();
    let present_stack_tab = world.spawn_empty().id();

    let state = restore_state(vec![SavedWorkspace {
        workspace_id: TEST_WORKSPACE_ID,
        display_id: Some(TEST_DISPLAY_ID),
        active_virtual_index: Some(1),
        strips: vec![
            SavedStrip {
                view: None,
                virtual_index: 0,
                columns: vec![SavedColumn::Single(saved_window(
                    10,
                    110,
                    "com.example.missing",
                    "Missing",
                ))],
            },
            SavedStrip {
                view: None,
                virtual_index: 1,
                columns: vec![
                    SavedColumn::Tabs(vec![
                        saved_window(11, 111, "com.example.missing", "Missing Tab"),
                        saved_window(12, 112, "com.example.editor", "Editor"),
                    ]),
                    SavedColumn::Stack(vec![
                        SavedStackItem::Single(saved_window(
                            13,
                            113,
                            "com.example.missing",
                            "Missing Stack",
                        )),
                        SavedStackItem::Tabs(vec![
                            saved_window(14, 114, "com.example.terminal", "Terminal"),
                            saved_window(15, 115, "com.example.missing", "Missing Stack Tab"),
                        ]),
                    ]),
                ],
            },
        ],
    }]);
    let current = vec![
        current_window(present_tab, 12, 112, "com.example.editor", "Editor"),
        current_window(
            present_stack_tab,
            14,
            114,
            "com.example.terminal",
            "Terminal",
        ),
    ];

    let plan = RestorePlanner::new(&state).plan(&current);

    assert_eq!(plan.strips.len(), 1);
    assert_eq!(plan.strips[0].workspace_id, TEST_WORKSPACE_ID);
    assert_eq!(plan.strips[0].display_id, Some(TEST_DISPLAY_ID));
    assert_eq!(plan.strips[0].virtual_index, 1);
    assert_eq!(
        plan.active_virtual_by_workspace.get(&TEST_WORKSPACE_ID),
        Some(&1)
    );
    assert_eq!(
        plan.strips[0].columns,
        vec![
            PlannedColumn::Single(present_tab),
            PlannedColumn::Single(present_stack_tab),
        ]
    );
    assert_eq!(
        plan.consumed_entities,
        [present_tab, present_stack_tab].into_iter().collect()
    );
    assert_eq!(plan.ignored_missing_windows, 4);
    assert_eq!(plan.skipped_ambiguous_matches, 0);
}

#[test]
fn restore_plan_prefers_later_hard_match_over_earlier_fallback_match() {
    use crate::ecs::restore::{PlannedColumn, RestorePlanner};

    let mut world = World::new();
    let current_x = world.spawn_empty().id();
    let saved_a = saved_window(20, 120, "com.example.notes", "Daily Notes");
    let saved_b = saved_window(21, 121, "com.example.notes", "Daily Notes");
    let state = restore_state(vec![SavedWorkspace {
        workspace_id: TEST_WORKSPACE_ID,
        display_id: Some(TEST_DISPLAY_ID),
        active_virtual_index: Some(0),
        strips: vec![
            SavedStrip {
                view: None,
                virtual_index: 0,
                columns: vec![SavedColumn::Single(saved_a)],
            },
            SavedStrip {
                view: None,
                virtual_index: 1,
                columns: vec![SavedColumn::Single(saved_b)],
            },
        ],
    }]);
    let current = vec![current_window(
        current_x,
        21,
        121,
        "com.example.notes",
        "Daily Notes",
    )];

    let plan = RestorePlanner::new(&state).plan(&current);

    assert_eq!(plan.strips.len(), 1);
    assert_eq!(plan.strips[0].virtual_index, 1);
    assert_eq!(
        plan.strips[0].columns,
        vec![PlannedColumn::Single(current_x)]
    );
    assert_eq!(plan.consumed_entities, [current_x].into_iter().collect());
    assert_eq!(plan.ignored_missing_windows, 1);
    assert_eq!(plan.skipped_ambiguous_matches, 0);
}

#[test]
fn restore_plan_skips_ambiguous_fallback_match() {
    use crate::ecs::restore::{CurrentWindowIdentity, RestorePlanner};

    let mut world = World::new();
    let first = world.spawn_empty().id();
    let second = world.spawn_empty().id();
    let saved = saved_window(20, 120, "com.example.notes", "Daily Notes");
    let state = restore_state(vec![SavedWorkspace {
        workspace_id: TEST_WORKSPACE_ID,
        display_id: None,
        active_virtual_index: Some(0),
        strips: vec![SavedStrip {
            view: None,
            virtual_index: 0,
            columns: vec![SavedColumn::Single(saved)],
        }],
    }]);
    let current = vec![
        CurrentWindowIdentity::fallback_only(first, "com.example.notes", "Daily Notes"),
        CurrentWindowIdentity::fallback_only(second, "com.example.notes", "Daily Notes"),
    ];

    let plan = RestorePlanner::new(&state).plan(&current);

    assert!(plan.strips.is_empty(), "{:?}", plan.strips);
    assert!(plan.active_virtual_by_workspace.is_empty());
    assert!(plan.consumed_entities.is_empty());
    assert_eq!(plan.ignored_missing_windows, 0);
    assert_eq!(plan.skipped_ambiguous_matches, 1);
}

#[test]
fn restore_plan_expands_live_tab_groups_without_missing_or_fallback_steal() {
    use bevy::ecs::entity::EntityHashMap;

    use crate::ecs::restore::{PlannedColumn, PlannedStackItem, RestorePlanner};

    let mut world = World::new();
    let active_tab = world.spawn_empty().id();
    let bg_tab = world.spawn_empty().id();
    let unrelated_same_title = world.spawn_empty().id();
    let stack_a = world.spawn_empty().id();
    let stack_b = world.spawn_empty().id();
    let stack_c = world.spawn_empty().id();
    let fs_a = world.spawn_empty().id();
    let fs_b = world.spawn_empty().id();

    let saved_active = saved_window(80, 1509, "com.mitchellh.ghostty", "~");
    let saved_bg = saved_window(36735, 1509, "com.mitchellh.ghostty", "~/Downloads");
    let saved_stack_a = saved_window(10, 1509, "com.mitchellh.ghostty", "A");
    let saved_stack_b = saved_window(11, 1509, "com.mitchellh.ghostty", "B");
    let saved_stack_c = saved_window(12, 1509, "com.mitchellh.ghostty", "C");
    let saved_fs_a = saved_window(20, 1509, "com.mitchellh.ghostty", "FS");

    let state = restore_state(vec![SavedWorkspace {
        workspace_id: TEST_WORKSPACE_ID,
        display_id: Some(TEST_DISPLAY_ID),
        active_virtual_index: Some(0),
        strips: vec![
            SavedStrip {
                view: None,
                virtual_index: 0,
                columns: vec![
                    SavedColumn::Single(saved_bg),
                    SavedColumn::Single(saved_active),
                    SavedColumn::Stack(vec![
                        SavedStackItem::Single(saved_stack_a),
                        SavedStackItem::Single(saved_stack_b),
                        SavedStackItem::Single(saved_stack_c),
                    ]),
                ],
            },
            SavedStrip {
                view: None,
                virtual_index: 1,
                columns: vec![SavedColumn::Fullscreen(saved_fs_a)],
            },
        ],
    }]);

    let current = vec![
        current_window(active_tab, 80, 1509, "com.mitchellh.ghostty", "~"),
        current_window(bg_tab, 36735, 1509, "com.mitchellh.ghostty", "~/Downloads"),
        current_window(
            unrelated_same_title,
            99999,
            1509,
            "com.mitchellh.ghostty",
            "~",
        ),
        current_window(stack_a, 10, 1509, "com.mitchellh.ghostty", "A"),
        current_window(stack_b, 11, 1509, "com.mitchellh.ghostty", "B"),
        current_window(stack_c, 12, 1509, "com.mitchellh.ghostty", "C"),
        current_window(fs_a, 20, 1509, "com.mitchellh.ghostty", "FS"),
        current_window(fs_b, 21, 1509, "com.mitchellh.ghostty", "FS tab 2"),
    ];

    let mut live_tabs = EntityHashMap::default();
    for pair in [[active_tab, bg_tab], [stack_a, stack_b], [fs_a, fs_b]] {
        live_tabs.insert(pair[0], pair.to_vec());
        live_tabs.insert(pair[1], pair.to_vec());
    }

    let plan = RestorePlanner::new(&state)
        .with_live_tabs(live_tabs, false)
        .plan(&current);

    assert_eq!(plan.strips.len(), 2);
    assert_eq!(
        plan.strips[0].columns,
        vec![
            PlannedColumn::Tabs(vec![active_tab, bg_tab]),
            PlannedColumn::Stack(vec![
                PlannedStackItem::Tabs(vec![stack_a, stack_b]),
                PlannedStackItem::Single(stack_c),
            ]),
        ]
    );
    assert_eq!(
        plan.strips[1].columns,
        vec![PlannedColumn::Tabs(vec![fs_a, fs_b])]
    );
    assert!(
        !plan.consumed_entities.contains(&unrelated_same_title),
        "already-grouped tab sibling must not fall back onto an unrelated same-title window"
    );
    assert_eq!(plan.ignored_missing_windows, 0);
    assert_eq!(plan.skipped_ambiguous_matches, 0);
}

#[test]
fn restore_plan_respects_trust_saved_tabs_flag() {
    use bevy::ecs::entity::EntityHashMap;

    use crate::ecs::restore::{PlannedColumn, PlannedStackItem, RestorePlanner};

    let mut world = World::new();
    let e0 = world.spawn_empty().id();
    let e1 = world.spawn_empty().id();
    let e2 = world.spawn_empty().id();
    let e3 = world.spawn_empty().id();
    let s0 = saved_window(1, 100, "com.example.term", "One");
    let s1 = saved_window(2, 100, "com.example.term", "Two");
    let s2 = saved_window(3, 100, "com.example.term", "Three");
    let s3 = saved_window(4, 100, "com.example.term", "Four");

    let state = restore_state(vec![SavedWorkspace {
        workspace_id: TEST_WORKSPACE_ID,
        display_id: Some(TEST_DISPLAY_ID),
        active_virtual_index: Some(0),
        strips: vec![SavedStrip {
            view: None,
            virtual_index: 0,
            columns: vec![
                SavedColumn::Tabs(vec![s0, s1]),
                SavedColumn::Stack(vec![SavedStackItem::Tabs(vec![s2, s3])]),
            ],
        }],
    }]);
    let current = vec![
        current_window(e0, 1, 100, "com.example.term", "One"),
        current_window(e1, 2, 100, "com.example.term", "Two"),
        current_window(e2, 3, 100, "com.example.term", "Three"),
        current_window(e3, 4, 100, "com.example.term", "Four"),
    ];

    // Live setup restore (`trust_saved_tabs = false`) does not invent Tabs for
    // detached windows.
    let setup_plan = RestorePlanner::new(&state)
        .with_live_tabs(EntityHashMap::default(), false)
        .plan(&current);
    assert_eq!(
        setup_plan.strips[0].columns,
        vec![
            PlannedColumn::Single(e0),
            PlannedColumn::Single(e1),
            PlannedColumn::Stack(vec![
                PlannedStackItem::Single(e2),
                PlannedStackItem::Single(e3),
            ]),
        ]
    );

    // Cold startup restore (`trust_saved_tabs = true`) still reconstructs saved
    // native tab groups.
    let startup_plan = RestorePlanner::new(&state)
        .with_live_tabs(EntityHashMap::default(), true)
        .plan(&current);
    assert_eq!(
        startup_plan.strips[0].columns,
        vec![
            PlannedColumn::Tabs(vec![e0, e1]),
            PlannedColumn::Tabs(vec![e2, e3]),
        ]
    );
}

fn restore_state(workspaces: Vec<SavedWorkspace>) -> PaneruState {
    test_saved_state(Vec::new(), workspaces)
}

fn saved_window(window_id: WinID, pid: Pid, bundle_id: &str, title: &str) -> SavedWindow {
    test_saved_window_for(window_id, pid, bundle_id, title)
}

fn current_window(
    entity: Entity,
    window_id: WinID,
    pid: Pid,
    bundle_id: &str,
    title: &str,
) -> CurrentWindowIdentity {
    CurrentWindowIdentity {
        entity,
        window_id,
        pid,
        bundle_id: bundle_id.to_string(),
        title: title.to_string(),
        identifier: "main".to_string(),
        role: "AXWindow".to_string(),
        subrole: "AXStandardWindow".to_string(),
        workspace_id: None,
    }
}

/// A tiled window reports the share it was given; a floating one none.
#[test]
fn test_query_state_reports_a_tiled_windows_width_share() {
    use crate::commands::Operation;
    use crate::tests::{TestHarness, find_window_entity};

    let mut harness = TestHarness::new().with_windows(2);
    harness.app.update();
    let world = harness.world();
    let entity = find_window_entity(1, world);
    world.entity_mut(entity).insert(crate::ecs::WidthRatio(0.3));

    let state = extract_query_state(world).expect("query state extraction");
    let shares: Vec<(i32, Option<f64>)> = state
        .virtual_workspaces
        .iter()
        .flat_map(|workspace| &workspace.windows)
        .map(|window| (window.window_id, window.width_share))
        .collect();
    assert!(shares.contains(&(1, Some(0.3))), "{shares:?}");

    // Non-finite or non-positive shares are omitted so JSON / MessagePack
    // clients never receive NaN or Infinity.
    let world = harness.world();
    world
        .entity_mut(entity)
        .insert(crate::ecs::WidthRatio(f64::INFINITY));
    let state = extract_query_state(world).expect("query state extraction");
    let non_finite = state
        .virtual_workspaces
        .iter()
        .flat_map(|workspace| &workspace.windows)
        .find(|window| window.window_id == 1)
        .expect("window 1 present");
    assert_eq!(non_finite.width_share, None);

    harness.mock_state.focus_window(1);
    harness.advance(std::time::Duration::from_millis(500));
    harness
        .world()
        .write_message(window_command(Operation::Manage));
    harness.advance(std::time::Duration::from_millis(500));
    let state = extract_query_state(harness.world()).expect("query state extraction");
    let floating = state
        .virtual_workspaces
        .iter()
        .flat_map(|workspace| &workspace.windows)
        .find(|window| window.window_id == 1)
        .expect("the window is still reported");
    assert!(floating.floating);
    assert_eq!(floating.width_share, None);
}

#[test]
fn test_query_state_contract_exposes_active_virtual_workspace_and_windows() {
    use crate::tests::harness::TestHarness;

    let mut harness = TestHarness::new().with_windows(1);

    harness.app.update();

    let world = harness.world();
    let mut active_display_query =
        world.query_filtered::<Entity, With<crate::ecs::ActiveDisplayMarker>>();
    let display_entity = active_display_query
        .single(world)
        .expect("active display should exist");
    world.spawn((
        LayoutStrip::new(TEST_WORKSPACE_ID, 2),
        ChildOf(display_entity),
    ));

    let state = extract_query_state(world).expect("query state extraction");

    assert_eq!(state.version, 1);
    assert_eq!(state.active.virtual_workspace_number, Some(1));
    assert_eq!(state.active.native_workspace_id, Some(TEST_WORKSPACE_ID));
    assert_eq!(state.active.focused_window_id, Some(0));
    assert_eq!(state.active.focused_bundle_id.as_deref(), Some("test"));
    assert_eq!(state.virtual_workspaces.len(), 3);
    assert_eq!(state.virtual_workspaces[0].number, 1);
    assert!(state.virtual_workspaces[0].active);
    assert_eq!(state.virtual_workspaces[0].windows.len(), 1);
    assert_eq!(state.virtual_workspaces[0].windows[0].window_id, 0);
    assert_eq!(state.virtual_workspaces[0].windows[0].bundle_id, "test");
    assert!(state.virtual_workspaces[0].windows[0].presence.focused);
    assert_eq!(state.virtual_workspaces[1].number, 2);
    assert!(
        state.virtual_workspaces[1].windows.is_empty(),
        "{:?}",
        state.virtual_workspaces[1].windows
    );
    assert_eq!(state.virtual_workspaces[2].number, 3);
    assert!(
        state.virtual_workspaces[2].windows.is_empty(),
        "{:?}",
        state.virtual_workspaces[2].windows
    );

    let json = serde_json::to_value(&state).expect("query state should serialize");
    assert_eq!(json["active"]["virtual_workspace_number"], 1);
    assert_eq!(
        json["virtual_workspaces"][0]["windows"][0]["bundle_id"],
        "test"
    );
}

#[test]
fn test_query_state_exposes_window_role_and_subrole() {
    use crate::tests::harness::TestHarness;

    let mut harness = TestHarness::new()
        .with_windows(1)
        .with_window(1, |window| window.subrole = "AXDialog".to_string())
        // An empty mock subrole models a window without an `AXSubrole` attribute.
        .with_window(2, |window| window.subrole = String::new());

    harness.app.update();

    let state = extract_query_state(harness.world()).expect("query state extraction");
    let windows = &state.virtual_workspaces[0].windows;
    let window = |id| {
        windows
            .iter()
            .find(|window| window.window_id == id)
            .unwrap_or_else(|| panic!("window {id} missing from query state"))
    };

    assert_eq!(window(0).role.as_deref(), Some("AXWindow"));
    assert_eq!(window(0).subrole.as_deref(), Some("AXStandardWindow"));
    assert_eq!(window(1).role.as_deref(), Some("AXWindow"));
    assert_eq!(window(1).subrole.as_deref(), Some("AXDialog"));
    assert_eq!(window(2).role.as_deref(), Some("AXWindow"));
    assert_eq!(window(2).subrole, None);

    let json = serde_json::to_value(&state).expect("query state should serialize");
    let json_window = |id: i32| {
        json["virtual_workspaces"][0]["windows"]
            .as_array()
            .expect("windows array")
            .iter()
            .find(|window| window["window_id"] == id)
            .unwrap_or_else(|| panic!("window {id} missing from JSON"))
            .clone()
    };
    assert_eq!(json_window(1)["role"], "AXWindow");
    assert_eq!(json_window(1)["subrole"], "AXDialog");
    assert!(json_window(2)["subrole"].is_null());
}

#[test]
fn test_query_state_includes_floating_windows() {
    use crate::commands::Operation;
    use crate::tests::harness::TestHarness;

    let mut harness = TestHarness::new().with_windows(1);
    harness.app.update();
    harness
        .app
        .world_mut()
        .write_message(window_command(Operation::Manage));
    harness.app.update();

    let state = extract_query_state(harness.world()).expect("query state extraction");

    assert_eq!(state.active.focused_window_id, Some(0));
    assert_eq!(state.virtual_workspaces[0].windows.len(), 1);
    assert!(state.virtual_workspaces[0].windows[0].presence.focused);
    assert!(state.virtual_workspaces[0].windows[0].floating);
    assert_eq!(state.virtual_workspaces[0].windows[0].column, None);
    assert_eq!(state.virtual_workspaces[0].windows[0].row, None);
}

#[test]
fn test_query_state_reports_each_tiled_window_column_and_row() {
    use crate::tests::harness::TestHarness;

    let mut harness = TestHarness::new().with_windows(3);
    harness.app.update();

    let world = harness.world();
    let mut strips = world.query_filtered::<&mut LayoutStrip, With<ActiveWorkspaceMarker>>();
    let mut strip = strips.single_mut(world).expect("active workspace");
    let last = strip.all_windows()[2];
    strip
        .stack(last, crate::commands::Side::West)
        .expect("the last column stacks onto its neighbour");

    let state = extract_query_state(world).expect("query state extraction");
    let positions = state.virtual_workspaces[0]
        .windows
        .iter()
        .map(|window| (window.column, window.row))
        .collect::<Vec<_>>();

    assert_eq!(
        positions,
        vec![(Some(0), Some(0)), (Some(1), Some(0)), (Some(1), Some(1))],
        "a stacked window shares its column and sits in the row below"
    );
}

#[test]
fn test_query_state_reports_a_stack_shown_as_tabs() {
    use crate::tests::harness::TestHarness;

    let mut harness = TestHarness::new().with_windows(3);
    harness.app.update();

    let world = harness.world();
    let mut strips = world.query_filtered::<&mut LayoutStrip, With<ActiveWorkspaceMarker>>();
    let mut strip = strips.single_mut(world).expect("active workspace");
    let last = strip.all_windows()[2];
    strip
        .stack(last, crate::commands::Side::West)
        .expect("the last column stacks onto its neighbour");
    let tabbed = |world: &mut World| {
        extract_query_state(world)
            .expect("query state extraction")
            .virtual_workspaces[0]
            .windows
            .iter()
            .map(|window| window.tabbed)
            .collect::<Vec<_>>()
    };
    assert_eq!(tabbed(world), vec![false, false, false], "a split stack");

    let mut strip = strips.single_mut(world).expect("active workspace");
    assert_eq!(strip.toggle_tabbed_display(last), Some(true));
    assert_eq!(
        tabbed(world),
        vec![false, true, true],
        "every window of the stack, and only those, is shown as a tab"
    );

    let mut strip = strips.single_mut(world).expect("active workspace");
    assert_eq!(strip.toggle_tabbed_display(last), Some(false));
    assert_eq!(tabbed(world), vec![false, false, false], "split again");
}

#[test]
fn test_query_state_assigns_float_only_to_active_row() {
    use crate::commands::Operation;
    use crate::tests::harness::TestHarness;

    let mut harness = TestHarness::new().with_windows(1);
    harness.app.update();
    harness
        .app
        .world_mut()
        .write_message(window_command(Operation::Manage));
    harness.app.update();

    let world = harness.world();
    let display_entity = world
        .query_filtered::<Entity, With<ActiveDisplayMarker>>()
        .single(world)
        .expect("active display");
    let active_strip_entity = world
        .query_filtered::<Entity, With<ActiveWorkspaceMarker>>()
        .single(world)
        .expect("active workspace");
    world
        .entity_mut(active_strip_entity)
        .remove::<SelectedVirtualMarker>();
    world.spawn((
        LayoutStrip::new(TEST_WORKSPACE_ID, 1),
        ChildOf(display_entity),
        SelectedVirtualMarker,
    ));

    let state = extract_query_state(world).expect("query state extraction");
    let occurrences = state
        .virtual_workspaces
        .iter()
        .flat_map(|workspace| &workspace.windows)
        .filter(|window| window.window_id == 0)
        .count();
    let active = state
        .virtual_workspaces
        .iter()
        .find(|workspace| workspace.active)
        .expect("active workspace state");

    assert_eq!(occurrences, 1);
    assert_eq!(active.windows[0].window_id, 0);
}

#[test]
fn test_query_state_shown_is_the_row_each_space_shows() {
    use crate::tests::EXT_WORKSPACE_ID;
    use crate::tests::harness::TestHarness;

    let mut harness = TestHarness::new().with_windows(1);
    harness.app.update();

    let world = harness.world();
    let display_entity = world
        .query_filtered::<Entity, With<ActiveDisplayMarker>>()
        .single(world)
        .expect("active display");
    let (active_strip_entity, active_index) = world
        .query_filtered::<(Entity, &LayoutStrip), With<ActiveWorkspaceMarker>>()
        .single(world)
        .map(|(entity, strip)| (entity, strip.virtual_index))
        .expect("active workspace");

    // On the focused space, a selection that has moved off the active row
    // leaves the active row the one shown.
    world
        .entity_mut(active_strip_entity)
        .remove::<SelectedVirtualMarker>();
    world.spawn((
        LayoutStrip::new(TEST_WORKSPACE_ID, active_index + 1),
        ChildOf(display_entity),
        SelectedVirtualMarker,
    ));
    // A space without focus shows its selected row, not its lowest-numbered.
    for index in 0..3 {
        let mut strip = world.spawn((
            LayoutStrip::new(EXT_WORKSPACE_ID, index),
            ChildOf(display_entity),
        ));
        if index == 2 {
            strip.insert(SelectedVirtualMarker);
        }
    }

    let state = extract_query_state(world).expect("query state extraction");
    let shown = |space: u64, number: u32| {
        state
            .virtual_workspaces
            .iter()
            .find(|row| row.native_workspace_id == space && row.number == number)
            .unwrap_or_else(|| panic!("row {space}/{number} missing from the query state"))
            .shown
    };

    assert!(shown(TEST_WORKSPACE_ID, active_index + 1), "the active row");
    assert!(
        !shown(TEST_WORKSPACE_ID, active_index + 2),
        "selected, not active"
    );
    assert!(
        !shown(EXT_WORKSPACE_ID, 1),
        "parked, though lowest-numbered"
    );
    assert!(!shown(EXT_WORKSPACE_ID, 2), "parked");
    assert!(
        shown(EXT_WORKSPACE_ID, 3),
        "selected on a space without focus"
    );
}

#[test]
fn test_query_state_tolerates_workspace_query_failure() {
    use crate::config::{Config, MainOptions, WindowParams};
    use crate::tests::harness::TestHarness;

    let mut params = WindowParams::new(".*", Some("test".to_string()));
    params.floating = Some(true);
    let config: Config = (MainOptions::default(), vec![params]).into();
    let mut harness = TestHarness::new()
        .with_config(config)
        .with_windows(1)
        .with_workspace_window(1, TEST_WORKSPACE_ID, |_| {});
    harness.app.update();
    harness.app.update();

    harness
        .mock_state
        .fail_membership_reads(TEST_WORKSPACE_ID, u16::MAX);

    let state =
        extract_query_state(harness.world()).expect("query state should survive workspace failure");
    assert_eq!(state.virtual_workspaces.len(), 1);

    let set =
        extract_window_set(harness.world()).expect("window set should survive workspace failure");
    assert_eq!(set.displays().len(), 1);
}

#[test]
fn test_query_state_includes_configured_floating_windows() {
    use crate::config::{Config, MainOptions, WindowParams};
    use crate::tests::harness::TestHarness;

    let mut params = WindowParams::new(".*", Some("test".to_string()));
    params.floating = Some(true);
    let config: Config = (MainOptions::default(), vec![params]).into();
    let mut harness = TestHarness::new().with_config(config).with_windows(1);
    harness.app.update();
    harness.app.update();

    let state = extract_query_state(harness.world()).expect("query state extraction");

    assert_eq!(state.virtual_workspaces[0].windows.len(), 1);
    assert!(state.virtual_workspaces[0].windows[0].floating);
}

#[test]
fn test_query_state_tracks_float_after_virtual_workspace_is_reaped() {
    use crate::commands::Operation;
    use crate::config::{Config, MainOptions};
    use crate::tests::harness::TestHarness;

    let config: Config = (
        MainOptions {
            reap_empty_workspaces: Some(true),
            ..Default::default()
        },
        vec![],
    )
        .into();

    let mut harness = TestHarness::new()
        .with_config(config)
        .with_display(
            TEST_DISPLAY_ID,
            IRect::new(0, 0, TEST_DISPLAY_WIDTH, TEST_DISPLAY_HEIGHT),
            vec![TEST_WORKSPACE_ID, TEST_WORKSPACE_ID + 1],
        )
        .with_windows(1);

    harness.settle();
    harness.run_cmd(Operation::Manage);
    harness.run_cmd(Operation::VirtualAdd);
    harness.settle();

    {
        let state = extract_query_state(harness.world()).expect("query state extraction");
        let active = state
            .virtual_workspaces
            .iter()
            .find(|workspace| workspace.active)
            .expect("active virtual workspace");

        assert_eq!(state.active.virtual_workspace_number, Some(1));
        assert!(
            !state.virtual_workspaces.iter().any(|workspace| {
                workspace.native_workspace_id == TEST_WORKSPACE_ID && workspace.number == 2
            }),
            "the empty desktop that the user left is gone"
        );
        assert_eq!(active.windows.len(), 1);
        assert!(active.windows[0].presence.visible);
        assert!(active.windows[0].floating);
    }

    harness.settle();
    harness
        .mock_state
        .update_window(0, |window| window.workspace_id = TEST_WORKSPACE_ID + 1);
    let moved = extract_query_state(harness.world()).expect("query state extraction");
    let original_workspace = moved
        .virtual_workspaces
        .iter()
        .find(|workspace| workspace.native_workspace_id == TEST_WORKSPACE_ID)
        .expect("original native workspace");
    let live_workspace = moved
        .virtual_workspaces
        .iter()
        .find(|workspace| workspace.native_workspace_id == TEST_WORKSPACE_ID + 1)
        .expect("live native workspace");

    assert!(
        original_workspace.windows.is_empty(),
        "{:?}",
        original_workspace.windows
    );
    assert_eq!(live_workspace.windows.len(), 1);
    assert!(live_workspace.windows[0].floating);
}

/// A query lists every desktop of a Space with its windows. A window of a hidden
/// one is on no screen, however much of it shows in the corner, and belongs to
/// the display of its desktop.
#[test]
fn a_query_lists_hidden_desktops_and_no_parked_window_is_on_screen() {
    use super::virtual_workspaces::{focus_window, run};
    use super::{EXT_DISPLAY_HEIGHT, EXT_DISPLAY_ID, EXT_DISPLAY_WIDTH, EXT_WORKSPACE_ID};

    let right = IRect::new(
        TEST_DISPLAY_WIDTH,
        0,
        TEST_DISPLAY_WIDTH + EXT_DISPLAY_WIDTH,
        EXT_DISPLAY_HEIGHT,
    );
    let mut harness = TestHarness::new()
        .with_display(EXT_DISPLAY_ID, right, vec![EXT_WORKSPACE_ID])
        .with_windows(3);
    harness.settle();
    run(&mut harness, "virtualadd");
    run(&mut harness, "virtual first");
    focus_window(&mut harness, 2);
    run(&mut harness, "virtualmove south");

    let desktops = |harness: &mut TestHarness| {
        let state = extract_query_state(harness.world()).expect("query state extraction");
        let mut on_screen = state
            .on_screen()
            .iter()
            .map(|w| w.window_id)
            .collect::<Vec<_>>();
        on_screen.sort_unstable();
        let rows = state
            .virtual_workspaces
            .iter()
            .filter(|row| row.native_workspace_id == TEST_WORKSPACE_ID)
            .map(|row| {
                let mut ids = row.windows.iter().map(|w| w.window_id).collect::<Vec<_>>();
                ids.sort_unstable();
                for window in &row.windows {
                    assert_eq!(window.display_id, Some(TEST_DISPLAY_ID));
                }
                (row.number, row.active, row.shown, ids)
            })
            .collect::<Vec<_>>();
        let scripted = extract_window_set(harness.world()).expect("window set extraction");
        let mut visible = scripted
            .windows()
            .filter(|window| window.presence.visible)
            .map(|window| window.id)
            .collect::<Vec<_>>();
        visible.sort_unstable();
        assert_eq!(visible, on_screen, "a script sees the same");
        (state.active.virtual_workspace_number, rows, on_screen)
    };
    assert_eq!(
        desktops(&mut harness),
        (
            Some(2),
            vec![(1, false, false, vec![0, 1]), (2, true, true, vec![2])],
            vec![2]
        )
    );
    run(&mut harness, "virtual first");
    assert_eq!(
        desktops(&mut harness),
        (
            Some(1),
            vec![(1, true, true, vec![0, 1]), (2, false, false, vec![2])],
            vec![0, 1]
        )
    );
}

/// Builds the `WindowSet` a Lua handler would be given, from the live world.
fn extract_window_set(
    world: &mut World,
) -> crate::errors::Result<crate::types::windowset::WindowSet> {
    use crate::ecs::state::QueryStateParams;

    let mut system_state: SystemState<QueryStateParams> = SystemState::new(world);
    let params = system_state.get(world)?;
    Ok(params.extract_window_set())
}

#[test]
fn test_window_set_keeps_the_column_structure_a_flat_query_loses() {
    use crate::tests::harness::TestHarness;
    use crate::types::windowset::ColumnKind;

    let mut harness = TestHarness::new().with_windows(3);
    harness.app.update();

    let set = extract_window_set(harness.world()).expect("window set extraction");

    assert_eq!(set.displays().len(), 1);
    let display = &set.displays()[0];
    assert_eq!(display.id, TEST_DISPLAY_ID);
    assert!(display.active);

    let workspace = set.current().expect("an active workspace");
    assert_eq!(workspace.number, 1);
    assert_eq!(workspace.native_id, TEST_WORKSPACE_ID);
    assert_eq!(
        workspace.columns.len(),
        3,
        "three unstacked windows are three columns"
    );
    for column in workspace.columns.iter() {
        assert_eq!(column.kind, ColumnKind::Single);
        assert_eq!(column.windows.len(), 1);
    }

    // ...and that structure is what makes adjacency answerable at all.
    let leftmost = workspace.columns[0].top().expect("a window").id;
    let middle = workspace.columns[1].top().expect("a window").id;
    assert_eq!(set.east(leftmost), Some(middle));
    assert_eq!(set.west(middle), Some(leftmost));
    assert_eq!(set.column_of(middle), Some(1));
}

#[test]
fn test_window_set_reports_focus_and_window_identity() {
    use crate::tests::harness::TestHarness;

    let mut harness = TestHarness::new().with_windows(2);
    harness.app.update();

    let set = extract_window_set(harness.world()).expect("window set extraction");

    let focused = set.focused().expect("something should be focused");
    let window = set
        .window(focused)
        .expect("the focused window is in the set");
    assert!(window.presence.focused);
    assert!(window.managed, "a tiled window is managed");
    assert!(!window.floating);
    assert_eq!(window.bundle_id, "test");
    assert!(window.frame.is_some(), "a laid-out window has a frame");
    assert_eq!(
        set.windows()
            .filter(|window| window.presence.focused)
            .count(),
        1,
        "exactly one window is focused"
    );
}

#[test]
fn test_window_set_marks_floating_windows_outside_the_strip() {
    use crate::commands::Operation;
    use crate::tests::harness::TestHarness;

    let mut harness = TestHarness::new().with_windows(1);
    harness.app.update();
    harness
        .app
        .world_mut()
        .write_message(window_command(Operation::Manage));
    harness.app.update();

    let set = extract_window_set(harness.world()).expect("window set extraction");
    let workspace = set.current().expect("an active workspace");

    assert!(
        workspace.columns.is_empty(),
        "a floating window holds no column, even though the strip still tracks it"
    );
    assert_eq!(workspace.floating.len(), 1);
    assert!(workspace.floating[0].floating);
    assert!(!workspace.floating[0].managed);
}

#[test]
fn test_layout_ops_apply_to_the_named_window_not_the_focused_one() {
    use crate::commands::Command;
    use crate::tests::harness::TestHarness;
    use crate::types::windowset::LayoutOp;

    let mut harness = TestHarness::new().with_windows(3);
    harness.app.update();

    let before = extract_window_set(harness.world()).expect("window set extraction");
    let workspace = before.current().expect("an active workspace");
    let order: Vec<i32> = workspace
        .columns
        .iter()
        .filter_map(|column| column.top().map(|window| window.id))
        .collect();
    assert_eq!(order.len(), 3);
    let focused = before.focused().expect("something is focused");

    // Swap the two windows that are *not* focused: every existing command
    // handler would have acted on the focused one instead.
    let (left, right) = (order[1], order[2]);
    assert!(
        left != focused && right != focused,
        "swapping unfocused windows"
    );

    harness.app.world_mut().write_message(Event::Command {
        command: Command::Layout(vec![LayoutOp::Swap(left, right)]),
    });
    harness.app.update();
    harness.app.update();

    let after = extract_window_set(harness.world()).expect("window set extraction");
    let swapped: Vec<i32> = after
        .current()
        .expect("an active workspace")
        .columns
        .iter()
        .filter_map(|column| column.top().map(|window| window.id))
        .collect();
    assert_eq!(swapped, vec![order[0], right, left]);
    assert_eq!(after.focused(), Some(focused), "the focus did not move");
}

#[test]
fn test_layout_op_place_reorders_and_ignores_invalid_destinations() {
    use crate::commands::Command;
    use crate::types::windowset::LayoutOp;

    let mut harness = TestHarness::new().with_windows(3);
    harness.app.update();
    let layout = |harness: &mut TestHarness| {
        let state = extract_window_set(harness.world()).unwrap();
        let columns = state
            .current()
            .unwrap()
            .columns
            .iter()
            .map(|column| column.top().unwrap().id)
            .collect::<Vec<_>>();
        (columns, state.focused())
    };
    let (before, focused) = layout(&mut harness);
    let window = before[0];
    for (workspace, index) in [(1, 2), (2, 0), (1, 3), (0, 0)] {
        harness.world().write_message(Event::Command {
            command: Command::Layout(vec![LayoutOp::Place {
                window,
                space: TEST_WORKSPACE_ID,
                workspace,
                index,
            }]),
        });
        harness.app.update();
        assert_eq!(
            layout(&mut harness),
            (vec![before[1], before[2], window], focused)
        );
    }
}

#[test]
fn test_layout_op_stack_lands_in_the_named_column() {
    use crate::commands::Command;
    use crate::tests::harness::TestHarness;
    use crate::types::windowset::LayoutOp;

    let mut harness = TestHarness::new().with_windows(3);
    harness.app.update();

    let columns = |harness: &mut TestHarness| -> Vec<Vec<i32>> {
        extract_window_set(harness.world())
            .expect("window set extraction")
            .current()
            .expect("an active workspace")
            .columns
            .iter()
            .map(|column| column.windows.iter().map(|window| window.id).collect())
            .collect()
    };
    let before = columns(&mut harness);
    assert_eq!(before.len(), 3);
    let (first, middle, last) = (before[0][0], before[1][0], before[2][0]);

    // Onto the first column, not the middle one that sits to its left: the
    // window set promised the script `onto`'s column, and so should the layout.
    harness.app.world_mut().write_message(Event::Command {
        command: Command::Layout(vec![LayoutOp::Stack {
            window: last,
            onto: first,
            tabs: false,
        }]),
    });
    harness.app.update();
    harness.app.update();

    assert_eq!(columns(&mut harness), vec![vec![first, last], vec![middle]]);
}

#[test]
fn test_layout_op_stack_onto_fullscreen_column_leaves_window_in_place() {
    use crate::commands::Command;
    use crate::ecs::ActiveWorkspaceMarker;
    use crate::tests::harness::{TestHarness, find_window_entity};
    use crate::types::windowset::LayoutOp;

    let mut harness = TestHarness::new().with_windows(3);
    harness.app.update();

    let columns = |harness: &mut TestHarness| -> Vec<Vec<i32>> {
        extract_window_set(harness.world())
            .expect("window set extraction")
            .current()
            .expect("an active workspace")
            .columns
            .iter()
            .map(|column| column.windows.iter().map(|window| window.id).collect())
            .collect()
    };
    let before = columns(&mut harness);
    assert_eq!(before.len(), 3);
    let (first, middle, last) = (before[0][0], before[1][0], before[2][0]);

    let first_entity = find_window_entity(first, harness.world());
    let middle_entity = find_window_entity(middle, harness.world());
    let last_entity = find_window_entity(last, harness.world());
    {
        let world = harness.world();
        let strip_entity = world
            .query_filtered::<Entity, (With<LayoutStrip>, With<ActiveWorkspaceMarker>)>()
            .single(world)
            .expect("active strip");
        let mut strip = world
            .get_mut::<LayoutStrip>(strip_entity)
            .expect("layout strip");
        *strip = LayoutStrip::fullscreen(TEST_WORKSPACE_ID, first_entity);
        strip.append(middle_entity);
        strip.append(last_entity);
    }

    harness.app.world_mut().write_message(Event::Command {
        command: Command::Layout(vec![LayoutOp::Stack {
            window: last,
            onto: first,
            tabs: false,
        }]),
    });
    harness.app.update();
    harness.app.update();

    assert_eq!(
        columns(&mut harness),
        vec![vec![first], vec![middle], vec![last]],
        "refused fullscreen stack must not move `last` next to `first`"
    );
}

#[test]
fn test_layout_ops_skip_a_vanished_window_and_apply_its_neighbours() {
    use crate::commands::Command;
    use crate::tests::harness::TestHarness;
    use crate::types::windowset::LayoutOp;

    let mut harness = TestHarness::new().with_windows(2);
    harness.app.update();

    let before = extract_window_set(harness.world()).expect("window set extraction");
    let live = before.focused().expect("something is focused");
    let gone = 9999;
    assert!(before.window(gone).is_none(), "no such window");

    // The handler ran against a stale snapshot: one of its targets is gone.
    // That op is dropped; the rest of the batch still applies.
    harness.app.world_mut().write_message(Event::Command {
        command: Command::Layout(vec![
            LayoutOp::Focus(gone),
            LayoutOp::SetFloating {
                window: live,
                floating: true,
            },
        ]),
    });
    harness.app.update();
    harness.app.update();

    let after = extract_window_set(harness.world()).expect("window set extraction");
    let workspace = after.current().expect("an active workspace");
    assert!(
        workspace.floating.iter().any(|window| window.id == live),
        "the surviving op applied"
    );
}

#[test]
fn test_set_frame_places_a_floating_window() {
    use crate::commands::Command;
    use crate::tests::harness::TestHarness;
    use crate::types::state::Frame;
    use crate::types::windowset::LayoutOp;

    let mut harness = TestHarness::new().with_windows(1);
    // Let the window settle into the strip first: a window still being added
    // is appended to the layout on the tick it appears, which would undo the
    // float on the very tick that asked for it.
    for _ in 0..3 {
        harness.app.update();
    }

    let before = extract_window_set(harness.world()).expect("window set extraction");
    let window = before.focused().expect("something is focused");

    // xmonad's customFloating: take it out of the layout, then place it.
    let placed = Frame {
        x: 100,
        y: 120,
        width: 640,
        height: 480,
    };
    harness.app.world_mut().write_message(Event::Command {
        command: Command::Layout(vec![
            LayoutOp::SetFloating {
                window,
                floating: true,
            },
            LayoutOp::SetFrame {
                window,
                frame: placed,
            },
        ]),
    });
    // Several ticks: the placement has to survive the layout passes that follow,
    // not just land for one frame.
    for _ in 0..4 {
        harness.app.update();
    }

    let after = extract_window_set(harness.world()).expect("window set extraction");
    let record = after.window(window).expect("the window survived");
    assert!(record.floating, "it should be out of the tiling layout");
    assert_eq!(
        record.frame,
        Some(placed),
        "and sitting exactly where it was put"
    );
}

#[test]
fn test_query_state_reports_live_manual_placement_override() {
    use crate::tests::TestHarness;

    let mut harness = TestHarness::new().with_windows(1);
    harness.settle();
    harness.run_event(Event::WindowFocused { window_id: 0 });

    let before = extract_query_state(harness.world()).expect("query state extraction");
    let before_win = &before.virtual_workspaces[0].windows[0];
    assert_eq!(before_win.manual_override, Some(false));

    harness.run_cmd(crate::commands::Operation::Manage);
    let after = extract_query_state(harness.world()).expect("query state extraction");
    let after_win = &after.virtual_workspaces[0].windows[0];
    assert!(after_win.floating);
    assert_eq!(
        after_win.manual_override,
        Some(true),
        "live ManualPlacementOverride::Float component must surface as manual_override=true in query state"
    );
}

#[test]
fn test_query_state_includes_minimized_tiled_and_floating_windows() {
    use crate::tests::TestHarness;

    let mut harness = TestHarness::new().with_windows(3);
    harness.settle();

    // Float window 2, then minimize both tiled window 0 and floating window 2.
    harness.run_event(Event::WindowFocused { window_id: 2 });
    harness.run_cmd(crate::commands::Operation::Manage);
    harness.mock_state.os_minimize_window(0, true);
    harness.mock_state.os_minimize_window(2, true);
    harness.settle();

    let state = extract_query_state(harness.world()).expect("query state extraction");
    let windows = &state.virtual_workspaces[0].windows;

    let win0 = windows
        .iter()
        .find(|w| w.window_id == 0)
        .expect("minimized tiled window should appear in query state");
    assert!(win0.minimized);
    assert!(!win0.floating);
    assert!(!win0.presence.visible);
    assert!(!win0.presence.focused);
    assert_eq!(win0.column, None);
    assert_eq!(win0.row, None);

    let win1 = windows
        .iter()
        .find(|w| w.window_id == 1)
        .expect("remaining tiled window should still appear");
    assert!(!win1.minimized);
    assert_eq!(win1.column, Some(0));

    let win2 = windows
        .iter()
        .find(|w| w.window_id == 2)
        .expect("minimized floating window should appear in query state");
    assert!(win2.minimized);
    assert!(!win2.floating);
    assert!(!win2.presence.visible);
    assert_eq!(win2.column, None);

    let on_screen_ids: Vec<i32> = state.on_screen().iter().map(|w| w.window_id).collect();
    assert!(
        !on_screen_ids.contains(&0) && !on_screen_ids.contains(&2),
        "minimized windows must never appear in on_screen(), got {on_screen_ids:?}"
    );
}

#[test]
fn test_query_state_reports_column_active_from_focus_history() {
    use crate::commands::{Direction, Operation, Side};
    use crate::tests::harness::TestHarness;

    let mut harness = TestHarness::new().with_windows(3);
    harness.settle();

    // Stack window 1 onto column 0 (windows [0, 1]) while window 2 remains in column 1,
    // leaving window 1 (row 1) as the last-focused window of column 0, then move east to column 1.
    harness.settle();
    harness.run_cmd(Operation::Focus(Direction::East));
    harness.run_cmd(Operation::Stack(Side::West));
    harness.run_cmd(Operation::Focus(Direction::East));
    harness.settle();

    let state = extract_query_state(harness.world()).expect("query state extraction");
    assert_eq!(state.active.focused_window_id, Some(2));
    let windows = &state.virtual_workspaces[0].windows;
    let column_active = |id| {
        windows
            .iter()
            .find(|w| w.window_id == id)
            .unwrap_or_else(|| panic!("window {id} missing"))
            .column_active
    };

    assert_eq!(
        column_active(0),
        Some(false),
        "inactive top row of unfocused stack must report column_active = false"
    );
    assert_eq!(
        column_active(1),
        Some(true),
        "last-focused row of unfocused stack must report column_active = true"
    );
    assert_eq!(
        column_active(2),
        Some(true),
        "focused single-window column must report column_active = true"
    );
}

fn apply_ops(
    harness: &mut TestHarness,
    ops: Vec<crate::types::windowset::LayoutOp>,
) -> crate::types::wire::Response {
    let (tx, rx) = apply_reply_channel();
    harness.world().write_message(Event::Apply {
        ops,
        respond_to: tx,
    });
    harness.app.update();
    rx.try_recv().expect("Event::Apply reply")
}

#[test]
fn test_apply_event_returns_ordered_outcomes_and_continues_past_refusals() {
    use bevy::ecs::message::Messages;

    use crate::ecs::layout_ops::LayoutOpsProcessed;
    use crate::types::windowset::LayoutOp;
    use crate::types::wire::{OpOutcome, Response};

    let mut harness = TestHarness::new().with_windows(3);
    harness.app.update();

    let columns = |harness: &mut TestHarness| -> Vec<Vec<i32>> {
        extract_window_set(harness.world())
            .expect("window set extraction")
            .current()
            .expect("an active workspace")
            .columns
            .iter()
            .map(|column| column.windows.iter().map(|window| window.id).collect())
            .collect()
    };
    let before = columns(&mut harness);
    assert_eq!(before.len(), 3);
    let (w0, w1, w2) = (before[0][0], before[1][0], before[2][0]);

    let mut cursor = harness
        .world()
        .resource::<Messages<LayoutOpsProcessed>>()
        .get_cursor_current();

    // Empty batch returns an empty outcome list and does not notify subscribers.
    assert_eq!(
        apply_ops(&mut harness, Vec::new()),
        Response::Applied(Vec::new())
    );
    assert_eq!(
        cursor
            .read(harness.world().resource::<Messages<LayoutOpsProcessed>>())
            .count(),
        0,
        "empty Apply must not write LayoutOpsProcessed"
    );

    // Mixed batch returns ordered Applied/Refused outcomes and still executes later ops.
    assert_eq!(
        apply_ops(
            &mut harness,
            vec![
                LayoutOp::Swap(w0, w1),
                LayoutOp::Focus(9999),
                LayoutOp::Stack {
                    window: w2,
                    onto: w1,
                    tabs: false,
                },
            ],
        ),
        Response::Applied(vec![
            OpOutcome::Applied,
            OpOutcome::Refused("window 9999 is gone".to_string()),
            OpOutcome::Applied,
        ])
    );
    assert_eq!(
        cursor
            .read(harness.world().resource::<Messages<LayoutOpsProcessed>>())
            .count(),
        1
    );
    assert_eq!(columns(&mut harness), vec![vec![w1, w2], vec![w0]]);

    // Multiple Event::Apply batches in one tick each receive their own reply in order.
    let (tx_a, rx_a) = apply_reply_channel();
    let (tx_b, rx_b) = apply_reply_channel();
    harness.world().write_message(Event::Apply {
        ops: vec![LayoutOp::Unstack(w2)],
        respond_to: tx_a,
    });
    harness.world().write_message(Event::Apply {
        ops: vec![LayoutOp::View { workspace: 0 }, LayoutOp::Focus(w0)],
        respond_to: tx_b,
    });
    harness.app.update();
    assert_eq!(
        rx_a.try_recv().expect("first same-tick reply"),
        Response::Applied(vec![OpOutcome::Applied])
    );
    assert_eq!(
        rx_b.try_recv().expect("second same-tick reply"),
        Response::Applied(vec![
            OpOutcome::Refused("workspaces are numbered from 1".to_string()),
            OpOutcome::Applied,
        ])
    );
    assert_eq!(columns(&mut harness), vec![vec![w1], vec![w2], vec![w0]]);
}

#[test]
fn test_apply_event_refuses_invalid_unstack_and_self_stack_without_dirtying_strip() {
    use bevy::ecs::message::Messages;

    use crate::ecs::layout_ops::LayoutOpsProcessed;
    use crate::types::windowset::LayoutOp;
    use crate::types::wire::{OpOutcome, Response};

    let mut harness = TestHarness::new().with_windows(2);
    for _ in 0..3 {
        harness.app.update();
    }

    let first = extract_window_set(harness.world())
        .expect("window set extraction")
        .focused()
        .expect("focused window");

    let strip_entity = {
        let world = harness.world();
        world
            .query_filtered::<Entity, (With<LayoutStrip>, With<ActiveWorkspaceMarker>)>()
            .single(world)
            .expect("active strip")
    };
    let strip_last_changed = |harness: &mut TestHarness| {
        harness
            .world()
            .entity(strip_entity)
            .get_ref::<LayoutStrip>()
            .expect("layout strip")
            .last_changed()
    };

    let mut cursor = harness
        .world()
        .resource::<Messages<LayoutOpsProcessed>>()
        .get_cursor_current();
    let tick_before = strip_last_changed(&mut harness);

    // Refused unstack, refused self-stack, and idempotent self-swap must neither
    // mutate/mark Changed<LayoutStrip> nor emit LayoutOpsProcessed.
    assert_eq!(
        apply_ops(
            &mut harness,
            vec![
                LayoutOp::Unstack(first),
                LayoutOp::Stack {
                    window: first,
                    onto: first,
                    tabs: true,
                },
                LayoutOp::Swap(first, first),
            ],
        ),
        Response::Applied(vec![
            OpOutcome::Refused("the window is not in a stack".to_string()),
            OpOutcome::Refused("cannot stack a window onto itself".to_string()),
            OpOutcome::Applied,
        ])
    );
    assert_eq!(
        strip_last_changed(&mut harness),
        tick_before,
        "refused or no-op strip ops must not mark LayoutStrip changed"
    );
    assert_eq!(
        cursor
            .read(harness.world().resource::<Messages<LayoutOpsProcessed>>())
            .count(),
        0,
        "refused or no-op strip ops must not write LayoutOpsProcessed"
    );
}

#[test]
fn test_apply_event_refuses_strip_ops_on_floating_windows() {
    use crate::types::windowset::LayoutOp;
    use crate::types::wire::{OpOutcome, Response};

    let mut harness = TestHarness::new().with_windows(2);
    for _ in 0..3 {
        harness.app.update();
    }

    let before = extract_window_set(harness.world()).expect("window set extraction");
    let first = before.focused().expect("focused window");
    let second = before
        .current()
        .expect("active workspace")
        .columns
        .iter()
        .filter_map(|column| column.top().map(|window| window.id))
        .find(|&id| id != first)
        .expect("second window");

    // Floating a window earlier in the batch must refuse subsequent strip-only ops in that batch.
    let floated_reason = "window was floated in this batch".to_string();
    assert_eq!(
        apply_ops(
            &mut harness,
            vec![
                LayoutOp::SetFloating {
                    window: first,
                    floating: true,
                },
                LayoutOp::Swap(first, second),
                LayoutOp::Stack {
                    window: first,
                    onto: second,
                    tabs: false,
                },
                LayoutOp::Unstack(first),
                LayoutOp::SetWidth {
                    window: first,
                    ratio: 0.5,
                },
            ],
        ),
        Response::Applied(vec![
            OpOutcome::Applied,
            OpOutcome::Refused(floated_reason.clone()),
            OpOutcome::Refused(floated_reason.clone()),
            OpOutcome::Refused(floated_reason.clone()),
            OpOutcome::Refused(floated_reason),
        ])
    );

    // Once floating and focused, SetWidth must still be refused consistently with unfocused floats.
    assert_eq!(
        apply_ops(
            &mut harness,
            vec![
                LayoutOp::Focus(first),
                LayoutOp::SetWidth {
                    window: first,
                    ratio: 0.5,
                },
            ],
        ),
        Response::Applied(vec![
            OpOutcome::Applied,
            OpOutcome::Refused("the window is in no strip".to_string()),
        ])
    );
}

#[test]
fn test_apply_event_cancels_resize_intent_except_focused_set_width() {
    use crate::ecs::{WidthAnchor, WidthRun};
    use crate::types::windowset::LayoutOp;
    use crate::types::wire::{OpOutcome, Response};

    let mut harness = TestHarness::new().with_windows(2);
    harness.app.update();

    let focused = extract_window_set(harness.world())
        .expect("window set extraction")
        .focused()
        .expect("focused window");
    let other = i32::from(focused == 0);
    let focused_entity = find_window_entity(focused, harness.world());

    harness.world().entity_mut(focused_entity).insert(WidthRun {
        anchor: WidthAnchor::Center(0),
    });

    // SetWidth targeting the focused window preserves WidthRun.
    assert_eq!(
        apply_ops(
            &mut harness,
            vec![LayoutOp::SetWidth {
                window: focused,
                ratio: 0.5,
            }],
        ),
        Response::Applied(vec![OpOutcome::Applied])
    );
    assert!(
        harness
            .world()
            .entity(focused_entity)
            .contains::<WidthRun>(),
        "focused SetWidth via Event::Apply must keep WidthRun"
    );

    // Other ops via Event::Apply cancel WidthRun, matching Command::Layout.
    assert_eq!(
        apply_ops(&mut harness, vec![LayoutOp::Swap(focused, other)]),
        Response::Applied(vec![OpOutcome::Applied])
    );
    assert!(
        !harness
            .world()
            .entity(focused_entity)
            .contains::<WidthRun>(),
        "non-SetWidth Event::Apply must cancel WidthRun"
    );
}

/// Updates the app until `rx` holds an answer, at most `limit` times.
fn answer_within(
    harness: &mut crate::tests::harness::TestHarness,
    rx: &crate::tests::harness::ReplyReceiver,
    limit: usize,
) -> Option<crate::types::wire::Response> {
    for _ in 0..limit {
        harness.app.update();
        if let Ok(response) = rx.try_recv() {
            return Some(response);
        }
    }
    None
}

#[test]
fn layout_waiter_waits_for_motion_but_apply_does_not() {
    use crate::ecs::RepositionMarker;
    use crate::manager::Origin;
    use crate::tests::harness::TestHarness;
    use crate::types::wire::Response;

    let mut harness = TestHarness::new();
    let moving = harness
        .world()
        .spawn(RepositionMarker(Origin::new(0, 0)))
        .id();
    let (settled_to, settled) = apply_reply_channel();
    let (applied_to, applied) = apply_reply_channel();
    harness.world().write_message(Event::AwaitLayout {
        respond_to: settled_to,
    });
    harness.world().write_message(Event::Apply {
        ops: vec![],
        respond_to: applied_to,
    });
    assert_eq!(
        answer_within(&mut harness, &applied, 1),
        Some(Response::Applied(vec![]))
    );
    assert_eq!(answer_within(&mut harness, &settled, 2), None);

    harness
        .world()
        .entity_mut(moving)
        .remove::<RepositionMarker>();
    assert_eq!(
        answer_within(&mut harness, &settled, 1),
        Some(Response::LayoutWaitComplete)
    );
}

#[test]
fn layout_waiter_replies_on_next_tick_when_idle() {
    use crate::tests::harness::TestHarness;
    use crate::types::wire::Response;

    let mut harness = TestHarness::new();
    let (tx, rx) = apply_reply_channel();
    harness
        .world()
        .write_message(Event::AwaitLayout { respond_to: tx });

    // Consumes the first_tick grace frame on the arrival tick, then settles on the next.
    assert_eq!(answer_within(&mut harness, &rx, 1), None);
    assert_eq!(
        answer_within(&mut harness, &rx, 1),
        Some(Response::LayoutWaitComplete)
    );
}

#[test]
fn layout_waiter_times_out_after_two_seconds() {
    use crate::ecs::RepositionMarker;
    use crate::ecs::layout_ops::LayoutWaiters;
    use crate::manager::Origin;
    use crate::tests::harness::TestHarness;
    use crate::types::wire::Response;
    use std::time::Duration;

    let mut harness = TestHarness::new();
    harness.world().spawn(RepositionMarker(Origin::new(0, 0)));
    let (tx, rx) = apply_reply_channel();
    harness
        .world()
        .write_message(Event::AwaitLayout { respond_to: tx });

    // A large frame-clock jump must not consume the wall-clock deadline.
    harness.advance(Duration::from_secs(3));
    assert!(rx.try_recv().is_err());

    harness
        .world()
        .resource_mut::<LayoutWaiters>()
        .expire_for_test();
    harness.app.update();
    assert_eq!(rx.try_recv().ok(), Some(Response::LayoutWaitComplete));
}

#[test]
fn layout_waiter_observes_motion_from_applied_swap() {
    use crate::config::Config;
    use crate::tests::harness::TestHarness;
    use crate::types::windowset::LayoutOp;
    use crate::types::wire::{OpOutcome, Response};
    use std::time::Duration;

    let config = Config::try_from("[options]\nanimation_speed = 12.0\n").expect("config");
    let mut harness = TestHarness::new().with_config(config).with_windows(2);
    harness.advance(Duration::from_secs(2));
    let (settled_to, settled) = apply_reply_channel();
    let (applied_to, applied) = apply_reply_channel();
    harness.world().write_message(Event::Apply {
        ops: vec![LayoutOp::Swap(0, 1)],
        respond_to: applied_to,
    });
    harness.world().write_message(Event::AwaitLayout {
        respond_to: settled_to,
    });

    assert_eq!(
        answer_within(&mut harness, &applied, 1),
        Some(Response::Applied(vec![OpOutcome::Applied]))
    );
    assert_eq!(answer_within(&mut harness, &settled, 1), None);
    harness.advance(Duration::from_secs(1));
    assert_eq!(settled.try_recv().ok(), Some(Response::LayoutWaitComplete));
}

#[test]
fn layout_waiters_answer_multiple_concurrent_and_drop_closed_receivers() {
    use crate::ecs::RepositionMarker;
    use crate::ecs::layout_ops::LayoutWaiters;
    use crate::manager::Origin;
    use crate::tests::harness::TestHarness;
    use crate::types::wire::Response;

    let mut harness = TestHarness::new();
    let moving = harness
        .world()
        .spawn(RepositionMarker(Origin::new(0, 0)))
        .id();
    let (tx1, rx1) = apply_reply_channel();
    let (tx2, rx2) = apply_reply_channel();
    let (tx_dropped, rx_dropped) = apply_reply_channel();
    drop(rx_dropped);

    harness
        .world()
        .write_message(Event::AwaitLayout { respond_to: tx1 });
    harness
        .world()
        .write_message(Event::AwaitLayout { respond_to: tx2 });
    harness.world().write_message(Event::AwaitLayout {
        respond_to: tx_dropped,
    });

    harness.app.update();
    assert!(!harness.world().resource::<LayoutWaiters>().is_empty());
    assert!(rx1.try_recv().is_err());
    assert!(rx2.try_recv().is_err());

    harness
        .world()
        .entity_mut(moving)
        .remove::<RepositionMarker>();
    harness.app.update();

    assert_eq!(rx1.try_recv().ok(), Some(Response::LayoutWaitComplete));
    assert_eq!(rx2.try_recv().ok(), Some(Response::LayoutWaitComplete));
    assert!(harness.world().resource::<LayoutWaiters>().is_empty());
}

#[test]
fn layout_waiter_observes_motion_from_focused_set_width() {
    use crate::config::Config;
    use crate::tests::harness::TestHarness;
    use crate::types::windowset::LayoutOp;
    use crate::types::wire::{OpOutcome, Response};
    use std::time::Duration;

    let config = Config::try_from("[options]\nanimation_speed = 12.0\n").expect("config");
    let mut harness = TestHarness::new().with_config(config).with_windows(2);
    harness.advance(Duration::from_secs(2));
    let focused_id = {
        let world = harness.world();
        let mut query =
            world.query_filtered::<&crate::manager::Window, bevy::prelude::With<crate::ecs::FocusedMarker>>();
        query.iter(world).next().expect("focused window").id()
    };

    let (settled_to, settled) = apply_reply_channel();
    let (applied_to, applied) = apply_reply_channel();
    harness.world().write_message(Event::Apply {
        ops: vec![LayoutOp::SetWidth {
            window: focused_id,
            ratio: 0.75,
        }],
        respond_to: applied_to,
    });
    harness.world().write_message(Event::AwaitLayout {
        respond_to: settled_to,
    });

    assert_eq!(
        answer_within(&mut harness, &applied, 1),
        Some(Response::Applied(vec![OpOutcome::Applied]))
    );
    // Focused SetWidth dispatches Event::Command via SendMessageTrigger for the
    // next frame; the first_tick grace frame ensures the resulting ResizeMarker
    // keeps the waiter parked until the resize animation settles.
    assert_eq!(answer_within(&mut harness, &settled, 2), None);
    harness.advance(Duration::from_secs(1));
    assert_eq!(settled.try_recv().ok(), Some(Response::LayoutWaitComplete));
}
