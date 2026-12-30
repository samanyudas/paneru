use std::cell::Cell;
use std::rc::Rc;
use std::time::Duration;

use bevy::prelude::*;
use bevy::time::TimeUpdateStrategy;

use crate::commands::{Command, Direction, MouseMove, MoveFocus, Operation, Reach, Side};
use crate::config::{Config, MainOptions};
use crate::ecs::layout::{LayoutStrip, PARKED_STRIP_SLIVER};
use crate::ecs::{DockPosition, Timeout};
use crate::events::Event;
use crate::manager::{Display, Origin, Size, Window};
use crate::platform::WinID;
use crate::{
    assert_focused, assert_not_on_workspace, assert_on_workspace, assert_window_at,
    assert_window_size,
};

use super::*;

#[test]
fn test_multi_display_lifecycle() {
    let commands = vec![
        Event::MenuOpened { window_id: 0 },
        Event::Command {
            command: Command::PrintState,
        },
        Event::DisplayRemoved {
            display_id: TEST_DISPLAY_ID,
        },
        Event::DisplayAdded {
            display_id: TEST_DISPLAY_ID,
        },
    ];

    let mut harness = TestHarness::new().with_windows(1).with_display(
        EXT_DISPLAY_ID,
        IRect::new(0, -EXT_DISPLAY_HEIGHT, EXT_DISPLAY_WIDTH, 0),
        vec![EXT_WORKSPACE_ID],
    );
    harness
        .app
        .insert_resource(TimeUpdateStrategy::ManualDuration(Duration::from_millis(
            500,
        )));

    harness
        .on_iteration(1, |world, state| {
            assert!(
                world
                    .query::<&Display>()
                    .iter(world)
                    .any(|display| display.id() == TEST_DISPLAY_ID)
            );
            state.remove_display(TEST_DISPLAY_ID);
        })
        .on_iteration(2, |world, mut state| {
            assert!(
                world
                    .query::<&Display>()
                    .iter(world)
                    .all(|display| display.id() != TEST_DISPLAY_ID),
                "display should be despawned"
            );

            let workspace_entity = world
                .query::<(Entity, &LayoutStrip)>()
                .iter(world)
                .find(|(_, strip)| strip.id() == TEST_WORKSPACE_ID)
                .expect("the workspace should survive")
                .0;
            let workspace = world.entity(workspace_entity);
            assert!(
                workspace.get::<Timeout>().is_some(),
                "orphaned workspace should have a timeout"
            );
            assert!(
                workspace.get::<ChildOf>().is_none(),
                "orphaned workspace should have no parent"
            );
            state.add_display(
                TEST_DISPLAY_ID,
                IRect::new(0, 0, TEST_DISPLAY_WIDTH, TEST_DISPLAY_HEIGHT),
                vec![TEST_WORKSPACE_ID],
            );
        })
        .on_iteration(3, |world, _state| {
            let new_display_entity = world
                .query::<(Entity, &Display)>()
                .iter(world)
                .find(|(_, display)| display.id() == TEST_DISPLAY_ID)
                .expect("display should be spawned again")
                .0;

            let workspace_entity = world
                .query::<(Entity, &LayoutStrip)>()
                .iter(world)
                .find(|(_, strip)| strip.id() == TEST_WORKSPACE_ID)
                .expect("the workspace should survive")
                .0;
            let workspace = world.entity(workspace_entity);
            assert!(
                workspace.get::<Timeout>().is_none(),
                "re-parented workspace should no longer have a timeout"
            );
            let child_of: &ChildOf = workspace
                .get::<ChildOf>()
                .expect("re-parented workspace should have a parent");
            assert_eq!(
                child_of.parent(),
                new_display_entity,
                "workspace should be child of the new display"
            );
        })
        .run(commands);
}

#[test]
fn test_multi_workspace_orphaning() {
    let mut commands = vec![
        Event::MenuOpened { window_id: 0 },
        Event::Command {
            command: Command::PrintState,
        },
        Event::DisplayRemoved {
            display_id: TEST_DISPLAY_ID,
        },
    ];
    commands.extend((0..6).map(|_| Event::Command {
        command: Command::PrintState,
    }));

    let workspaces = vec![TEST_WORKSPACE_ID, TEST_WORKSPACE_ID + 1];
    let harness = TestHarness::new()
        .with_display(
            TEST_DISPLAY_ID,
            IRect::new(0, 0, TEST_DISPLAY_WIDTH, TEST_DISPLAY_HEIGHT),
            workspaces,
        )
        .with_display(
            EXT_DISPLAY_ID,
            IRect::new(0, -EXT_DISPLAY_HEIGHT, EXT_DISPLAY_WIDTH, 0),
            vec![EXT_WORKSPACE_ID],
        );
    harness
        .on_iteration(1, |world, state| {
            let display_entity = world
                .query::<(Entity, &Display)>()
                .iter(world)
                .find(|(_, display)| display.id() == TEST_DISPLAY_ID)
                .expect("should have test display")
                .0;

            let workspace_entities = world
                .query::<(Entity, &LayoutStrip)>()
                .iter(world)
                .filter(|(_, strip)| {
                    strip.id() == TEST_WORKSPACE_ID || strip.id() == TEST_WORKSPACE_ID + 1
                })
                .map(|(entity, _)| entity)
                .collect::<Vec<_>>();
            assert_eq!(workspace_entities.len(), 2, "should have two workspaces");

            for &ws in &workspace_entities {
                let child_of: &ChildOf = world
                    .entity(ws)
                    .get::<ChildOf>()
                    .expect("workspace should have parent");
                assert_eq!(child_of.parent(), display_entity);
            }
            state.remove_display(TEST_DISPLAY_ID);
        })
        .on_iteration(8, |world, _state| {
            let workspace_entities = world
                .query::<(Entity, &LayoutStrip)>()
                .iter(world)
                .filter(|(_, strip)| {
                    strip.id() == TEST_WORKSPACE_ID || strip.id() == TEST_WORKSPACE_ID + 1
                })
                .map(|(entity, _)| entity)
                .collect::<Vec<_>>();
            assert_eq!(workspace_entities.len(), 2);
            for &ws in &workspace_entities {
                let entity: EntityRef = world.entity(ws);
                assert!(
                    entity.get::<Timeout>().is_some(),
                    "each workspace should have a timeout"
                );
                assert!(
                    entity.get::<ChildOf>().is_none(),
                    "each workspace should have no parent"
                );
            }
        })
        .run(commands);
}

#[test]
fn test_multi_display_no_height_crosstalk() {
    let mut harness = TestHarness::new();
    harness.mock_state.add_display(
        EXT_DISPLAY_ID,
        IRect::new(0, -EXT_DISPLAY_HEIGHT, EXT_DISPLAY_WIDTH, 0),
        vec![EXT_WORKSPACE_ID],
    );

    let origin = Origin::new(0, 0);
    let ext_origin = Origin::new(0, -EXT_DISPLAY_HEIGHT + TEST_MENUBAR_HEIGHT);
    let size = Size::new(TEST_WINDOW_WIDTH, TEST_WINDOW_HEIGHT);
    let frame = IRect::from_corners(origin, origin + size);
    let ext_frame = IRect::from_corners(ext_origin, ext_origin + size);

    harness
        .mock_state
        .spawn_window(TEST_PROCESS_ID, EXT_WORKSPACE_ID, 100, ext_frame);
    harness
        .mock_state
        .spawn_window(TEST_PROCESS_ID, TEST_WORKSPACE_ID, 200, frame);

    let ext_usable_height = EXT_DISPLAY_HEIGHT - TEST_MENUBAR_HEIGHT;

    let commands = vec![
        Event::MenuOpened { window_id: 100 },
        Event::Command {
            command: Command::PrintState,
        },
        Event::DisplayChanged,
        Event::MenuOpened { window_id: 100 },
        Event::Command {
            command: Command::PrintState,
        },
    ];

    harness
        .on_iteration(1, move |world, _state| {
            assert_window_size!(world, 100, TEST_WINDOW_WIDTH, ext_usable_height);
        })
        .on_iteration(2, |world, _state| {
            use crate::ecs::ActiveWorkspaceMarker;
            let mut strip_query =
                world.query_filtered::<&mut LayoutStrip, Without<ActiveWorkspaceMarker>>();
            for mut strip in strip_query.iter_mut(world) {
                strip.set_changed();
            }
        })
        .on_iteration(4, move |world, _state| {
            assert_window_size!(world, 100, TEST_WINDOW_WIDTH, ext_usable_height);
        })
        .run(commands);
}

#[test]
fn test_next_display_inserts_into_target_strip() {
    let commands = vec![
        Event::MenuOpened { window_id: 0 },
        Event::Command {
            command: Command::PrintState,
        },
        Event::Command {
            command: Command::Window(Operation::ToNextDisplay(MoveFocus::Follow)),
        },
        Event::Command {
            command: Command::PrintState,
        },
    ];

    TestHarness::new()
        .with_windows(1)
        .with_display(
            EXT_DISPLAY_ID,
            IRect::new(0, -EXT_DISPLAY_HEIGHT, EXT_DISPLAY_WIDTH, 0),
            vec![EXT_WORKSPACE_ID],
        )
        .on_iteration(1, move |world, _state| {
            assert_on_workspace!(world, 0, TEST_WORKSPACE_ID);
        })
        .on_iteration(2, move |world, _state| {
            assert_on_workspace!(world, 0, EXT_WORKSPACE_ID);
            assert_not_on_workspace!(world, 0, TEST_WORKSPACE_ID);
        })
        .run(commands);
}

#[test]
fn test_send_next_display_stays_on_source() {
    let mut harness = TestHarness::new();
    harness.mock_state.add_display(
        EXT_DISPLAY_ID,
        IRect::new(0, -EXT_DISPLAY_HEIGHT, EXT_DISPLAY_WIDTH, 0),
        vec![EXT_WORKSPACE_ID],
    );

    let origin = Origin::new(0, 0);
    let size = Size::new(TEST_WINDOW_WIDTH, TEST_WINDOW_HEIGHT);
    let frame = IRect::from_corners(origin, origin + size);

    harness
        .mock_state
        .spawn_window(TEST_PROCESS_ID, TEST_WORKSPACE_ID, 101, frame);
    harness
        .mock_state
        .spawn_window(TEST_PROCESS_ID, TEST_WORKSPACE_ID, 100, frame);

    let commands = vec![
        Event::MenuOpened { window_id: 101 },
        Event::Command {
            command: Command::PrintState,
        },
        Event::Command {
            command: Command::Window(Operation::ToNextDisplay(MoveFocus::Stay)),
        },
        Event::Command {
            command: Command::PrintState,
        },
    ];

    harness
        .on_iteration(1, move |world, _state| {
            assert_on_workspace!(world, 100, TEST_WORKSPACE_ID);
        })
        .on_iteration(2, move |world, state| {
            assert_on_workspace!(world, 100, EXT_WORKSPACE_ID);
            assert_not_on_workspace!(world, 100, TEST_WORKSPACE_ID);
            assert_eq!(state.active_display(), TEST_DISPLAY_ID);
        })
        .run(commands);
}

#[test]
fn test_mouse_to_next_display() {
    let commands = vec![
        Event::MenuOpened { window_id: 101 },
        Event::Command {
            command: Command::PrintState,
        },
        Event::Command {
            command: Command::Mouse(MouseMove::ToNextDisplay),
        },
        Event::Command {
            command: Command::PrintState,
        },
    ];
    let origin = Origin::new(0, 0);
    let size = Size::new(TEST_WINDOW_WIDTH, TEST_WINDOW_HEIGHT);
    let frame = IRect::from_corners(origin, origin + size);
    let display_bounds = IRect::new(0, -EXT_DISPLAY_HEIGHT, EXT_DISPLAY_WIDTH, 0);

    // harness
    //     .mock_state
    //     .spawn_window(TEST_PROCESS_ID, TEST_WORKSPACE_ID, 101, frame);
    // harness
    //     .mock_state
    //     .spawn_window(TEST_PROCESS_ID, TEST_WORKSPACE_ID, 100, frame);
    // The pointer starts on window 100, inside one display. Starting the
    // engine moves no pointer (#339), so the test puts it there.
    let config: Config = (
        MainOptions {
            mouse_follows_focus: Some(true),
            ..Default::default()
        },
        vec![],
    )
        .into();
    TestHarness::new()
        .with_config(config)
        .with_display(EXT_DISPLAY_ID, display_bounds, vec![EXT_WORKSPACE_ID])
        .with_window(100, |data| {
            data.pid = TEST_PROCESS_ID;
            data.workspace_id = TEST_WORKSPACE_ID;
            data.frame = frame;
        })
        .on_iteration(1, move |world, state| {
            let entity = find_window_entity(100, world);
            let window = world.get::<Window>(entity).expect("need window");
            state.set_cursor_position(window.frame().center());
        })
        .on_iteration(3, move |world, state| {
            let mut query = world.query::<(&Display, Option<&DockPosition>)>();
            let (display, dock) = query
                .iter(world)
                .find(|display| display.0.id() == EXT_DISPLAY_ID)
                .expect("need display");
            let config = world.resource::<Config>();
            let bounds = display.actual_display_bounds(dock, config);
            assert_eq!(state.cursor_position(), bounds.center());
        })
        .run(commands);
}

/// Regression test: paneru's init pass must not drag windows that live on
/// inactive displays onto the active display. `apply_window_properties`
/// initially appends every observed window to the active strip; if the
/// layout writers run before `finish_setup` has reassigned them, they
/// cache active-display coordinates into `Position` and `commit_window_position`
/// later pushes those to macOS, moving the windows.
#[test]
fn test_init_keeps_windows_on_their_real_displays() {
    // Internal (test) display is active. Window 100 lives on the external
    // display's space, window 200 lives on the active display's space.

    let mut harness = TestHarness::new();
    harness.mock_state.add_display(
        EXT_DISPLAY_ID,
        IRect::new(0, -EXT_DISPLAY_HEIGHT, EXT_DISPLAY_WIDTH, 0),
        vec![EXT_WORKSPACE_ID],
    );

    let origin = Origin::new(0, 0);
    let ext_origin = Origin::new(0, -EXT_DISPLAY_HEIGHT + TEST_MENUBAR_HEIGHT);
    let size = Size::new(TEST_WINDOW_WIDTH, TEST_WINDOW_HEIGHT);
    let frame = IRect::from_corners(origin, origin + size);
    let ext_frame = IRect::from_corners(ext_origin, ext_origin + size);

    harness
        .mock_state
        .spawn_window(TEST_PROCESS_ID, TEST_WORKSPACE_ID, 200, ext_frame);
    harness
        .mock_state
        .spawn_window(TEST_PROCESS_ID, EXT_WORKSPACE_ID, 100, frame);

    let commands = vec![
        Event::Command {
            command: Command::PrintState,
        },
        Event::Command {
            command: Command::PrintState,
        },
    ];

    harness
        .on_iteration(0, move |world, _state| {
            assert_on_workspace!(world, 100, EXT_WORKSPACE_ID);
            assert_not_on_workspace!(world, 100, TEST_WORKSPACE_ID);
            assert_on_workspace!(world, 200, TEST_WORKSPACE_ID);
            assert_not_on_workspace!(world, 200, EXT_WORKSPACE_ID);
            // The OS frame for window 100 must stay within the external
            // display's vertical bounds (negative y); if init moved it
            // onto the active display the frame would land at y >= 0.
            assert_window_at!(world, 100, ext_origin.x, ext_origin.y);
        })
        .run(commands);
}

/// Waking from sleep (or a resolution/configuration change) with a monitor
/// gone should reconcile the ECS display set against the OS even though no
/// per-display `DisplayRemoved` flag arrives: the vanished display is removed
/// and its workspace is orphaned.
#[test]
fn test_wake_reconciles_unplugged_display() {
    let harness = TestHarness::new().with_display(
        EXT_DISPLAY_ID,
        IRect::new(0, -EXT_DISPLAY_HEIGHT, EXT_DISPLAY_WIDTH, 0),
        vec![EXT_WORKSPACE_ID],
    );

    // A window on the external display so its workspace strip actually exists.
    let ext_origin = Origin::new(0, -EXT_DISPLAY_HEIGHT + TEST_MENUBAR_HEIGHT);
    let size = Size::new(TEST_WINDOW_WIDTH, TEST_WINDOW_HEIGHT);
    let ext_frame = IRect::from_corners(ext_origin, ext_origin + size);
    harness
        .mock_state
        .spawn_window(TEST_PROCESS_ID, EXT_WORKSPACE_ID, 100, ext_frame);

    let commands = vec![
        Event::MenuOpened { window_id: 100 },
        Event::Command {
            command: Command::PrintState,
        },
        Event::SystemWoke { msg: String::new() },
    ];

    harness
        .on_iteration(1, |world, state| {
            let displays = world
                .query_filtered::<Entity, With<Display>>()
                .iter(world)
                .count();
            assert_eq!(displays, 2, "should start with two displays");

            // Unplug the external display behind paneru's back — no
            // DisplayRemoved event is sent, mimicking a wake-from-sleep.
            state.remove_display(EXT_DISPLAY_ID);
        })
        .on_iteration(2, |world, _state| {
            let displays = world
                .query_filtered::<Entity, With<Display>>()
                .iter(world)
                .count();
            assert_eq!(displays, 1, "reconcile should despawn the vanished display");

            // The external display's workspace must be orphaned, not lost.
            let orphan = world
                .query::<(&LayoutStrip, Option<&ChildOf>, Has<Timeout>)>()
                .iter(world)
                .find(|(strip, _, _)| strip.id() == EXT_WORKSPACE_ID)
                .map(|(_, child, timeout)| (child.is_some(), timeout));
            let (has_parent, has_timeout) =
                orphan.expect("external workspace strip should still exist");
            assert!(!has_parent, "orphaned workspace should have no parent");
            assert!(has_timeout, "orphaned workspace should carry a timeout");
        })
        .run(commands);
}

#[test]
fn test_display_configuration_reapplies_layout_after_geometry_change() {
    let mut harness = TestHarness::new().with_windows(1);
    harness.advance(Duration::from_millis(500));
    let window_entity = find_window_entity(0, harness.world());
    let original = harness
        .world()
        .get::<Window>(window_entity)
        .unwrap()
        .frame();

    let new_height = TEST_DISPLAY_HEIGHT - 100;
    harness.mock_state.set_display_bounds(
        TEST_DISPLAY_ID,
        IRect::new(120, 0, TEST_DISPLAY_WIDTH + 120, new_height),
    );
    harness
        .world()
        .write_message::<Event>(Event::DisplayConfigured {
            display_id: TEST_DISPLAY_ID,
        });

    harness.advance(Duration::from_millis(200));
    let world = harness.world();
    let display = world.query::<&Display>().single(world).unwrap();
    assert_eq!(display.bounds().min.x, 0, "wait for the display to settle");

    harness.advance(Duration::from_secs(1));
    let updated = harness
        .world()
        .get::<Window>(window_entity)
        .unwrap()
        .frame();
    assert_eq!(updated.min.x, original.min.x + 120);
    assert_eq!(updated.height(), new_height - TEST_MENUBAR_HEIGHT);
}

#[test]
fn test_display_configuration_catches_late_geometry_change() {
    let mut harness = TestHarness::new().with_windows(1);
    harness.advance(Duration::from_millis(500));
    let window_entity = find_window_entity(0, harness.world());
    let original_x = harness
        .world()
        .get::<Window>(window_entity)
        .unwrap()
        .frame()
        .min
        .x;
    harness
        .world()
        .write_message::<Event>(Event::DisplayConfigured {
            display_id: TEST_DISPLAY_ID,
        });
    // The first settled scan still sees the old display configuration.
    harness.advance(Duration::from_millis(600));

    harness.mock_state.set_display_bounds(
        TEST_DISPLAY_ID,
        IRect::new(90, 0, TEST_DISPLAY_WIDTH + 90, TEST_DISPLAY_HEIGHT),
    );
    harness.advance(Duration::from_millis(1300));

    let world = harness.world();
    let display = world.query::<&Display>().single(world).unwrap();
    assert_eq!(display.bounds().min.x, 90);
    assert_eq!(
        world.get::<Window>(window_entity).unwrap().frame().min.x,
        original_x + 90
    );
}

#[test]
fn test_transient_empty_display_list_keeps_layout_and_retries() {
    let mut harness = TestHarness::new().with_windows(1);
    harness.advance(Duration::from_millis(500));
    harness.mock_state.remove_display(TEST_DISPLAY_ID);
    harness
        .world()
        .write_message::<Event>(Event::DisplayConfigured {
            display_id: TEST_DISPLAY_ID,
        });
    harness.advance(Duration::from_millis(600));

    let world = harness.world();
    let display_entity = world
        .query_filtered::<Entity, With<Display>>()
        .single(world)
        .unwrap();
    let strip_entity = world
        .query_filtered::<Entity, With<LayoutStrip>>()
        .single(world)
        .unwrap();
    assert_eq!(
        world.get::<ChildOf>(strip_entity).unwrap().parent(),
        display_entity
    );

    harness.mock_state.add_display(
        TEST_DISPLAY_ID,
        IRect::new(100, 0, TEST_DISPLAY_WIDTH + 100, TEST_DISPLAY_HEIGHT),
        vec![TEST_WORKSPACE_ID],
    );
    harness.advance(Duration::from_millis(1600));
    let world = harness.world();
    let display = world.query::<&Display>().single(world).unwrap();
    assert_eq!(
        display.bounds().min.x,
        100,
        "retry should use the recovered display"
    );
}

#[test]
fn test_empty_display_list_keeps_layout_and_stops_retrying_until_display_returns() {
    use crate::ecs::display::DisplayReconcileState;

    let mut harness = TestHarness::new().with_windows(1);
    harness.advance(Duration::from_millis(500));
    harness.mock_state.remove_display(TEST_DISPLAY_ID);
    harness
        .world()
        .write_message::<Event>(Event::DisplayConfigured {
            display_id: TEST_DISPLAY_ID,
        });
    // Advance past the full bounded retry schedule (350ms + 1s + 1s + 2s + 4s = 8.35s).
    harness.advance(Duration::from_secs(10));

    let world = harness.world();
    let display_entity = world
        .query_filtered::<Entity, With<Display>>()
        .single(world)
        .unwrap();
    let strip_entity = world
        .query_filtered::<Entity, With<LayoutStrip>>()
        .single(world)
        .unwrap();
    assert_eq!(
        world.get::<ChildOf>(strip_entity).unwrap().parent(),
        display_entity
    );
    let reconcile = world.resource::<DisplayReconcileState>();
    assert!(
        reconcile.is_idle(),
        "reconcile must stop polling once retries are exhausted"
    );
    assert!(
        !reconcile.is_settling(),
        "reconcile must not remain stuck in settling state while idle"
    );

    // A returning display wakes reconciliation via a display event.
    harness.mock_state.add_display(
        TEST_DISPLAY_ID,
        IRect::new(100, 0, TEST_DISPLAY_WIDTH + 100, TEST_DISPLAY_HEIGHT),
        vec![TEST_WORKSPACE_ID],
    );
    harness.world().write_message::<Event>(Event::DisplayAdded {
        display_id: TEST_DISPLAY_ID,
    });
    harness.advance(Duration::from_millis(600));
    let world = harness.world();
    let display = world.query::<&Display>().single(world).unwrap();
    assert_eq!(
        display.bounds().min.x,
        100,
        "display event should wake reconciliation and apply the recovered display"
    );
}

#[test]
fn test_empty_display_list_recovers_within_slow_dock_retry_window() {
    let mut harness = TestHarness::new().with_windows(1);
    harness.advance(Duration::from_millis(500));
    harness.mock_state.remove_display(TEST_DISPLAY_ID);
    harness
        .world()
        .write_message::<Event>(Event::DisplayConfigured {
            display_id: TEST_DISPLAY_ID,
        });
    // Still within the extended 8.35s backoff window (past the old 3.35s cap).
    harness.advance(Duration::from_secs(5));

    harness.mock_state.add_display(
        TEST_DISPLAY_ID,
        IRect::new(100, 0, TEST_DISPLAY_WIDTH + 100, TEST_DISPLAY_HEIGHT),
        vec![TEST_WORKSPACE_ID],
    );
    harness.advance(Duration::from_secs(4));
    let world = harness.world();
    let display = world.query::<&Display>().single(world).unwrap();
    assert_eq!(
        display.bounds().min.x,
        100,
        "extended bounded retry should catch a slow dock before going idle"
    );
}

#[test]
fn test_pass_final_gets_fresh_incomplete_scan_retry_budget_after_pass_first_exhausted_retries() {
    let mut harness = TestHarness::new().with_windows(1);
    harness.advance(Duration::from_millis(500));

    // Burn all 4 incomplete-scan retries (1s, 1s, 2s, 4s) during Pass::First.
    harness.mock_state.remove_display(TEST_DISPLAY_ID);
    harness
        .world()
        .write_message::<Event>(Event::DisplayConfigured {
            display_id: TEST_DISPLAY_ID,
        });
    harness.advance(Duration::from_millis(400)); // settle -> retry 0 (1s)
    harness.advance(Duration::from_millis(1100)); // retry 1 (1s)
    harness.advance(Duration::from_millis(1100)); // retry 2 (2s)
    harness.advance(Duration::from_millis(2100)); // retry 3 (4s)

    // Recover right before the 4s retry fires so Pass::First succeeds and
    // schedules Pass::Final (1s verify timer) with a fresh retry budget.
    harness.mock_state.add_display(
        TEST_DISPLAY_ID,
        IRect::new(100, 0, TEST_DISPLAY_WIDTH + 100, TEST_DISPLAY_HEIGHT),
        vec![TEST_WORKSPACE_ID],
    );
    harness.advance(Duration::from_millis(4100));
    {
        let world = harness.world();
        let display = world.query::<&Display>().single(world).unwrap();
        assert_eq!(display.bounds().min.x, 100, "Pass::First applied scan");
    }

    // Transient empty display list arrives right when Pass::Final fires.
    // Pass::Final must have its own retry budget instead of applying the empty
    // scan immediately and despawning the display / orphaning its strip.
    harness.mock_state.remove_display(TEST_DISPLAY_ID);
    harness.advance(Duration::from_millis(1100));
    {
        let world = harness.world();
        let display_entity = world
            .query_filtered::<Entity, With<Display>>()
            .single(world)
            .expect("Pass::Final must retry instead of despawning display on first empty scan");
        let strip_entity = world
            .query_filtered::<Entity, With<LayoutStrip>>()
            .single(world)
            .unwrap();
        assert_eq!(
            world.get::<ChildOf>(strip_entity).unwrap().parent(),
            display_entity,
            "strip must remain attached to its display during Pass::Final retry"
        );
    }

    // Once macOS reports the display again, Pass::Final retry applies it cleanly.
    harness.mock_state.add_display(
        TEST_DISPLAY_ID,
        IRect::new(200, 0, TEST_DISPLAY_WIDTH + 200, TEST_DISPLAY_HEIGHT),
        vec![TEST_WORKSPACE_ID],
    );
    harness.advance(Duration::from_millis(1100));
    let world = harness.world();
    let display = world.query::<&Display>().single(world).unwrap();
    assert_eq!(
        display.bounds().min.x,
        200,
        "Pass::Final retry should apply the recovered display"
    );
}

