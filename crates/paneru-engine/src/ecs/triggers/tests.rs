use super::resize_verify::{LATE_RESIZE_GRACE, SizeCheckReady};
use super::rules::changed_config_files;
use super::spawn::starting_width;
use super::*;
use crate::tests::{TestHarness, find_window_entity};
use bevy::ecs::system::RunSystemOnce;
use bevy::math::IVec2;
use std::time::Duration;

#[test]
fn a_new_column_starts_at_the_share_of_the_tiling_area() {
    assert_eq!(starting_width(380, 2552, Some(0.5), false), Some(1276));
    assert_eq!(starting_width(1500, 2552, Some(0.5), false), Some(1276));
    assert_eq!(starting_width(1276, 2552, Some(0.5), false), None);
    assert_eq!(starting_width(330, 990, Some(1.0 / 3.0), false), None);
}

#[test]
fn a_new_column_is_never_wider_than_the_tiling_area() {
    assert_eq!(starting_width(380, 2544, Some(1.0), false), Some(2544));
    assert_eq!(starting_width(3000, 2544, None, false), Some(2544));
    assert_eq!(starting_width(3000, 2544, Some(0.5), true), Some(2544));
}

#[test]
fn a_rule_width_or_no_option_keeps_the_width_the_window_has() {
    assert_eq!(starting_width(640, 2544, Some(0.5), true), None);
    assert_eq!(starting_width(380, 2544, None, false), None);
    assert_eq!(starting_width(2544, 2544, None, false), None);
}

#[test]
fn test_persistent_frame_refresh_failure_keeps_the_live_window() {
    let mut harness = TestHarness::new().with_windows(1);
    harness.settle();
    harness.advance(Duration::from_millis(2000));
    let entity = find_window_entity(0, harness.world());
    harness.mock_state.update_window(0, |window| {
        window.frame_read_failures = u8::MAX;
    });
    harness
        .world()
        .entity_mut(entity)
        .insert(AwaitingHandle(Timer::new(
            HANDLE_RECOVERY_TIMEOUT,
            TimerMode::Once,
        )));
    harness.advance(Duration::from_millis(1500));
    assert!(
        harness.world().get::<Window>(entity).is_some(),
        "an ordered-in window with a valid handle must not be closed"
    );
    assert!(harness.world().get::<AwaitingHandle>(entity).is_none());
    assert!(
        !harness
            .world()
            .run_system_once(|activity: crate::ecs::params::FrameActivity| activity.mid_frame())
            .unwrap()
    );
    crate::assert_focused!(harness.world(), 0);
}

#[test]
fn test_handle_recovery_retries_a_transient_frame_refresh_failure() {
    let mut harness = TestHarness::new().with_windows(1);
    harness.settle();
    harness.advance(Duration::from_millis(2000));
    harness.advance(Duration::from_millis(20));
    let entity = find_window_entity(0, harness.world());
    let mut size = harness.world().get::<Bounds>(entity).unwrap().0;
    size.x = 800;
    harness.world().get_mut::<Bounds>(entity).unwrap().0 = size;
    harness.mock_state.update_window(0, |window| {
        window.frame_read_failures = 1;
    });
    harness
        .world()
        .entity_mut(entity)
        .insert(AwaitingHandle(Timer::new(
            HANDLE_RECOVERY_TIMEOUT,
            TimerMode::Once,
        )));
    harness
        .world()
        .run_system_once(super::recover_window_handles)
        .unwrap();
    assert!(
        harness.world().get::<AwaitingHandle>(entity).is_some(),
        "a failed frame refresh must not finish recovery"
    );
    harness
        .world()
        .run_system_once(super::recover_window_handles)
        .unwrap();
    assert!(harness.world().get::<AwaitingHandle>(entity).is_none());
    assert_eq!(harness.mock_state.create_window(0).frame().width(), 800);
}

fn column_of(
    world: &mut bevy::ecs::world::World,
    window_id: WinID,
) -> Option<(Entity, crate::platform::WorkspaceId, usize)> {
    let entity = world
        .query::<(&Window, Entity)>()
        .iter(world)
        .find_map(|(window, entity)| (window.id() == window_id).then_some(entity))?;
    world
        .query::<&LayoutStrip>()
        .iter(world)
        .find_map(|strip| Some((entity, strip.id(), strip.index_of(entity).ok()?)))
}

#[test]
fn test_locked_screen_keeps_a_window_whose_handle_died() {
    let mut harness = TestHarness::new().with_windows(2);
    harness.run(vec![Event::MenuOpened { window_id: 1 }]);
    harness.advance(Duration::from_millis(2000));
    let before = column_of(harness.world(), 1);
    assert!(before.is_some(), "window 1 starts in a strip");

    harness.mock_state.os_lock_screen(true);
    harness
        .mock_state
        .os_transfer_window_late(1, crate::tests::TEST_WORKSPACE_ID);
    harness.advance(Duration::from_millis(3000));
    assert_eq!(
        column_of(harness.world(), 1),
        before,
        "a locked screen must not close a window whose AX element went dead"
    );

    harness.mock_state.os_lock_screen(false);
    harness.mock_state.os_list_window(1);
    harness.advance(Duration::from_millis(2000));
    assert_eq!(
        column_of(harness.world(), 1),
        before,
        "the window keeps its entity and column after the unlock"
    );
    let (entity, _, _) = before.unwrap();
    assert!(harness.world().get::<AwaitingHandle>(entity).is_none());
}

/// A wake moves windows between displays while the lock screen is still
/// up, and a moved window can be ordered out for a moment.
#[test]
fn test_locked_screen_keeps_a_window_ordered_out_for_a_moment() {
    let mut harness = TestHarness::new().with_windows(2);
    harness.run(vec![Event::MenuOpened { window_id: 1 }]);
    harness.advance(Duration::from_millis(2000));
    let before = column_of(harness.world(), 1);
    assert!(before.is_some(), "window 1 starts in a strip");

    harness.mock_state.os_lock_screen(true);
    harness.mock_state.set_window_unordered(1, true);
    harness.advance(Duration::from_millis(3000));
    assert_eq!(
        column_of(harness.world(), 1),
        before,
        "a locked screen must not close an ordered-out window whose AX element looks dead"
    );

    harness.mock_state.set_window_unordered(1, false);
    harness.mock_state.os_lock_screen(false);
    harness.advance(Duration::from_millis(2000));
    assert_eq!(column_of(harness.world(), 1), before);
}

#[test]
fn test_locked_screen_keeps_a_window_that_left_a_space_while_ordered_out() {
    let mut harness = TestHarness::new().with_windows(2);
    harness.run(vec![Event::MenuOpened { window_id: 1 }]);
    harness.advance(Duration::from_millis(2000));
    let before = column_of(harness.world(), 1);
    assert!(before.is_some(), "window 1 starts in a strip");

    harness.mock_state.os_lock_screen(true);
    harness.mock_state.set_window_unordered(1, true);
    harness.mock_state.os_repeat_space_destroy(1);
    harness.advance(Duration::from_millis(100));
    harness.mock_state.set_window_unordered(1, false);
    harness.advance(Duration::from_millis(3000));
    assert_eq!(
        column_of(harness.world(), 1),
        before,
        "a space notification during a lock must not close a window whose AX element looks dead"
    );

    harness.mock_state.os_lock_screen(false);
    harness.advance(Duration::from_millis(2000));
    assert_eq!(column_of(harness.world(), 1), before);
    let (entity, _, _) = before.unwrap();
    assert!(harness.world().get::<AwaitingHandle>(entity).is_none());
}

/// On a wake, an app can leave one AX read unanswered and answer the next
/// as an invalid element. The engine closed Notes this way in a live run
/// (#210): one read let it skip the wait, and the next one closed it.
#[test]
fn test_locked_screen_keeps_a_window_whose_app_answers_late() {
    let mut harness = TestHarness::new().with_windows(2);
    harness.run(vec![Event::MenuOpened { window_id: 1 }]);
    harness.advance(Duration::from_millis(2000));
    let before = column_of(harness.world(), 1);
    assert!(before.is_some(), "window 1 starts in a strip");

    harness.mock_state.os_lock_screen(true);
    harness.mock_state.os_leave_role_reads_unanswered(1, 1);
    harness.mock_state.os_repeat_space_destroy(1);
    harness.advance(Duration::from_millis(3000));
    assert_eq!(
        column_of(harness.world(), 1),
        before,
        "a late AX answer during a lock must not close a window that is still there"
    );

    harness.mock_state.os_lock_screen(false);
    harness.advance(Duration::from_millis(2000));
    assert_eq!(column_of(harness.world(), 1), before);
}