#[test]
fn test_unplug_rehomes_workspace_and_window_on_surviving_display() {
    let mut harness = TestHarness::new().with_display(
        EXT_DISPLAY_ID,
        IRect::new(0, -EXT_DISPLAY_HEIGHT, EXT_DISPLAY_WIDTH, 0),
        vec![EXT_WORKSPACE_ID],
    );
    let ext_origin = Origin::new(0, -EXT_DISPLAY_HEIGHT + TEST_MENUBAR_HEIGHT);
    let frame = IRect::from_corners(
        ext_origin,
        ext_origin + Size::new(TEST_WINDOW_WIDTH, TEST_WINDOW_HEIGHT),
    );
    harness
        .mock_state
        .spawn_window(TEST_PROCESS_ID, EXT_WORKSPACE_ID, 100, frame);
    harness.advance(Duration::from_millis(500));

    harness.mock_state.remove_display(EXT_DISPLAY_ID);
    harness.mock_state.add_display(
        TEST_DISPLAY_ID,
        IRect::new(0, 0, TEST_DISPLAY_WIDTH, TEST_DISPLAY_HEIGHT),
        vec![TEST_WORKSPACE_ID, EXT_WORKSPACE_ID],
    );
    harness
        .world()
        .write_message::<Event>(Event::DisplayRemoved {
            display_id: EXT_DISPLAY_ID,
        });
    harness.advance(Duration::from_secs(1));

    let world = harness.world();
    let main = world.query::<(&Display, Entity)>().single(world).unwrap().1;
    let external_parent = world
        .query::<(&LayoutStrip, &ChildOf)>()
        .iter(world)
        .find(|(strip, _)| strip.id() == EXT_WORKSPACE_ID)
        .map(|(_, child)| child.parent())
        .expect("external workspace should remain managed");
    assert_eq!(external_parent, main);
    let window_entity = find_window_entity(100, world);
    let window = world.get::<Window>(window_entity).unwrap();
    assert!(window.frame().min.y >= TEST_MENUBAR_HEIGHT);
}

#[test]
fn test_late_space_rehome_reapplies_window_frame() {
    let mut harness = TestHarness::new().with_display(
        EXT_DISPLAY_ID,
        IRect::new(0, -EXT_DISPLAY_HEIGHT, EXT_DISPLAY_WIDTH, 0),
        vec![EXT_WORKSPACE_ID],
    );
    let ext_origin = Origin::new(0, -EXT_DISPLAY_HEIGHT + TEST_MENUBAR_HEIGHT);
    harness.mock_state.spawn_window(
        TEST_PROCESS_ID,
        EXT_WORKSPACE_ID,
        100,
        IRect::from_corners(
            ext_origin,
            ext_origin + Size::new(TEST_WINDOW_WIDTH, TEST_WINDOW_HEIGHT),
        ),
    );
    harness.advance(Duration::from_millis(500));
    harness.mock_state.remove_display(EXT_DISPLAY_ID);
    harness
        .world()
        .write_message::<Event>(Event::DisplayRemoved {
            display_id: EXT_DISPLAY_ID,
        });
    harness.advance(Duration::from_millis(650));

    let world = harness.world();
    let orphan = world
        .query::<(&LayoutStrip, Option<&ChildOf>)>()
        .iter(world)
        .find(|(strip, _)| strip.id() == EXT_WORKSPACE_ID)
        .expect("external workspace should be retained");
    assert!(orphan.1.is_none(), "workspace should await its new display");

    harness.mock_state.add_display(
        TEST_DISPLAY_ID,
        IRect::new(0, 0, TEST_DISPLAY_WIDTH, TEST_DISPLAY_HEIGHT),
        vec![TEST_WORKSPACE_ID, EXT_WORKSPACE_ID],
    );
    harness.advance(Duration::from_millis(1200));

    let world = harness.world();
    let external_parent = world
        .query::<(&LayoutStrip, &ChildOf)>()
        .iter(world)
        .find(|(strip, _)| strip.id() == EXT_WORKSPACE_ID)
        .map(|(_, child)| child.parent())
        .expect("external workspace should be reparented");
    let main = world.query::<(&Display, Entity)>().single(world).unwrap().1;
    assert_eq!(external_parent, main);
    let window_entity = find_window_entity(100, world);
    assert!(world.get::<Window>(window_entity).unwrap().frame().min.y >= TEST_MENUBAR_HEIGHT);
}

#[test]
fn test_wake_reapplies_window_frame_without_geometry_change() {
    let mut harness = TestHarness::new().with_windows(1);
    harness.advance(Duration::from_millis(500));
    let window_entity = find_window_entity(0, harness.world());
    let original = harness
        .world()
        .get::<Window>(window_entity)
        .unwrap()
        .frame();

    harness.mock_state.update_window(0, |window| {
        window.frame.min.x += 200;
        window.frame.max.x += 200;
    });
    harness
        .world()
        .write_message::<Event>(Event::SystemWoke { msg: String::new() });
    harness.advance(Duration::from_secs(1));

    let restored = harness
        .world()
        .get::<Window>(window_entity)
        .unwrap()
        .frame();
    assert_eq!(restored, original);
}

#[test]
fn test_vertical_swap_within_stack_stays_on_display() {
    // Regression test: with a display arranged *below* the active one, a
    // `Swap(South)` inside a stack used to swap the two windows and then
    // immediately send the focused one to the display below, because the
    // "is there anything left to swap with?" check ran against the layout
    // after the swap had already happened.
    let mut harness = TestHarness::new().with_windows(2);
    harness.mock_state.add_display(
        EXT_DISPLAY_ID,
        IRect::new(
            0,
            TEST_DISPLAY_HEIGHT,
            EXT_DISPLAY_WIDTH,
            TEST_DISPLAY_HEIGHT + EXT_DISPLAY_HEIGHT,
        ),
        vec![EXT_WORKSPACE_ID],
    );

    let commands = vec![
        Event::MenuOpened { window_id: 0 },
        Event::Command {
            command: Command::Window(Operation::Focus(Direction::Last)),
        },
        Event::Command {
            command: Command::Window(Operation::Stack(Side::West)),
        },
        Event::Command {
            command: Command::Window(Operation::Focus(Direction::North)),
        },
        Event::Command {
            command: Command::PrintState,
        },
        Event::Command {
            command: Command::Window(Operation::Swap(Direction::South)),
        },
        Event::Command {
            command: Command::PrintState,
        },
    ];

    harness
        .on_iteration(4, |world, state| {
            assert_on_workspace!(world, 0, TEST_WORKSPACE_ID);
            assert_on_workspace!(world, 1, TEST_WORKSPACE_ID);
            assert_eq!(state.active_display(), TEST_DISPLAY_ID);
        })
        .on_iteration(6, |world, state| {
            assert_on_workspace!(world, 0, TEST_WORKSPACE_ID);
            assert_on_workspace!(world, 1, TEST_WORKSPACE_ID);
            assert_not_on_workspace!(world, 0, EXT_WORKSPACE_ID);
            assert_not_on_workspace!(world, 1, EXT_WORKSPACE_ID);
            assert_eq!(
                state.active_display(),
                TEST_DISPLAY_ID,
                "swapping inside a stack must not move focus to another display"
            );
        })
        .run(commands);
}

/// Paneru's exit cleanup centers each window on its own display. A hidden
/// workspace's windows are parked at the display's bottom-right corner, so
/// their centers lie in the display below; they used to be centered there.
#[test]
fn test_exit_keeps_hidden_windows_on_their_display() {
    use bevy::ecs::system::RunSystemOnce as _;

    let mut harness = TestHarness::new().with_windows(2);
    harness.mock_state.add_display(
        EXT_DISPLAY_ID,
        IRect::new(
            0,
            TEST_DISPLAY_HEIGHT,
            EXT_DISPLAY_WIDTH,
            TEST_DISPLAY_HEIGHT + EXT_DISPLAY_HEIGHT,
        ),
        vec![EXT_WORKSPACE_ID],
    );

    let commands = vec![
        Event::Command {
            command: Command::Window(Operation::VirtualNumber(1)),
        },
        Event::Command {
            command: Command::PrintState,
        },
    ];

    harness
        .on_iteration(1, |world, _state| {
            // Run the cleanup alone: a frame would also run the exit save,
            // which writes the user's real state file.
            world.write_message(AppExit::Success);
            world
                .run_system_once(crate::ecs::systems::cleanup_on_exit)
                .expect("the exit cleanup runs");
            world.resource_mut::<Messages<AppExit>>().clear();

            let display = IRect::new(0, 0, TEST_DISPLAY_WIDTH, TEST_DISPLAY_HEIGHT);
            let mut query = world.query::<&crate::manager::Window>();
            for window in query.iter(world) {
                let frame = window.frame();
                assert!(
                    display.contains(frame.min) && display.contains(frame.max),
                    "window {} centered at {:?}, off its own display",
                    window.id(),
                    frame
                );
            }
        })
        .run(commands);
}

/// Focusing a window on another display and coming back must not re-derive the
/// strip offset on the display we left: the centering the user asked for there
/// is still what they want to see when they return.
#[test]
fn test_center_survives_display_round_trip() {
    let config: Config = (
        MainOptions {
            auto_center: Some(crate::config::AutoCenter::Off),
            continuous_swipe: Some(false),
            animation_speed: Some(10000.0),
            ..Default::default()
        },
        vec![],
    )
        .into();

    let centered = (TEST_DISPLAY_WIDTH - TEST_WINDOW_WIDTH) / 2;
    let window_x = |world: &mut World, id: WinID| -> i32 {
        let mut query = world.query::<&Window>();
        query
            .iter(world)
            .find(|window| window.id() == id)
            .expect("window not found")
            .frame()
            .min
            .x
    };

    let commands = vec![
        // 0: boot with focus on window 0.
        Event::MenuOpened { window_id: 0 },
        // 1: center it on the main display.
        Event::Command {
            command: Command::Window(Operation::Center),
        },
        // 2: focus moves to the window on the external display.
        Event::Command {
            command: Command::PrintState,
        },
        // 3: and back to window 0.
        Event::Command {
            command: Command::PrintState,
        },
    ];

    TestHarness::new()
        .with_config(config)
        .with_display(
            EXT_DISPLAY_ID,
            IRect::new(0, -EXT_DISPLAY_HEIGHT, EXT_DISPLAY_WIDTH, 0),
            vec![EXT_WORKSPACE_ID],
        )
        .with_windows(4)
        .with_workspace_window(100, EXT_WORKSPACE_ID, |window| {
            window.workspace_id = EXT_WORKSPACE_ID;
        })
        .on_iteration(1, move |world, state| {
            assert_eq!(window_x(world, 0), centered, "window 0 must be centered");
            state.focus_window(100);
        })
        .on_iteration(2, move |_world, state| {
            state.focus_window(0);
        })
        .on_iteration(3, move |world, _state| {
            assert_eq!(
                window_x(world, 0),
                centered,
                "returning from another display must not undo the centering"
            );
        })
        .run(commands);
}

#[test]
fn focusing_another_display_without_switching_its_workspace_does_not_flash() {
    let mut harness = TestHarness::new()
        .with_workspace_popup()
        .with_display(
            EXT_DISPLAY_ID,
            IRect::new(0, -EXT_DISPLAY_HEIGHT, EXT_DISPLAY_WIDTH, 0),
            vec![EXT_WORKSPACE_ID],
        )
        .with_windows(1)
        .with_workspace_window(100, EXT_WORKSPACE_ID, |window| {
            window.workspace_id = EXT_WORKSPACE_ID;
        });
    harness.settle();

    // The focus event can arrive before the active-display notification.
    harness.mock_state.focus_window(100);
    harness.advance(Duration::from_millis(60));
    let world = harness.world();
    let mut active =
        world.query_filtered::<&LayoutStrip, With<crate::ecs::ActiveWorkspaceMarker>>();
    assert_eq!(active.single(world).unwrap().id(), EXT_WORKSPACE_ID);
    let mut messages = world.query::<&crate::ecs::FlashMessage>();
    assert!(
        messages.iter(world).next().is_none(),
        "focus on another display must not flash on the original display"
    );

    harness.mock_state.activate_display(EXT_DISPLAY_ID);
    harness.advance(Duration::from_millis(60));
    let world = harness.world();
    let mut messages = world.query::<&crate::ecs::FlashMessage>();
    assert!(
        messages.iter(world).next().is_none(),
        "recognizing the new display must not turn focus into a workspace popup"
    );

    harness.mock_state.focus_window(0);
    harness.advance(Duration::from_millis(60));
    let world = harness.world();
    let mut messages = world.query::<&crate::ecs::FlashMessage>();
    assert!(
        messages.iter(world).next().is_none(),
        "returning to an unchanged strip must also stay quiet"
    );

    harness.mock_state.activate_display(TEST_DISPLAY_ID);
    harness.advance(Duration::from_millis(60));
    let world = harness.world();
    let mut messages = world.query::<&crate::ecs::FlashMessage>();
    assert!(messages.iter(world).next().is_none());
}

#[test]
fn focus_display_south_does_not_flash() {
    let mut harness = TestHarness::new()
        .with_workspace_popup()
        .with_display(
            EXT_DISPLAY_ID,
            IRect::new(
                0,
                TEST_DISPLAY_HEIGHT,
                EXT_DISPLAY_WIDTH,
                TEST_DISPLAY_HEIGHT + EXT_DISPLAY_HEIGHT,
            ),
            vec![EXT_WORKSPACE_ID],
        )
        .with_windows(1)
        .with_workspace_window(100, EXT_WORKSPACE_ID, |window| {
            window.workspace_id = EXT_WORKSPACE_ID;
        });
    harness.run(vec![
        Event::MenuOpened { window_id: 0 },
        Event::Command {
            command: Command::Window(Operation::FocusDisplay(Direction::South)),
        },
    ]);

    let world = harness.world();
    let mut active =
        world.query_filtered::<&LayoutStrip, With<crate::ecs::ActiveWorkspaceMarker>>();
    assert_eq!(active.single(world).unwrap().id(), EXT_WORKSPACE_ID);
    let mut messages = world.query::<&crate::ecs::FlashMessage>();
    assert!(
        messages.iter(world).next().is_none(),
        "focus_display south must not create a workspace popup"
    );
}

#[test]
fn popup_waits_until_the_destination_display_is_active() {
    let other_space = EXT_WORKSPACE_ID + 1;
    let mut harness = TestHarness::new()
        .with_workspace_popup()
        .with_display(
            EXT_DISPLAY_ID,
            IRect::new(0, -EXT_DISPLAY_HEIGHT, EXT_DISPLAY_WIDTH, 0),
            vec![EXT_WORKSPACE_ID, other_space],
        )
        .with_windows(1)
        .with_workspace_window(100, EXT_WORKSPACE_ID, |window| {
            window.workspace_id = EXT_WORKSPACE_ID;
        });
    harness.settle();

    let target = {
        let world = harness.world();
        world
            .query::<(Entity, &LayoutStrip)>()
            .iter(world)
            .find_map(|(entity, strip)| (strip.id() == other_space).then_some(entity))
            .expect("the other Space's strip")
    };
    harness
        .mock_state
        .activate_workspace(EXT_DISPLAY_ID, other_space, false);

    // Workspace activation arrives while the original display is still marked active.
    harness
        .world()
        .entity_mut(target)
        .insert(crate::ecs::ActiveWorkspaceMarker);
    harness.advance(Duration::from_millis(20));
    let world = harness.world();
    let mut messages = world.query::<&crate::ecs::FlashMessage>();
    assert!(
        messages.iter(world).next().is_none(),
        "the popup must not render on the old display"
    );

    harness.mock_state.activate_display(EXT_DISPLAY_ID);
    harness.advance(Duration::from_millis(60));
    let world = harness.world();
    let mut messages = world.query::<&crate::ecs::FlashMessage>();
    assert!(
        messages.iter(world).any(|message| message.0 == "1"),
        "the pending workspace change should flash after display recognition"
    );
}

/// An empty row 0 must survive its display going away. Despawning it left the
/// space renumbered from "2" — the menu bar lists only the rows that exist —
/// with no switch or reap path that recreates row 0.
#[test]
fn test_empty_baseline_row_survives_display_removal() {
    let mut commands = vec![
        Event::Command {
            command: Command::PrintState,
        },
        Event::DisplayRemoved {
            display_id: TEST_DISPLAY_ID,
        },
    ];
    commands.extend((0..6).map(|_| Event::Command {
        command: Command::PrintState,
    }));
    commands.push(Event::DisplayAdded {
        display_id: TEST_DISPLAY_ID,
    });

    TestHarness::new()
        .with_display(
            EXT_DISPLAY_ID,
            IRect::new(0, -EXT_DISPLAY_HEIGHT, EXT_DISPLAY_WIDTH, 0),
            vec![EXT_WORKSPACE_ID],
        )
        .on_iteration(0, |world, state| {
            let strips = world
                .query::<&LayoutStrip>()
                .iter(world)
                .filter(|strip| strip.id() == TEST_WORKSPACE_ID)
                .map(|strip| strip.virtual_index)
                .collect::<Vec<_>>();
            assert_eq!(strips, vec![0], "the space starts with an empty row 0");
            state.remove_display(TEST_DISPLAY_ID);
        })
        .on_iteration(7, |world, mut state| {
            let entity = world
                .query::<(Entity, &LayoutStrip)>()
                .iter(world)
                .find(|(_, strip)| strip.id() == TEST_WORKSPACE_ID)
                .expect("empty row 0 should be orphaned, not despawned")
                .0;
            assert!(
                world.entity(entity).get::<Timeout>().is_some(),
                "orphaned row 0 should carry a timeout"
            );
            state.add_display(
                TEST_DISPLAY_ID,
                IRect::new(0, 0, TEST_DISPLAY_WIDTH, TEST_DISPLAY_HEIGHT),
                vec![TEST_WORKSPACE_ID],
            );
        })
        .on_iteration(8, |world, _state| {
            let entity = world
                .query::<(Entity, &LayoutStrip)>()
                .iter(world)
                .find(|(_, strip)| strip.id() == TEST_WORKSPACE_ID)
                .expect("row 0 should still exist after the display returns")
                .0;
            assert!(
                world.entity(entity).get::<ChildOf>().is_some(),
                "row 0 should be re-parented to the returning display"
            );
        })
        .run(commands);
}

fn window_entity(world: &mut World, id: WinID) -> Option<Entity> {
    world
        .query::<(&Window, Entity)>()
        .iter(world)
        .find_map(|(window, entity)| (window.id() == id).then_some(entity))
}

/// The external display sits above the built-in one, with window 100 on it.
fn harness_with_display_above() -> TestHarness {
    let ext_bounds = IRect::new(0, -EXT_DISPLAY_HEIGHT, EXT_DISPLAY_WIDTH, 0);
    TestHarness::new()
        .with_windows(1)
        .with_display(EXT_DISPLAY_ID, ext_bounds, vec![EXT_WORKSPACE_ID])
        .with_window(100, |data| {
            data.workspace_id = EXT_WORKSPACE_ID;
            data.frame = IRect::new(100, -EXT_DISPLAY_HEIGHT + 100, 900, -100);
        })
}

/// Runs `operation`, then lets macOS make `lands_on` the active display, as it
/// does once focus or the focused window reaches that display.
fn run_and_land(harness: &mut TestHarness, operation: Operation, lands_on: u32) {
    harness
        .world()
        .write_message::<Event>(window_command(operation));
    harness.advance(Duration::from_millis(300));
    harness.mock_state.os_activate_display(lands_on);
    harness.advance(Duration::from_millis(300));
}

/// A window moved to another display keeps its focus, so macOS reports no new
/// focus. That display still returns to it after a visit to another display.
#[test]
fn test_focus_display_returns_to_a_window_moved_there() {
    let mut harness = TestHarness::new()
        .with_windows(2)
        .with_display(
            EXT_DISPLAY_ID,
            IRect::new(0, -EXT_DISPLAY_HEIGHT, EXT_DISPLAY_WIDTH, 0),
            vec![EXT_WORKSPACE_ID],
        )
        .with_window(100, |data| {
            data.workspace_id = EXT_WORKSPACE_ID;
            data.frame = IRect::new(100, -EXT_DISPLAY_HEIGHT + 100, 900, -100);
        });
    harness
        .world()
        .write_message::<Event>(Event::MenuOpened { window_id: 0 });
    harness.advance(Duration::from_millis(300));
    run_and_land(
        &mut harness,
        Operation::Focus(Direction::Last),
        TEST_DISPLAY_ID,
    );
    run_and_land(
        &mut harness,
        Operation::FocusDisplay(Direction::North),
        EXT_DISPLAY_ID,
    );
    assert_focused!(harness.world(), 100);
    run_and_land(
        &mut harness,
        Operation::FocusDisplay(Direction::South),
        TEST_DISPLAY_ID,
    );
    run_and_land(
        &mut harness,
        Operation::MoveToDisplay(Direction::North),
        EXT_DISPLAY_ID,
    );
    assert_on_workspace!(harness.world(), 1, EXT_WORKSPACE_ID);
    assert_focused!(harness.world(), 1);

    run_and_land(
        &mut harness,
        Operation::FocusDisplay(Direction::South),
        TEST_DISPLAY_ID,
    );
    assert_focused!(harness.world(), 0);
    run_and_land(
        &mut harness,
        Operation::FocusDisplay(Direction::North),
        EXT_DISPLAY_ID,
    );

    assert_focused!(harness.world(), 1);
}

/// A window sent to another display while focus stays behind does not become
/// the window that display returns to.
#[test]
fn test_focus_display_ignores_a_window_sent_there_without_focus() {
    let mut harness = TestHarness::new()
        .with_windows(2)
        .with_display(
            EXT_DISPLAY_ID,
            IRect::new(0, -EXT_DISPLAY_HEIGHT, EXT_DISPLAY_WIDTH, 0),
            vec![EXT_WORKSPACE_ID],
        )
        .with_window(100, |data| {
            data.workspace_id = EXT_WORKSPACE_ID;
            data.frame = IRect::new(100, -EXT_DISPLAY_HEIGHT + 100, 900, -100);
        });
    harness
        .world()
        .write_message::<Event>(Event::MenuOpened { window_id: 0 });
    harness.advance(Duration::from_millis(300));
    run_and_land(
        &mut harness,
        Operation::Focus(Direction::Last),
        TEST_DISPLAY_ID,
    );
    run_and_land(
        &mut harness,
        Operation::FocusDisplay(Direction::North),
        EXT_DISPLAY_ID,
    );
    assert_focused!(harness.world(), 100);
    run_and_land(
        &mut harness,
        Operation::FocusDisplay(Direction::South),
        TEST_DISPLAY_ID,
    );
    assert_focused!(harness.world(), 1);
    run_and_land(
        &mut harness,
        Operation::ToNextDisplay(MoveFocus::Stay),
        TEST_DISPLAY_ID,
    );
    assert_on_workspace!(harness.world(), 1, EXT_WORKSPACE_ID);
    assert_focused!(harness.world(), 0);

    run_and_land(
        &mut harness,
        Operation::FocusDisplay(Direction::North),
        EXT_DISPLAY_ID,
    );

    assert_focused!(harness.world(), 100);
}

/// A display with no window gets its desktop focused, which makes it the
/// active display without moving the pointer.
#[test]
fn test_focus_display_without_a_window_focuses_its_desktop() {
    let ext_bounds = IRect::new(0, -EXT_DISPLAY_HEIGHT, EXT_DISPLAY_WIDTH, 0);
    TestHarness::new()
        .with_windows(1)
        .with_display(EXT_DISPLAY_ID, ext_bounds, vec![EXT_WORKSPACE_ID])
        .on_iteration(1, move |world, state| {
            let target = world
                .query::<&Display>()
                .iter(world)
                .find(|display| display.id() == EXT_DISPLAY_ID)
                .map(Display::bounds)
                .expect("the target display should exist");
            assert_eq!(state.focused_desktop(), Some(target));
            assert_eq!(state.cursor_position(), Origin::ZERO);
        })
        .run(vec![
            Event::MenuOpened { window_id: 0 },
            window_command(Operation::FocusDisplay(Direction::North)),
        ]);
}

/// The flash messages on screen, oldest first.
fn flash_messages(world: &mut World) -> Vec<String> {
    let mut query = world.query::<&crate::ecs::FlashMessage>();
    query.iter(world).map(|message| message.0.clone()).collect()
}

/// A harness with `windows` windows whose display at `bounds` has none, so
/// focusing that display focuses its desktop.
fn harness_with_empty_display(windows: i32, bounds: IRect) -> TestHarness {
    TestHarness::new().with_windows(windows).with_display(
        EXT_DISPLAY_ID,
        bounds,
        vec![EXT_WORKSPACE_ID],
    )
}

fn harness_with_empty_display_above() -> TestHarness {
    harness_with_empty_display(1, IRect::new(0, -EXT_DISPLAY_HEIGHT, EXT_DISPLAY_WIDTH, 0))
}