#[test]
fn test_window_that_vanished_during_a_lock_is_forgotten_after_the_unlock() {
    let mut harness = TestHarness::new().with_windows(2);
    harness.run(vec![Event::MenuOpened { window_id: 1 }]);
    harness.advance(Duration::from_millis(2000));

    harness.mock_state.os_lock_screen(true);
    harness.mock_state.os_vanish_window(1);
    harness.mock_state.os_repeat_space_destroy(1);
    harness.advance(Duration::from_millis(3000));

    harness.mock_state.os_lock_screen(false);
    harness.advance(Duration::from_millis(3000));
    assert_eq!(
        column_of(harness.world(), 1),
        None,
        "a window that really closed during the lock is dropped after the unlock"
    );
    assert!(column_of(harness.world(), 0).is_some());
}

#[test]
fn test_size_verification_retries_a_transient_read_failure() {
    let mut harness = TestHarness::new().with_windows(1);
    harness.settle();
    harness.advance(Duration::from_millis(2000));
    let entity = find_window_entity(0, harness.world());
    let mut size = harness.world().get::<crate::ecs::Bounds>(entity).unwrap().0;
    size.x = 800;
    harness.mock_state.update_window(0, |window| {
        window.maximum_size = Some(IVec2::new(600, 2000));
        window.frame_read_failures = 1;
    });
    harness
        .world()
        .get_mut::<Window>(entity)
        .unwrap()
        .resize(size);
    harness
        .world()
        .get_mut::<crate::ecs::Bounds>(entity)
        .unwrap()
        .0 = size;
    harness
        .world()
        .entity_mut(entity)
        .insert(crate::ecs::VerifyWindowSize::default());
    let verifier = harness
        .world()
        .register_system(super::window_resize_verifier);
    // The fourth pass reads the width again after the late-resize grace.
    for _ in 0..4 {
        harness.world().run_system(verifier).unwrap();
        harness
            .world()
            .resource_mut::<Time>()
            .advance_by(LATE_RESIZE_GRACE);
    }
    assert_eq!(
        harness
            .world()
            .get::<crate::ecs::Bounds>(entity)
            .unwrap()
            .0
            .x,
        600,
        "a successful retry must reconcile the native size constraint"
    );
    assert!(
        harness
            .world()
            .get::<crate::ecs::VerifyWindowSize>(entity)
            .is_none()
    );
}

#[test]
fn test_size_verification_stops_after_persistent_read_failures() {
    let mut harness = TestHarness::new().with_windows(1);
    harness.settle();
    harness.advance(Duration::from_millis(2000));
    let entity = find_window_entity(0, harness.world());
    harness.mock_state.update_window(0, |window| {
        window.frame_read_failures = u8::MAX;
    });
    harness
        .world()
        .entity_mut(entity)
        .insert(crate::ecs::VerifyWindowSize::default());
    let verifier = harness
        .world()
        .register_system(super::window_resize_verifier);
    for _ in 0..4 {
        harness.world().run_system(verifier).unwrap();
    }
    assert!(
        harness
            .world()
            .get::<crate::ecs::VerifyWindowSize>(entity)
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
fn test_size_verification_widening_preserves_pending_sibling_resize_target() {
    let mut harness = TestHarness::new().with_windows(2);
    harness.settle();
    harness.mock_state.focus_window(1);
    harness.settle();
    harness.world().write_message(crate::tests::window_command(
        crate::commands::Operation::Stack(crate::commands::Side::West),
    ));
    for _ in 0..40 {
        harness.advance(Duration::from_millis(200));
        harness.settle();
    }
    harness.mock_state.focus_window(0);
    harness.settle();
    harness.world().write_message(crate::tests::window_command(
        crate::commands::Operation::SetWidth(500.0 / 1024.0),
    ));
    for _ in 0..40 {
        harness.advance(Duration::from_millis(200));
        harness.settle();
    }

    let e0 = find_window_entity(0, harness.world());
    let e1 = find_window_entity(1, harness.world());
    let h0 = harness
        .world()
        .get::<crate::ecs::Bounds>(e0)
        .expect("e0 has Bounds")
        .0
        .y;
    harness
        .world()
        .entity_mut(e0)
        .insert(crate::ecs::ResizeMarker(Size::new(700, h0)));
    harness.mock_state.update_window(1, |window| {
        window.minimum_size = Some(Size::new(650, 0));
        window.frame.max.x = window.frame.min.x + 650;
    });
    harness
        .world()
        .entity_mut(e1)
        .insert(crate::ecs::VerifyWindowSize::default());

    let verifier = harness
        .world()
        .register_system(super::window_resize_verifier);
    for _ in 0..4 {
        harness.world().run_system(verifier).unwrap();
        harness
            .world()
            .resource_mut::<Time>()
            .advance_by(LATE_RESIZE_GRACE);
    }

    assert_eq!(
        harness
            .world()
            .get::<crate::ecs::WidthLimits>(e1)
            .and_then(|limits| limits.min),
        Some(650)
    );
    assert_eq!(
        harness
            .world()
            .get::<crate::ecs::Bounds>(e0)
            .map(|bounds| bounds.0.x),
        Some(500)
    );
    assert_eq!(
        harness
            .world()
            .get::<crate::ecs::ResizeMarker>(e0)
            .map(|marker| marker.0.x),
        Some(700)
    );
}

fn run_queued_height_reconcile_case(
    b_width: i32,
    expected_target_x: i32,
    expected_limits: (Option<i32>, Option<i32>),
) {
    let mut harness = TestHarness::new().with_windows(4);
    harness.settle();
    for id in [1, 2] {
        harness.mock_state.focus_window(id);
        harness.settle();
        harness.world().write_message(crate::tests::window_command(
            crate::commands::Operation::Stack(crate::commands::Side::West),
        ));
        for _ in 0..40 {
            harness.advance(Duration::from_millis(200));
            harness.settle();
        }
    }
    harness.mock_state.focus_window(0);
    harness.settle();
    harness.world().write_message(crate::tests::window_command(
        crate::commands::Operation::SetWidth(600.0 / 1024.0),
    ));
    for _ in 0..40 {
        harness.advance(Duration::from_millis(200));
        harness.settle();
    }
    harness.mock_state.focus_window(3);
    harness.settle();

    let e0 = find_window_entity(0, harness.world());
    let e1 = find_window_entity(1, harness.world());
    let e2 = find_window_entity(2, harness.world());
    let h1 = harness
        .world()
        .get::<crate::ecs::Bounds>(e1)
        .expect("e1")
        .0
        .y;
    let h2 = harness
        .world()
        .get::<crate::ecs::Bounds>(e2)
        .expect("e2")
        .0
        .y;

    let verifier = harness
        .world()
        .register_system(super::window_resize_verifier);
    harness.world().run_system(verifier).unwrap();

    harness.mock_state.update_window(0, |window| {
        window.minimum_size = Some(Size::new(750, 0));
        window.frame.max.x = window.frame.min.x + 750;
    });
    harness.mock_state.update_window(1, |window| {
        window.traits.fixed_size = true;
        window.frame.max.y = window.frame.min.y + h1 + 40;
    });
    harness.mock_state.update_window(2, |window| {
        window.frame.max.x = window.frame.min.x + b_width;
    });
    harness.world().entity_mut(e0).insert((
        crate::ecs::VerifyWindowSize::default(),
        crate::ecs::StepPartners(vec![]),
    ));
    harness.world().entity_mut(e1).insert((
        crate::ecs::VerifyWindowSize::default(),
        crate::ecs::StepPartners(vec![(e2, 40)]),
    ));
    harness.world().entity_mut(e2).insert((
        crate::ecs::VerifyWindowSize::default(),
        crate::ecs::StepPartners(vec![]),
    ));

    let order: Vec<Entity> = harness
        .world()
        .query_filtered::<Entity, (With<crate::ecs::VerifyWindowSize>, SizeCheckReady)>()
        .iter(harness.world())
        .collect();
    assert_eq!(order, vec![e0, e1, e2]);

    harness.world().run_system(verifier).unwrap();
    harness
        .world()
        .resource_mut::<Time>()
        .advance_by(LATE_RESIZE_GRACE);
    harness.world().run_system(verifier).unwrap();

    assert_eq!(
        harness
            .world()
            .get::<crate::ecs::WidthLimits>(e2)
            .map(|limits| (limits.min, limits.max)),
        Some(expected_limits)
    );
    assert_eq!(
        harness
            .world()
            .get::<crate::ecs::ResizeMarker>(e2)
            .map(|marker| marker.0),
        Some(Size::new(expected_target_x, h2 - 40))
    );
    assert!(
        harness
            .world()
            .get::<crate::ecs::VerifyWindowSize>(e2)
            .is_some()
    );
}

#[test]
fn test_size_verification_preserves_queued_height_correction_on_width_refusal() {
    run_queued_height_reconcile_case(640, 750, (Some(640), None));
    run_queued_height_reconcile_case(500, 500, (None, Some(500)));
    run_queued_height_reconcile_case(800, 800, (Some(800), None));
}

/// Which files a reload reads after `kinds` arrive for a config file that is,
/// or is not, there.
fn reloaded(name: &str, there: bool, kinds: &[notify::EventKind]) -> usize {
    let path = std::env::temp_dir().join(format!("paneru-{name}-{}.toml", std::process::id()));
    if there {
        std::fs::write(&path, "").expect("writing the config");
    }
    let events = kinds
        .iter()
        .map(|&kind| notify::Event::new(kind).add_path(path.clone()))
        .collect::<Vec<_>>();
    let changed = changed_config_files(events.iter());
    if there {
        std::fs::remove_file(&path).expect("removing the config");
    }
    assert!(changed.iter().all(|changed| *changed == path));
    changed.len()
}

/// The events are the ones macOS sent for each kind of save (miri#765).
#[test]
fn a_config_file_reloads_once_however_a_program_saves_it() {
    use notify::EventKind::{Create, Modify, Remove};
    use notify::event::{CreateKind, DataChange, MetadataKind, ModifyKind, RemoveKind, RenameMode};
    let created = Create(CreateKind::File);
    let content = Modify(ModifyKind::Data(DataChange::Content));
    let metadata = |kind| Modify(ModifyKind::Metadata(kind));
    let removed = Remove(RemoveKind::File);
    let renamed = Modify(ModifyKind::Name(RenameMode::Any));

    let extended = metadata(MetadataKind::Extended);
    for (name, kinds) in [
        ("in-place", vec![created, extended, content]),
        ("rename", vec![renamed, renamed]),
        ("git-checkout", vec![removed, content, created, content]),
        ("hard-link", vec![removed, created]),
        ("symlink-target", vec![metadata(MetadataKind::WriteTime)]),
        ("symlink-target-back", vec![Create(CreateKind::Any)]),
        (
            "poll-watcher-v9",
            vec![Modify(ModifyKind::Data(DataChange::Any))],
        ),
    ] {
        assert_eq!(reloaded(name, true, &kinds), 1, "{name}");
    }
}

#[test]
fn a_config_file_that_is_gone_or_unchanged_does_not_reload() {
    use notify::EventKind::{Modify, Remove};
    use notify::event::{MetadataKind, ModifyKind, RemoveKind, RenameMode};
    let renamed = Modify(ModifyKind::Name(RenameMode::Any));
    let removed = Remove(RemoveKind::File);
    let attributes = Modify(ModifyKind::Metadata(MetadataKind::Extended));

    assert_eq!(reloaded("gone", false, &[renamed, removed]), 0);
    assert_eq!(reloaded("attributes", true, &[attributes]), 0);
}