/// Sends each command and runs one frame after it.
fn send(harness: &mut TestHarness, events: Vec<Event>) {
    for event in events {
        harness.world().write_message::<Event>(event);
        harness.advance(Duration::from_millis(20));
    }
}

/// Runs past the engine's wait for a desktop focus to take effect.
fn wait_out_desktop_focus(harness: &mut TestHarness) {
    harness.advance(Duration::from_secs(1));
}

/// A desktop focus that makes its display active shows no message.
#[test]
fn test_accepted_desktop_focus_shows_no_message() {
    let mut harness = harness_with_empty_display_above();
    send(
        &mut harness,
        vec![
            Event::MenuOpened { window_id: 0 },
            window_command(Operation::FocusDisplay(Direction::North)),
        ],
    );
    wait_out_desktop_focus(&mut harness);

    assert_eq!(harness.mock_state.active_display(), EXT_DISPLAY_ID);
    assert_eq!(flash_messages(harness.world()), [] as [String; 0]);
}

/// macOS can ignore a desktop focus and still report success. The engine
/// then sees that the display did not become active and says so.
#[test]
fn test_ignored_desktop_focus_shows_a_message() {
    let mut harness = harness_with_empty_display_above();
    harness.mock_state.ignore_desktop_focus();
    send(
        &mut harness,
        vec![
            Event::MenuOpened { window_id: 0 },
            window_command(Operation::FocusDisplay(Direction::North)),
        ],
    );
    harness.advance(Duration::from_millis(400));
    assert!(
        flash_messages(harness.world()).is_empty(),
        "macOS gets time to act before the check"
    );
    wait_out_desktop_focus(&mut harness);

    assert_eq!(harness.mock_state.active_display(), TEST_DISPLAY_ID);
    assert_eq!(
        flash_messages(harness.world()),
        vec!["macOS did not switch to the other display".to_owned()]
    );
}

/// Once the display is active the check ends, so a switch back before the
/// wait ends, such as a click on the first display, is not a refusal. Here
/// macOS makes the display active a while after the request.
#[test]
fn test_switch_back_after_a_late_desktop_focus_shows_no_message() {
    let mut harness = harness_with_empty_display_above();
    harness.mock_state.ignore_desktop_focus();
    send(
        &mut harness,
        vec![
            Event::MenuOpened { window_id: 0 },
            window_command(Operation::FocusDisplay(Direction::North)),
        ],
    );
    harness.advance(Duration::from_millis(100));
    harness.mock_state.activate_display(EXT_DISPLAY_ID);
    harness.advance(Duration::from_millis(40));
    harness.mock_state.activate_display(TEST_DISPLAY_ID);
    wait_out_desktop_focus(&mut harness);

    assert_eq!(flash_messages(harness.world()), [] as [String; 0]);
}

/// A newer focus replaces the desktop focus the check waits on, so the
/// check does not report on a request the user already moved past.
#[test]
fn test_newer_focus_cancels_the_desktop_focus_check() {
    let mut harness =
        harness_with_empty_display(2, IRect::new(0, -EXT_DISPLAY_HEIGHT, EXT_DISPLAY_WIDTH, 0));
    harness.mock_state.ignore_desktop_focus();
    send(
        &mut harness,
        vec![
            Event::MenuOpened { window_id: 0 },
            window_command(Operation::Focus(Direction::Last)),
            window_command(Operation::FocusDisplay(Direction::North)),
            window_command(Operation::FocusEdge(Side::West, Reach::Display)),
        ],
    );
    wait_out_desktop_focus(&mut harness);

    assert_eq!(flash_messages(harness.world()), [] as [String; 0]);
}

/// A held edge key crosses to an empty display once and ignores its
/// repeats. An ignored repeat is no newer focus, so a refusal of the fresh
/// press still shows the message.
#[test]
fn test_ignored_repeat_keeps_the_desktop_focus_check() {
    let mut harness =
        harness_with_empty_display(1, IRect::new(-EXT_DISPLAY_WIDTH, 0, 0, EXT_DISPLAY_HEIGHT));
    harness.mock_state.ignore_desktop_focus();
    send(
        &mut harness,
        vec![
            Event::MenuOpened { window_id: 0 },
            window_command(Operation::Focus(Direction::First)),
            window_command(Operation::FocusEdge(Side::West, Reach::Display)),
            window_command(Operation::FocusEdge(Side::West, Reach::Strip)),
        ],
    );
    assert!(
        harness.mock_state.focused_desktop().is_some(),
        "the fresh press crossed"
    );
    wait_out_desktop_focus(&mut harness);

    assert_eq!(
        flash_messages(harness.world()),
        vec!["macOS did not switch to the other display".to_owned()]
    );
}

/// Centre column and moving a window to another display leave the pointer
/// where it is.
#[test]
fn test_center_and_move_to_display_keep_the_pointer() {
    harness_with_display_above()
        .on_iteration(2, |_world, state| {
            assert_eq!(state.cursor_position(), Origin::ZERO);
        })
        .on_iteration(3, |world, state| {
            assert_on_workspace!(world, 0, EXT_WORKSPACE_ID);
            assert_eq!(state.cursor_position(), Origin::ZERO);
        })
        .run(vec![
            Event::MenuOpened { window_id: 0 },
            window_command(Operation::Focus(Direction::First)),
            window_command(Operation::Center),
            window_command(Operation::MoveToDisplay(Direction::North)),
        ]);
}

/// Focus moves to the display in the pressed direction and nowhere else,
/// and the pointer stays where it is.
#[test]
fn test_focus_display_follows_the_physical_arrangement() {
    harness_with_display_above()
        .on_iteration(2, |world, state| {
            assert_focused!(world, 0);
            assert_eq!(state.cursor_position(), Origin::ZERO);
        })
        .on_iteration(3, |world, state| {
            assert_focused!(world, 100);
            assert_eq!(state.cursor_position(), Origin::ZERO);
            assert_eq!(state.focused_desktop(), None);
        })
        .run(vec![
            Event::MenuOpened { window_id: 0 },
            window_command(Operation::Focus(Direction::First)),
            window_command(Operation::FocusDisplay(Direction::South)),
            window_command(Operation::FocusDisplay(Direction::North)),
        ]);
}

#[test]
fn test_focus_display_keeps_the_foreground_native_tab() {
    for remember_background in [false, true] {
        harness_with_display_above()
            .with_window(101, |data| {
                data.workspace_id = EXT_WORKSPACE_ID;
                data.frame = IRect::new(900, -EXT_DISPLAY_HEIGHT + 100, 1300, -100);
            })
            .on_iteration(1, move |world, state| {
                let front = find_window_entity(100, world);
                let back = find_window_entity(101, world);
                for mut strip in world.query::<&mut LayoutStrip>().iter_mut(world) {
                    if strip.id() == EXT_WORKSPACE_ID {
                        strip.append_tab_group(&[front, back]);
                    }
                }
                let mut history = world.resource_mut::<crate::ecs::focus::FocusHistory>();
                history.forget(front);
                history.forget(back);
                if remember_background {
                    history.record(EXT_WORKSPACE_ID, back, None);
                }
                state.window_visible(101, false);
            })
            .on_iteration(3, |world, _state| {
                assert_focused!(world, 100);
            })
            .run(vec![
                Event::MenuOpened { window_id: 0 },
                window_command(Operation::Focus(Direction::First)),
                Event::Command {
                    command: Command::PrintState,
                },
                window_command(Operation::FocusDisplay(Direction::North)),
            ]);
    }
}

/// The focused window moves to the display in the pressed direction only.
#[test]
fn test_move_to_display_follows_the_physical_arrangement() {
    harness_with_display_above()
        .on_iteration(2, |world, _state| {
            assert_on_workspace!(world, 0, TEST_WORKSPACE_ID);
        })
        .on_iteration(3, |world, _state| {
            assert_on_workspace!(world, 0, EXT_WORKSPACE_ID);
            assert_not_on_workspace!(world, 0, TEST_WORKSPACE_ID);
        })
        .run(vec![
            Event::MenuOpened { window_id: 0 },
            window_command(Operation::Focus(Direction::First)),
            window_command(Operation::MoveToDisplay(Direction::East)),
            window_command(Operation::MoveToDisplay(Direction::North)),
        ]);
}

#[test]
fn test_move_to_display_round_trip_refits_source_strip_with_continuous_swipe() {
    assert_display_round_trip_refits_source_strip(true);
}

#[test]
fn test_move_to_display_round_trip_refits_source_strip_without_continuous_swipe() {
    assert_display_round_trip_refits_source_strip(false);
}

/// Windows 1 to 3 on the main display below and window 0 on the display
/// above. The arrival tests focus window 3 before they leave the main
/// display, so window 0 arrives after that last column.
fn display_round_trip_harness(
    options: MainOptions,
    origin_x: i32,
    middle_width: i32,
) -> TestHarness {
    let config: Config = (
        MainOptions {
            padding_left: Some(4),
            padding_right: Some(4),
            ..options
        },
        vec![],
    )
        .into();
    let mut harness = TestHarness::new()
        .with_config(config)
        .with_display(
            TEST_DISPLAY_ID,
            IRect::new(origin_x, 1440, origin_x + 2048, 2772),
            vec![TEST_WORKSPACE_ID],
        )
        .with_display(
            EXT_DISPLAY_ID,
            IRect::new(0, 0, 2560, 1440),
            vec![EXT_WORKSPACE_ID],
        );

    for (id, x, width) in [
        (1, 4, 508),
        (2, 512, middle_width),
        (3, 512 + middle_width, 508),
    ] {
        harness = harness.with_workspace_window(id, TEST_WORKSPACE_ID, |window| {
            window.frame = IRect::new(origin_x + x, 1460, origin_x + x + width, 2772);
        });
    }
    harness.with_workspace_window(0, EXT_WORKSPACE_ID, |window| {
        window.frame = IRect::new(996, 20, 1706, 1440);
    })
}

/// A window open at launch on one display and later moved to another must
/// stay on the display that now holds it when the engine exits, not jump back
/// to its frame from before launch.
#[test]
fn exit_cleanup_keeps_a_moved_window_on_its_current_display() {
    let main_bounds = IRect::new(0, 1440, 2048, 2772);
    let mut harness = pending_display_arrival(MainOptions::default(), 0, 890);
    harness.advance(Duration::from_secs(3));

    let world = harness.world();
    run_exit_cleanup(world);

    let frame = harness.mock_state.create_window(0).frame();
    assert!(
        main_bounds.contains(frame.min) && main_bounds.contains(frame.max),
        "exit frame {frame:?} must lie inside the main display {main_bounds:?}"
    );
}

fn assert_display_round_trip_refits_source_strip(continuous_swipe: bool) {
    let harness = display_round_trip_harness(
        MainOptions {
            auto_center: Some(crate::config::AutoCenter::Off),
            continuous_swipe: Some(continuous_swipe),
            ..Default::default()
        },
        0,
        890,
    );
    harness
        .on_iteration(2, |world, state| {
            assert_focused!(world, 0);
            assert_window_at!(world, 1, 4, 1460);
            assert_window_at!(world, 2, 512, 1460);
            assert_window_at!(world, 3, 1402, 1460);
            state.os_activate_display(EXT_DISPLAY_ID);
        })
        .on_iteration(4, |world, state| {
            assert_on_workspace!(world, 0, TEST_WORKSPACE_ID);
            state.update_window(0, |window| window.workspace_id = TEST_WORKSPACE_ID);
            state.os_activate_display(TEST_DISPLAY_ID);
        })
        .on_iteration(5, |world, state| {
            assert_focused!(world, 0);
            assert_on_workspace!(world, 0, TEST_WORKSPACE_ID);
            assert_eq!(state.active_display(), TEST_DISPLAY_ID);
            let first = find_window_entity(1, world);
            assert!(
                world.get::<Window>(first).unwrap().frame().min.x < 4,
                "inserting the fourth column must scroll the overflowing strip"
            );
        })
        .on_iteration(6, |world, state| {
            assert_on_workspace!(world, 0, EXT_WORKSPACE_ID);
            state.update_window(0, |window| window.workspace_id = EXT_WORKSPACE_ID);
            state.os_activate_display(EXT_DISPLAY_ID);
        })
        .on_iteration(7, |world, state| {
            assert_focused!(world, 0);
            assert_on_workspace!(world, 0, EXT_WORKSPACE_ID);
            assert_not_on_workspace!(world, 0, TEST_WORKSPACE_ID);
            assert_eq!(state.active_display(), EXT_DISPLAY_ID);

            let frames: Vec<_> = [1, 2, 3]
                .into_iter()
                .map(|id| {
                    assert_on_workspace!(world, id, TEST_WORKSPACE_ID);
                    let entity = find_window_entity(id, world);
                    world.get::<Window>(entity).unwrap().frame()
                })
                .collect();
            assert_eq!(
                frames.iter().map(IRect::width).collect::<Vec<_>>(),
                vec![508, 890, 508],
                "the surviving columns must retain their widths"
            );
            assert!(
                frames.iter().all(|frame| frame.min.x >= 4 && frame.max.x <= 2044),
                "all three surviving columns fit and must remain visible after the round trip: {frames:?}"
            );
            assert_eq!(frames[1].min.x - frames[0].min.x, 508);
            assert_eq!(frames[2].min.x - frames[1].min.x, 890);
        })
        .run(vec![
            Event::MenuOpened { window_id: 1 },
            window_command(Operation::Focus(Direction::Last)),
            window_command(Operation::FocusDisplay(Direction::North)),
            Event::Command {
                command: Command::PrintState,
            },
            window_command(Operation::MoveToDisplay(Direction::South)),
            Event::Command {
                command: Command::PrintState,
            },
            window_command(Operation::MoveToDisplay(Direction::North)),
            Event::Command {
                command: Command::PrintState,
            },
        ]);
}

fn source_strip_after_arrival(
    options: MainOptions,
    origin_x: i32,
    middle_width: i32,
) -> TestHarness {
    let mut harness = display_round_trip_harness(options, origin_x, middle_width);
    harness.run(vec![
        Event::MenuOpened { window_id: 1 },
        window_command(Operation::Focus(Direction::Last)),
        window_command(Operation::FocusDisplay(Direction::North)),
    ]);
    harness.mock_state.os_activate_display(EXT_DISPLAY_ID);
    harness.run(vec![
        Event::Command {
            command: Command::PrintState,
        },
        window_command(Operation::MoveToDisplay(Direction::South)),
    ]);
    harness
        .mock_state
        .update_window(0, |window| window.workspace_id = TEST_WORKSPACE_ID);
    harness.mock_state.os_activate_display(TEST_DISPLAY_ID);
    harness.advance(Duration::from_millis(500));
    assert_focused!(harness.world(), 0);
    assert_on_workspace!(harness.world(), 0, TEST_WORKSPACE_ID);
    harness
}

fn source_frames(harness: &TestHarness) -> [IRect; 3] {
    [1, 2, 3].map(|id| harness.mock_state.create_window(id).frame())
}

#[test]
fn test_move_to_display_right_aligns_overflowing_arrival_after_width_adaptation() {
    let mut harness = source_strip_after_arrival(
        MainOptions {
            auto_center: Some(crate::config::AutoCenter::Off),
            ..Default::default()
        },
        0,
        890,
    );
    assert_focused!(harness.world(), 0);
    assert_eq!(harness.mock_state.active_display(), TEST_DISPLAY_ID);
    for id in [1, 2, 3, 0] {
        assert_on_workspace!(harness.world(), id, TEST_WORKSPACE_ID);
        assert_not_on_workspace!(harness.world(), id, EXT_WORKSPACE_ID);
    }

    let frames = [1, 2, 3, 0].map(|id| harness.mock_state.create_window(id).frame());
    assert_eq!(
        frames.map(|frame| frame.width()),
        [508, 890, 508, 568],
        "the arriving width must adapt from 710/2552 to the 2040-point viewport"
    );
    let world = harness.world();
    let expected_columns = [1, 2, 3, 0].map(|id| find_window_entity(id, world));
    let destination = world
        .query::<&LayoutStrip>()
        .iter(world)
        .find(|strip| strip.id() == TEST_WORKSPACE_ID)
        .unwrap();
    assert_eq!(
        destination.all_columns(),
        expected_columns,
        "arrival must append the column without changing the existing order"
    );
    assert_eq!(
        frames[3].max.x, 2044,
        "the focused last column must finish at the usable right edge after width adaptation"
    );
}

fn pending_display_arrival(options: MainOptions, origin_x: i32, middle_width: i32) -> TestHarness {
    begin_display_arrival(display_round_trip_harness(options, origin_x, middle_width))
}

fn begin_display_arrival(harness: TestHarness) -> TestHarness {
    send_display_arrival(prepare_display_arrival(harness))
}

fn prepare_display_arrival(mut harness: TestHarness) -> TestHarness {
    harness.run(vec![
        Event::MenuOpened { window_id: 1 },
        window_command(Operation::Focus(Direction::Last)),
        window_command(Operation::FocusDisplay(Direction::North)),
    ]);
    harness.mock_state.os_activate_display(EXT_DISPLAY_ID);
    harness.run(vec![Event::Command {
        command: Command::PrintState,
    }]);
    harness
}

fn send_display_arrival(mut harness: TestHarness) -> TestHarness {
    harness
        .world()
        .write_message(window_command(Operation::MoveToDisplay(Direction::South)));
    harness.advance(Duration::from_millis(20));
    harness
        .mock_state
        .update_window(0, |window| window.workspace_id = TEST_WORKSPACE_ID);
    harness.mock_state.os_activate_display(TEST_DISPLAY_ID);
    harness.advance(Duration::from_millis(60));
    harness
}

#[test]
fn test_overflowing_arrival_uses_pending_width_and_survives_delayed_focus() {
    for continuous_swipe in [false, true] {
        for hidden_ratio in [0.0, 0.5, 1.0] {
            let mut harness = pending_display_arrival(
                MainOptions {
                    animation_speed: Some(8.0),
                    continuous_swipe: Some(continuous_swipe),
                    window_hidden_ratio: Some(hidden_ratio),
                    ..Default::default()
                },
                -2048,
                890,
            );
            let world = harness.world();
            let entity = find_window_entity(0, world);
            let slot = world.get::<crate::ecs::LayoutPosition>(entity).unwrap().0;
            let target = world
                .query::<(&LayoutStrip, &crate::ecs::RepositionMarker)>()
                .iter(world)
                .find(|(strip, _)| strip.contains(entity))
                .unwrap()
                .1
                .0;
            assert_eq!(slot.x + target.x + 568, -4);
            harness.advance(Duration::from_millis(140));
            if continuous_swipe {
                harness
                    .world()
                    .write_message(Event::WindowFocused { window_id: 0 });
            }
            harness.advance(Duration::from_secs(3));
            assert_focused!(harness.world(), 0);
            let frame = harness.mock_state.create_window(0).frame();
            assert_eq!(frame.width(), 568);
            assert_eq!(
                frame.max.x, -4,
                "continuous={continuous_swipe}, hidden={hidden_ratio}"
            );
            assert_window_at!(harness.world(), 0, -572, 1460);
        }
    }
}

#[test]
fn test_arrival_keeps_all_fit_and_auto_center_placement() {
    for (auto_center, middle_width) in [(false, 200), (true, 890)] {
        let mut harness = source_strip_after_arrival(
            MainOptions {
                auto_center: Some(auto_center.into()),
                ..Default::default()
            },
            0,
            middle_width,
        );
        assert_eq!(harness.mock_state.create_window(0).frame().min.x, 669);
        assert_window_at!(harness.world(), 0, 669, 1460);
    }
}

#[test]
fn test_arrival_keeps_a_later_center_or_snap() {
    for operation in [Operation::Center, Operation::Snap] {
        let mut harness = pending_display_arrival(MainOptions::default(), 0, 890);
        harness.world().write_message(window_command(operation));
        harness.advance(Duration::from_millis(40));
        let placed = harness.mock_state.create_window(0).frame().min.x;
        harness.advance(Duration::from_millis(500));
        let frame = harness.mock_state.create_window(0).frame();
        assert_eq!(frame.width(), 568);
        assert_eq!(
            frame.min.x, placed,
            "arrival must preserve the newer placement"
        );
    }
}

#[test]
fn test_arrival_allows_free_panning_after_placement() {
    let mut harness = source_strip_after_arrival(
        MainOptions {
            swipe_gesture_fingers: Some(3),
            ..Default::default()
        },
        0,
        890,
    );
    assert_eq!(harness.mock_state.create_window(0).frame().max.x, 2044);
    // A swipe moves the strip under the pointer, so the pointer is on the
    // display the window arrived on.
    harness
        .mock_state
        .set_cursor_position(IVec2::new(1000, 1450));
    harness.run(vec![Event::Swipe {
        delta: -0.04,
        fingers: 3,
        distance_cm: 0.0,
    }]);
    assert_ne!(harness.mock_state.create_window(0).frame().max.x, 2044);
    let frames = [1, 2, 3, 0].map(|id| harness.mock_state.create_window(id).frame());
    assert!(frames.windows(2).all(|pair| pair[0].max.x == pair[1].min.x));
}

#[test]
fn test_arrival_preserves_a_completed_modifier_scroll() {
    let mut harness = pending_display_arrival(MainOptions::default(), 0, 890);
    // A scroll moves the strip under the pointer, so the pointer is on the
    // display the window arrives on.
    harness
        .mock_state
        .set_cursor_position(IVec2::new(1000, 1450));
    harness.world().write_message(Event::Scroll { delta: -0.1 });
    // A wheel tick counts as finished after a 150 ms pause.
    harness.advance(Duration::from_millis(160));
    let before = harness.mock_state.create_window(0).frame().min.x;
    harness.advance(Duration::from_millis(40));
    let world = harness.world();
    let entity = find_window_entity(0, world);
    let strip = world
        .query::<(Entity, &LayoutStrip)>()
        .iter(world)
        .find(|(_, strip)| strip.contains(entity))
        .unwrap()
        .0;
    assert!(world.get::<crate::ecs::Scrolling>(strip).is_none());
    harness.advance(Duration::from_millis(500));
    let after = harness.mock_state.create_window(0).frame().min.x;
    assert_eq!(
        after, before,
        "arrival must preserve a completed modifier-scroll"
    );
}

#[test]
fn test_repeated_display_transfer_preserves_width_ratio() {
    let mut harness = pending_display_arrival(MainOptions::default(), 0, 890);
    harness
        .world()
        .write_message(window_command(Operation::MoveToDisplay(Direction::North)));
    harness.advance(Duration::from_millis(60));
    harness
        .mock_state
        .update_window(0, |window| window.workspace_id = EXT_WORKSPACE_ID);
    harness.mock_state.os_activate_display(EXT_DISPLAY_ID);
    harness.advance(Duration::from_millis(60));
    assert_on_workspace!(harness.world(), 0, EXT_WORKSPACE_ID);
    harness.advance(Duration::from_millis(500));
    // Window 0 started at 710 px (1706 - 996) on EXT_DISPLAY; preserving its
    // exact WidthRatio across the round-trip avoids the old 710 -> 568 -> 711 rounding drift.
    assert_eq!(harness.mock_state.create_window(0).frame().width(), 710);
}

#[test]
fn test_arrival_keeps_a_later_reorder() {
    let mut harness = pending_display_arrival(MainOptions::default(), 0, 890);
    harness
        .world()
        .write_message(window_command(Operation::Swap(Direction::West)));
    harness.advance(Duration::from_millis(40));
    let placed = harness.mock_state.create_window(0).frame().min.x;
    harness.advance(Duration::from_millis(500));
    let frame = harness.mock_state.create_window(0).frame();
    assert_eq!(frame.width(), 568);
    assert_eq!(frame.min.x, placed);
    let world = harness.world();
    let entity = find_window_entity(0, world);
    assert!(world.query::<&LayoutStrip>().iter(world).any(|strip| {
        strip.contains(entity) && !matches!(strip.last(), Ok(crate::ecs::layout::Column::Single(last)) if *last == entity)
    }));
}

#[test]
fn test_arrival_consumes_intent_when_native_width_is_constrained() {
    let harness =
        prepare_display_arrival(display_round_trip_harness(MainOptions::default(), 0, 890));
    harness
        .mock_state
        .update_window(0, |window| window.maximum_size = Some(Size::new(500, 1312)));
    let mut harness = send_display_arrival(harness);
    harness.advance(Duration::from_secs(2));
    let frame = harness.mock_state.create_window(0).frame();
    assert_eq!(frame.width(), 500);
    let world = harness.world();
    let entity = find_window_entity(0, world);
    assert_eq!(world.get::<crate::ecs::Bounds>(entity).unwrap().x, 500);
    assert!(world.get::<crate::ecs::PlaceAfterArrival>(entity).is_none());
    assert!(
        world
            .get::<crate::ecs::ReshuffleAroundMarker>(entity)
            .is_none()
    );
}

#[test]
fn test_arrival_window_close_clears_intent() {
    let mut harness = pending_display_arrival(MainOptions::default(), 0, 890);
    harness.mock_state.os_close_window(0);
    harness.advance(Duration::from_secs(1));
    let world = harness.world();
    assert!(
        world
            .query::<&Window>()
            .iter(world)
            .all(|window| window.id() != 0)
    );
    assert!(
        world
            .query::<&crate::ecs::PlaceAfterArrival>()
            .iter(world)
            .next()
            .is_none()
    );
}

#[test]
fn test_arrival_uses_the_destination_width_before_layout() {
    let mut grows = begin_display_arrival(
        display_round_trip_harness(MainOptions::default(), 0, 700)
            .with_display(
                TEST_DISPLAY_ID,
                IRect::new(0, 1440, 2560, 2772),
                vec![TEST_WORKSPACE_ID],
            )
            .with_display(
                EXT_DISPLAY_ID,
                IRect::new(0, 0, 2048, 1440),
                vec![EXT_WORKSPACE_ID],
            ),
    );
    assert_eq!(grows.mock_state.create_window(0).frame().max.x, 2556);
    grows.advance(Duration::from_millis(500));
    let frame = grows.mock_state.create_window(0).frame();
    assert_eq!(frame.width(), 888);
    assert_eq!(frame.max.x, 2556);

    let mut shrinks = pending_display_arrival(MainOptions::default(), 0, 400);
    let initial = shrinks.mock_state.create_window(0).frame();
    assert_eq!(initial.min.x, 669);
    shrinks.advance(Duration::from_millis(500));
    let frame = shrinks.mock_state.create_window(0).frame();
    assert_eq!(frame.width(), 568);
    assert_eq!(
        frame.min.x, initial.min.x,
        "fitting content keeps generic placement"
    );
}

#[test]
fn test_arrival_resize_survives_a_replaced_native_handle() {
    let mut harness = pending_display_arrival(MainOptions::default(), 0, 890);
    let original = find_window_entity(0, harness.world());
    harness.mock_state.os_transfer_window(0, TEST_WORKSPACE_ID);
    harness.advance(Duration::from_secs(2));
    assert_eq!(find_window_entity(0, harness.world()), original);
    assert_on_workspace!(harness.world(), 0, TEST_WORKSPACE_ID);
    assert_focused!(harness.world(), 0);
    assert_eq!(harness.mock_state.create_window(0).frame().max.x, 2044);
    assert_eq!(harness.mock_state.create_window(0).frame().width(), 568);
}

#[test]
fn test_source_refit_preserves_overflow_and_auto_center_anchoring() {
    for (auto_center, middle_width) in [(false, 1400), (true, 890)] {
        let mut harness = source_strip_after_arrival(
            MainOptions {
                auto_center: Some(auto_center.into()),
                ..Default::default()
            },
            0,
            middle_width,
        );
        let before = source_frames(&harness);
        assert!(before[2].min.x >= 4 && before[2].max.x <= 2044);
        harness.run(vec![window_command(Operation::MoveToDisplay(
            Direction::North,
        ))]);
        let after = source_frames(&harness);
        if auto_center {
            assert_eq!(
                after, before,
                "source neighbour anchoring must remain unchanged"
            );
        } else {
            // The strip still overflows, so it closes the space the column
            // left at its end instead of leaving an empty band (#320).
            assert_eq!(after[2].max.x, 2044, "{after:?}");
            assert_eq!(
                after.map(|frame| frame.width()),
                before.map(|frame| frame.width())
            );
        }
    }
}

#[test]
fn test_source_refit_preserves_fixed_edge_after_stale_center() {
    let mut harness = display_round_trip_harness(
        MainOptions {
            continuous_swipe: Some(false),
            ..Default::default()
        },
        0,
        890,
    );
    harness.run(vec![
        Event::MenuOpened { window_id: 1 },
        window_command(Operation::Focus(Direction::First)),
        window_command(Operation::Center),
    ]);
    assert_eq!(source_frames(&harness)[0].min.x, 770);
    harness.run(vec![window_command(Operation::MoveToDisplay(
        Direction::North,
    ))]);
    assert_eq!(
        source_frames(&harness)[1].min.x,
        4,
        "removing a centered column must restore the noncontinuous left edge"
    );
}

#[test]
fn test_source_refit_discards_stale_center_placement() {
    let mut harness = source_strip_after_arrival(MainOptions::default(), 0, 890);
    harness.run(vec![window_command(Operation::Center)]);
    assert!(source_frames(&harness)[0].min.x < 4);
    harness.run(vec![window_command(Operation::MoveToDisplay(
        Direction::North,
    ))]);
    assert!(
        source_frames(&harness)
            .iter()
            .all(|frame| frame.min.x >= 4 && frame.max.x <= 2044)
    );
}

#[test]
fn test_source_refit_uses_nonzero_viewport_and_ignores_hidden_ratio() {
    let mut harness = source_strip_after_arrival(
        MainOptions {
            window_hidden_ratio: Some(1.0),
            ..Default::default()
        },
        -2048,
        890,
    );
    harness.run(vec![window_command(Operation::MoveToDisplay(
        Direction::North,
    ))]);
    assert!(
        source_frames(&harness)
            .iter()
            .all(|frame| frame.min.x >= -2044 && frame.max.x <= -4)
    );
}

#[test]
fn test_source_refit_preserves_a_fitting_pending_target() {
    let mut harness = source_strip_after_arrival(MainOptions::default(), 0, 890);
    let world = harness.world();
    let strip = world
        .query::<(Entity, &LayoutStrip)>()
        .iter(world)
        .find(|(_, strip)| strip.id() == TEST_WORKSPACE_ID)
        .unwrap()
        .0;
    world
        .entity_mut(strip)
        .insert(crate::ecs::RepositionMarker(IVec2::new(100, 1460)));
    harness.run(vec![window_command(Operation::MoveToDisplay(
        Direction::North,
    ))]);
    assert_eq!(
        source_frames(&harness)[0].min.x,
        100,
        "an already fitting target needs no correction"
    );
}

#[test]
fn test_source_refit_survives_delayed_stay_focus_during_animation() {
    assert_source_refit_survives_delayed_stay_focus(0.0);
}

#[test]
fn test_source_refit_survives_delayed_stay_focus_with_hidden_ratio() {
    assert_source_refit_survives_delayed_stay_focus(0.5);
}

fn assert_source_refit_survives_delayed_stay_focus(hidden_ratio: f64) {
    let mut harness = source_strip_after_arrival(
        MainOptions {
            window_hidden_ratio: Some(hidden_ratio),
            ..Default::default()
        },
        0,
        890,
    );
    let config: Config = (
        MainOptions {
            animation_speed: Some(8.0),
            window_hidden_ratio: Some(hidden_ratio),
            padding_left: Some(4),
            padding_right: Some(4),
            ..Default::default()
        },
        vec![],
    )
        .into();
    harness.world().insert_resource(config);
    harness
        .world()
        .write_message(window_command(Operation::ToNextDisplay(MoveFocus::Stay)));
    harness.advance(Duration::from_millis(60));
    harness
        .mock_state
        .update_window(0, |window| window.workspace_id = EXT_WORKSPACE_ID);
    assert!(
        source_frames(&harness)[0].min.x < 4,
        "the focus event must arrive before the animation finishes"
    );
    harness
        .world()
        .write_message(Event::WindowFocused { window_id: 3 });
    harness.advance(Duration::from_millis(2000));
    assert_focused!(harness.world(), 3);
    assert_eq!(harness.mock_state.active_display(), TEST_DISPLAY_ID);
    assert!(
        source_frames(&harness)
            .iter()
            .all(|frame| frame.min.x >= 4 && frame.max.x <= 2044),
        "delayed source focus must not stop the fitting correction: {:?}",
        source_frames(&harness)
    );
}

#[test]
fn test_move_to_display_keeps_focus_when_the_app_rebuilds_the_ax_element() {
    let moved = Rc::new(Cell::new(None));
    let recorded = moved.clone();
    harness_with_display_above()
        .on_iteration(2, move |world, state| {
            assert_on_workspace!(world, 0, EXT_WORKSPACE_ID);
            recorded.set(Some(find_window_entity(0, world)));
            state.os_transfer_window(0, EXT_WORKSPACE_ID);
            state.os_activate_display(EXT_DISPLAY_ID);
        })
        .on_iteration(3, move |world, state| {
            assert_eq!(
                state.focused_window_id(TEST_PROCESS_ID),
                Some(0),
                "the app should still report the moved window as focused"
            );
            assert_focused!(world, 0);
            assert_eq!(
                window_entity(world, 0),
                moved.get(),
                "the moved window should keep its entity"
            );
            assert_on_workspace!(world, 0, EXT_WORKSPACE_ID);
        })
        .on_iteration(4, |world, _state| {
            assert_on_workspace!(world, 0, TEST_WORKSPACE_ID);
            assert_on_workspace!(world, 100, EXT_WORKSPACE_ID);
        })
        .run(vec![
            Event::MenuOpened { window_id: 0 },
            window_command(Operation::Focus(Direction::First)),
            window_command(Operation::MoveToDisplay(Direction::North)),
            Event::Command {
                command: Command::PrintState,
            },
            window_command(Operation::MoveToDisplay(Direction::South)),
        ]);
}

/// Sending a window away leaves focus on its source neighbour, and the sent
/// window stays managed on the target even when its AX element is rebuilt.
#[test]
fn test_send_to_display_keeps_the_window_when_the_app_rebuilds_the_ax_element() {
    let moved = Rc::new(Cell::new(None));
    let recorded = moved.clone();
    harness_with_display_above()
        .with_window(1, |_| {})
        .on_iteration(2, move |world, state| {
            assert_on_workspace!(world, 0, EXT_WORKSPACE_ID);
            recorded.set(Some(find_window_entity(0, world)));
            state.os_transfer_window(0, EXT_WORKSPACE_ID);
        })
        .on_iteration(3, move |world, state| {
            assert_eq!(state.focused_window_id(TEST_PROCESS_ID), Some(1));
            assert_focused!(world, 1);
            assert_eq!(
                window_entity(world, 0),
                moved.get(),
                "the sent window should keep its entity"
            );
            assert_on_workspace!(world, 0, EXT_WORKSPACE_ID);
        })
        .run(vec![
            Event::MenuOpened { window_id: 0 },
            window_command(Operation::Focus(Direction::First)),
            window_command(Operation::ToNextDisplay(MoveFocus::Stay)),
            Event::Command {
                command: Command::PrintState,
            },
        ]);
}

/// Closing a window after it moved displays still removes it and hands focus
/// to the window beside it.
#[test]
fn test_close_after_move_to_display_still_removes_the_window() {
    harness_with_display_above()
        .on_iteration(2, |_world, state| {
            state.os_transfer_window(0, EXT_WORKSPACE_ID);
            state.os_activate_display(EXT_DISPLAY_ID);
        })
        .on_iteration(3, |_world, state| {
            state.os_close_window(0);
        })
        .on_iteration(4, |world, state| {
            assert_eq!(window_entity(world, 0), None);
            assert_focused!(world, 100);
            assert_eq!(state.focused_window_id(TEST_PROCESS_ID), Some(100));
        })
        .run(vec![
            Event::MenuOpened { window_id: 0 },
            window_command(Operation::Focus(Direction::First)),
            window_command(Operation::MoveToDisplay(Direction::North)),
            Event::Command {
                command: Command::PrintState,
            },
            Event::Command {
                command: Command::PrintState,
            },
        ]);
}

/// The app tears the old AX element down after replacing it. That teardown
/// names an element the moved window no longer uses, so the window stays.
#[test]
fn test_move_to_display_ignores_the_teardown_of_the_replaced_ax_element() {
    let moved = Rc::new(Cell::new(None));
    let recorded = moved.clone();
    harness_with_display_above()
        .on_iteration(2, move |world, state| {
            recorded.set(Some(find_window_entity(0, world)));
            state.os_transfer_window(0, EXT_WORKSPACE_ID);
            state.os_tear_down_replaced_element(0);
            state.os_activate_display(EXT_DISPLAY_ID);
        })
        .on_iteration(3, move |world, state| {
            assert_eq!(window_entity(world, 0), moved.get());
            assert_eq!(state.focused_window_id(TEST_PROCESS_ID), Some(0));
            assert_focused!(world, 0);
        })
        .run(vec![
            Event::MenuOpened { window_id: 0 },
            window_command(Operation::Focus(Direction::First)),
            window_command(Operation::MoveToDisplay(Direction::North)),
            Event::Command {
                command: Command::PrintState,
            },
        ]);
}

/// The app may list the fresh AX element a while after the old one died. The
/// moved window keeps its entity and focus while it waits, then takes the
/// fresh element, so the reverse move takes it back.
#[test]
fn test_move_to_display_waits_for_a_late_ax_element() {
    let moved = Rc::new(Cell::new(None));
    let (recorded, waiting) = (moved.clone(), moved.clone());
    harness_with_display_above()
        .on_iteration(2, move |world, state| {
            recorded.set(Some(find_window_entity(0, world)));
            state.os_transfer_window_late(0, EXT_WORKSPACE_ID);
            state.os_activate_display(EXT_DISPLAY_ID);
        })
        .on_iteration(3, move |world, state| {
            assert_eq!(window_entity(world, 0), waiting.get());
            assert_eq!(state.focused_window_id(TEST_PROCESS_ID), Some(0));
            assert_focused!(world, 0);
            state.os_list_window(0);
        })
        .on_iteration(4, move |world, state| {
            let entity = window_entity(world, 0);
            assert_eq!(entity, moved.get());
            let window = world.get::<Window>(entity.unwrap()).unwrap();
            assert!(
                window.role().is_ok(),
                "the window should use the fresh element"
            );
            assert_eq!(state.focused_window_id(TEST_PROCESS_ID), Some(0));
            assert_focused!(world, 0);
        })
        .on_iteration(5, |world, _state| {
            assert_on_workspace!(world, 0, TEST_WORKSPACE_ID);
            assert_on_workspace!(world, 100, EXT_WORKSPACE_ID);
        })
        .run(vec![
            Event::MenuOpened { window_id: 0 },
            window_command(Operation::Focus(Direction::First)),
            window_command(Operation::MoveToDisplay(Direction::North)),
            Event::Command {
                command: Command::PrintState,
            },
            Event::Command {
                command: Command::PrintState,
            },
            window_command(Operation::MoveToDisplay(Direction::South)),
        ]);
}

#[test]
fn test_close_while_waiting_for_a_late_ax_element_removes_the_window() {
    harness_with_display_above()
        .on_iteration(2, |_world, state| {
            state.os_transfer_window_late(0, EXT_WORKSPACE_ID);
            state.os_activate_display(EXT_DISPLAY_ID);
        })
        .on_iteration(3, |_world, state| {
            state.os_close_window(0);
        })
        .on_iteration(4, |world, state| {
            assert_eq!(window_entity(world, 0), None);
            assert_focused!(world, 100);
            assert_eq!(state.focused_window_id(TEST_PROCESS_ID), Some(100));
        })
        .run(vec![
            Event::MenuOpened { window_id: 0 },
            window_command(Operation::Focus(Direction::First)),
            window_command(Operation::MoveToDisplay(Direction::North)),
            Event::Command {
                command: Command::PrintState,
            },
            Event::Command {
                command: Command::PrintState,
            },
        ]);
}

/// With no fresh AX element, the window is closed the usual way after a
/// bounded wait, and repeated notifications do not extend that wait.
#[test]
fn test_move_to_display_stops_waiting_for_an_ax_element_that_never_comes() {
    let moved = Rc::new(Cell::new(None));
    let (recorded, waiting) = (moved.clone(), moved.clone());
    harness_with_display_above()
        .on_iteration(2, move |world, state| {
            recorded.set(Some(find_window_entity(0, world)));
            state.os_transfer_window_late(0, EXT_WORKSPACE_ID);
            state.os_activate_display(EXT_DISPLAY_ID);
        })
        .on_iteration(3, move |world, state| {
            assert_eq!(window_entity(world, 0), waiting.get());
            state.os_repeat_space_destroy(0);
        })
        .on_iteration(4, |_world, state| {
            state.os_repeat_space_destroy(0);
        })
        .on_iteration(5, move |world, state| {
            assert_ne!(window_entity(world, 0), moved.get());
            assert_focused!(world, 100);
            assert_eq!(state.focused_window_id(TEST_PROCESS_ID), Some(100));
        })
        .run(vec![
            Event::MenuOpened { window_id: 0 },
            window_command(Operation::Focus(Direction::First)),
            window_command(Operation::MoveToDisplay(Direction::North)),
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

/// Focus and swap within a column stay on the display at the column's edge.
/// Only the display commands cross to another display.
#[test]
fn test_vertical_focus_and_swap_stay_on_the_display_at_a_column_edge() {
    harness_with_display_above()
        .on_iteration(2, |world, state| {
            assert_focused!(world, 0);
            assert_eq!(state.cursor_position(), Origin::ZERO);
        })
        .on_iteration(3, |world, _state| {
            assert_focused!(world, 0);
            assert_on_workspace!(world, 0, TEST_WORKSPACE_ID);
            assert_not_on_workspace!(world, 0, EXT_WORKSPACE_ID);
        })
        .run(vec![
            Event::MenuOpened { window_id: 0 },
            window_command(Operation::Focus(Direction::First)),
            window_command(Operation::Focus(Direction::North)),
            window_command(Operation::Swap(Direction::North)),
        ]);
}

#[test]
fn test_late_handle_replays_pending_geometry() {
    let mut harness = harness_with_display_above();
    harness.run(vec![
        Event::MenuOpened { window_id: 0 },
        window_command(Operation::Focus(Direction::First)),
    ]);
    let entity = find_window_entity(0, harness.world());
    harness
        .world()
        .write_message(window_command(Operation::MoveToDisplay(Direction::North)));
    harness.advance(Duration::from_millis(60));
    harness
        .mock_state
        .os_transfer_window_late(0, EXT_WORKSPACE_ID);
    harness.mock_state.os_activate_display(EXT_DISPLAY_ID);
    harness.advance(Duration::from_millis(600));
    assert!(
        harness
            .world()
            .get::<crate::ecs::AwaitingHandle>(entity)
            .is_some()
    );
    let expected = harness.world().get::<crate::ecs::Bounds>(entity).unwrap().0;
    let expected_origin = harness
        .world()
        .get::<crate::ecs::Position>(entity)
        .unwrap()
        .0;
    harness.mock_state.os_list_window(0);
    harness.advance(Duration::from_millis(2000));
    assert_eq!(window_entity(harness.world(), 0), Some(entity));
    assert!(
        harness
            .world()
            .get::<crate::ecs::AwaitingHandle>(entity)
            .is_none()
    );
    let actual = harness.mock_state.create_window(0).frame();
    assert_eq!(
        actual.size(),
        expected,
        "native size must catch up after handle recovery"
    );
    assert_eq!(
        actual.min, expected_origin,
        "native position must catch up after handle recovery"
    );
}

#[test]
fn test_late_handle_reconciles_native_size_constraints() {
    let mut harness = harness_with_display_above();
    harness.run(vec![
        Event::MenuOpened { window_id: 0 },
        window_command(Operation::Focus(Direction::First)),
    ]);
    let entity = find_window_entity(0, harness.world());
    harness
        .world()
        .write_message(window_command(Operation::MoveToDisplay(Direction::North)));
    harness.advance(Duration::from_millis(60));
    harness
        .mock_state
        .os_transfer_window_late(0, EXT_WORKSPACE_ID);
    harness.mock_state.os_activate_display(EXT_DISPLAY_ID);
    harness.advance(Duration::from_millis(600));
    harness.mock_state.update_window(0, |window| {
        window.maximum_size = Some(IVec2::new(600, 2000));
    });
    harness.mock_state.os_list_window(0);
    harness.advance(Duration::from_millis(2000));
    assert_eq!(window_entity(harness.world(), 0), Some(entity));
    assert_eq!(harness.mock_state.create_window(0).frame().width(), 600);
    assert_eq!(
        harness
            .world()
            .get::<crate::ecs::Bounds>(entity)
            .unwrap()
            .0
            .x,
        600
    );
}

#[test]
fn test_late_handle_keeps_width_ratio_after_active_display_changes() {
    let mut harness = harness_with_display_above().with_window(1, |_| {});
    harness.run(vec![
        Event::MenuOpened { window_id: 0 },
        window_command(Operation::Focus(Direction::First)),
    ]);
    let entity = find_window_entity(0, harness.world());
    harness
        .world()
        .write_message(window_command(Operation::MoveToDisplay(Direction::North)));
    harness.advance(Duration::from_millis(60));
    harness
        .mock_state
        .os_transfer_window_late(0, EXT_WORKSPACE_ID);
    harness.mock_state.os_activate_display(EXT_DISPLAY_ID);
    harness.advance(Duration::from_millis(600));
    harness.mock_state.focus_window(1);
    harness.mock_state.os_activate_display(TEST_DISPLAY_ID);
    harness.advance(Duration::from_millis(100));
    let expected = harness
        .world()
        .get::<crate::ecs::WidthRatio>(entity)
        .unwrap()
        .0;
    harness.mock_state.os_list_window(0);
    harness.advance(Duration::from_millis(2000));
    assert_eq!(window_entity(harness.world(), 0), Some(entity));
    assert_eq!(
        harness
            .world()
            .get::<crate::ecs::WidthRatio>(entity)
            .unwrap()
            .0,
        expected
    );
}

#[test]
fn test_late_recovery_respects_new_user_focus() {
    let mut harness = harness_with_display_above();
    harness.run(vec![
        Event::MenuOpened { window_id: 0 },
        window_command(Operation::Focus(Direction::First)),
        window_command(Operation::MoveToDisplay(Direction::North)),
    ]);
    let entity = find_window_entity(0, harness.world());
    harness
        .mock_state
        .os_transfer_window_late(0, EXT_WORKSPACE_ID);
    harness.mock_state.os_activate_display(EXT_DISPLAY_ID);
    harness.advance(Duration::from_millis(200));
    harness.mock_state.focus_window(100);
    harness.advance(Duration::from_millis(100));
    harness.mock_state.os_list_window(0);
    harness.advance(Duration::from_millis(200));
    assert_eq!(window_entity(harness.world(), 0), Some(entity));
    assert_eq!(
        harness.mock_state.focused_window_id(TEST_PROCESS_ID),
        Some(100)
    );
    assert_focused!(harness.world(), 100);
}

#[test]
fn test_current_close_with_warm_membership_is_authoritative() {
    let mut harness = harness_with_display_above();
    harness.run(vec![
        Event::MenuOpened { window_id: 0 },
        window_command(Operation::Focus(Direction::First)),
        window_command(Operation::MoveToDisplay(Direction::North)),
    ]);
    harness.mock_state.os_transfer_window(0, EXT_WORKSPACE_ID);
    harness.mock_state.os_activate_display(EXT_DISPLAY_ID);
    harness.advance(Duration::from_millis(100));
    let entity = find_window_entity(0, harness.world());
    let element = harness.world().get::<Window>(entity).unwrap().element();
    harness.world().write_message(Event::WindowDestroyed {
        window_id: 0,
        source: crate::events::DestroySource::Accessibility { element },
    });
    harness.advance(Duration::from_millis(40));
    assert_eq!(window_entity(harness.world(), 0), None);
}

#[test]
fn test_close_new_generation_before_recovery_is_not_a_ghost() {
    let mut harness = harness_with_display_above();
    harness.run(vec![
        Event::MenuOpened { window_id: 0 },
        window_command(Operation::Focus(Direction::First)),
        window_command(Operation::MoveToDisplay(Direction::North)),
    ]);
    harness
        .mock_state
        .os_transfer_window_late(0, EXT_WORKSPACE_ID);
    harness.mock_state.os_activate_display(EXT_DISPLAY_ID);
    harness.advance(Duration::from_millis(200));
    harness.mock_state.os_close_window(0);
    harness.advance(Duration::from_millis(100));
    assert_eq!(window_entity(harness.world(), 0), None);
}

#[test]
fn test_fix_window_size_on_focus_only_after_display_change() {
    use crate::ecs::{Bounds, RefreshWindowSizeOnFocus};

    let commands = vec![
        Event::MenuOpened { window_id: 0 },
        Event::Command {
            command: Command::Window(Operation::Focus(Direction::East)),
        },
        Event::DisplayChanged,
        Event::Command {
            command: Command::Window(Operation::Focus(Direction::West)),
        },
        Event::Command {
            command: Command::Window(Operation::Focus(Direction::East)),
        },
    ];

    TestHarness::new()
        .with_windows(2)
        .on_iteration(0, |_world, state| {
            // Silently change window 1's OS width without emitting WindowResized.
            state.update_window(1, |window| {
                window.frame.max.x = window.frame.min.x + 600;
            });
        })
        .on_iteration(1, |world, _state| {
            let win1 = find_window_entity(1, world);
            assert_eq!(
                world.get::<Bounds>(win1).expect("win1 bounds").0.x,
                TEST_WINDOW_WIDTH,
                "ordinary focus changes must not poll AX to re-read window size"
            );
            assert!(world.get::<RefreshWindowSizeOnFocus>(win1).is_none());
        })
        .on_iteration(2, |world, _state| {
            let win0 = find_window_entity(0, world);
            let win1 = find_window_entity(1, world);
            assert!(
                world.get::<RefreshWindowSizeOnFocus>(win0).is_some()
                    && world.get::<RefreshWindowSizeOnFocus>(win1).is_some(),
                "DisplayChanged only attaches RefreshWindowSizeOnFocus without immediately polling AX"
            );
            assert_eq!(
                world.get::<Bounds>(win1).expect("win1 bounds").0.x,
                TEST_WINDOW_WIDTH,
                "already-focused window is not re-read until it next gains focus"
            );
        })
        .on_iteration(3, |world, _state| {
            let win0 = find_window_entity(0, world);
            let win1 = find_window_entity(1, world);
            assert!(
                world.get::<RefreshWindowSizeOnFocus>(win0).is_none(),
                "focusing window 0 consumes its RefreshWindowSizeOnFocus marker"
            );
            assert!(
                world.get::<RefreshWindowSizeOnFocus>(win1).is_some(),
                "window 1 keeps RefreshWindowSizeOnFocus until it gains focus"
            );
        })
        .on_iteration(4, |world, _state| {
            let win1 = find_window_entity(1, world);
            assert_eq!(
                world.get::<Bounds>(win1).expect("win1 bounds").0.x,
                600,
                "focusing window 1 with RefreshWindowSizeOnFocus refreshes its Bounds from AX"
            );
            assert!(
                world.get::<RefreshWindowSizeOnFocus>(win1).is_none(),
                "window 1's RefreshWindowSizeOnFocus marker is removed after checking"
            );
        })
        .run(commands);
}

#[test]
fn test_attach_display_only_moves_windows_reported_by_os() {
    attach_moves_only_reported_windows(IRect::new(0, -EXT_DISPLAY_HEIGHT, EXT_DISPLAY_WIDTH, 0));
}

#[test]
fn test_attach_display_only_moves_windows_reported_by_os_below() {
    attach_moves_only_reported_windows(IRect::new(
        0,
        TEST_DISPLAY_HEIGHT,
        EXT_DISPLAY_WIDTH,
        TEST_DISPLAY_HEIGHT + EXT_DISPLAY_HEIGHT,
    ));
}

#[test]
fn test_attach_display_only_moves_windows_reported_by_os_to_the_right() {
    attach_moves_only_reported_windows(IRect::new(
        TEST_DISPLAY_WIDTH,
        0,
        TEST_DISPLAY_WIDTH + EXT_DISPLAY_WIDTH,
        EXT_DISPLAY_HEIGHT,
    ));
}

/// Attaches the external display at `ext`.
fn attach_moves_only_reported_windows(ext: IRect) {
    let commands = vec![
        Event::MenuOpened { window_id: 0 },
        Event::DisplayAdded {
            display_id: EXT_DISPLAY_ID,
        },
    ];

    let mut harness = TestHarness::new().with_windows(4);
    harness
        .app
        .insert_resource(TimeUpdateStrategy::ManualDuration(Duration::from_millis(
            500,
        )));

    harness
        .on_iteration(0, move |_world, mut state| {
            // Attach EXT_DISPLAY_ID, but macOS only reports window 2 (not 3) on EXT_WORKSPACE_ID.
            state.add_display(EXT_DISPLAY_ID, ext, vec![EXT_WORKSPACE_ID]);
            state.update_window(2, |w| {
                w.workspace_id = EXT_WORKSPACE_ID;
                w.frame = IRect::from_corners(ext.min, ext.min + w.frame.size());
            });
        })
        .on_iteration(1, |world, _state| {
            let win0 = find_window_entity(0, world);
            let win1 = find_window_entity(1, world);
            let win2 = find_window_entity(2, world);
            let win3 = find_window_entity(3, world);

            let mut main_strips: Vec<(u32, Vec<Entity>)> = world
                .query::<&LayoutStrip>()
                .iter(world)
                .filter(|s| s.id() == TEST_WORKSPACE_ID)
                .map(|s| (s.virtual_index, s.all_windows()))
                .collect();
            main_strips.sort_by_key(|(idx, _)| *idx);
            assert_eq!(
                main_strips,
                vec![(0, vec![win0, win1, win3])],
                "window 3 was not reported on the new display and must stay on the main display"
            );

            let ext_strips: Vec<(u32, Vec<Entity>)> = world
                .query::<&LayoutStrip>()
                .iter(world)
                .filter(|s| s.id() == EXT_WORKSPACE_ID)
                .map(|s| (s.virtual_index, s.all_windows()))
                .collect();
            assert_eq!(
                ext_strips,
                vec![(0, vec![win2])],
                "only window 2 should move to the new display"
            );
        })
        .run(commands);
}

#[test]
fn test_remove_display_appends_windows_to_surviving_strip() {
    let mut harness = TestHarness::new()
        .with_display(
            EXT_DISPLAY_ID,
            IRect::new(0, -EXT_DISPLAY_HEIGHT, EXT_DISPLAY_WIDTH, 0),
            vec![EXT_WORKSPACE_ID],
        )
        .with_windows(2)
        .with_workspace_window(100, EXT_WORKSPACE_ID, |_| {})
        .with_workspace_window(101, EXT_WORKSPACE_ID, |_| {});

    harness
        .app
        .insert_resource(TimeUpdateStrategy::ManualDuration(Duration::from_millis(
            500,
        )));

    let commands = vec![
        Event::MenuOpened { window_id: 0 },
        Event::DisplayRemoved {
            display_id: EXT_DISPLAY_ID,
        },
    ];

    harness
        .on_iteration(0, |_world, state| {
            // Unplug EXT_DISPLAY_ID; macOS moves windows 100 and 101 to TEST_WORKSPACE_ID.
            state.remove_display(EXT_DISPLAY_ID);
            state.update_window(100, |w| w.workspace_id = TEST_WORKSPACE_ID);
            state.update_window(101, |w| w.workspace_id = TEST_WORKSPACE_ID);
        })
        .on_iteration(1, |world, _state| {
            let win0 = find_window_entity(0, world);
            let win1 = find_window_entity(1, world);
            let win100 = find_window_entity(100, world);
            let win101 = find_window_entity(101, world);

            let mut main_strips: Vec<(u32, Vec<Entity>)> = world
                .query::<&LayoutStrip>()
                .iter(world)
                .filter(|s| s.id() == TEST_WORKSPACE_ID)
                .map(|s| (s.virtual_index, s.all_windows()))
                .collect();
            main_strips.sort_by_key(|(idx, _)| *idx);
            assert_eq!(
                main_strips,
                vec![(0, vec![win0, win1, win100, win101])],
                "windows from the removed display must join the end of the surviving Space's strip in order"
            );

            let leftover_ext = world
                .query::<&LayoutStrip>()
                .iter(world)
                .filter(|s| s.id() == EXT_WORKSPACE_ID)
                .count();
            assert_eq!(
                leftover_ext, 0,
                "emptied orphan strip from removed display should be despawned"
            );
        })
        .run(commands);
}

#[test]
fn test_remove_display_populates_empty_first_workspace_on_surviving_display() {
    let mut harness = TestHarness::new()
        .with_display(
            EXT_DISPLAY_ID,
            IRect::new(0, -EXT_DISPLAY_HEIGHT, EXT_DISPLAY_WIDTH, 0),
            vec![EXT_WORKSPACE_ID],
        )
        .with_workspace_window(100, EXT_WORKSPACE_ID, |_| {})
        .with_workspace_window(101, EXT_WORKSPACE_ID, |_| {});

    harness
        .app
        .insert_resource(TimeUpdateStrategy::ManualDuration(Duration::from_millis(
            500,
        )));

    let commands = vec![
        Event::MenuOpened { window_id: 100 },
        Event::DisplayRemoved {
            display_id: EXT_DISPLAY_ID,
        },
    ];

    harness
        .on_iteration(0, |_world, state| {
            // TEST_WORKSPACE_ID has no windows (empty v0); EXT_DISPLAY_ID has [100, 101].
            state.remove_display(EXT_DISPLAY_ID);
            state.update_window(100, |w| w.workspace_id = TEST_WORKSPACE_ID);
            state.update_window(101, |w| w.workspace_id = TEST_WORKSPACE_ID);
        })
        .on_iteration(1, |world, _state| {
            let win100 = find_window_entity(100, world);
            let win101 = find_window_entity(101, world);

            let main_strips: Vec<(u32, Vec<Entity>)> = world
                .query::<&LayoutStrip>()
                .iter(world)
                .filter(|s| s.id() == TEST_WORKSPACE_ID)
                .map(|s| (s.virtual_index, s.all_windows()))
                .collect();
            assert_eq!(
                main_strips,
                vec![(0, vec![win100, win101])],
                "surviving display with empty v0 must have no empty first workspace after receiving strip from removed display"
            );
        })
        .run(commands);
}

/// Mission Control can drag a window to an inactive Space without telling the
/// engine. When a display topology read finds it there first, the window must
/// join that Space's one strip, not a hidden extra row (#89).
#[test]
fn test_topology_read_appends_window_moved_to_inactive_space_into_its_strip() {
    use crate::ecs::NativeFullscreenMarker;

    let inactive_space = TEST_WORKSPACE_ID + 1;
    let mut harness = TestHarness::new()
        .with_display(
            TEST_DISPLAY_ID,
            IRect::new(0, 0, TEST_DISPLAY_WIDTH, TEST_DISPLAY_HEIGHT),
            vec![TEST_WORKSPACE_ID, inactive_space],
        )
        .with_windows(2)
        .with_workspace_window(100, inactive_space, |_| {});
    harness.settle();

    harness
        .mock_state
        .update_window(1, |window| window.workspace_id = inactive_space);
    harness.mock_state.set_display_bounds(
        TEST_DISPLAY_ID,
        IRect::new(1, 0, TEST_DISPLAY_WIDTH + 1, TEST_DISPLAY_HEIGHT),
    );
    harness
        .world()
        .write_message::<Event>(Event::DisplayConfigured {
            display_id: TEST_DISPLAY_ID,
        });
    harness.advance(Duration::from_secs(2));

    let world = harness.world();
    let moved = find_window_entity(1, world);
    let resident = find_window_entity(100, world);
    let strips: Vec<(u32, Vec<Entity>)> = world
        .query::<(&LayoutStrip, Has<NativeFullscreenMarker>)>()
        .iter(world)
        .filter(|(strip, fullscreen)| !fullscreen && strip.id() == inactive_space)
        .map(|(strip, _)| (strip.virtual_index, strip.all_windows()))
        .collect();
    assert_eq!(
        strips,
        vec![(0, vec![resident, moved])],
        "the moved window must be the last column of the Space's only strip"
    );
}

#[test]
fn test_remove_focused_display_appends_and_shows_migrated_window() {
    assert_removed_display_follows_focus(true);
}

#[test]
fn test_remove_inactive_display_appends_migrated_window_without_scrolling() {
    assert_removed_display_follows_focus(false);
}

struct RemovedDisplayFixture {
    harness: TestHarness,
    destination_selected: Entity,
    destination_frame: IRect,
}

fn removed_display_fixture(removed_display_focused: bool) -> RemovedDisplayFixture {
    use crate::ecs::ActiveWorkspaceMarker;

    let mut harness = TestHarness::new()
        .with_display(
            EXT_DISPLAY_ID,
            IRect::new(0, -EXT_DISPLAY_HEIGHT, EXT_DISPLAY_WIDTH, 0),
            vec![EXT_WORKSPACE_ID],
        )
        .with_windows(2)
        .with_workspace_window(100, EXT_WORKSPACE_ID, |_| {});
    let commands = vec![Event::MenuOpened { window_id: 0 }];
    harness = harness.on_iteration(0, |world, _state| {
        assert_focused!(world, 0);
    });
    harness.run(commands);
    let destination_selected = harness
        .world()
        .query_filtered::<Entity, (With<LayoutStrip>, With<ActiveWorkspaceMarker>)>()
        .single(harness.world())
        .unwrap();
    let destination_frame = harness.mock_state.create_window(0).frame();

    if removed_display_focused {
        harness.mock_state.os_activate_display(EXT_DISPLAY_ID);
        harness.mock_state.focus_window(100);
        let commands = vec![Event::WindowFocused { window_id: 100 }];
        harness = harness.on_iteration(0, |world, _state| {
            assert_focused!(world, 100);
        });
        harness.run(commands);
    }

    harness.mock_state.remove_display(EXT_DISPLAY_ID);
    harness
        .mock_state
        .update_window(100, |window| window.workspace_id = TEST_WORKSPACE_ID);
    harness
        .app
        .world_mut()
        .write_message(Event::DisplayRemoved {
            display_id: EXT_DISPLAY_ID,
        });

    RemovedDisplayFixture {
        harness,
        destination_selected,
        destination_frame,
    }
}

/// The strip of the surviving Space that holds window 100, at each frame
/// after the removal, from the first frame it holds it.
fn sample_migrated_strips(harness: &mut TestHarness) -> Vec<(u32, Entity)> {
    let mut samples = Vec::new();
    for tick in 1..=175 {
        harness.advance(Duration::from_millis(20));
        let migrated_window = find_window_entity(100, harness.world());
        let migrated_strip = harness
            .world()
            .query::<(Entity, &LayoutStrip)>()
            .iter(harness.world())
            .find_map(|(entity, strip)| {
                (strip.id() == TEST_WORKSPACE_ID && strip.contains(migrated_window))
                    .then_some(entity)
            });
        if let Some(migrated_strip) = migrated_strip {
            samples.push((tick, migrated_strip));
        }
    }
    samples
}

/// A removed display's window joins the end of the surviving Space's selected
/// strip and adds no row. It takes the view only if it had focus.
fn assert_removed_display_follows_focus(removed_display_focused: bool) {
    use crate::ecs::{ActiveWorkspaceMarker, SelectedVirtualMarker};

    let RemovedDisplayFixture {
        mut harness,
        destination_selected,
        destination_frame,
    } = removed_display_fixture(removed_display_focused);
    let samples = sample_migrated_strips(&mut harness);
    assert!(
        !samples.is_empty(),
        "the removed display's window must migrate"
    );
    for (tick, migrated_strip) in &samples {
        assert_eq!(
            *migrated_strip, destination_selected,
            "the migrated window must join the selected strip at {tick} frames"
        );
    }

    let world = harness.world();
    let migrated_window = find_window_entity(100, world);
    let strip = world.get::<LayoutStrip>(destination_selected).unwrap();
    assert_eq!(strip.virtual_index, 0);
    assert_eq!(
        strip.all_windows().last(),
        Some(&migrated_window),
        "the migrated window must be the strip's last column"
    );
    let rows = world
        .query::<&LayoutStrip>()
        .iter(world)
        .filter(|strip| strip.id() == TEST_WORKSPACE_ID)
        .count();
    assert_eq!(rows, 1, "the migration must not add a row");
    assert!(
        world
            .get::<SelectedVirtualMarker>(destination_selected)
            .is_some()
    );
    assert!(
        world
            .get::<ActiveWorkspaceMarker>(destination_selected)
            .is_some()
    );
    if removed_display_focused {
        assert_focused!(world, 100);
        let display = IRect::new(0, 0, TEST_DISPLAY_WIDTH, TEST_DISPLAY_HEIGHT);
        let frame = harness.mock_state.create_window(100).frame();
        assert_eq!(
            frame.intersect(display),
            frame,
            "the focused migrated window must be in view"
        );
    } else {
        assert_focused!(world, 0);
        assert_eq!(
            harness.mock_state.create_window(0).frame(),
            destination_frame,
            "a background migration must not scroll the strip"
        );
    }
}

/// How much of window `id` shows on the built-in display, in points across.
fn shown_width(world: &mut World, id: WinID) -> i32 {
    let display = IRect::new(0, 0, TEST_DISPLAY_WIDTH, TEST_DISPLAY_HEIGHT);
    world
        .query::<&Window>()
        .iter(world)
        .find(|window| window.id() == id)
        .map_or(0, |window| window.frame().intersect(display).width())
}

/// Closing every window shown on a display whose strip overflows, while
/// focus is on another display, must not leave that display empty with its
/// other windows parked off screen (#73).
#[test]
fn test_closing_the_shown_windows_of_an_unfocused_display_shows_another() {
    let closed = Rc::new(Cell::new(Vec::new()));
    let recorded = closed.clone();
    harness_with_display_above()
        .with_windows(5)
        .on_iteration(4, move |world, state| {
            assert_focused!(world, 100);
            let shown = (0..5)
                .filter(|&id| shown_width(world, id) > PARKED_STRIP_SLIVER)
                .collect::<Vec<_>>();
            assert!(
                !shown.is_empty() && shown.len() < 5,
                "the strip overflows: {shown:?}"
            );
            for &id in &shown {
                state.os_close_window(id);
            }
            recorded.set(shown);
        })
        .on_iteration(6, move |world, _state| {
            let closed = closed.take();
            assert!(!closed.is_empty(), "the shown windows were closed");
            assert_focused!(world, 100);
            let left = (0..5).filter(|id| !closed.contains(id)).collect::<Vec<_>>();
            let widths = left
                .iter()
                .map(|&id| (id, shown_width(world, id)))
                .collect::<Vec<_>>();
            assert!(
                widths.iter().any(|&(_, width)| width > PARKED_STRIP_SLIVER),
                "a remaining window shows on the display: {widths:?}"
            );
        })
        .run(vec![
            Event::MenuOpened { window_id: 0 },
            window_command(Operation::Focus(Direction::Last)),
            window_command(Operation::FocusDisplay(Direction::North)),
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
        ]);
}

/// The same closes on a display that has since switched to another native
/// Space leave that hidden Space's strip where it was.
#[test]
fn test_closing_windows_of_a_hidden_space_does_not_scroll_its_strip() {
    let before = Rc::new(Cell::new(Vec::new()));
    let recorded = before.clone();
    harness_with_display_above()
        .with_windows(5)
        .on_iteration(4, move |world, state| {
            assert_focused!(world, 100);
            let shown = (0..5)
                .filter(|&id| shown_width(world, id) > PARKED_STRIP_SLIVER)
                .collect::<Vec<_>>();
            assert!(!shown.is_empty() && shown.len() < 5, "{shown:?}");
            state.show_space(TEST_DISPLAY_ID, TEST_WORKSPACE_ID + 1000);
            for &id in &shown {
                state.os_close_window(id);
            }
            recorded.set(
                (0..5)
                    .filter(|id| !shown.contains(id))
                    .map(|id| (id, window_x(world, id)))
                    .collect(),
            );
        })
        .on_iteration(6, move |world, _state| {
            let before = before.take();
            assert!(!before.is_empty(), "the shown windows were closed");
            let after = before
                .iter()
                .map(|&(id, _)| (id, window_x(world, id)))
                .collect::<Vec<_>>();
            assert_eq!(after, before, "the hidden Space's strip stayed put");
        })
        .run(vec![
            Event::MenuOpened { window_id: 0 },
            window_command(Operation::Focus(Direction::Last)),
            window_command(Operation::FocusDisplay(Direction::North)),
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
        ]);
}

fn window_x(world: &mut World, id: WinID) -> i32 {
    world
        .query::<&Window>()
        .iter(world)
        .find(|window| window.id() == id)
        .map_or(i32::MIN, |window| window.frame().min.x)
}

/// Moves window `id` from the display it is on to the display in `direction`
/// and lets the arrival settle.
fn move_and_settle(harness: &mut TestHarness, id: WinID, direction: Direction) -> IRect {
    let (from, to, workspace) = match direction {
        Direction::South => (EXT_DISPLAY_ID, TEST_DISPLAY_ID, TEST_WORKSPACE_ID),
        _ => (TEST_DISPLAY_ID, EXT_DISPLAY_ID, EXT_WORKSPACE_ID),
    };
    harness.mock_state.os_activate_display(from);
    harness.run(vec![Event::Command {
        command: Command::PrintState,
    }]);
    harness.run(vec![window_command(Operation::MoveToDisplay(direction))]);
    harness
        .mock_state
        .update_window(id, |window| window.workspace_id = workspace);
    harness.mock_state.os_activate_display(to);
    harness.advance(Duration::from_secs(3));
    harness.mock_state.create_window(id).frame()
}

/// A window that fills its display, as macOS Fill or Zoom leaves it, is wider
/// than the tiled viewport. Moved to another display, it fills that display's
/// viewport instead of overflowing it, in both directions.
#[test]
fn test_move_to_display_fits_a_filled_window_to_the_destination() {
    let mut harness = display_round_trip_harness(MainOptions::default(), 0, 890);
    harness
        .mock_state
        .update_window(0, |window| window.frame = IRect::new(0, 20, 2560, 1440));
    harness.run(vec![
        Event::MenuOpened { window_id: 1 },
        window_command(Operation::Focus(Direction::First)),
        window_command(Operation::FocusDisplay(Direction::North)),
    ]);
    let frame = move_and_settle(&mut harness, 0, Direction::South);
    assert_eq!(frame, IRect::new(4, 1460, 2044, 2772));
    assert_focused!(harness.world(), 0);

    harness
        .mock_state
        .update_window(0, |window| window.frame = IRect::new(0, 1460, 2048, 2772));
    harness
        .world()
        .write_message(Event::WindowResized { window_id: 0 });
    harness.advance(Duration::from_secs(1));
    let frame = move_and_settle(&mut harness, 0, Direction::North);
    assert_eq!((frame.min.x, frame.max.x), (4, 2556));
    assert_focused!(harness.world(), 0);
}

/// A column as wide as the viewport already fits it, so it moves unchanged.
#[test]
fn test_move_to_display_keeps_a_full_width_column_full_width() {
    let mut harness = display_round_trip_harness(MainOptions::default(), 0, 890);
    harness.run(vec![
        Event::MenuOpened { window_id: 1 },
        window_command(Operation::Focus(Direction::First)),
        window_command(Operation::FocusDisplay(Direction::North)),
    ]);
    harness.mock_state.os_activate_display(EXT_DISPLAY_ID);
    harness.run(vec![
        Event::Command {
            command: Command::PrintState,
        },
        window_command(Operation::SetWidth(1.0)),
    ]);
    harness.advance(Duration::from_secs(1));
    assert_eq!(harness.mock_state.create_window(0).frame().width(), 2552);
    let frame = move_and_settle(&mut harness, 0, Direction::South);
    assert_eq!(frame, IRect::new(4, 1460, 2044, 2772));
}

/// A window whose minimum width exceeds the destination stays at its minimum
/// and overflows only where the strip can pan to it.
#[test]
fn test_move_to_display_leaves_a_window_too_wide_to_fit_reachable() {
    let mut harness = display_round_trip_harness(MainOptions::default(), 0, 890);
    harness.mock_state.update_window(0, |window| {
        window.frame = IRect::new(0, 20, 2560, 1440);
        window.minimum_size = Some(Size::new(2300, 400));
    });
    harness.run(vec![
        Event::MenuOpened { window_id: 1 },
        window_command(Operation::Focus(Direction::First)),
        window_command(Operation::FocusDisplay(Direction::North)),
    ]);
    let frame = move_and_settle(&mut harness, 0, Direction::South);
    assert_eq!(frame.width(), 2300);
    assert!(frame.min.x <= 4 && frame.max.x >= 2044, "{frame:?}");
    assert_focused!(harness.world(), 0);
}

/// A window that refuses the narrower width its move to a smaller display asks
/// for keeps its own width, and the strip still shows all of it.
#[test]
fn test_move_to_display_keeps_a_window_that_refused_its_width_visible() {
    let viewport = 4..=2044;
    for (fixed, width) in [(false, 1100), (true, 600)] {
        let mut harness = display_round_trip_harness(MainOptions::default(), 0, 890);
        harness.mock_state.update_window(0, |window| {
            window.frame = IRect::new(996, 20, 996 + width, 1440);
            window.minimum_size = Some(Size::new(width, 0));
        });
        harness.run(vec![
            Event::MenuOpened { window_id: 1 },
            window_command(Operation::Focus(Direction::First)),
            window_command(Operation::FocusDisplay(Direction::North)),
        ]);
        // Set once tiled, as a window the user tiled although it cannot be
        // resized: such a window floats when it appears.
        if fixed {
            harness.mock_state.update_window(0, |window| {
                window.traits.fixed_size = true;
                window.maximum_size = Some(Size::new(width, i32::MAX));
            });
        }
        let frame = move_and_settle(&mut harness, 0, Direction::South);
        assert_eq!(frame.width(), width, "fixed: {fixed}");
        assert!(
            viewport.contains(&frame.min.x) && viewport.contains(&frame.max.x),
            "fixed: {fixed}, the focused window {frame:?} must lie inside the viewport {viewport:?}"
        );
        assert_focused!(harness.world(), 0);
    }
}

/// If `join_column` fails after a display move (for example because the target
/// column is maximized and cannot accept a stack item), the moved window is
/// appended to the destination strip instead of being lost outside every strip.
#[test]
fn test_move_to_display_appends_when_join_column_fails() {
    use crate::ecs::display::{DisplayMoves, Placement};
    use crate::ecs::layout::Column;

    let mut harness = TestHarness::new()
        .with_windows(1)
        .with_display(2, IRect::new(1024, 0, 2048, 768), vec![20])
        .with_workspace_window(10, 20, |window| {
            window.frame = IRect::new(1024, 40, 1524, 540);
        });
    harness.run(vec![
        Event::MenuOpened { window_id: 0 },
        window_command(Operation::FocusDisplay(Direction::East)),
        window_command(Operation::Maximize),
    ]);
    harness.settle();

    // Verify column 0 on display 2 is actually maximized so `Placement::Into(0, 0)`
    // passes the fullscreen pre-check and fails `join_column`.
    {
        let world = harness.world();
        let mut strips = world.query::<&LayoutStrip>();
        let strip = strips
            .iter(world)
            .find(|strip| strip.id() == 20)
            .expect("strip 20");
        assert_eq!(strip.len(), 1);
        assert!(
            matches!(strip.get(0), Ok(Column::Maximized(_))),
            "column 0 on display 2 must be maximized before move, got {:?}",
            strip.get(0)
        );
    }

    let entity = find_window_entity(0, harness.world());
    let mut system = bevy::ecs::system::IntoSystem::into_system(
        move |mut strips: DisplayMoves, mut commands: Commands| {
            let moved = strips.move_to_display(
                entity,
                2,
                Placement::Into(0, 0),
                Size::new(500, 500),
                |_| Some(IRect::new(0, 20, 500, 520)),
                &mut commands,
            );
            assert!(moved.is_some(), "move_to_display should complete");
        },
    );
    system.initialize(harness.world());
    system.run((), harness.world()).expect("run DisplayMoves");
    system.apply_deferred(harness.world());

    assert_on_workspace!(harness.world(), 0, 20);
    let world = harness.world();
    let mut strips = world.query::<&LayoutStrip>();
    let strip = strips
        .iter(world)
        .find(|strip| strip.id() == 20)
        .expect("strip 20");
    assert_eq!(
        strip.len(),
        2,
        "window 0 should be appended as its own new column after join_column fails"
    );
    assert_eq!(strip.get(1).ok(), Some(&Column::Single(entity)));
}

/// A window's width is kept as a share of its own display, not of the one
/// with focus: 400 wide on the 1920 monitor is 400/1920 of it, though the
/// laptop has focus.
#[test]
fn test_a_window_keeps_its_share_of_its_own_display() {
    let mut harness = TestHarness::new();
    harness.mock_state.add_display(
        EXT_DISPLAY_ID,
        IRect::new(0, -EXT_DISPLAY_HEIGHT, EXT_DISPLAY_WIDTH, 0),
        vec![EXT_WORKSPACE_ID],
    );
    let ext_origin = Origin::new(0, -EXT_DISPLAY_HEIGHT + TEST_MENUBAR_HEIGHT);
    let size = Size::new(TEST_WINDOW_WIDTH, TEST_WINDOW_HEIGHT);
    harness.mock_state.spawn_window(
        TEST_PROCESS_ID,
        EXT_WORKSPACE_ID,
        100,
        IRect::from_corners(ext_origin, ext_origin + size),
    );
    harness.mock_state.spawn_window(
        TEST_PROCESS_ID,
        TEST_WORKSPACE_ID,
        200,
        IRect::from_corners(Origin::new(0, 0), Size::new(0, 0) + size),
    );

    let commands = vec![
        Event::MenuOpened { window_id: 200 },
        Event::MenuOpened { window_id: 200 },
        Event::MenuOpened { window_id: 200 },
    ];
    harness
        .on_iteration(2, |world, _state| {
            let ratio = width_share(100, world);
            let expected = f64::from(TEST_WINDOW_WIDTH) / f64::from(EXT_DISPLAY_WIDTH);
            assert!(
                (ratio - expected).abs() < 0.001,
                "400 of the monitor's 1920 is a share of {expected}, not {ratio}"
            );
        })
        .run(commands);
}

#[test]
fn test_remove_display_keeps_windows_whose_space_is_destroyed() {
    let mut harness = TestHarness::new()
        .with_display(
            EXT_DISPLAY_ID,
            IRect::new(0, -EXT_DISPLAY_HEIGHT, EXT_DISPLAY_WIDTH, 0),
            vec![EXT_WORKSPACE_ID],
        )
        .with_windows(2)
        .with_workspace_window(100, EXT_WORKSPACE_ID, |_| {})
        .with_workspace_window(101, EXT_WORKSPACE_ID, |_| {});

    harness
        .app
        .insert_resource(TimeUpdateStrategy::ManualDuration(Duration::from_millis(
            500,
        )));

    let commands = vec![
        Event::MenuOpened { window_id: 0 },
        Event::DisplayRemoved {
            display_id: EXT_DISPLAY_ID,
        },
    ];

    harness
        .on_iteration(0, |world, state| {
            state.remove_display(EXT_DISPLAY_ID);
            state.update_window(100, |w| w.workspace_id = TEST_WORKSPACE_ID);
            state.update_window(101, |w| w.workspace_id = TEST_WORKSPACE_ID);
            world.write_message(Event::SpaceDestroyed {
                space_id: EXT_WORKSPACE_ID,
            });
        })
        .on_iteration(1, |world, _state| {
            let win100 = find_window_entity(100, world);
            let win101 = find_window_entity(101, world);
            let main_strips: Vec<(u32, Vec<Entity>)> = world
                .query::<&LayoutStrip>()
                .iter(world)
                .filter(|s| s.id() == TEST_WORKSPACE_ID)
                .map(|s| (s.virtual_index, s.all_windows()))
                .collect();
            assert!(
                main_strips
                    .iter()
                    .any(|(_, windows)| windows.contains(&win100) && windows.contains(&win101)),
                "windows from the destroyed space must land in a strip on the surviving display: {main_strips:?}"
            );
        })
        .run(commands);
}

#[test]
fn test_remove_display_keeps_windows_when_the_space_goes_after_the_display() {
    let mut harness = TestHarness::new()
        .with_display(
            EXT_DISPLAY_ID,
            IRect::new(0, -EXT_DISPLAY_HEIGHT, EXT_DISPLAY_WIDTH, 0),
            vec![EXT_WORKSPACE_ID],
        )
        .with_windows(2)
        .with_workspace_window(100, EXT_WORKSPACE_ID, |_| {})
        .with_workspace_window(101, EXT_WORKSPACE_ID, |_| {});
    harness.run(vec![Event::MenuOpened { window_id: 0 }]);

    harness.mock_state.remove_display(EXT_DISPLAY_ID);
    harness
        .mock_state
        .update_window(100, |w| w.workspace_id = TEST_WORKSPACE_ID);
    harness
        .mock_state
        .update_window(101, |w| w.workspace_id = TEST_WORKSPACE_ID);
    harness.world().write_message(Event::DisplayRemoved {
        display_id: EXT_DISPLAY_ID,
    });
    harness.advance(Duration::from_millis(100));
    harness.world().write_message(Event::SpaceDestroyed {
        space_id: EXT_WORKSPACE_ID,
    });
    harness.advance(Duration::from_secs(2));

    let world = harness.world();
    let win100 = find_window_entity(100, world);
    let win101 = find_window_entity(101, world);
    let main_strips: Vec<(u32, Vec<Entity>)> = world
        .query::<&LayoutStrip>()
        .iter(world)
        .filter(|s| s.id() == TEST_WORKSPACE_ID)
        .map(|s| (s.virtual_index, s.all_windows()))
        .collect();
    assert!(
        main_strips.iter().any(|(_, windows)| {
            let i100 = windows.iter().position(|w| *w == win100);
            let i101 = windows.iter().position(|w| *w == win101);
            matches!((i100, i101), (Some(a), Some(b)) if a < b)
        }),
        "windows from the destroyed space must keep their order on the surviving display: {main_strips:?}"
    );
    let expected_width = crate::util::round_px(
        f64::from(TEST_WINDOW_WIDTH) / f64::from(EXT_DISPLAY_WIDTH) * f64::from(TEST_DISPLAY_WIDTH),
    );
    for id in [100, 101] {
        let entity = find_window_entity(id, world);
        let bounds = world.get::<crate::ecs::Bounds>(entity).expect("bounds");
        assert!(
            (bounds.0.x - expected_width).abs() <= 2,
            "migrated tiled width must preserve its viewport share: expected {expected_width}, got {}",
            bounds.0.x
        );
    }
    assert_eq!(
        world
            .query::<&crate::ecs::display::OrphanedWindowWidths>()
            .iter(world)
            .count(),
        0,
        "all temporary width snapshots must be consumed"
    );
}

#[test]
fn test_destroyed_space_on_a_present_display_is_not_orphaned() {
    let mut harness = TestHarness::new()
        .with_display(
            EXT_DISPLAY_ID,
            IRect::new(0, -EXT_DISPLAY_HEIGHT, EXT_DISPLAY_WIDTH, 0),
            vec![EXT_WORKSPACE_ID],
        )
        .with_windows(1)
        .with_workspace_window(100, EXT_WORKSPACE_ID, |_| {});
    harness.run(vec![Event::MenuOpened { window_id: 0 }]);

    harness.world().write_message(Event::SpaceDestroyed {
        space_id: EXT_WORKSPACE_ID,
    });
    harness.advance(Duration::from_millis(100));

    let world = harness.world();
    let leftover = world
        .query::<&LayoutStrip>()
        .iter(world)
        .filter(|strip| strip.id() == EXT_WORKSPACE_ID)
        .count();
    assert_eq!(
        leftover, 0,
        "a space destroyed on a connected display is dropped, as before"
    );
}

#[test]
fn test_destroyed_space_removes_all_strips_sharing_the_space() {
    let mut harness = TestHarness::new()
        .with_display(
            EXT_DISPLAY_ID,
            IRect::new(0, -EXT_DISPLAY_HEIGHT, EXT_DISPLAY_WIDTH, 0),
            vec![EXT_WORKSPACE_ID],
        )
        .with_windows(1)
        .with_workspace_window(100, EXT_WORKSPACE_ID, |_| {});
    harness.run(vec![Event::MenuOpened { window_id: 0 }]);

    let ext_display = {
        let world = harness.world();
        world
            .query::<(Entity, &Display)>()
            .iter(world)
            .find_map(|(entity, display)| (display.id() == EXT_DISPLAY_ID).then_some(entity))
            .expect("external display should exist")
    };
    harness
        .world()
        .spawn((LayoutStrip::new(EXT_WORKSPACE_ID, 1), ChildOf(ext_display)));

    let before = {
        let world = harness.world();
        world
            .query::<&LayoutStrip>()
            .iter(world)
            .filter(|strip| strip.id() == EXT_WORKSPACE_ID)
            .count()
    };
    assert_eq!(
        before, 2,
        "both strips sharing the native Space must exist before SpaceDestroyed"
    );

    harness.world().write_message(Event::SpaceDestroyed {
        space_id: EXT_WORKSPACE_ID,
    });
    harness.world().run_schedule(PostUpdate);

    let after = {
        let world = harness.world();
        world
            .query::<&LayoutStrip>()
            .iter(world)
            .filter(|strip| strip.id() == EXT_WORKSPACE_ID)
            .count()
    };
    assert_eq!(
        after, 0,
        "SpaceDestroyed must remove every strip belonging to the destroyed native Space"
    );
}

#[test]
fn test_horizontal_mouse_warp_also_warps_a_drag() {
    let config: Config = (
        MainOptions {
            horizontal_mouse_warp: Some(1),
            ..Default::default()
        },
        vec![],
    )
        .into();
    let above = IRect::new(0, -EXT_DISPLAY_HEIGHT, EXT_DISPLAY_WIDTH, 0);
    let approach = objc2_core_foundation::CGPoint {
        x: f64::from(TEST_DISPLAY_WIDTH - 20),
        y: f64::from(TEST_DISPLAY_HEIGHT / 2),
    };
    let edge = objc2_core_foundation::CGPoint {
        x: f64::from(TEST_DISPLAY_WIDTH - 1),
        y: f64::from(TEST_DISPLAY_HEIGHT / 2),
    };
    let modifiers = crate::platform::Modifiers::empty();
    for (first, second) in [
        (
            Event::MouseMoved {
                point: approach,
                delta_y: 0,
                timestamp: std::time::Instant::now(),
                modifiers,
            },
            Event::MouseMoved {
                point: edge,
                delta_y: 0,
                timestamp: std::time::Instant::now(),
                modifiers,
            },
        ),
        (
            Event::MouseDragged {
                point: approach,
                delta_y: 0,
                timestamp: std::time::Instant::now(),
                modifiers,
                button: crate::events::MouseButton::Left,
            },
            Event::MouseDragged {
                point: edge,
                delta_y: 0,
                timestamp: std::time::Instant::now(),
                modifiers,
                button: crate::events::MouseButton::Left,
            },
        ),
    ] {
        let label = format!("{second:?}");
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
            .with_config(config.clone())
            .with_windows(1)
            .with_display(EXT_DISPLAY_ID, above, vec![EXT_WORKSPACE_ID])
            .on_iteration(1, move |world, _state| {
                world.write_message(first.clone());
                world.write_message(second.clone());
            })
            .on_iteration(2, move |_world, state| {
                let cursor = state.cursor_position();
                assert!(
                    above.contains(cursor),
                    "{label} at the right edge left the pointer at {cursor:?}"
                );
            })
            .run(commands);
    }
}

const THIRD_DISPLAY_ID: u32 = 3;
const THIRD_WORKSPACE_ID: u64 = 30;

fn ext_display_bounds() -> IRect {
    IRect::new(0, -EXT_DISPLAY_HEIGHT, EXT_DISPLAY_WIDTH, 0)
}

fn third_display_bounds() -> IRect {
    IRect::new(
        0,
        TEST_DISPLAY_HEIGHT,
        EXT_DISPLAY_WIDTH,
        TEST_DISPLAY_HEIGHT + EXT_DISPLAY_HEIGHT,
    )
}

/// The harness adds the external display first, so it is the "next" display.
fn with_stacked_displays(harness: TestHarness) -> TestHarness {
    harness
        .with_display(EXT_DISPLAY_ID, ext_display_bounds(), vec![EXT_WORKSPACE_ID])
        .with_display(
            THIRD_DISPLAY_ID,
            third_display_bounds(),
            vec![THIRD_WORKSPACE_ID],
        )
}

fn display_window_commands(operation: Operation) -> Vec<Event> {
    vec![
        Event::MenuOpened { window_id: 0 },
        Event::Command {
            command: Command::PrintState,
        },
        Event::Command {
            command: Command::Window(operation),
        },
        Event::Command {
            command: Command::PrintState,
        },
        Event::Command {
            command: Command::PrintState,
        },
    ]
}

#[test]
fn test_display_move_targets_the_named_display() {
    with_stacked_displays(TestHarness::new().with_windows(1))
        .on_iteration(1, |world, _state| {
            assert_on_workspace!(world, 0, TEST_WORKSPACE_ID);
        })
        .on_iteration(2, |world, _state| {
            assert_on_workspace!(world, 0, THIRD_WORKSPACE_ID);
            assert_not_on_workspace!(world, 0, EXT_WORKSPACE_ID);
            assert_not_on_workspace!(world, 0, TEST_WORKSPACE_ID);
        })
        .run(display_window_commands(Operation::ToDisplay(
            THIRD_DISPLAY_ID,
            MoveFocus::Follow,
        )));
}

#[test]
fn test_display_send_moves_the_window_and_keeps_the_source_active() {
    with_stacked_displays(TestHarness::new().with_windows(2))
        .on_iteration(2, |world, state| {
            assert_on_workspace!(world, 0, THIRD_WORKSPACE_ID);
            assert_not_on_workspace!(world, 0, TEST_WORKSPACE_ID);
            assert_on_workspace!(world, 1, TEST_WORKSPACE_ID);
            assert_eq!(state.active_display(), TEST_DISPLAY_ID);
        })
        .run(display_window_commands(Operation::ToDisplay(
            THIRD_DISPLAY_ID,
            MoveFocus::Stay,
        )));
}

#[test]
fn test_display_send_of_last_column_focuses_source_desktop() {
    let source_bounds = IRect::new(
        0,
        TEST_MENUBAR_HEIGHT,
        TEST_DISPLAY_WIDTH,
        TEST_DISPLAY_HEIGHT,
    );
    with_stacked_displays(TestHarness::new().with_windows(1))
        .on_iteration(2, move |world, state| {
            assert_on_workspace!(world, 0, THIRD_WORKSPACE_ID);
            assert_not_on_workspace!(world, 0, TEST_WORKSPACE_ID);
            assert_eq!(state.focused_desktop(), Some(source_bounds));
            assert_eq!(state.active_display(), TEST_DISPLAY_ID);
        })
        .run(display_window_commands(Operation::ToDisplay(
            THIRD_DISPLAY_ID,
            MoveFocus::Stay,
        )));
}

#[test]
fn test_display_move_to_an_unknown_display_keeps_the_window() {
    with_stacked_displays(TestHarness::new().with_windows(1))
        .on_iteration(3, |world, _state| {
            assert_on_workspace!(world, 0, TEST_WORKSPACE_ID);
        })
        .run(display_window_commands(Operation::ToDisplay(
            99,
            MoveFocus::Follow,
        )));
}

#[test]
fn test_mouse_display_targets_the_named_display() {
    let bounds = third_display_bounds();
    with_stacked_displays(TestHarness::new().with_windows(1))
        .on_iteration(3, move |_world, state| {
            let cursor = state.cursor_position();
            assert!(
                bounds.contains(cursor),
                "mouse display {THIRD_DISPLAY_ID} left the pointer at {cursor:?}, outside {bounds:?}"
            );
        })
        .run(vec![
            Event::MenuOpened { window_id: 0 },
            Event::Command {
                command: Command::PrintState,
            },
            Event::Command {
                command: Command::Mouse(MouseMove::ToDisplay(THIRD_DISPLAY_ID)),
            },
            Event::Command {
                command: Command::PrintState,
            },
            Event::Command {
                command: Command::PrintState,
            },
        ]);
}

/// Regression (35793a9c): sending a window to an empty display while focus is
/// moving must not let a mid-flight `SpaceChanged` or stale `DisplayChanged`
/// yank the window back while `SkyLight` still lists it on the source Space.
#[test]
fn test_next_display_survives_delayed_focus_and_space_changed() {
    use crate::ecs::{ActiveDisplayMarker, ActiveWorkspaceMarker};

    let ext_bounds = IRect::new(
        TEST_DISPLAY_WIDTH,
        0,
        TEST_DISPLAY_WIDTH + EXT_DISPLAY_WIDTH,
        EXT_DISPLAY_HEIGHT,
    );
    let config: Config = (
        MainOptions {
            animation_speed: Some(12.0),
            focus_follows_mouse: Some(true),
            mouse_follows_focus: Some(true),
            ..Default::default()
        },
        vec![],
    )
        .into();
    let mut harness = TestHarness::new()
        .with_config(config)
        .with_windows(4)
        .with_display(EXT_DISPLAY_ID, ext_bounds, vec![EXT_WORKSPACE_ID]);

    harness.run(vec![
        Event::MenuOpened { window_id: 0 },
        Event::Command {
            command: Command::Window(Operation::Focus(Direction::Last)),
        },
    ]);
    harness.advance(Duration::from_secs(1));

    // Focus left and back so the strip is still settling and the OS focus
    // notification for window 3 is queued asynchronously.
    harness.world().write_message(Event::Command {
        command: Command::Window(Operation::Focus(Direction::West)),
    });
    harness.advance(Duration::from_millis(30));
    harness.world().write_message(Event::Command {
        command: Command::Window(Operation::Focus(Direction::East)),
    });
    harness.advance(Duration::from_millis(20));

    harness.world().write_message(Event::Command {
        command: Command::Window(Operation::ToNextDisplay(MoveFocus::Follow)),
    });
    harness.advance(Duration::from_millis(20));

    // Before SkyLight migrates window 3 out of TEST_WORKSPACE_ID, the OS
    // delivers SpaceChanged (and even a transient DisplayChanged still naming
    // Display 1). Transit protection must keep window 3 on the destination strip.
    harness.world().write_message(Event::SpaceChanged);
    harness.advance(Duration::from_millis(20));
    {
        let world = harness.world();
        let active_disp = world
            .query_filtered::<&Display, With<ActiveDisplayMarker>>()
            .single(world)
            .expect("active display")
            .id();
        let active_ws = world
            .query_filtered::<&LayoutStrip, With<ActiveWorkspaceMarker>>()
            .single(world)
            .expect("active workspace")
            .id();
        assert_eq!(active_disp, EXT_DISPLAY_ID);
        assert_eq!(active_ws, EXT_WORKSPACE_ID);
    }

    // Even if macOS transiently reports Display 1 active while Display 2 is
    // empty, re-activating TEST_WORKSPACE_ID must not steal window 3 back.
    harness.world().write_message(Event::DisplayChanged);
    harness.advance(Duration::from_secs(2));

    let world = harness.world();
    assert_on_workspace!(world, 3, EXT_WORKSPACE_ID);
    assert_not_on_workspace!(world, 3, TEST_WORKSPACE_ID);
    let frame = harness.mock_state.create_window(3).frame();
    assert!(
        ext_bounds.contains(frame.center()),
        "window 3 must finish on Display 2 ({ext_bounds:?}), got {frame:?}"
    );
    assert_eq!(
        frame.width(),
        750,
        "window 3 should keep its 400/1024 proportion on 1920px Display 2"
    );
}

/// Regression (35793a9c): sending a window to an empty display while a
/// `Maximize` toggle-off resize is still animating must keep the window on the
/// target display (even when `WindowFocused` + `SpaceChanged` arrive mid-flight)
/// and scale its intended post-toggle width rather than its transient frame width.
#[test]
fn test_next_display_after_fullwidth_toggle_keeps_target_display_and_intended_width() {
    use crate::ecs::{ActiveDisplayMarker, ActiveWorkspaceMarker};

    let ext_bounds = IRect::new(
        TEST_DISPLAY_WIDTH,
        0,
        TEST_DISPLAY_WIDTH + EXT_DISPLAY_WIDTH,
        EXT_DISPLAY_HEIGHT,
    );
    let config: Config = (
        MainOptions {
            animation_speed: Some(12.0),
            focus_follows_mouse: Some(true),
            mouse_follows_focus: Some(true),
            ..Default::default()
        },
        vec![],
    )
        .into();
    let mut harness = TestHarness::new()
        .with_config(config)
        .with_windows(4)
        .with_display(EXT_DISPLAY_ID, ext_bounds, vec![EXT_WORKSPACE_ID]);

    harness.run(vec![
        Event::MenuOpened { window_id: 0 },
        Event::Command {
            command: Command::Window(Operation::Focus(Direction::Last)),
        },
    ]);
    harness.advance(Duration::from_secs(1));

    // Expand to Maximize and toggle back to normal size, then send mid-resize.
    harness.world().write_message(Event::Command {
        command: Command::Window(Operation::Maximize),
    });
    harness.advance(Duration::from_millis(50));
    harness.world().write_message(Event::Command {
        command: Command::Window(Operation::Maximize),
    });
    harness.advance(Duration::from_millis(20));

    harness.world().write_message(Event::Command {
        command: Command::Window(Operation::ToNextDisplay(MoveFocus::Follow)),
    });
    harness
        .world()
        .write_message(Event::WindowFocused { window_id: 3 });
    harness.advance(Duration::from_millis(20));
    harness.world().write_message(Event::SpaceChanged);
    harness.advance(Duration::from_secs(2));

    let world = harness.world();
    assert_on_workspace!(world, 3, EXT_WORKSPACE_ID);
    assert_not_on_workspace!(world, 3, TEST_WORKSPACE_ID);
    let active_disp = world
        .query_filtered::<&Display, With<ActiveDisplayMarker>>()
        .single(world)
        .expect("active display")
        .id();
    let active_ws = world
        .query_filtered::<&LayoutStrip, With<ActiveWorkspaceMarker>>()
        .single(world)
        .expect("active workspace")
        .id();
    assert_eq!(active_disp, EXT_DISPLAY_ID);
    assert_eq!(active_ws, EXT_WORKSPACE_ID);
    let frame = harness.mock_state.create_window(3).frame();
    assert_eq!(
        frame.width(),
        750,
        "window 3 must carry its intended pre-Maximize ratio (400/1024 -> 750px), got {frame:?}"
    );
}

/// Regression (35793a9c): `ToNextDisplay(MoveFocus::Stay)` must guard the
/// moving window in transit so display reconciliation while the window is
/// mid-flight cannot pull it back onto the source display.
#[test]
fn test_next_display_send_survives_reconciliation_in_transit() {
    let ext_bounds = IRect::new(
        TEST_DISPLAY_WIDTH,
        0,
        TEST_DISPLAY_WIDTH + EXT_DISPLAY_WIDTH,
        EXT_DISPLAY_HEIGHT,
    );
    let mut harness = TestHarness::new().with_windows(2).with_display(
        EXT_DISPLAY_ID,
        ext_bounds,
        vec![EXT_WORKSPACE_ID],
    );
    harness.run(vec![Event::MenuOpened { window_id: 0 }]);
    harness.advance(Duration::from_secs(1));

    harness.world().write_message(Event::Command {
        command: Command::Window(Operation::ToNextDisplay(MoveFocus::Stay)),
    });
    harness.advance(Duration::from_millis(20));

    // SkyLight still lists window 0 in TEST_WORKSPACE_ID while it animates.
    crate::ecs::native_membership::NativeMembership::display_pass(harness.world());
    harness.advance(Duration::from_secs(1));

    let world = harness.world();
    assert_on_workspace!(world, 0, EXT_WORKSPACE_ID);
    assert_not_on_workspace!(world, 0, TEST_WORKSPACE_ID);
    assert_on_workspace!(world, 1, TEST_WORKSPACE_ID);
}

/// Regression (35793a9c): moving a window to an empty display updates both
/// active markers immediately, allowing an immediate send-back without losing
/// the window or letting the first move's delayed resize apply the other
/// display's size.
#[test]
fn test_next_display_rapid_round_trip_keeps_window_and_skips_stale_resize() {
    use crate::ecs::{ActiveDisplayMarker, ActiveWorkspaceMarker};

    let ext_bounds = IRect::new(
        TEST_DISPLAY_WIDTH,
        0,
        TEST_DISPLAY_WIDTH + EXT_DISPLAY_WIDTH,
        EXT_DISPLAY_HEIGHT,
    );
    let mut harness = TestHarness::new().with_windows(2).with_display(
        EXT_DISPLAY_ID,
        ext_bounds,
        vec![EXT_WORKSPACE_ID],
    );
    harness.run(vec![Event::MenuOpened { window_id: 0 }]);
    harness.advance(Duration::from_secs(1));

    harness.world().write_message(Event::Command {
        command: Command::Window(Operation::ToNextDisplay(MoveFocus::Follow)),
    });
    harness.advance(Duration::from_millis(50));
    {
        let world = harness.world();
        assert_on_workspace!(world, 0, EXT_WORKSPACE_ID);
        let active_disp = world
            .query_filtered::<&Display, With<ActiveDisplayMarker>>()
            .single(world)
            .expect("active display")
            .id();
        let active_ws = world
            .query_filtered::<&LayoutStrip, With<ActiveWorkspaceMarker>>()
            .single(world)
            .expect("active workspace")
            .id();
        assert_eq!(active_disp, EXT_DISPLAY_ID);
        assert_eq!(active_ws, EXT_WORKSPACE_ID);
    }

    // Bounce straight back before the first move's delayed resize fires.
    harness.world().write_message(Event::Command {
        command: Command::Window(Operation::ToNextDisplay(MoveFocus::Follow)),
    });
    harness.advance(Duration::from_secs(1));

    let world = harness.world();
    assert_on_workspace!(world, 0, TEST_WORKSPACE_ID);
    assert_not_on_workspace!(world, 0, EXT_WORKSPACE_ID);
    let active_disp = world
        .query_filtered::<&Display, With<ActiveDisplayMarker>>()
        .single(world)
        .expect("active display")
        .id();
    let active_ws = world
        .query_filtered::<&LayoutStrip, With<ActiveWorkspaceMarker>>()
        .single(world)
        .expect("active workspace")
        .id();
    assert_eq!(active_disp, TEST_DISPLAY_ID);
    assert_eq!(active_ws, TEST_WORKSPACE_ID);
    let frame = harness.mock_state.create_window(0).frame();
    assert_eq!(
        frame.height(),
        TEST_DISPLAY_HEIGHT - TEST_MENUBAR_HEIGHT,
        "stale resize from Display 2 must not resize window 0 back to Display 2's height: {frame:?}"
    );
}

#[test]
fn test_layout_op_place_carries_the_tabbed_column_without_following() {
    use crate::types::windowset::LayoutOp;

    let mut harness = TestHarness::new().with_windows(3).with_display(
        EXT_DISPLAY_ID,
        IRect::new(
            TEST_DISPLAY_WIDTH,
            0,
            TEST_DISPLAY_WIDTH + EXT_DISPLAY_WIDTH,
            EXT_DISPLAY_HEIGHT,
        ),
        vec![EXT_WORKSPACE_ID],
    );
    harness.advance(Duration::from_millis(500));
    harness.world().write_message(Event::Command {
        command: Command::Layout(vec![
            LayoutOp::Stack {
                window: 2,
                onto: 1,
                tabs: true,
            },
            LayoutOp::Focus(0),
        ]),
    });
    harness.advance(Duration::from_millis(500));
    let world = harness.world();
    let first = find_window_entity(1, world);
    let second = find_window_entity(2, world);
    let source = world
        .query::<&LayoutStrip>()
        .iter(world)
        .find(|strip| strip.id() == TEST_WORKSPACE_ID)
        .unwrap();
    assert!(source.is_tabbed_display(first));
    assert!(source.is_tabbed_display(second));
    assert_focused!(world, 0);

    // The target is addressed by its Space and may still be unfocused.
    world.write_message(Event::Command {
        command: Command::Layout(vec![LayoutOp::Place {
            window: 2,
            space: EXT_WORKSPACE_ID,
            workspace: 1,
            index: 0,
        }]),
    });
    harness.advance(Duration::from_millis(900));
    let world = harness.world();
    let moved = world
        .query::<&LayoutStrip>()
        .iter(world)
        .find(|strip| strip.id() == EXT_WORKSPACE_ID)
        .unwrap();
    assert_eq!(moved.index_of(first).unwrap(), 0);
    assert_eq!(moved.index_of(second).unwrap(), 0);
    assert!(moved.is_tabbed_display(first));
    assert!(moved.is_tabbed_display(second));
    assert_not_on_workspace!(world, 1, TEST_WORKSPACE_ID);
    assert_not_on_workspace!(world, 2, TEST_WORKSPACE_ID);
    assert_focused!(world, 0);
    assert!(world.get::<Window>(first).unwrap().frame().min.x >= TEST_DISPLAY_WIDTH);
    assert!(world.get::<Window>(second).unwrap().frame().min.x >= TEST_DISPLAY_WIDTH);
}

#[test]
fn test_layout_op_unstack_then_place_moves_only_one_window() {
    use crate::types::windowset::LayoutOp;

    let mut harness = TestHarness::new().with_windows(3).with_display(
        EXT_DISPLAY_ID,
        IRect::new(0, -EXT_DISPLAY_HEIGHT, EXT_DISPLAY_WIDTH, 0),
        vec![EXT_WORKSPACE_ID],
    );
    harness.advance(Duration::from_millis(500));
    harness.world().write_message(Event::Command {
        command: Command::Layout(vec![LayoutOp::Stack {
            window: 2,
            onto: 1,
            tabs: false,
        }]),
    });
    harness.advance(Duration::from_millis(500));
    let world = harness.world();
    let first = find_window_entity(1, world);
    let second = find_window_entity(2, world);
    let source = world
        .query::<&LayoutStrip>()
        .iter(world)
        .find(|strip| strip.id() == TEST_WORKSPACE_ID)
        .unwrap();
    assert_eq!(
        source.index_of(first).unwrap(),
        source.index_of(second).unwrap()
    );

    world.write_message(Event::Command {
        command: Command::Layout(vec![
            LayoutOp::Unstack(2),
            LayoutOp::Place {
                window: 2,
                space: EXT_WORKSPACE_ID,
                workspace: 1,
                index: 0,
            },
        ]),
    });
    harness.advance(Duration::from_millis(900));
    let world = harness.world();
    assert_on_workspace!(world, 1, TEST_WORKSPACE_ID);
    assert_not_on_workspace!(world, 1, EXT_WORKSPACE_ID);
    assert_on_workspace!(world, 2, EXT_WORKSPACE_ID);
    assert_not_on_workspace!(world, 2, TEST_WORKSPACE_ID);
    let frame = world.get::<Window>(second).unwrap().frame();
    assert!(frame.min.y < 0);
    assert_eq!(
        frame.width(),
        TEST_WINDOW_WIDTH * EXT_DISPLAY_WIDTH / TEST_DISPLAY_WIDTH
    );
}

#[test]
fn test_layout_op_place_leaves_the_column_when_native_space_is_inactive() {
    use crate::types::windowset::LayoutOp;

    let mut harness = TestHarness::new()
        .with_windows(1)
        .with_display(
            TEST_DISPLAY_ID,
            IRect::new(0, 0, TEST_DISPLAY_WIDTH, TEST_DISPLAY_HEIGHT),
            vec![TEST_WORKSPACE_ID, TEST_WORKSPACE_ID + 1],
        )
        .with_display(
            EXT_DISPLAY_ID,
            IRect::new(0, -EXT_DISPLAY_HEIGHT, EXT_DISPLAY_WIDTH, 0),
            vec![EXT_WORKSPACE_ID, EXT_WORKSPACE_ID + 1],
        );
    harness.advance(Duration::from_millis(500));
    for inactive_space in [TEST_WORKSPACE_ID + 1, EXT_WORKSPACE_ID + 1] {
        let world = harness.world();
        assert!(
            world
                .query::<&LayoutStrip>()
                .iter(world)
                .any(|strip| strip.id() == inactive_space)
        );
        world.write_message(Event::Command {
            command: Command::Layout(vec![LayoutOp::Place {
                window: 0,
                space: inactive_space,
                workspace: 1,
                index: 0,
            }]),
        });
        harness.advance(Duration::from_millis(900));
        let world = harness.world();
        assert_on_workspace!(world, 0, TEST_WORKSPACE_ID);
        assert_not_on_workspace!(world, 0, inactive_space);
    }
    harness
        .mock_state
        .activate_workspace(TEST_DISPLAY_ID, TEST_WORKSPACE_ID + 1, false);
    harness.advance(Duration::from_millis(500));
    harness.world().write_message(Event::Command {
        command: Command::Layout(vec![LayoutOp::Place {
            window: 0,
            space: EXT_WORKSPACE_ID,
            workspace: 1,
            index: 0,
        }]),
    });
    harness.advance(Duration::from_millis(900));
    let world = harness.world();
    assert_on_workspace!(world, 0, TEST_WORKSPACE_ID);
    assert_not_on_workspace!(world, 0, EXT_WORKSPACE_ID);
}

#[test]
fn test_layout_op_place_left_of_focus_keeps_the_focused_window_stationary() {
    use crate::ecs::ActiveWorkspaceMarker;
    use crate::types::windowset::LayoutOp;

    let mut harness = TestHarness::new().with_windows(5).with_display(
        EXT_DISPLAY_ID,
        IRect::new(
            TEST_DISPLAY_WIDTH,
            0,
            TEST_DISPLAY_WIDTH + EXT_DISPLAY_WIDTH,
            EXT_DISPLAY_HEIGHT,
        ),
        vec![EXT_WORKSPACE_ID],
    );
    harness.advance(Duration::from_millis(500));
    harness.world().write_message(Event::Command {
        command: Command::Window(Operation::Focus(Direction::Last)),
    });
    harness.advance(Duration::from_millis(900));
    let world = harness.world();
    assert_focused!(world, 4);
    let focused = find_window_entity(4, world);
    let left = find_window_entity(3, world);
    let strip = world
        .query_filtered::<&LayoutStrip, With<ActiveWorkspaceMarker>>()
        .single(world)
        .unwrap();
    assert!(strip.index_of(left).unwrap() < strip.index_of(focused).unwrap());
    let x = world.get::<Window>(focused).unwrap().frame().min.x;
    world.write_message(Event::Command {
        command: Command::Layout(vec![LayoutOp::Place {
            window: 3,
            space: EXT_WORKSPACE_ID,
            workspace: 1,
            index: 0,
        }]),
    });
    harness.advance(Duration::from_millis(900));
    let world = harness.world();
    assert_focused!(world, 4);
    assert_eq!(world.get::<Window>(focused).unwrap().frame().min.x, x);
    assert_on_workspace!(world, 3, EXT_WORKSPACE_ID);
    assert_not_on_workspace!(world, 3, TEST_WORKSPACE_ID);
}

#[test]
fn test_layout_op_place_keeps_a_reordered_focused_column_visible() {
    use crate::ecs::ActiveWorkspaceMarker;
    use crate::types::windowset::LayoutOp;

    let mut harness = TestHarness::new().with_windows(6);
    harness.advance(Duration::from_millis(500));
    harness.world().write_message(Event::Command {
        command: Command::Layout(vec![LayoutOp::Focus(0)]),
    });
    harness.advance(Duration::from_millis(900));
    let world = harness.world();
    assert_focused!(world, 0);
    let focused = find_window_entity(0, world);
    world.write_message(Event::Command {
        command: Command::Layout(vec![LayoutOp::Place {
            window: 0,
            space: TEST_WORKSPACE_ID,
            workspace: 1,
            index: 5,
        }]),
    });
    harness.advance(Duration::from_millis(900));
    let world = harness.world();
    let strip = world
        .query_filtered::<&LayoutStrip, With<ActiveWorkspaceMarker>>()
        .single(world)
        .unwrap();
    assert_eq!(strip.index_of(focused).unwrap(), 5);
    assert_focused!(world, 0);
    let frame = world.get::<Window>(focused).unwrap().frame();
    assert!(
        frame.min.x >= 0 && frame.max.x <= TEST_DISPLAY_WIDTH,
        "{frame:?}"
    );
}

#[test]
fn test_layout_op_place_rejects_a_fullscreen_strip() {
    use crate::types::windowset::LayoutOp;

    let mut harness = TestHarness::new().with_windows(1).with_display(
        EXT_DISPLAY_ID,
        IRect::new(0, -EXT_DISPLAY_HEIGHT, EXT_DISPLAY_WIDTH, 0),
        vec![EXT_WORKSPACE_ID],
    );
    harness.advance(Duration::from_millis(500));
    let world = harness.world();
    let window = find_window_entity(0, world);
    let mut strips = world.query::<&mut LayoutStrip>();
    let mut source = strips
        .iter_mut(world)
        .find(|strip| strip.id() == TEST_WORKSPACE_ID)
        .unwrap();
    *source = LayoutStrip::fullscreen(TEST_WORKSPACE_ID, window);
    world.write_message(Event::Command {
        command: Command::Layout(vec![LayoutOp::Place {
            window: 0,
            space: EXT_WORKSPACE_ID,
            workspace: 1,
            index: 0,
        }]),
    });
    harness.app.update();
    let world = harness.world();
    assert_on_workspace!(world, 0, TEST_WORKSPACE_ID);
    assert_not_on_workspace!(world, 0, EXT_WORKSPACE_ID);
}

#[test]
fn test_layout_op_place_batch_round_trip_preserves_width() {
    use crate::types::windowset::LayoutOp;

    let mut harness = TestHarness::new().with_windows(2).with_display(
        EXT_DISPLAY_ID,
        IRect::new(
            TEST_DISPLAY_WIDTH,
            0,
            TEST_DISPLAY_WIDTH + EXT_DISPLAY_WIDTH,
            EXT_DISPLAY_HEIGHT,
        ),
        vec![EXT_WORKSPACE_ID],
    );
    harness.advance(Duration::from_millis(600));
    let entity = find_window_entity(1, harness.world());
    let width = harness
        .world()
        .get::<Window>(entity)
        .unwrap()
        .frame()
        .width();
    harness.world().write_message(Event::Command {
        command: Command::Layout(vec![
            LayoutOp::Place {
                window: 1,
                space: EXT_WORKSPACE_ID,
                workspace: 1,
                index: 0,
            },
            LayoutOp::Place {
                window: 1,
                space: TEST_WORKSPACE_ID,
                workspace: 1,
                index: 1,
            },
        ]),
    });
    harness.advance(Duration::from_millis(900));
    let world = harness.world();
    assert_on_workspace!(world, 1, TEST_WORKSPACE_ID);
    assert_eq!(world.get::<Window>(entity).unwrap().frame().width(), width);
}

#[test]
fn test_layout_op_place_batch_does_not_focus_an_offscreen_neighbour() {
    use crate::ecs::FocusedMarker;
    use crate::types::windowset::LayoutOp;

    let mut harness = TestHarness::new().with_windows(2).with_display(
        EXT_DISPLAY_ID,
        IRect::new(
            TEST_DISPLAY_WIDTH,
            0,
            TEST_DISPLAY_WIDTH + EXT_DISPLAY_WIDTH,
            EXT_DISPLAY_HEIGHT,
        ),
        vec![EXT_WORKSPACE_ID],
    );
    harness.advance(Duration::from_millis(500));
    harness.world().write_message(Event::Command {
        command: Command::Layout(vec![LayoutOp::Focus(0)]),
    });
    harness.advance(Duration::from_millis(250));
    assert_focused!(harness.world(), 0);
    harness.world().write_message(Event::Command {
        command: Command::Layout(vec![
            LayoutOp::Place {
                window: 0,
                space: EXT_WORKSPACE_ID,
                workspace: 1,
                index: 0,
            },
            LayoutOp::Place {
                window: 1,
                space: EXT_WORKSPACE_ID,
                workspace: 1,
                index: 1,
            },
        ]),
    });
    harness.advance(Duration::from_millis(900));
    let world = harness.world();
    assert_on_workspace!(world, 0, EXT_WORKSPACE_ID);
    assert_on_workspace!(world, 1, EXT_WORKSPACE_ID);
    let focused = world
        .query_filtered::<&Window, With<FocusedMarker>>()
        .iter(world)
        .map(|w| w.id())
        .collect::<Vec<_>>();
    assert!(
        focused.is_empty(),
        "moved windows holding focus after emptying source strip: {focused:?}"
    );
}

#[test]
fn test_layout_op_place_then_set_width_keeps_the_requested_width() {
    use crate::types::windowset::LayoutOp;

    let mut harness = TestHarness::new().with_windows(2).with_display(
        EXT_DISPLAY_ID,
        IRect::new(
            TEST_DISPLAY_WIDTH,
            0,
            TEST_DISPLAY_WIDTH + EXT_DISPLAY_WIDTH,
            EXT_DISPLAY_HEIGHT,
        ),
        vec![EXT_WORKSPACE_ID],
    );
    harness.advance(Duration::from_millis(500));
    harness.world().write_message(Event::Command {
        command: Command::Layout(vec![LayoutOp::Focus(0)]),
    });
    harness.advance(Duration::from_millis(250));
    assert_focused!(harness.world(), 0);
    let neighbour_entity = find_window_entity(1, harness.world());
    let neighbour_width = harness
        .world()
        .get::<Window>(neighbour_entity)
        .unwrap()
        .frame()
        .width();

    harness.world().write_message(Event::Command {
        command: Command::Layout(vec![
            LayoutOp::Place {
                window: 0,
                space: EXT_WORKSPACE_ID,
                workspace: 1,
                index: 0,
            },
            LayoutOp::SetWidth {
                window: 0,
                ratio: 0.5,
            },
        ]),
    });
    harness.advance(Duration::from_millis(900));
    let world = harness.world();
    assert_on_workspace!(world, 0, EXT_WORKSPACE_ID);
    assert_focused!(world, 1);
    let placed_entity = find_window_entity(0, world);
    assert_eq!(
        world.get::<Window>(placed_entity).unwrap().frame().width(),
        EXT_DISPLAY_WIDTH / 2,
        "delayed cross-display resize must not overwrite SetWidth from the same batch"
    );
    assert_eq!(
        world
            .get::<Window>(neighbour_entity)
            .unwrap()
            .frame()
            .width(),
        neighbour_width,
        "SetWidth after moving the focused window must not resize its remaining neighbour"
    );
}

#[test]
fn test_layout_op_place_focus_and_set_width_uses_destination_display_width() {
    use crate::types::windowset::LayoutOp;

    let mut harness = TestHarness::new().with_windows(2).with_display(
        EXT_DISPLAY_ID,
        IRect::new(
            TEST_DISPLAY_WIDTH,
            0,
            TEST_DISPLAY_WIDTH + EXT_DISPLAY_WIDTH,
            EXT_DISPLAY_HEIGHT,
        ),
        vec![EXT_WORKSPACE_ID],
    );
    harness.advance(Duration::from_millis(500));

    harness.world().write_message(Event::Command {
        command: Command::Layout(vec![
            LayoutOp::Place {
                window: 0,
                space: EXT_WORKSPACE_ID,
                workspace: 1,
                index: 0,
            },
            LayoutOp::Focus(0),
            LayoutOp::SetWidth {
                window: 0,
                ratio: 0.75,
            },
        ]),
    });
    harness.advance(Duration::from_millis(900));
    let world = harness.world();
    assert_on_workspace!(world, 0, EXT_WORKSPACE_ID);
    let placed_entity = find_window_entity(0, world);
    let expected = crate::util::round_px(0.75 * f64::from(EXT_DISPLAY_WIDTH));
    assert_eq!(
        world.get::<Window>(placed_entity).unwrap().frame().width(),
        expected,
        "Place + Focus + SetWidth must size against the destination display width"
    );
}

#[test]
fn test_secondary_display_space_switch_adopts_window_on_existing_space() {
    const EXT_SPACE_2: u64 = EXT_WORKSPACE_ID + 1;

    let mut harness = TestHarness::new().with_windows(2).with_display(
        EXT_DISPLAY_ID,
        IRect::new(
            TEST_DISPLAY_WIDTH,
            0,
            TEST_DISPLAY_WIDTH + EXT_DISPLAY_WIDTH,
            EXT_DISPLAY_HEIGHT,
        ),
        vec![EXT_WORKSPACE_ID, EXT_SPACE_2],
    );
    harness.advance(Duration::from_millis(500));

    // Move window 1 in macOS into the secondary display's second Space, then switch
    // that secondary display to EXT_SPACE_2 while keeping focus on the primary display.
    let reads_before = harness.mock_state.membership_reads(EXT_SPACE_2);
    harness.mock_state.update_window(1, |window| {
        window.workspace_id = EXT_SPACE_2;
        window.frame = IRect::new(
            TEST_DISPLAY_WIDTH + 10,
            TEST_MENUBAR_HEIGHT,
            TEST_DISPLAY_WIDTH + 410,
            EXT_DISPLAY_HEIGHT,
        );
    });
    harness.mock_state.show_space(EXT_DISPLAY_ID, EXT_SPACE_2);
    harness.run(vec![Event::SpaceCurrentChanged {
        space_id: EXT_SPACE_2,
    }]);
    harness.advance(Duration::from_millis(500));

    assert!(
        harness.mock_state.membership_reads(EXT_SPACE_2) > reads_before,
        "secondary display Space switch must request native membership for the existing Space"
    );
    let world = harness.world();
    assert_on_workspace!(world, 1, EXT_SPACE_2);
}

/// While the screen is locked, macOS moves windows across spaces when monitors
/// sleep or disconnect and emits destroy notifications for them; ignoring those
/// avoids dropping live windows before the real close sweep runs on unlock.
#[test]
fn test_window_destroyed_ignored_while_screen_locked() {
    use crate::events::DestroySource;

    let mut harness = TestHarness::new().with_windows(2);
    harness.run(vec![Event::MenuOpened { window_id: 0 }]);
    harness.advance(Duration::from_millis(200));

    harness.mock_state.os_lock_screen(true);
    for source in [
        DestroySource::SpaceNotification,
        DestroySource::Accessibility { element: None },
    ] {
        harness.world().write_message(Event::WindowDestroyed {
            window_id: 1,
            source,
        });
    }
    harness.advance(Duration::from_millis(200));
    harness.mock_state.os_lock_screen(false);
    harness.advance(Duration::from_millis(200));

    let world = harness.world();
    assert_on_workspace!(world, 0, TEST_WORKSPACE_ID);
    assert_on_workspace!(world, 1, TEST_WORKSPACE_ID);
}

/// While macOS reports no displays (e.g. lid-closed transition), space-change
/// destroy notifications must not tear down windows that are still alive.
#[test]
fn test_window_destroyed_ignored_while_displays_unsettled() {
    use crate::events::DestroySource;

    let mut harness = TestHarness::new().with_windows(2);
    harness.run(vec![Event::MenuOpened { window_id: 0 }]);
    harness.advance(Duration::from_millis(200));

    harness.mock_state.remove_display(TEST_DISPLAY_ID);
    for source in [
        DestroySource::SpaceNotification,
        DestroySource::Accessibility { element: None },
    ] {
        harness.world().write_message(Event::WindowDestroyed {
            window_id: 1,
            source,
        });
    }
    harness.advance(Duration::from_millis(200));

    harness.mock_state.add_display(
        TEST_DISPLAY_ID,
        IRect::new(0, 0, TEST_DISPLAY_WIDTH, TEST_DISPLAY_HEIGHT),
        vec![TEST_WORKSPACE_ID],
    );
    harness.advance(Duration::from_millis(200));

    let world = harness.world();
    assert_on_workspace!(world, 0, TEST_WORKSPACE_ID);
    assert_on_workspace!(world, 1, TEST_WORKSPACE_ID);
}

/// A window that genuinely closes while the screen is locked stays until unlock,
/// then is removed once the app list settles.
#[test]
fn test_window_closed_while_screen_locked_is_swept_after_unlock() {
    let mut harness = TestHarness::new().with_windows(2);
    harness.run(vec![Event::MenuOpened { window_id: 0 }]);
    harness.advance(Duration::from_millis(200));

    harness.mock_state.os_lock_screen(true);
    harness.mock_state.os_close_window(1);
    harness.advance(Duration::from_secs(2));
    assert_on_workspace!(harness.world(), 1, TEST_WORKSPACE_ID);

    harness.mock_state.os_settle_window_list();
    harness.mock_state.os_lock_screen(false);
    harness.advance(Duration::from_secs(3));

    let world = harness.world();
    assert_on_workspace!(world, 0, TEST_WORKSPACE_ID);
    assert!(
        !world.query::<&Window>().iter(world).any(|w| w.id() == 1),
        "window 1 should be despawned after unlock"
    );
}

/// A floating window (`Unmanaged::Floating`, not in any `LayoutStrip`) that
/// closes while the screen is locked must still be reaped once unlocked.
#[test]
fn test_floating_window_closed_while_screen_locked_is_swept_after_unlock() {
    use crate::ecs::Unmanaged;

    let mut harness = TestHarness::new().with_windows(2);
    harness.run(vec![
        Event::MenuOpened { window_id: 0 },
        Event::Command {
            command: Command::Window(Operation::Focus(Direction::East)),
        },
        Event::Command {
            command: Command::Window(Operation::Manage),
        },
    ]);
    harness.advance(Duration::from_millis(200));
    {
        let world = harness.world();
        let entity = find_window_entity(1, world);
        assert!(
            matches!(world.get::<Unmanaged>(entity), Some(Unmanaged::Floating)),
            "test setup: window 1 must be floating"
        );
    }

    harness.mock_state.os_lock_screen(true);
    harness.mock_state.os_close_window(1);
    harness.advance(Duration::from_secs(2));
    assert!(
        harness
            .world()
            .query::<&Window>()
            .iter(harness.world())
            .any(|w| w.id() == 1),
        "floating window 1 stays while screen is locked"
    );

    harness.mock_state.os_settle_window_list();
    harness.mock_state.os_lock_screen(false);
    harness.advance(Duration::from_secs(3));

    assert!(
        !harness
            .world()
            .query::<&Window>()
            .iter(harness.world())
            .any(|w| w.id() == 1),
        "floating window 1 should be despawned after unlock"
    );
}

/// A minimized window (excluded from the steady-state unordered sweep) whose
/// destroy event is deferred while locked must still be reaped once unlocked.
#[test]
fn test_minimized_window_closed_while_screen_locked_is_swept_after_unlock() {
    use crate::ecs::Unmanaged;

    let mut harness = TestHarness::new().with_windows(2);
    harness.run(vec![Event::MenuOpened { window_id: 0 }]);
    harness.advance(Duration::from_millis(200));

    harness.mock_state.os_minimize_window(1, true);
    harness.advance(Duration::from_millis(200));
    {
        let world = harness.world();
        let entity = find_window_entity(1, world);
        assert!(
            matches!(world.get::<Unmanaged>(entity), Some(Unmanaged::Minimized)),
            "test setup: window 1 must be minimized"
        );
    }

    harness.mock_state.os_lock_screen(true);
    harness.mock_state.os_close_window(1);
    harness.advance(Duration::from_secs(2));
    assert!(
        harness
            .world()
            .query::<&Window>()
            .iter(harness.world())
            .any(|w| w.id() == 1),
        "minimized window 1 stays while screen is locked"
    );

    harness.mock_state.os_settle_window_list();
    harness.mock_state.os_lock_screen(false);
    harness.advance(Duration::from_secs(3));

    assert!(
        !harness
            .world()
            .query::<&Window>()
            .iter(harness.world())
            .any(|w| w.id() == 1),
        "minimized window 1 should be despawned after unlock"
    );
}

/// While the screen is locked, `cleanup_unordered_windows` must stay idle rather
/// than emitting a dropped `Event::WindowDestroyed` every sweep (which would
/// spam Lua listeners and state broadcasts) or polling AX IPC.
#[test]
fn test_cleanup_unordered_windows_silent_while_screen_locked() {
    #[derive(Resource, Default)]
    struct DestroyCount(usize);

    fn count_destroys(mut events: MessageReader<Event>, mut count: ResMut<DestroyCount>) {
        for event in events.read() {
            if matches!(event, Event::WindowDestroyed { .. }) {
                count.0 += 1;
            }
        }
    }

    let mut harness = TestHarness::new().with_windows(2);
    harness.app.init_resource::<DestroyCount>();
    harness.app.add_systems(PostUpdate, count_destroys);
    harness.run(vec![Event::MenuOpened { window_id: 0 }]);
    harness.advance(Duration::from_millis(200));

    harness.mock_state.os_lock_screen(true);
    harness.mock_state.os_close_window(1);
    // Let the initial two OS close events flush through the bus.
    harness.advance(Duration::from_millis(100));
    harness.world().resource_mut::<DestroyCount>().0 = 0;

    // Advance past the 5-second UNORDERED_WINDOW_SWEEP_FREQ timer while locked.
    harness.advance(Duration::from_secs(6));
    assert_eq!(
        harness.world().resource::<DestroyCount>().0,
        0,
        "cleanup_unordered_windows must not emit WindowDestroyed while screen is locked"
    );

    harness.mock_state.os_settle_window_list();
    harness.mock_state.os_lock_screen(false);
    harness.advance(Duration::from_secs(2));
    assert!(
        !harness
            .world()
            .query::<&Window>()
            .iter(harness.world())
            .any(|w| w.id() == 1),
        "window 1 should be despawned after unlock"
    );
}

/// While any present display reports zero spaces (mid-reconfiguration), destroy
/// notifications must be ignored so live windows survive, and the deferred
/// liveness marker must expire cleanly once displays settle.
#[test]
fn test_window_destroyed_ignored_when_display_has_no_spaces() {
    use crate::ecs::PendingDestroyCheck;
    use crate::events::DestroySource;

    let mut harness = TestHarness::new().with_windows(2);
    harness.run(vec![Event::MenuOpened { window_id: 0 }]);
    harness.advance(Duration::from_millis(200));

    harness.mock_state.add_display(
        EXT_DISPLAY_ID,
        IRect::new(0, -EXT_DISPLAY_HEIGHT, EXT_DISPLAY_WIDTH, 0),
        vec![],
    );
    for source in [
        DestroySource::SpaceNotification,
        DestroySource::Accessibility { element: None },
    ] {
        harness.world().write_message(Event::WindowDestroyed {
            window_id: 1,
            source,
        });
    }
    harness.advance(Duration::from_millis(200));
    {
        let world = harness.world();
        let entity = find_window_entity(1, world);
        assert!(
            world.get::<PendingDestroyCheck>(entity).is_some(),
            "suppressed destroy must attach PendingDestroyCheck while unsettled"
        );
    }

    // Give the external display a space so topology settles.
    harness.mock_state.add_display(
        EXT_DISPLAY_ID,
        IRect::new(0, -EXT_DISPLAY_HEIGHT, EXT_DISPLAY_WIDTH, 0),
        vec![EXT_WORKSPACE_ID],
    );
    harness.advance(Duration::from_secs(4));

    let world = harness.world();
    assert_on_workspace!(world, 0, TEST_WORKSPACE_ID);
    assert_on_workspace!(world, 1, TEST_WORKSPACE_ID);
    let entity = find_window_entity(1, world);
    assert!(
        world.get::<PendingDestroyCheck>(entity).is_none(),
        "PendingDestroyCheck must expire cleanly on a live window once settled"
    );
}

/// `window_destroyed_trigger` must short-circuit `displays_unsettled()` when
/// locked, never call `present_displays()`, and evaluate the locked/unsettled
/// guard at most once per tick across a burst of destroy events.
#[test]
fn test_window_destroyed_short_circuits_and_caches_display_check() {
    use crate::events::DestroySource;
    use crate::manager::{MockWindowManagerApi, WindowManager};

    // Case 1: locked - neither `displays_unsettled()` nor `present_displays()`
    // is called, and `screen_locked_fresh()` is checked once for the whole burst.
    {
        let mut harness = TestHarness::new().with_windows(2);
        harness.run(vec![Event::MenuOpened { window_id: 0 }]);
        harness.advance(Duration::from_millis(100));

        let mut wm = MockWindowManagerApi::new();
        wm.expect_screen_locked_fresh().times(1).returning(|| true);
        wm.expect_displays_unsettled().never();
        wm.expect_present_displays().never();
        harness.world().insert_resource(WindowManager(Box::new(wm)));

        for window_id in [0, 1] {
            harness.world().write_message(Event::WindowDestroyed {
                window_id,
                source: DestroySource::Accessibility { element: None },
            });
        }
        harness.app.update();
    }

    // Case 2: unlocked with unsettled displays - both `screen_locked_fresh()`
    // and `displays_unsettled()` are called once for the whole burst, and
    // `present_displays()` (which queries menubar height) is never called.
    {
        let mut harness = TestHarness::new().with_windows(2);
        harness.run(vec![Event::MenuOpened { window_id: 0 }]);
        harness.advance(Duration::from_millis(100));

        let mut wm = MockWindowManagerApi::new();
        wm.expect_screen_locked_fresh().times(1).returning(|| false);
        wm.expect_displays_unsettled().times(1).returning(|| true);
        wm.expect_present_displays().never();
        harness.world().insert_resource(WindowManager(Box::new(wm)));

        for window_id in [0, 1] {
            harness.world().write_message(Event::WindowDestroyed {
                window_id,
                source: DestroySource::Accessibility { element: None },
            });
        }
        harness.app.update();
    }
}

/// In steady state (unlocked, all windows ordered in, no deferred destroys),
/// the periodic `cleanup_unordered_windows` sweep must not query
/// `displays_unsettled()` or `present_displays()`.
#[test]
fn test_cleanup_unordered_windows_skips_present_displays_when_all_windows_ordered() {
    use crate::manager::{MockWindowManagerApi, WindowManager};

    let mut harness = TestHarness::new().with_windows(2);
    harness.run(vec![Event::MenuOpened { window_id: 0 }]);
    harness.advance(Duration::from_millis(100));

    let mut wm = MockWindowManagerApi::new();
    wm.expect_screen_locked().returning(|| false);
    wm.expect_screen_locked_fresh().never();
    wm.expect_window_ordered_in().returning(|_| Ok(true));
    wm.expect_active_display_space()
        .returning(|_| Ok(TEST_WORKSPACE_ID));
    wm.expect_displays_unsettled().never();
    wm.expect_present_displays().never();
    wm.expect_windows_on_screen().never();
    harness.world().insert_resource(WindowManager(Box::new(wm)));

    // Advance past two 5-second UNORDERED_WINDOW_SWEEP_FREQ ticks.
    harness.advance(Duration::from_secs(11));
}

/// Live windows on an inactive native macOS Space (both managed strip windows
/// and floating windows) report `SLSWindowIsOrderedIn == 0`. The periodic
/// `cleanup_unordered_windows` sweep must skip them without calling
/// `displays_unsettled()`, `present_displays()`, or probing AX `is_alive()`,
/// while still sweeping dead floating windows that have left all Spaces.
#[test]
fn test_cleanup_unordered_windows_skips_inactive_native_space_windows() {
    use crate::ecs::Unmanaged;
    use crate::manager::{MockWindowManagerApi, WindowManager};

    let inactive_space = TEST_WORKSPACE_ID + 1;
    let mut harness = TestHarness::new()
        .with_display(
            TEST_DISPLAY_ID,
            IRect::new(0, 0, TEST_DISPLAY_WIDTH, TEST_DISPLAY_HEIGHT),
            vec![TEST_WORKSPACE_ID, inactive_space],
        )
        .with_workspace_window(10, TEST_WORKSPACE_ID, |_| {})
        .with_workspace_window(20, inactive_space, |_| {})
        .with_workspace_window(30, inactive_space, |_| {});
    harness.run(vec![
        Event::MenuOpened { window_id: 10 },
        Event::DisplayChanged,
    ]);
    harness.advance(Duration::from_millis(100));

    // Mark window 30 (on the inactive native Space) as floating (`Unmanaged::Floating`).
    {
        let world = harness.world();
        let floating_entity = find_window_entity(30, world);
        world
            .entity_mut(floating_entity)
            .insert(Unmanaged::Floating);
        let mut strips = world.query::<&mut LayoutStrip>();
        for mut strip in strips.iter_mut(world) {
            strip.remove(floating_entity);
        }
    }

    // Both windows on the inactive native Space report unordered while alive.
    // Neither `displays_unsettled()` nor `present_displays()` may be called.
    {
        let mut wm = MockWindowManagerApi::new();
        wm.expect_screen_locked().returning(|| false);
        wm.expect_screen_locked_fresh().never();
        wm.expect_window_ordered_in()
            .returning(|id| Ok(id != 20 && id != 30));
        wm.expect_active_display_space()
            .returning(|_| Ok(TEST_WORKSPACE_ID));
        wm.expect_windows_in_workspace().returning(move |space| {
            Ok(if space == TEST_WORKSPACE_ID {
                vec![10]
            } else {
                vec![20, 30]
            })
        });
        wm.expect_all_window_ids().returning(|| vec![10, 20, 30]);
        wm.expect_displays_unsettled().never();
        wm.expect_present_displays().never();
        wm.expect_windows_on_screen().never();
        harness.world().insert_resource(WindowManager(Box::new(wm)));
    }
    harness.advance(Duration::from_secs(6));

    {
        let world = harness.world();
        assert_on_workspace!(world, 10, TEST_WORKSPACE_ID);
        assert_on_workspace!(world, 20, inactive_space);
        assert!(
            world.query::<&Window>().iter(world).any(|w| w.id() == 30),
            "live floating window on inactive Space must survive"
        );
    }

    // Restore default mock WindowManager, then close floating window 30 silently
    // (removing it from WindowServer without emitting WindowDestroyed). Because
    // window 30 is no longer present in WindowServer, the 5-second sweep must
    // reap it.
    let restored_wm = harness.mock_state.create_window_manager();
    harness
        .world()
        .insert_resource(WindowManager(Box::new(restored_wm)));
    harness.mock_state.os_vanish_window(30);
    harness.advance(Duration::from_secs(6));

    assert!(
        !harness
            .world()
            .query::<&Window>()
            .iter(harness.world())
            .any(|w| w.id() == 30),
        "dead floating window no longer on any Space must be reaped"
    );
    assert_on_workspace!(harness.world(), 20, inactive_space);
}

/// Moving a window to another display resizes it to the new display a moment
/// later. A Center pressed before that resize must still leave the window
/// centered once the resize lands. (#28 / 17d73444)
#[test]
fn test_center_right_after_next_display_survives_the_delayed_resize() {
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
        .with_display(
            EXT_DISPLAY_ID,
            IRect::new(0, -EXT_DISPLAY_HEIGHT, EXT_DISPLAY_WIDTH, 0),
            vec![EXT_WORKSPACE_ID],
        )
        .with_workspace_window(0, TEST_WORKSPACE_ID, |window| {
            window.frame = IRect::new(0, 0, TEST_DISPLAY_WIDTH / 2, 700);
        });
    for id in [1, 2] {
        harness = harness.with_workspace_window(id, EXT_WORKSPACE_ID, |window| {
            window.frame = IRect::new(0, -EXT_DISPLAY_HEIGHT, 800, -100);
        });
    }
    harness.run(vec![Event::MenuOpened { window_id: 0 }]);

    harness.world().write_message(Event::Command {
        command: Command::Window(Operation::ToNextDisplay(MoveFocus::Follow)),
    });
    harness.advance(Duration::from_millis(20));
    harness
        .mock_state
        .update_window(0, |window| window.workspace_id = EXT_WORKSPACE_ID);
    harness.mock_state.activate_display(EXT_DISPLAY_ID);
    harness.advance(Duration::from_millis(60));
    harness.world().write_message(Event::Command {
        command: Command::Window(Operation::Center),
    });
    harness.advance(Duration::from_secs(3));

    let width = EXT_DISPLAY_WIDTH / 2;
    let left = (EXT_DISPLAY_WIDTH - width) / 2;
    let frame = harness.mock_state.create_window(0).frame();
    assert_eq!(
        (frame.min.x, frame.max.x),
        (left, left + width),
        "the window must stay centered after the delayed resize, got {frame:?}"
    );
}

/// Unlocking the screen reconciles displays and queues position verification
/// that catches a window macOS drifted while the engine's cached frame stayed
/// stale. (#18 / c7590aab)
#[test]
fn screen_unlocked_reconciles_displays_and_restores_drifted_window() {
    let mut harness = TestHarness::new().with_windows(2);
    harness.advance(Duration::from_secs(1));

    let expected = harness.mock_state.create_window(0).frame();
    let drifted = IRect::from_corners(
        expected.min + Origin::new(180, 90),
        expected.max + Origin::new(180, 90),
    );
    harness
        .mock_state
        .update_window(0, |window| window.frame = drifted);

    harness.world().write_message(Event::ScreenUnlocked);
    harness.advance(Duration::from_secs(2));

    assert_eq!(
        harness.mock_state.create_window(0).frame().min,
        expected.min,
        "ScreenUnlocked reconcile + VerifyWindowPosition must restore a drifted window"
    );
}

/// Floating or minimizing a window clears any in-flight `VerifyWindowPosition`
/// so verification never lingers on an unmanaged window. (#19 / 06bd39da)
#[test]
fn floating_and_minimizing_clear_verify_window_position() {
    let mut harness = TestHarness::new().with_windows(2);
    harness.advance(Duration::from_millis(500));

    let e0 = find_window_entity(0, harness.world());
    let e1 = find_window_entity(1, harness.world());
    harness
        .world()
        .entity_mut(e0)
        .insert(crate::ecs::VerifyWindowPosition::after_slide());
    harness
        .world()
        .entity_mut(e1)
        .insert(crate::ecs::VerifyWindowPosition::after_slide());

    harness
        .world()
        .entity_mut(e0)
        .insert(crate::ecs::Unmanaged::Floating);
    harness
        .world()
        .entity_mut(e1)
        .insert(crate::ecs::Unmanaged::Minimized);
    harness.app.update();

    assert!(
        harness
            .world()
            .get::<crate::ecs::VerifyWindowPosition>(e0)
            .is_none(),
        "floating a window must clear VerifyWindowPosition"
    );
    assert!(
        harness
            .world()
            .get::<crate::ecs::VerifyWindowPosition>(e1)
            .is_none(),
        "minimizing a window must clear VerifyWindowPosition"
    );
}

/// Non-fullscreen strips spawned at startup, on `SpaceCreated`, and on hot-plugged
/// `add_display` (with a left Dock!) must all land at the exact padded, dock-inset
/// viewport origin without double-applying the Dock shift. (#31 / 54825a63)
#[test]
fn unfocused_startup_space_created_and_add_display_respect_padded_left_dock_without_double_shift() {
    use crate::ecs::{DockPosition, Position};
    use crate::manager::DockFrame;

    const PAD_TOP: u16 = 6;
    const PAD_LEFT: u16 = 14;
    const LEFT_DOCK_LIST_MAX_X: i32 = 76; // DockFrame inset = 4 -> DockPosition::Left(72)
    const LEFT_DOCK_WIDTH: i32 = 72;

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

    let mut harness = TestHarness::new().with_config(config).with_windows(1);
    harness
        .mock_state
        .os_set_dock_frame(Some(DockFrame::Shown(IRect::new(
            0,
            0,
            LEFT_DOCK_LIST_MAX_X,
            TEST_DISPLAY_HEIGHT,
        ))));
    harness.advance(Duration::from_millis(500));

    let strip_origin = |world: &mut World, space_id| {
        world
            .query::<(&LayoutStrip, &Position)>()
            .iter(world)
            .find_map(|(s, p)| (s.id() == space_id).then_some(p.0))
            .expect("strip")
    };

    let expected_main_origin = Origin::new(
        i32::from(PAD_LEFT) + LEFT_DOCK_WIDTH,
        TEST_MENUBAR_HEIGHT + i32::from(PAD_TOP),
    );
    assert_eq!(
        strip_origin(harness.world(), TEST_WORKSPACE_ID),
        expected_main_origin,
        "startup strip must sit at padded + left-dock origin"
    );

    // SpaceCreated on main display must also spawn inside padded + left-dock viewport.
    let new_space = TEST_WORKSPACE_ID + 99;
    harness.mock_state.add_display(
        TEST_DISPLAY_ID,
        IRect::new(0, 0, TEST_DISPLAY_WIDTH, TEST_DISPLAY_HEIGHT),
        vec![TEST_WORKSPACE_ID, new_space],
    );
    harness.world().write_message(Event::SpaceCreated {
        space_id: new_space,
    });
    harness.advance(Duration::from_millis(200));
    assert_eq!(
        strip_origin(harness.world(), new_space),
        expected_main_origin,
        "SpaceCreated strip must spawn inside padded + left-dock viewport"
    );

    // Hot-plug an external display whose Dock sits on its left edge and verify
    // `add_display` + `SetDock` + `refresh_display_layout` lands at exact
    // `viewport.min` with zero double-shift.
    let ext_bounds = IRect::new(
        TEST_DISPLAY_WIDTH,
        0,
        TEST_DISPLAY_WIDTH + EXT_DISPLAY_WIDTH,
        EXT_DISPLAY_HEIGHT,
    );
    harness
        .mock_state
        .add_display(EXT_DISPLAY_ID, ext_bounds, vec![EXT_WORKSPACE_ID]);
    harness
        .mock_state
        .os_set_dock_frame(Some(DockFrame::Shown(IRect::new(
            ext_bounds.min.x,
            ext_bounds.min.y,
            ext_bounds.min.x + LEFT_DOCK_LIST_MAX_X,
            ext_bounds.max.y,
        ))));
    harness.world().write_message(Event::DisplayAdded {
        display_id: EXT_DISPLAY_ID,
    });
    harness.advance(Duration::from_secs(2));

    let expected_ext_origin = Origin::new(
        ext_bounds.min.x + i32::from(PAD_LEFT) + LEFT_DOCK_WIDTH,
        ext_bounds.min.y + TEST_MENUBAR_HEIGHT + i32::from(PAD_TOP),
    );
    let ext_dock = {
        let world = harness.world();
        world
            .query::<(&Display, Option<&DockPosition>)>()
            .iter(world)
            .find_map(|(d, dock)| (d.id() == EXT_DISPLAY_ID).then_some(dock.copied()))
            .flatten()
    };
    assert_eq!(ext_dock, Some(DockPosition::Left(LEFT_DOCK_WIDTH)));
    assert_eq!(
        strip_origin(harness.world(), EXT_WORKSPACE_ID),
        expected_ext_origin,
        "hot-plugged display with left Dock must not double-shift its strip origin"
    );
}

/// Toggling macOS menu bar auto-hide (`MenuBarHiddenChanged`) re-reads live
/// system menu bar height and reflows tiled windows into the freed top band.
/// (#55 / 39f95c85)
#[test]
fn menubar_hidden_changed_reflows_tiled_windows() {
    let mut harness = TestHarness::new().with_windows(2);
    harness.advance(Duration::from_millis(500));

    let initial_frame = harness.mock_state.create_window(0).frame();
    assert_eq!(initial_frame.min.y, TEST_MENUBAR_HEIGHT);
    assert_eq!(
        initial_frame.height(),
        TEST_DISPLAY_HEIGHT - TEST_MENUBAR_HEIGHT
    );

    // Hide the system menu bar (0 px).
    harness
        .mock_state
        .os_set_display_menubar_height(TEST_DISPLAY_ID, 0);
    harness.world().write_message(Event::MenuBarHiddenChanged {
        msg: "hidden".to_owned(),
    });
    harness.advance(Duration::from_secs(1));

    let hidden_frame = harness.mock_state.create_window(0).frame();
    assert_eq!(
        hidden_frame.min.y, 0,
        "window must rise to y=0 when menu bar hides"
    );
    assert_eq!(
        hidden_frame.height(),
        TEST_DISPLAY_HEIGHT,
        "window must grow to full display height when menu bar hides"
    );

    // Show the system menu bar again.
    harness
        .mock_state
        .os_set_display_menubar_height(TEST_DISPLAY_ID, TEST_MENUBAR_HEIGHT);
    harness.world().write_message(Event::MenuBarHiddenChanged {
        msg: "shown".to_owned(),
    });
    harness.advance(Duration::from_secs(1));

    let restored_frame = harness.mock_state.create_window(0).frame();
    assert_eq!(restored_frame.min.y, TEST_MENUBAR_HEIGHT);
    assert_eq!(
        restored_frame.height(),
        TEST_DISPLAY_HEIGHT - TEST_MENUBAR_HEIGHT
    );
}

/// The share an unplugged display's windows keep is the one they were given,
/// not that of the width an app with a larger least width shows.
#[test]
fn test_hotplug_keeps_the_share_not_the_width_an_app_shows() {
    let mut harness = TestHarness::new()
        .with_display(
            EXT_DISPLAY_ID,
            IRect::new(0, -EXT_DISPLAY_HEIGHT, EXT_DISPLAY_WIDTH, 0),
            vec![EXT_WORKSPACE_ID],
        )
        .with_windows(1)
        .with_workspace_window(100, EXT_WORKSPACE_ID, |_| {})
        .with_workspace_window(101, EXT_WORKSPACE_ID, |_| {});
    harness.run(vec![Event::MenuOpened { window_id: 0 }]);
    harness.advance(Duration::from_millis(500));

    let source_width = crate::util::round_px(0.6 * f64::from(EXT_DISPLAY_WIDTH));
    for id in [100, 101] {
        let world = harness.world();
        let entity = find_window_entity(id, world);
        world
            .get_mut::<crate::ecs::Bounds>(entity)
            .expect("bounds")
            .0
            .x = source_width;
        world.entity_mut(entity).insert(crate::ecs::WidthRatio(0.3));
    }
    harness.advance(Duration::from_millis(500));

    harness.mock_state.remove_display(EXT_DISPLAY_ID);
    for id in [100, 101] {
        harness
            .mock_state
            .update_window(id, |w| w.workspace_id = TEST_WORKSPACE_ID);
    }
    harness.world().write_message(Event::SpaceDestroyed {
        space_id: EXT_WORKSPACE_ID,
    });
    harness.world().write_message(Event::DisplayRemoved {
        display_id: EXT_DISPLAY_ID,
    });
    harness.advance(Duration::from_secs(3));

    for id in [100, 101] {
        let width = harness.mock_state.create_window(id).frame().width();
        assert_eq!(
            width,
            crate::util::round_px(0.3 * f64::from(TEST_DISPLAY_WIDTH)),
            "window {id} should keep its 0.3 width share on hotplug, not the app's wider shown size"
        );
    }
}

/// Toggling a left Dock keeps every tiled window's share of the viewport, not
/// only a maximized window's.
#[test]
fn left_dock_toggle_keeps_a_half_width_windows_share() {
    use crate::manager::DockFrame;

    const LEFT_DOCK_LIST_MAX_X: i32 = 84; // DockFrame inset = 4 -> DockPosition::Left(80)
    const LEFT_DOCK: i32 = 80;

    let mut harness = TestHarness::new().with_windows(2);
    harness
        .mock_state
        .os_set_dock_frame(Some(DockFrame::Shown(IRect::new(
            10,
            200,
            LEFT_DOCK_LIST_MAX_X,
            600,
        ))));
    harness.run(vec![
        Event::MenuOpened { window_id: 0 },
        Event::Command {
            command: Command::Window(Operation::SetWidth(0.5)),
        },
    ]);
    harness.advance(Duration::from_millis(500));

    for (dock_frame, viewport) in [
        (DockFrame::AutoHidden, TEST_DISPLAY_WIDTH),
        (
            DockFrame::Shown(IRect::new(10, 200, LEFT_DOCK_LIST_MAX_X, 600)),
            TEST_DISPLAY_WIDTH - LEFT_DOCK,
        ),
    ] {
        harness.mock_state.os_set_dock_frame(Some(dock_frame));
        harness
            .world()
            .write_message(Event::ScreenParametersChanged);
        harness.advance(Duration::from_millis(500));
        let width = harness.mock_state.create_window(0).frame().width();
        assert_eq!(width, viewport / 2, "half of a {viewport} px viewport");
    }
}

/// Repeated `ScreenUnlocked` reconciles on an unfocused display whose live
/// menu bar height, notch height, or menu bar override exceeds the scan value
/// must keep its strips pinned to the top inset instead of drifting downward.
#[test]
fn repeated_screen_unlocks_do_not_drift_unfocused_display_with_tall_menubar_or_notch() {
    let mut harness = harness_with_display_above();
    // Live menu bar height is 50 px against the 20 px scan default.
    harness
        .mock_state
        .os_set_display_menubar_height(EXT_DISPLAY_ID, 50);
    harness.run(vec![
        Event::MenuOpened { window_id: 0 },
        window_command(Operation::Focus(Direction::First)),
    ]);
    harness.advance(Duration::from_millis(500));

    let expected_top = -EXT_DISPLAY_HEIGHT + 50;
    let expected_height = EXT_DISPLAY_HEIGHT - 50;
    let initial = harness.mock_state.create_window(100).frame();
    assert_eq!(initial.min.y, expected_top);
    assert_eq!(initial.height(), expected_height);

    // Also attach a notch and override on the unfocused display, which
    // `move_display` must carry across reconciles.
    {
        let world = harness.world();
        let mut query = world.query::<&mut Display>();
        let mut ext = query
            .iter_mut(world)
            .find(|display| display.id() == EXT_DISPLAY_ID)
            .expect("external display");
        ext.set_notch_height(50);
        ext.set_menubar_height_override(Some(50));
    }

    for unlock in 1..=3 {
        harness.world().write_message(Event::ScreenUnlocked);
        harness.advance(Duration::from_secs(3));
        let frame = harness.mock_state.create_window(100).frame();
        assert_eq!(
            frame.min.y, expected_top,
            "unlock {unlock}: unfocused display must not drift downward"
        );
        assert_eq!(
            frame.height(),
            expected_height,
            "unlock {unlock}: unfocused display height must stay intact"
        );
        let world = harness.world();
        let ext = world
            .query::<&Display>()
            .iter(world)
            .find(|display| display.id() == EXT_DISPLAY_ID)
            .expect("external display");
        assert_eq!(ext.notch_height(), 50);
        assert_eq!(ext.menubar_height_override(), Some(50));
    }
}

/// A real menu bar inset change discovered during a display reconcile shifts
/// unfocused strips once (via rebase), not twice (via rebase + `ViewportMoved`).
#[test]
fn real_menubar_height_change_during_reconcile_shifts_once() {
    let mut harness = harness_with_display_above();
    harness.run(vec![
        Event::MenuOpened { window_id: 0 },
        window_command(Operation::Focus(Direction::First)),
    ]);
    harness.advance(Duration::from_millis(500));

    let before = harness.mock_state.create_window(100).frame();
    assert_eq!(before.min.y, -EXT_DISPLAY_HEIGHT + TEST_MENUBAR_HEIGHT);

    harness
        .mock_state
        .os_set_display_menubar_height(EXT_DISPLAY_ID, 50);
    harness.world().write_message(Event::ScreenUnlocked);
    harness.advance(Duration::from_secs(3));

    let after = harness.mock_state.create_window(100).frame();
    assert_eq!(
        after.min.y,
        -EXT_DISPLAY_HEIGHT + 50,
        "a +30 px menu bar growth during reconcile must shift once, not twice"
    );
    assert_eq!(after.height(), EXT_DISPLAY_HEIGHT - 50);
}
