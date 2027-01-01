//! Unplugging and replugging a display, as macOS 27 does it with separate
//! Spaces per display and the external display as the main display.
//!
//! On unplug macOS moves the external display's Spaces to the built-in
//! display. On replug it hands the external display every Space that existed
//! before, the built-in display's Space included, and gives the built-in
//! display a new empty Space. Each window must still end up on the display it
//! was on before the unplug, in its old column and stack.

use std::time::Duration;

use bevy::prelude::*;

use crate::assert_focused;
use crate::commands::Side;
use crate::config::Config;
use crate::ecs::layout::LayoutStrip;
use crate::ecs::{SelectedVirtualMarker, Unmanaged};
use crate::events::Event;
use crate::manager::{Display, Size, Window};
use crate::platform::{WinID, WorkspaceId};

use super::*;

pub(super) const EXT: u32 = 3;
pub(super) const BUILTIN: u32 = TEST_DISPLAY_ID;
pub(super) const EXT_SPACE: WorkspaceId = 515;
pub(super) const BUILTIN_SPACE: WorkspaceId = 1214;
pub(super) const BUILTIN_EMPTY_SPACE: WorkspaceId = 1249;
pub(super) const NEW_BUILTIN_SPACE: WorkspaceId = 1382;
pub(super) const SETTLE: Duration = Duration::from_secs(5);
const WIDTH: i32 = 600;
const HEIGHT: i32 = 900;

pub(super) fn ext_bounds() -> IRect {
    IRect::new(0, 0, 2560, 1440)
}

pub(super) fn builtin_bounds() -> IRect {
    IRect::new(302, 1440, 2350, 2772)
}

/// The built-in display alone, which macOS makes the main display at the origin.
pub(super) fn builtin_alone_bounds() -> IRect {
    IRect::new(0, 0, 2048, 1332)
}

pub(super) fn spawn_row(harness: &TestHarness, space: WorkspaceId, ids: &[WinID], bounds: IRect) {
    for (i, &id) in (0..).zip(ids) {
        let x = bounds.min.x + i * WIDTH;
        let y = bounds.min.y + TEST_MENUBAR_HEIGHT;
        harness.mock_state.spawn_window(
            TEST_PROCESS_ID,
            space,
            id,
            IRect::new(x, y, x + WIDTH, y + HEIGHT),
        );
    }
}

fn stack_onto_left(harness: &mut TestHarness, id: WinID) {
    let entity = find_window_entity(id, harness.world());
    let world = harness.world();
    let mut strips = world.query::<&mut LayoutStrip>();
    let mut strip = strips
        .iter_mut(world)
        .find(|strip| strip.contains(entity))
        .expect("a strip holding the window");
    strip
        .stack(entity, Side::West)
        .expect("stacking the window");
}

/// Moves windows by the offset between two display origins, as macOS does when
/// it moves their Space to another display.
pub(super) fn carry(harness: &TestHarness, ids: &[WinID], from: IRect, to: IRect) {
    let shift = to.min - from.min;
    for &id in ids {
        harness.mock_state.update_window(id, |window| {
            window.frame.min += shift;
            window.frame.max += shift;
        });
    }
}

/// The columns of `space`'s shown strip as window IDs, and the display that
/// strip is on.
fn layout_on(world: &mut World, space: WorkspaceId) -> (u32, Vec<Vec<WinID>>) {
    let ids = world
        .query::<(Entity, &Window)>()
        .iter(world)
        .map(|(entity, window)| (entity, window.id()))
        .collect::<std::collections::HashMap<_, _>>();
    let displays = world
        .query::<(Entity, &Display)>()
        .iter(world)
        .map(|(entity, display)| (entity, display.id()))
        .collect::<std::collections::HashMap<_, _>>();
    let (strip, parent) = world
        .query_filtered::<(&LayoutStrip, &ChildOf), With<SelectedVirtualMarker>>()
        .iter(world)
        .find(|(strip, _)| strip.id() == space)
        .unwrap_or_else(|| panic!("no shown strip for Space {space}"));
    let columns = strip
        .columns()
        .map(|column| column.window_iter().map(|entity| ids[&entity]).collect())
        .collect();
    (displays[&parent.parent()], columns)
}

/// The built-in display shows `[10] [11 12]` in its current Space, beside an
/// empty Space. The external main display shows `[50] [51 52] [53]`.
pub(super) fn two_displays() -> TestHarness {
    two_displays_with(Config::default())
}

pub(super) fn two_displays_with(config: Config) -> TestHarness {
    let mut harness = TestHarness::new().with_config(config);
    harness.mock_state.add_display(
        BUILTIN,
        builtin_bounds(),
        vec![BUILTIN_SPACE, BUILTIN_EMPTY_SPACE],
    );
    harness
        .mock_state
        .add_display(EXT, ext_bounds(), vec![EXT_SPACE]);
    identify_displays(&harness);
    harness.mock_state.activate_display(EXT);
    harness.mock_state.set_spaces_follow_frames(true);
    spawn_row(&harness, BUILTIN_SPACE, &[10, 11, 12], builtin_bounds());
    spawn_row(&harness, EXT_SPACE, &[50, 51, 52, 53], ext_bounds());
    harness.advance(Duration::from_secs(2));
    stack_onto_left(&mut harness, 12);
    stack_onto_left(&mut harness, 52);
    harness.advance(Duration::from_secs(2));

    assert_eq!(
        layout_on(harness.world(), BUILTIN_SPACE),
        (BUILTIN, vec![vec![10], vec![11, 12]])
    );
    assert_eq!(
        layout_on(harness.world(), EXT_SPACE),
        (EXT, vec![vec![50], vec![51, 52], vec![53]])
    );
    harness
}

/// What macOS does with the built-in display's Space when the external main
/// display goes away.
#[derive(Clone, Copy)]
enum BuiltinSpace {
    /// It keeps the Space beside the external display's, as seen on 28 October
    /// with a software unplug.
    Survives,
    /// It destroys the Space and moves its windows into the external display's
    /// Space, as seen on Sam's Mac with a cable unplug.
    Destroyed,
}

/// macOS starts reconfiguring, then moves the external display's Space to the
/// built-in display and makes it current there, and destroys the built-in
/// display's empty Space.
fn unplug_external(harness: &mut TestHarness, builtin_space: BuiltinSpace) {
    harness
        .world()
        .write_message(Event::DisplayConfigured { display_id: EXT });
    harness.advance(Duration::from_millis(20));
    harness.mock_state.remove_display(EXT);
    carry(
        harness,
        &[50, 51, 52, 53],
        ext_bounds(),
        builtin_alone_bounds(),
    );
    carry(
        harness,
        &[10, 11, 12],
        builtin_bounds(),
        builtin_alone_bounds(),
    );
    let spaces = match builtin_space {
        BuiltinSpace::Survives => vec![EXT_SPACE, BUILTIN_SPACE],
        BuiltinSpace::Destroyed => {
            for id in [10, 11, 12] {
                harness
                    .mock_state
                    .update_window(id, |window| window.workspace_id = EXT_SPACE);
            }
            harness.world().write_message(Event::SpaceDestroyed {
                space_id: BUILTIN_SPACE,
            });
            vec![EXT_SPACE]
        }
    };
    harness
        .mock_state
        .add_display(BUILTIN, builtin_alone_bounds(), spaces);
    harness.world().write_message(Event::SpaceDestroyed {
        space_id: BUILTIN_EMPTY_SPACE,
    });
    harness
        .world()
        .write_message(Event::DisplayRemoved { display_id: EXT });
    harness.advance(SETTLE);
}

/// macOS starts reconfiguring, then hands the external display every Space
/// that survived, with its windows, and gives the built-in display a new empty
/// Space.
fn replug_external(harness: &mut TestHarness, builtin_space: BuiltinSpace, carried: &[WinID]) {
    harness
        .world()
        .write_message(Event::DisplayConfigured { display_id: EXT });
    harness.advance(Duration::from_millis(20));
    let spaces = match builtin_space {
        BuiltinSpace::Survives => vec![EXT_SPACE, BUILTIN_SPACE],
        BuiltinSpace::Destroyed => vec![EXT_SPACE],
    };
    harness.mock_state.add_display(EXT, ext_bounds(), spaces);
    harness
        .mock_state
        .add_display(BUILTIN, builtin_bounds(), vec![NEW_BUILTIN_SPACE]);
    carry(harness, carried, builtin_alone_bounds(), ext_bounds());
    harness.world().write_message(Event::SpaceCreated {
        space_id: NEW_BUILTIN_SPACE,
    });
    harness
        .world()
        .write_message(Event::DisplayAdded { display_id: EXT });
    harness.advance(Duration::from_millis(100));
    harness.mock_state.os_activate_display(EXT);
    harness.advance(SETTLE);
}

fn assert_back_home(harness: &mut TestHarness, builtin: &[Vec<WinID>], ext: &[Vec<WinID>]) {
    assert_eq!(
        layout_on(harness.world(), NEW_BUILTIN_SPACE),
        (BUILTIN, builtin.to_vec())
    );
    assert_eq!(layout_on(harness.world(), EXT_SPACE), (EXT, ext.to_vec()));
    for id in builtin.iter().flatten() {
        assert_eq!(
            harness.mock_state.space_of(*id),
            NEW_BUILTIN_SPACE,
            "window {id}"
        );
    }
    for id in ext.iter().flatten() {
        assert_eq!(harness.mock_state.space_of(*id), EXT_SPACE, "window {id}");
    }
}

#[test]
fn replugging_the_external_display_returns_each_window_to_its_display() {
    let mut harness = two_displays();

    unplug_external(&mut harness, BuiltinSpace::Survives);
    replug_external(
        &mut harness,
        BuiltinSpace::Survives,
        &[10, 11, 12, 50, 51, 52, 53],
    );

    assert_back_home(
        &mut harness,
        &[vec![10], vec![11, 12]],
        &[vec![50], vec![51, 52], vec![53]],
    );
}

#[test]
fn windows_of_a_destroyed_builtin_space_return_with_their_stack() {
    let mut harness = two_displays();

    unplug_external(&mut harness, BuiltinSpace::Destroyed);
    replug_external(
        &mut harness,
        BuiltinSpace::Destroyed,
        &[10, 11, 12, 50, 51, 52, 53],
    );

    assert_back_home(
        &mut harness,
        &[vec![10], vec![11, 12]],
        &[vec![50], vec![51, 52], vec![53]],
    );
}

#[test]
fn a_window_opened_while_unplugged_stays_on_the_builtin_display() {
    let mut harness = two_displays();
    unplug_external(&mut harness, BuiltinSpace::Survives);

    let origin = builtin_alone_bounds().min + IVec2::new(100, TEST_MENUBAR_HEIGHT);
    let window = harness.mock_state.spawn_window(
        TEST_PROCESS_ID,
        EXT_SPACE,
        60,
        IRect::from_corners(origin, origin + IVec2::new(WIDTH, HEIGHT)),
    );
    harness
        .world()
        .trigger(crate::ecs::SpawnWindowTrigger(vec![window]));
    harness.mock_state.os_close_window(53);
    harness.advance(SETTLE);
    replug_external(
        &mut harness,
        BuiltinSpace::Survives,
        &[10, 11, 12, 50, 51, 52, 60],
    );

    assert_back_home(
        &mut harness,
        &[vec![10], vec![11, 12], vec![60]],
        &[vec![50], vec![51, 52]],
    );
}

fn swap_columns(harness: &mut TestHarness, space: WorkspaceId, left: usize, right: usize) {
    let world = harness.world();
    let mut strips = world.query_filtered::<&mut LayoutStrip, With<SelectedVirtualMarker>>();
    strips
        .iter_mut(world)
        .find(|strip| strip.id() == space)
        .expect("the shown strip of the Space")
        .swap(left, right);
}

fn widths(harness: &TestHarness, ids: &[WinID]) -> Vec<i32> {
    ids.iter()
        .map(|id| harness.mock_state.ax_frame(*id).width())
        .collect()
}

/// A strip as its Space, virtual row, display, and columns of window IDs.
type StripLayout = (WorkspaceId, u32, Option<u32>, Vec<Vec<WinID>>);

fn every_strip(world: &mut World) -> Vec<StripLayout> {
    let ids = world
        .query::<(Entity, &Window)>()
        .iter(world)
        .map(|(entity, window)| (entity, window.id()))
        .collect::<std::collections::HashMap<_, _>>();
    let displays = world
        .query::<(Entity, &Display)>()
        .iter(world)
        .map(|(entity, display)| (entity, display.id()))
        .collect::<std::collections::HashMap<_, _>>();
    let mut strips = world
        .query::<(&LayoutStrip, Option<&ChildOf>)>()
        .iter(world)
        .map(|(strip, parent)| {
            let columns = strip
                .columns()
                .map(|column| column.window_iter().map(|entity| ids[&entity]).collect())
                .collect();
            let display = parent.and_then(|parent| displays.get(&parent.parent()).copied());
            (strip.id(), strip.virtual_index, display, columns)
        })
        .collect::<Vec<_>>();
    strips.sort();
    strips
}

#[test]
fn three_unplug_and_replug_cycles_leave_the_same_layout_and_widths() {
    const ALL: [WinID; 7] = [10, 11, 12, 50, 51, 52, 53];
    let mut harness = two_displays();
    let before = widths(&harness, &ALL);
    let mut builtin_space = BUILTIN_SPACE;
    // The Spaces macOS keeps handing the external display after each replug.
    let mut ext_spaces = vec![EXT_SPACE];

    for new_space in [
        NEW_BUILTIN_SPACE,
        NEW_BUILTIN_SPACE + 1,
        NEW_BUILTIN_SPACE + 2,
    ] {
        ext_spaces.push(builtin_space);
        harness
            .world()
            .write_message(Event::DisplayConfigured { display_id: EXT });
        harness.advance(Duration::from_millis(20));
        harness.mock_state.remove_display(EXT);
        carry(&harness, &ALL[3..], ext_bounds(), builtin_alone_bounds());
        carry(
            &harness,
            &ALL[..3],
            builtin_bounds(),
            builtin_alone_bounds(),
        );
        harness
            .mock_state
            .add_display(BUILTIN, builtin_alone_bounds(), ext_spaces.clone());
        harness.world().write_message(Event::SpaceDestroyed {
            space_id: BUILTIN_EMPTY_SPACE,
        });
        harness
            .world()
            .write_message(Event::DisplayRemoved { display_id: EXT });
        harness.advance(SETTLE);

        harness
            .world()
            .write_message(Event::DisplayConfigured { display_id: EXT });
        harness.advance(Duration::from_millis(20));
        harness
            .mock_state
            .add_display(EXT, ext_bounds(), ext_spaces.clone());
        harness
            .mock_state
            .add_display(BUILTIN, builtin_bounds(), vec![new_space]);
        carry(&harness, &ALL, builtin_alone_bounds(), ext_bounds());
        harness.world().write_message(Event::SpaceCreated {
            space_id: new_space,
        });
        harness
            .world()
            .write_message(Event::DisplayAdded { display_id: EXT });
        harness.advance(Duration::from_millis(100));
        harness.mock_state.os_activate_display(EXT);
        harness.advance(SETTLE);
        builtin_space = new_space;

        assert_eq!(
            layout_on(harness.world(), builtin_space),
            (BUILTIN, vec![vec![10], vec![11, 12]]),
            "cycle into Space {new_space}"
        );
        assert_eq!(
            layout_on(harness.world(), EXT_SPACE),
            (EXT, vec![vec![50], vec![51, 52], vec![53]]),
            "cycle into Space {new_space}"
        );
        for id in &ALL[..3] {
            assert_eq!(
                harness.mock_state.space_of(*id),
                builtin_space,
                "window {id}"
            );
        }
        for (id, (now, was)) in ALL.iter().zip(widths(&harness, &ALL).iter().zip(&before)) {
            assert!(
                (now - was).abs() <= 2,
                "window {id} is {now} wide, was {was}, after the cycle into Space {new_space}"
            );
        }
    }
}

#[test]
fn a_reorder_while_unplugged_is_dropped_for_windows_that_return() {
    let mut harness = two_displays();
    unplug_external(&mut harness, BuiltinSpace::Survives);
    swap_columns(&mut harness, EXT_SPACE, 0, 2);
    harness.advance(Duration::from_secs(1));
    assert_eq!(
        layout_on(harness.world(), EXT_SPACE),
        (BUILTIN, vec![vec![53], vec![51, 52], vec![50]])
    );

    replug_external(
        &mut harness,
        BuiltinSpace::Survives,
        &[10, 11, 12, 50, 51, 52, 53],
    );

    assert_back_home(
        &mut harness,
        &[vec![10], vec![11, 12]],
        &[vec![50], vec![51, 52], vec![53]],
    );
}

/// This event order is modeled on the unplug, not observed: macOS moves the
/// closed built-in display's Space to the external display, and on opening
/// gives the built-in display a new empty Space.
#[test]
fn closing_and_opening_the_lid_returns_the_builtin_windows_and_keeps_the_external_reorder() {
    let mut harness = two_displays();
    harness.world().write_message(Event::DisplayConfigured {
        display_id: BUILTIN,
    });
    harness.advance(Duration::from_millis(20));
    harness.mock_state.remove_display(BUILTIN);
    harness
        .mock_state
        .add_display(EXT, ext_bounds(), vec![EXT_SPACE, BUILTIN_SPACE]);
    carry(&harness, &[10, 11, 12], builtin_bounds(), ext_bounds());
    harness.world().write_message(Event::SpaceDestroyed {
        space_id: BUILTIN_EMPTY_SPACE,
    });
    harness.world().write_message(Event::DisplayRemoved {
        display_id: BUILTIN,
    });
    harness.advance(SETTLE);

    swap_columns(&mut harness, EXT_SPACE, 0, 2);
    harness.advance(Duration::from_secs(1));

    harness.world().write_message(Event::DisplayConfigured {
        display_id: BUILTIN,
    });
    harness.advance(Duration::from_millis(20));
    harness
        .mock_state
        .add_display(BUILTIN, builtin_bounds(), vec![NEW_BUILTIN_SPACE]);
    harness.world().write_message(Event::SpaceCreated {
        space_id: NEW_BUILTIN_SPACE,
    });
    harness.world().write_message(Event::DisplayAdded {
        display_id: BUILTIN,
    });
    harness.advance(SETTLE);

    assert_back_home(
        &mut harness,
        &[vec![10], vec![11, 12]],
        &[vec![53], vec![51, 52], vec![50]],
    );
}

/// As seen on 28 October with the built-in display turned off in software:
/// macOS destroys the built-in display's Space and moves its windows into the
/// external display's Space, where a native read admits them one by one.
#[test]
fn closing_the_lid_returns_the_windows_of_its_destroyed_space_with_their_stack() {
    let mut harness = two_displays();
    harness.world().write_message(Event::DisplayConfigured {
        display_id: BUILTIN,
    });
    harness.advance(Duration::from_millis(20));
    harness.mock_state.remove_display(BUILTIN);
    harness
        .mock_state
        .add_display(EXT, ext_bounds(), vec![EXT_SPACE]);
    carry(&harness, &[10, 11, 12], builtin_bounds(), ext_bounds());
    for id in [10, 11, 12] {
        harness
            .mock_state
            .update_window(id, |window| window.workspace_id = EXT_SPACE);
    }
    for space_id in [BUILTIN_SPACE, BUILTIN_EMPTY_SPACE] {
        harness
            .world()
            .write_message(Event::SpaceDestroyed { space_id });
    }
    harness.world().write_message(Event::DisplayRemoved {
        display_id: BUILTIN,
    });
    harness.advance(SETTLE);

    harness.world().write_message(Event::DisplayConfigured {
        display_id: BUILTIN,
    });
    harness.advance(Duration::from_millis(20));
    harness
        .mock_state
        .add_display(BUILTIN, builtin_bounds(), vec![NEW_BUILTIN_SPACE]);
    harness.world().write_message(Event::SpaceCreated {
        space_id: NEW_BUILTIN_SPACE,
    });
    harness.world().write_message(Event::DisplayAdded {
        display_id: BUILTIN,
    });
    harness.advance(SETTLE);

    assert_back_home(
        &mut harness,
        &[vec![10], vec![11, 12]],
        &[vec![50], vec![51, 52], vec![53]],
    );
}

/// The lid closes: macOS removes the built-in display, destroys its Spaces,
/// and lists their windows in the external display's Space over one read per
/// slice of `reads`. The first slice moves before the Spaces are destroyed
/// when `destroy_after_first_read` is set.
fn close_lid_listing(
    harness: &mut TestHarness,
    reads: &[&[WinID]],
    destroy_after_first_read: bool,
) {
    harness.world().write_message(Event::DisplayConfigured {
        display_id: BUILTIN,
    });
    harness.advance(Duration::from_millis(20));
    harness.mock_state.remove_display(BUILTIN);
    harness
        .mock_state
        .add_display(EXT, ext_bounds(), vec![EXT_SPACE]);
    carry(harness, &[10, 11, 12], builtin_bounds(), ext_bounds());
    let destroy = |harness: &mut TestHarness| {
        for space_id in [BUILTIN_SPACE, BUILTIN_EMPTY_SPACE] {
            harness
                .world()
                .write_message(Event::SpaceDestroyed { space_id });
        }
        harness.world().write_message(Event::DisplayRemoved {
            display_id: BUILTIN,
        });
    };
    if !destroy_after_first_read {
        destroy(harness);
    }
    for (index, read) in reads.iter().enumerate() {
        for &id in *read {
            harness
                .mock_state
                .update_window(id, |window| window.workspace_id = EXT_SPACE);
        }
        if index == 0 && destroy_after_first_read {
            harness.advance(Duration::from_millis(600));
            destroy(harness);
        }
        harness.advance(Duration::from_millis(600));
    }
    harness.advance(SETTLE);
}

fn assert_lid_closed_layout(harness: &mut TestHarness) {
    assert_eq!(
        layout_on(harness.world(), EXT_SPACE),
        (
            EXT,
            vec![vec![50], vec![51, 52], vec![53], vec![10], vec![11, 12]]
        )
    );
}

#[test]
fn closing_the_lid_keeps_its_stack_on_the_external_display() {
    let mut harness = two_displays();
    close_lid_listing(&mut harness, &[&[10, 11, 12]], false);
    assert_lid_closed_layout(&mut harness);
}

#[test]
fn a_stack_macos_lists_top_window_first_stays_one_stack() {
    let mut harness = two_displays();
    close_lid_listing(&mut harness, &[&[10, 11], &[12]], false);
    assert_lid_closed_layout(&mut harness);
}

#[test]
fn a_stack_macos_lists_bottom_window_first_stays_one_stack() {
    let mut harness = two_displays();
    close_lid_listing(&mut harness, &[&[10, 12], &[11]], false);
    assert_lid_closed_layout(&mut harness);
}

#[test]
fn a_stack_split_by_a_read_before_its_space_is_destroyed_stays_one_stack() {
    let mut harness = two_displays();
    close_lid_listing(&mut harness, &[&[10, 11], &[12]], true);
    assert_lid_closed_layout(&mut harness);
}

#[test]
fn a_three_window_stack_split_before_its_space_is_destroyed_stays_one_stack() {
    let mut harness = two_displays();
    let entity = find_window_entity(10, harness.world());
    let world = harness.world();
    let mut strips = world.query::<&mut LayoutStrip>();
    strips
        .iter_mut(world)
        .find(|strip| strip.contains(entity))
        .expect("a strip holding the window")
        .stack(entity, Side::East)
        .expect("stacking the window");
    harness.advance(Duration::from_secs(2));
    let (_, columns) = layout_on(harness.world(), BUILTIN_SPACE);
    let [stack] = &columns[..] else {
        panic!("one stack on the built-in display, got {columns:?}");
    };
    let stack = stack.clone();

    close_lid_listing(&mut harness, &[&stack[..1], &stack[1..]], true);

    assert_eq!(
        layout_on(harness.world(), EXT_SPACE),
        (EXT, vec![vec![50], vec![51, 52], vec![53], stack])
    );
}

#[test]
fn a_burst_that_moves_no_space_changes_no_strip() {
    let mut harness = two_displays();
    let before = every_strip(harness.world());

    harness
        .world()
        .write_message(Event::DisplayConfigured { display_id: EXT });
    harness.advance(SETTLE);

    assert_eq!(every_strip(harness.world()), before);
}

/// The built-in display below the external display, each display with more
/// columns than it shows, so columns park past both side edges of each.
fn two_displays_with_parked_columns() -> TestHarness {
    let mut harness = TestHarness::new();
    harness.mock_state.add_display(
        BUILTIN,
        builtin_bounds(),
        vec![BUILTIN_SPACE, BUILTIN_EMPTY_SPACE],
    );
    harness
        .mock_state
        .add_display(EXT, ext_bounds(), vec![EXT_SPACE]);
    harness.mock_state.activate_display(EXT);
    harness.mock_state.set_spaces_follow_frames(true);
    spawn_row(
        &harness,
        BUILTIN_SPACE,
        &[10, 11, 12, 13, 14, 15],
        builtin_bounds(),
    );
    spawn_row(&harness, EXT_SPACE, &[50, 51, 52, 53, 54, 55], ext_bounds());
    harness.advance(Duration::from_secs(2));
    harness.mock_state.focus_window(12);
    harness.mock_state.focus_window(53);
    harness.advance(Duration::from_secs(2));
    harness
}

/// Moves the built-in display to `to`, carrying its windows, and files every
/// window in the current Space of the display that now holds its center, as
/// macOS does. Returns the windows macOS filed in another display's Space.
fn move_builtin(harness: &mut TestHarness, from: IRect, to: IRect) -> Vec<WinID> {
    let builtin = [10, 11, 12, 13, 14, 15];
    let ext = [50, 51, 52, 53, 54, 55];
    harness.world().write_message(Event::DisplayMoved {
        display_id: BUILTIN,
    });
    harness.advance(Duration::from_millis(20));
    harness.mock_state.set_display_bounds(BUILTIN, to);
    carry(harness, &builtin, from, to);
    let mut refiled = Vec::new();
    for id in builtin.into_iter().chain(ext) {
        let center = harness.mock_state.ax_frame(id).center();
        let space = if ext_bounds().contains(center) {
            EXT_SPACE
        } else if to.contains(center) {
            BUILTIN_SPACE
        } else {
            continue;
        };
        if harness.mock_state.space_of(id) != space {
            harness
                .mock_state
                .update_window(id, |window| window.workspace_id = space);
            refiled.push(id);
        }
    }
    harness.world().write_message(Event::DisplayMoved {
        display_id: BUILTIN,
    });
    harness.advance(SETTLE);
    refiled
}

#[test]
fn moving_a_display_beside_another_keeps_every_window_in_its_strip() {
    for beside in [
        IRect::new(-2048, 0, 0, 1332),
        IRect::new(2560, 0, 4608, 1332),
    ] {
        let mut harness = two_displays_with_parked_columns();
        let before = every_strip(harness.world());

        let refiled = move_builtin(&mut harness, builtin_bounds(), beside);
        assert!(
            !refiled.is_empty(),
            "macOS files a parked window in the other display's Space at {beside:?}"
        );
        assert_eq!(
            every_strip(harness.world()),
            before,
            "beside at {beside:?}, after macOS refiled {refiled:?}"
        );

        move_builtin(&mut harness, beside, builtin_bounds());
        assert_eq!(
            every_strip(harness.world()),
            before,
            "back below from {beside:?}"
        );
    }
}

/// After the built-in display moves beside the external display, one of its
/// shown windows moves itself back toward where it was, as System Settings
/// does after you click Done in Arrange. Its frame then overlaps the external
/// display by 44 pt with its center on no display, and macOS files it in the
/// external display's Space. With `notify`, the window's app reports the
/// move. Without it, the report is lost, as when it lands during an animation.
fn strand_beside(harness: &mut TestHarness, id: WinID, notify: bool) {
    harness.mock_state.update_window(id, |window| {
        let shift = IVec2::new(44 - window.frame.max.x, 0);
        window.frame.min += shift;
        window.frame.max += shift;
        window.workspace_id = EXT_SPACE;
    });
    if notify {
        harness
            .world()
            .write_message(Event::WindowMoved { window_id: id });
    }
    harness.advance(Duration::from_millis(500));
}

#[test]
fn a_window_its_app_strands_off_every_display_returns_to_its_strip() {
    let beside = IRect::new(2560, 0, 4608, 1332);
    for notify in [true, false] {
        let mut harness = two_displays_with_parked_columns();
        let before = every_strip(harness.world());
        move_builtin(&mut harness, builtin_bounds(), beside);
        assert_eq!(every_strip(harness.world()), before, "notify {notify}");

        strand_beside(&mut harness, 12, notify);
        if notify {
            assert!(
                beside.contains(harness.mock_state.ax_frame(12).center()),
                "the reported move is undone at once, not at {:?}",
                harness.mock_state.ax_frame(12)
            );
        }
        harness.world().write_message(Event::SpaceChanged);
        harness.advance(SETTLE);
        assert_eq!(
            every_strip(harness.world()),
            before,
            "notify {notify}: the stranded window keeps its strip"
        );
        assert!(
            beside.contains(harness.mock_state.ax_frame(12).center()),
            "notify {notify}: the stranded window is back on the built-in display at {:?}",
            harness.mock_state.ax_frame(12)
        );

        move_builtin(&mut harness, beside, builtin_bounds());
        assert_eq!(
            every_strip(harness.world()),
            before,
            "notify {notify}: back below"
        );
    }
}

/// macOS carries the built-in display's shown windows with it and reports
/// their moves before the engine has read the new arrangement. Each carried
/// window is on the moved display, so none goes back to where it was.
#[test]
fn a_window_macos_carries_with_its_display_stays_where_macos_put_it() {
    let beside = IRect::new(2560, 0, 4608, 1332);
    let mut harness = two_displays_with_parked_columns();
    let before = every_strip(harness.world());
    let shown: Vec<WinID> = [10, 11, 12, 13, 14, 15]
        .into_iter()
        .filter(|&id| builtin_bounds().contains(harness.mock_state.ax_frame(id).center()))
        .collect();
    assert!(!shown.is_empty(), "the built-in display shows a window");
    harness.world().write_message(Event::DisplayMoved {
        display_id: BUILTIN,
    });
    harness.mock_state.set_display_bounds(BUILTIN, beside);
    carry(&harness, &shown, builtin_bounds(), beside);
    for &id in &shown {
        harness
            .world()
            .write_message(Event::WindowMoved { window_id: id });
    }
    harness.advance(Duration::from_millis(100));
    for &id in &shown {
        assert!(
            beside.contains(harness.mock_state.ax_frame(id).center()),
            "window {id} stays on the moved display, not at {:?}",
            harness.mock_state.ax_frame(id)
        );
    }
    harness.world().write_message(Event::DisplayMoved {
        display_id: BUILTIN,
    });
    harness.advance(SETTLE);
    assert_eq!(every_strip(harness.world()), before);
}

/// #489: a small sideways move of the built-in display. macOS carries its
/// shown windows before the engine reads the new arrangement, and each
/// carried window's center stays inside the display's old bounds, so the
/// carry looks like an app's move on the same display. The engine leaves
/// each window where macOS put it.
#[test]
fn a_window_macos_carries_within_its_displays_old_bounds_stays_where_macos_put_it() {
    let shifted = IRect::from_corners(
        builtin_bounds().min + IVec2::new(100, 0),
        builtin_bounds().max + IVec2::new(100, 0),
    );
    let mut harness = two_displays_with_parked_columns();
    let shown: Vec<WinID> = [10, 11, 12, 13, 14, 15]
        .into_iter()
        .filter(|&id| {
            let center = harness.mock_state.ax_frame(id).center();
            builtin_bounds().contains(center)
                && builtin_bounds().contains(center + IVec2::new(100, 0))
        })
        .collect();
    assert!(
        !shown.is_empty(),
        "a carried window stays inside the old bounds"
    );
    harness.world().write_message(Event::DisplayMoved {
        display_id: BUILTIN,
    });
    harness.mock_state.set_display_bounds(BUILTIN, shifted);
    carry(&harness, &shown, builtin_bounds(), shifted);
    let carried: Vec<IRect> = shown
        .iter()
        .map(|&id| harness.mock_state.ax_frame(id))
        .collect();
    for &id in &shown {
        harness
            .world()
            .write_message(Event::WindowMoved { window_id: id });
    }
    harness.advance(Duration::from_millis(100));
    for (&id, &frame) in shown.iter().zip(&carried) {
        assert_eq!(
            harness.mock_state.ax_frame(id),
            frame,
            "window {id} stays where macOS carried it"
        );
    }
}

/// #489: an app moves a tiled window in a Space its display does not show.
/// macOS files a window that the engine moves into the Space its display
/// shows, so the engine does not write the window's place back.
#[test]
fn a_window_its_app_moves_in_a_hidden_space_is_not_put_back() {
    let mut harness = TestHarness::new();
    harness.mock_state.add_display(
        BUILTIN,
        builtin_bounds(),
        vec![BUILTIN_SPACE, BUILTIN_EMPTY_SPACE],
    );
    harness
        .mock_state
        .add_display(EXT, ext_bounds(), vec![EXT_SPACE]);
    harness.mock_state.activate_display(EXT);
    spawn_row(&harness, BUILTIN_SPACE, &[10, 11], builtin_bounds());
    spawn_row(&harness, BUILTIN_EMPTY_SPACE, &[70, 71], builtin_bounds());
    spawn_row(&harness, EXT_SPACE, &[50, 51], ext_bounds());
    harness.advance(Duration::from_secs(2));
    let entity = find_window_entity(70, harness.world());
    let world = harness.world();
    assert!(
        world
            .query::<&LayoutStrip>()
            .iter(world)
            .any(|strip| strip.id() == BUILTIN_EMPTY_SPACE && strip.contains(entity)),
        "the hidden Space's strip holds the window"
    );
    assert_eq!(harness.mock_state.shown_space(BUILTIN), BUILTIN_SPACE);
    let moved = harness.mock_state.ax_frame(70).min + IVec2::new(150, 0);
    harness.mock_state.os_move_window(70, moved);
    harness.advance(Duration::from_millis(500));
    assert_eq!(harness.mock_state.ax_frame(70).min, moved);
}

/// macOS moves `ids` into `space` and onto the display at `to`, and the
/// engine sees each window's new frame.
fn refile(harness: &mut TestHarness, ids: &[WinID], space: WorkspaceId, to: IRect) {
    for (i, &id) in (0..).zip(ids) {
        let x = to.min.x + i * WIDTH;
        let y = to.min.y + TEST_MENUBAR_HEIGHT;
        harness.mock_state.update_window(id, |window| {
            window.workspace_id = space;
            window.frame = IRect::new(x, y, x + WIDTH, y + HEIGHT);
        });
        harness
            .world()
            .write_message(Event::WindowMoved { window_id: id });
    }
    harness.advance(Duration::from_millis(250));
}

/// As seen with a real lid on 5 November 2026: the engine sends the
/// built-in display's windows home when the lid opens, macOS files them back
/// in the external display's Space, then lists the stack's windows in the
/// built-in display's new Space one read at a time. This lists 10 and 11, and
/// leaves 12 in the external display's Space.
fn open_lid_returning_one_stack_window(harness: &mut TestHarness) {
    close_lid_listing(harness, &[&[10, 11, 12]], false);
    assert_lid_closed_layout(harness);
    harness.world().write_message(Event::DisplayConfigured {
        display_id: BUILTIN,
    });
    harness.advance(Duration::from_millis(20));
    harness
        .mock_state
        .add_display(BUILTIN, builtin_bounds(), vec![NEW_BUILTIN_SPACE]);
    harness.world().write_message(Event::SpaceCreated {
        space_id: NEW_BUILTIN_SPACE,
    });
    harness.world().write_message(Event::DisplayAdded {
        display_id: BUILTIN,
    });
    harness.advance(Duration::from_millis(400));
    assert_eq!(
        layout_on(harness.world(), NEW_BUILTIN_SPACE),
        (BUILTIN, vec![vec![10], vec![11, 12]]),
        "the engine sends the windows home"
    );

    refile(harness, &[10, 11, 12], EXT_SPACE, ext_bounds());
    refile(harness, &[10, 11], NEW_BUILTIN_SPACE, builtin_bounds());
}

#[test]
fn a_stack_macos_returns_one_window_at_a_time_when_the_lid_opens_stays_one_stack() {
    let mut harness = two_displays();
    open_lid_returning_one_stack_window(&mut harness);
    refile(&mut harness, &[12], NEW_BUILTIN_SPACE, builtin_bounds());

    assert_eq!(
        layout_on(harness.world(), NEW_BUILTIN_SPACE),
        (BUILTIN, vec![vec![10], vec![11, 12]]),
        "the stack is one column as soon as its windows are back"
    );
    harness.advance(SETTLE);
    assert_back_home(
        &mut harness,
        &[vec![10], vec![11, 12]],
        &[vec![50], vec![51, 52], vec![53]],
    );
}

#[test]
fn a_stack_the_display_change_puts_back_stays_unstacked_after_a_person_unstacks_it() {
    let mut harness = two_displays();
    open_lid_returning_one_stack_window(&mut harness);
    harness.advance(SETTLE);
    assert_back_home(
        &mut harness,
        &[vec![10], vec![11, 12]],
        &[vec![50], vec![51, 52], vec![53]],
    );

    let entity = find_window_entity(12, harness.world());
    let world = harness.world();
    let mut strips = world.query::<&mut LayoutStrip>();
    strips
        .iter_mut(world)
        .find(|strip| strip.contains(entity))
        .expect("a strip holding the window")
        .unstack(entity, Side::East)
        .expect("unstacking the window");
    harness.advance(Duration::from_secs(1));
    refile(&mut harness, &[53], NEW_BUILTIN_SPACE, builtin_bounds());
    harness.advance(Duration::from_secs(1));

    let (_, columns) = layout_on(harness.world(), NEW_BUILTIN_SPACE);
    assert!(
        columns.contains(&vec![11]) && columns.contains(&vec![12]),
        "11 and 12 stay apart, got {columns:?}"
    );
}

/// As seen on 10 November 2026 with the external display as the main display:
/// macOS destroys the built-in display's Space on unplug and keeps its windows
/// in a Space it does not show. On replug it shows the old main Space, which
/// holds the external display's windows, on the built-in display, and moves the
/// built-in display's windows into a new Space there that it does not show.
fn replug_into_a_hidden_space(harness: &mut TestHarness) {
    harness
        .world()
        .write_message(Event::DisplayConfigured { display_id: EXT });
    harness.advance(Duration::from_millis(20));
    harness.mock_state.remove_display(EXT);
    carry(
        harness,
        &[50, 51, 52, 53],
        ext_bounds(),
        builtin_alone_bounds(),
    );
    carry(
        harness,
        &[10, 11, 12],
        builtin_bounds(),
        builtin_alone_bounds(),
    );
    for id in [10, 11, 12] {
        harness
            .mock_state
            .update_window(id, |window| window.workspace_id = BUILTIN_EMPTY_SPACE);
    }
    harness.mock_state.add_display(
        BUILTIN,
        builtin_alone_bounds(),
        vec![EXT_SPACE, BUILTIN_EMPTY_SPACE],
    );
    harness.world().write_message(Event::SpaceDestroyed {
        space_id: BUILTIN_SPACE,
    });
    harness
        .world()
        .write_message(Event::DisplayRemoved { display_id: EXT });
    harness.advance(SETTLE);

    harness
        .world()
        .write_message(Event::DisplayConfigured { display_id: EXT });
    harness.advance(Duration::from_millis(20));
    for id in [10, 11, 12] {
        harness
            .mock_state
            .update_window(id, |window| window.workspace_id = NEW_BUILTIN_SPACE);
    }
    harness
        .mock_state
        .add_display(EXT, ext_bounds(), vec![BUILTIN_EMPTY_SPACE]);
    harness.mock_state.add_display(
        BUILTIN,
        builtin_bounds(),
        vec![EXT_SPACE, NEW_BUILTIN_SPACE],
    );
    carry(
        harness,
        &[10, 11, 12, 50, 51, 52, 53],
        builtin_alone_bounds(),
        builtin_bounds(),
    );
    harness.world().write_message(Event::SpaceCreated {
        space_id: NEW_BUILTIN_SPACE,
    });
    harness
        .world()
        .write_message(Event::DisplayAdded { display_id: EXT });
    harness.advance(Duration::from_millis(100));
    harness.mock_state.os_activate_display(EXT);
}

#[test]
fn a_display_left_showing_none_of_its_windows_shows_the_space_that_holds_them() {
    let mut harness = two_displays();
    harness.mock_state.set_spaces_follow_focus(true);
    harness.mock_state.focus_window(51);
    harness.advance(Duration::from_secs(1));

    replug_into_a_hidden_space(&mut harness);
    harness.advance(SETTLE);

    assert_eq!(
        harness.mock_state.shown_space(BUILTIN),
        NEW_BUILTIN_SPACE,
        "the built-in display shows the Space that holds its windows"
    );
    assert_eq!(
        layout_on(harness.world(), NEW_BUILTIN_SPACE),
        (BUILTIN, vec![vec![10], vec![11, 12]])
    );
    let ext_space = harness.mock_state.shown_space(EXT);
    assert_eq!(
        layout_on(harness.world(), ext_space),
        (EXT, vec![vec![50], vec![51, 52], vec![53]])
    );
    for id in [50, 51, 52, 53] {
        assert_eq!(harness.mock_state.space_of(id), ext_space, "window {id}");
    }
    assert_eq!(
        harness.mock_state.focused_window_id(TEST_PROCESS_ID),
        Some(51),
        "focus returns to the window that had it"
    );
}

#[test]
fn a_person_who_focuses_a_window_after_the_replug_keeps_the_spaces_macos_shows() {
    let mut harness = two_displays();
    harness.mock_state.set_spaces_follow_focus(true);
    harness.mock_state.focus_window(51);
    harness.advance(Duration::from_secs(1));

    replug_into_a_hidden_space(&mut harness);
    harness.advance(Duration::from_millis(1500));
    harness.mock_state.focus_window(53);
    harness.advance(SETTLE);

    assert_eq!(
        harness.mock_state.shown_space(BUILTIN),
        EXT_SPACE,
        "the engine does not switch Spaces after the person moved focus"
    );
    assert_eq!(
        harness.mock_state.focused_window_id(TEST_PROCESS_ID),
        Some(53)
    );
}

/// As seen on 10 November 2026: macOS reports the external display removed
/// before the engine first hears of the change. While it is unplugged the
/// built-in display shows its own Space. On replug macOS gives that Space,
/// now empty, to the external display as the Space it shows, keeps the
/// external display's windows in its old Space there, which it does not
/// show, and moves the built-in display's windows into a new Space.
fn replug_showing_an_empty_space_on_the_external(harness: &mut TestHarness) {
    harness.mock_state.remove_display(EXT);
    harness
        .world()
        .write_message(Event::DisplayConfigured { display_id: EXT });
    harness.advance(Duration::from_millis(20));
    carry(
        harness,
        &[50, 51, 52, 53],
        ext_bounds(),
        builtin_alone_bounds(),
    );
    carry(
        harness,
        &[10, 11, 12],
        builtin_bounds(),
        builtin_alone_bounds(),
    );
    harness.mock_state.add_display(
        BUILTIN,
        builtin_alone_bounds(),
        vec![BUILTIN_SPACE, EXT_SPACE],
    );
    harness.world().write_message(Event::SpaceDestroyed {
        space_id: BUILTIN_EMPTY_SPACE,
    });
    harness
        .world()
        .write_message(Event::DisplayRemoved { display_id: EXT });
    harness.advance(SETTLE);

    harness
        .world()
        .write_message(Event::DisplayConfigured { display_id: EXT });
    harness.advance(Duration::from_millis(20));
    for id in [10, 11, 12] {
        harness
            .mock_state
            .update_window(id, |window| window.workspace_id = NEW_BUILTIN_SPACE);
    }
    harness
        .mock_state
        .add_display(EXT, ext_bounds(), vec![BUILTIN_SPACE, EXT_SPACE]);
    harness
        .mock_state
        .add_display(BUILTIN, builtin_bounds(), vec![NEW_BUILTIN_SPACE]);
    carry(
        harness,
        &[50, 51, 52, 53],
        builtin_alone_bounds(),
        ext_bounds(),
    );
    carry(
        harness,
        &[10, 11, 12],
        builtin_alone_bounds(),
        builtin_bounds(),
    );
    harness.world().write_message(Event::SpaceCreated {
        space_id: NEW_BUILTIN_SPACE,
    });
    harness
        .world()
        .write_message(Event::DisplayAdded { display_id: EXT });
    harness.advance(Duration::from_millis(100));
    harness.mock_state.os_activate_display(EXT);
}

#[test]
fn an_external_display_that_returns_showing_none_of_its_windows_shows_the_space_that_holds_them() {
    let mut harness = two_displays();
    harness.mock_state.set_spaces_follow_focus(true);
    harness.mock_state.focus_window(11);
    harness.advance(Duration::from_secs(1));

    replug_showing_an_empty_space_on_the_external(&mut harness);
    harness.advance(SETTLE);

    assert_eq!(
        harness.mock_state.shown_space(EXT),
        EXT_SPACE,
        "the external display shows the Space that holds its windows"
    );
    assert_eq!(
        layout_on(harness.world(), EXT_SPACE),
        (EXT, vec![vec![50], vec![51, 52], vec![53]])
    );
    assert_eq!(
        layout_on(harness.world(), NEW_BUILTIN_SPACE),
        (BUILTIN, vec![vec![10], vec![11, 12]])
    );
    assert_eq!(
        harness.mock_state.focused_window_id(TEST_PROCESS_ID),
        Some(11),
        "focus returns to the window that had it"
    );
}

#[test]
fn a_floating_window_that_had_focus_gets_it_back_after_the_space_switch() {
    let mut harness = two_displays();
    harness.mock_state.set_spaces_follow_focus(true);
    let origin = ext_bounds().min + IVec2::new(100, TEST_MENUBAR_HEIGHT);
    let window = harness.mock_state.spawn_window(
        TEST_PROCESS_ID,
        EXT_SPACE,
        54,
        IRect::from_corners(origin, origin + IVec2::new(WIDTH, HEIGHT)),
    );
    harness
        .mock_state
        .update_window(54, |window| window.traits.fixed_size = true);
    harness
        .world()
        .trigger(crate::ecs::SpawnWindowTrigger(vec![window]));
    harness.mock_state.focus_window(54);
    harness.advance(Duration::from_secs(1));

    replug_showing_an_empty_space_on_the_external(&mut harness);
    harness.advance(SETTLE);

    assert_eq!(harness.mock_state.shown_space(EXT), EXT_SPACE);
    assert_eq!(
        harness.mock_state.focused_window_id(TEST_PROCESS_ID),
        Some(54),
        "focus returns to the floating window that had it"
    );
}

#[test]
fn space_destroyed_before_display_removed_still_restores_external_home() {
    const NEW_EXT_SPACE: WorkspaceId = 1555;
    let mut harness = two_displays();

    // Unplug EXT and deliver SpaceDestroyed one frame before DisplayRemoved,
    // with macOS migrating one of its windows onto the surviving display.
    harness.mock_state.remove_display(EXT);
    harness
        .mock_state
        .add_display(BUILTIN, builtin_alone_bounds(), vec![BUILTIN_SPACE]);
    harness.world().write_message(Event::SpaceDestroyed {
        space_id: EXT_SPACE,
    });
    harness.advance(Duration::from_millis(50));

    harness
        .mock_state
        .update_window(50, |window| window.workspace_id = BUILTIN_SPACE);
    carry(&harness, &[50], ext_bounds(), builtin_alone_bounds());
    harness
        .world()
        .write_message(Event::DisplayRemoved { display_id: EXT });
    harness.advance(SETTLE);

    // Replug EXT with a fresh Space. Both the migrated window (50) and the
    // windows kept in the orphaned strip (51..53) must return to EXT.
    harness
        .mock_state
        .add_display(BUILTIN, builtin_bounds(), vec![BUILTIN_SPACE]);
    harness
        .mock_state
        .add_display(EXT, ext_bounds(), vec![NEW_EXT_SPACE]);
    harness
        .world()
        .write_message(Event::DisplayAdded { display_id: EXT });
    harness.advance(SETTLE);

    assert_eq!(
        layout_on(harness.world(), NEW_EXT_SPACE),
        (EXT, vec![vec![50], vec![51, 52], vec![53]])
    );
    assert_eq!(
        layout_on(harness.world(), BUILTIN_SPACE),
        (BUILTIN, vec![vec![10], vec![11, 12]])
    );
}

// Portable layouts across monitor setups (miri#584). The built-in display
// and monitor A start as `two_displays` sets them up. Monitor B is a
// different external monitor that can take monitor A's place.

pub(super) const MONITOR_B: u32 = 4;
pub(super) const B_SPACE: WorkspaceId = 2001;
const BUILTIN_UUID: &str = "BUILTIN-UUID";
pub(super) const MONITOR_A_UUID: &str = "MONITOR-A-UUID";
const ALL: [WinID; 7] = [10, 11, 12, 50, 51, 52, 53];

/// Gives each display the UUID, name, and kind macOS reports for it.
pub(super) fn identify_displays(harness: &TestHarness) {
    let state = &harness.mock_state;
    state.set_display_metadata(
        BUILTIN,
        Some(BUILTIN_UUID),
        Some("Built-in Retina Display"),
        true,
    );
    state.set_display_metadata(EXT, Some(MONITOR_A_UUID), Some("Monitor A"), false);
    state.set_display_metadata(MONITOR_B, Some("MONITOR-B-UUID"), Some("Monitor B"), false);
}

pub(super) fn config(toml: &str) -> Config {
    Config::try_from(toml).expect("config parses")
}

/// Monitor B is wider than monitor A, so columns that keep their share of
/// the display get wider.
pub(super) fn monitor_b_bounds() -> IRect {
    IRect::new(0, 0, 3840, 2160)
}

pub(super) fn builtin_below_b() -> IRect {
    IRect::new(896, 2160, 2944, 3492)
}

/// macOS starts reconfiguring, then adds monitor B as the main display with
/// a new empty Space. The built-in display keeps `builtin_spaces` and moves
/// below it, with every window it holds.
pub(super) fn plug_monitor_b(
    harness: &mut TestHarness,
    builtin_spaces: Vec<WorkspaceId>,
    carried: &[WinID],
) {
    harness.world().write_message(Event::DisplayConfigured {
        display_id: MONITOR_B,
    });
    harness.advance(Duration::from_millis(20));
    harness
        .mock_state
        .add_display(MONITOR_B, monitor_b_bounds(), vec![B_SPACE]);
    harness
        .mock_state
        .add_display(BUILTIN, builtin_below_b(), builtin_spaces);
    carry(harness, carried, builtin_alone_bounds(), builtin_below_b());
    harness
        .world()
        .write_message(Event::SpaceCreated { space_id: B_SPACE });
    harness.world().write_message(Event::DisplayAdded {
        display_id: MONITOR_B,
    });
    harness.advance(Duration::from_millis(100));
    harness.mock_state.os_activate_display(MONITOR_B);
    harness.advance(SETTLE);
}

/// The width a column of `width` on monitor A has on monitor B, with the
/// same share of the display. Both have no Dock and no edge padding.
fn on_monitor_b(width: i32) -> i32 {
    width * monitor_b_bounds().width() / ext_bounds().width()
}

#[track_caller]
fn assert_widths_near(harness: &TestHarness, ids: &[WinID], expected: i32) {
    for (id, width) in ids.iter().zip(widths(harness, ids)) {
        assert!(
            (width - expected).abs() <= 2,
            "window {id} is {width} wide, not {expected}"
        );
    }
}

/// Every managed window is in a strip on a present display, or floats with
/// its centre on one.
fn assert_reachable(world: &mut World) {
    let displays = world
        .query::<(Entity, &Display)>()
        .iter(world)
        .map(|(entity, display)| (entity, display.bounds()))
        .collect::<std::collections::HashMap<_, _>>();
    let strips = world
        .query::<(&LayoutStrip, &ChildOf)>()
        .iter(world)
        .filter(|(_, parent)| displays.contains_key(&parent.parent()))
        .flat_map(|(strip, _)| strip.all_windows())
        .collect::<Vec<_>>();
    for (entity, window, unmanaged) in world
        .query::<(Entity, &Window, Option<&Unmanaged>)>()
        .iter(world)
    {
        match unmanaged {
            None => assert!(
                strips.contains(&entity),
                "window {} is in no strip on a display",
                window.id()
            ),
            Some(Unmanaged::Floating) => {
                let center = window.frame().center();
                assert!(
                    displays.values().any(|bounds| bounds.contains(center)),
                    "floating window {} is off every display",
                    window.id()
                );
            }
            Some(_) => {}
        }
    }
}

#[test]
fn a_transfer_gives_monitor_a_layout_to_monitor_b_in_its_place() {
    let mut harness = two_displays_with(config(
        "[options]\nportable_display_transfer = true\n[bindings]\n",
    ));
    unplug_external(&mut harness, BuiltinSpace::Survives);
    plug_monitor_b(&mut harness, vec![EXT_SPACE, BUILTIN_SPACE], &ALL);

    assert_eq!(
        layout_on(harness.world(), B_SPACE),
        (MONITOR_B, vec![vec![50], vec![51, 52], vec![53]])
    );
    assert_eq!(
        layout_on(harness.world(), BUILTIN_SPACE),
        (BUILTIN, vec![vec![10], vec![11, 12]])
    );
    for id in [50, 51, 52, 53] {
        assert_eq!(harness.mock_state.space_of(id), B_SPACE, "window {id}");
    }
    assert_widths_near(&harness, &[50, 51, 53], on_monitor_b(WIDTH));
    assert_reachable(harness.world());
}

/// Monitor A alone, as on a desktop Mac, showing `[50] [51 52] [53]`.
fn monitor_a_alone(config: Config) -> TestHarness {
    let mut harness = TestHarness::new().with_config(config);
    harness.mock_state.remove_display(TEST_DISPLAY_ID);
    harness
        .mock_state
        .add_display(EXT, ext_bounds(), vec![EXT_SPACE]);
    identify_displays(&harness);
    harness.mock_state.activate_display(EXT);
    harness.mock_state.set_spaces_follow_frames(true);
    spawn_row(&harness, EXT_SPACE, &[50, 51, 52, 53], ext_bounds());
    harness.advance(Duration::from_secs(2));
    stack_onto_left(&mut harness, 52);
    harness.advance(Duration::from_secs(2));
    assert_eq!(
        layout_on(harness.world(), EXT_SPACE),
        (EXT, vec![vec![50], vec![51, 52], vec![53]])
    );
    harness
}

#[test]
fn a_transfer_gives_a_lone_monitor_layout_to_the_monitor_that_replaces_it() {
    let mut harness = monitor_a_alone(config(
        "[options]\nportable_display_transfer = true\n[bindings]\n",
    ));
    // In one burst monitor A goes, and macOS moves its windows into the new
    // Space of monitor B with a different width.
    harness
        .world()
        .write_message(Event::DisplayConfigured { display_id: EXT });
    harness.advance(Duration::from_millis(20));
    harness.mock_state.remove_display(EXT);
    harness
        .mock_state
        .add_display(MONITOR_B, monitor_b_bounds(), vec![B_SPACE]);
    for id in [50, 51, 52, 53] {
        harness.mock_state.update_window(id, |window| {
            window.workspace_id = B_SPACE;
            window.frame.max.x = window.frame.min.x + 400;
        });
    }
    for event in [
        Event::SpaceDestroyed {
            space_id: EXT_SPACE,
        },
        Event::SpaceCreated { space_id: B_SPACE },
        Event::DisplayRemoved { display_id: EXT },
        Event::DisplayAdded {
            display_id: MONITOR_B,
        },
    ] {
        harness.world().write_message(event);
    }
    harness.advance(Duration::from_millis(100));
    harness.mock_state.os_activate_display(MONITOR_B);
    harness.advance(SETTLE);

    assert_eq!(
        layout_on(harness.world(), B_SPACE),
        (MONITOR_B, vec![vec![50], vec![51, 52], vec![53]])
    );
    assert_widths_near(&harness, &[50, 51, 53], on_monitor_b(WIDTH));
    assert_reachable(harness.world());
}

#[test]
fn an_empty_surviving_laptop_does_not_consume_an_unplugged_monitors_home() {
    let mut harness = TestHarness::new().with_config(config(
        "[options]\nportable_display_transfer = true\n[bindings]\n",
    ));
    harness
        .mock_state
        .add_display(BUILTIN, builtin_bounds(), vec![BUILTIN_SPACE]);
    harness
        .mock_state
        .add_display(EXT, ext_bounds(), vec![EXT_SPACE]);
    identify_displays(&harness);
    harness.mock_state.activate_display(EXT);
    harness.mock_state.set_spaces_follow_frames(true);
    spawn_row(&harness, EXT_SPACE, &[50, 51, 52, 53], ext_bounds());
    harness.advance(Duration::from_secs(2));
    stack_onto_left(&mut harness, 52);
    harness.advance(Duration::from_secs(2));

    // Unplug monitor A while the built-in display has no windows of its own.
    harness
        .world()
        .write_message(Event::DisplayConfigured { display_id: EXT });
    harness.advance(Duration::from_millis(20));
    harness.mock_state.remove_display(EXT);
    carry(
        &harness,
        &[50, 51, 52, 53],
        ext_bounds(),
        builtin_alone_bounds(),
    );
    harness.mock_state.add_display(
        BUILTIN,
        builtin_alone_bounds(),
        vec![EXT_SPACE, BUILTIN_SPACE],
    );
    harness
        .world()
        .write_message(Event::DisplayRemoved { display_id: EXT });
    harness.advance(Duration::from_millis(100));
    harness.mock_state.os_activate_display(BUILTIN);
    harness.advance(SETTLE);

    // Plugging monitor B transfers monitor A's waiting layout onto monitor B.
    plug_monitor_b(
        &mut harness,
        vec![EXT_SPACE, BUILTIN_SPACE],
        &[50, 51, 52, 53],
    );
    assert_eq!(
        layout_on(harness.world(), B_SPACE),
        (MONITOR_B, vec![vec![50], vec![51, 52], vec![53]])
    );
    assert_widths_near(&harness, &[50, 51, 53], on_monitor_b(WIDTH));
    assert_reachable(harness.world());
}

#[test]
fn without_a_transfer_monitor_b_does_not_take_monitor_a_layout() {
    let mut harness = two_displays();
    unplug_external(&mut harness, BuiltinSpace::Survives);
    plug_monitor_b(&mut harness, vec![EXT_SPACE, BUILTIN_SPACE], &ALL);

    assert_eq!(layout_on(harness.world(), B_SPACE), (MONITOR_B, vec![]));
    assert_eq!(
        layout_on(harness.world(), EXT_SPACE),
        (BUILTIN, vec![vec![50], vec![51, 52], vec![53]]),
        "monitor A's windows stay where macOS put them"
    );
    assert_reachable(harness.world());

    // Monitor B goes and monitor A comes back, with every Space macOS had.
    harness
        .world()
        .write_message(Event::DisplayConfigured { display_id: EXT });
    harness.advance(Duration::from_millis(20));
    harness.mock_state.remove_display(MONITOR_B);
    harness
        .mock_state
        .add_display(EXT, ext_bounds(), vec![EXT_SPACE, BUILTIN_SPACE]);
    harness
        .mock_state
        .add_display(BUILTIN, builtin_bounds(), vec![NEW_BUILTIN_SPACE]);
    carry(&harness, &ALL, builtin_below_b(), ext_bounds());
    for event in [
        Event::SpaceDestroyed { space_id: B_SPACE },
        Event::SpaceCreated {
            space_id: NEW_BUILTIN_SPACE,
        },
        Event::DisplayRemoved {
            display_id: MONITOR_B,
        },
        Event::DisplayAdded { display_id: EXT },
    ] {
        harness.world().write_message(event);
    }
    harness.advance(Duration::from_millis(100));
    harness.mock_state.os_activate_display(EXT);
    harness.advance(SETTLE);

    assert_back_home(
        &mut harness,
        &[vec![10], vec![11, 12]],
        &[vec![50], vec![51, 52], vec![53]],
    );
}

#[test]
fn a_monitor_that_returns_with_a_new_id_gets_its_layout_back_by_uuid() {
    const RENUMBERED: u32 = 5;
    let mut harness = two_displays();
    unplug_external(&mut harness, BuiltinSpace::Survives);

    harness.mock_state.set_display_metadata(
        RENUMBERED,
        Some(&MONITOR_A_UUID.to_lowercase()),
        Some("Monitor A"),
        false,
    );
    harness.world().write_message(Event::DisplayConfigured {
        display_id: RENUMBERED,
    });
    harness.advance(Duration::from_millis(20));
    harness
        .mock_state
        .add_display(RENUMBERED, ext_bounds(), vec![B_SPACE]);
    harness
        .mock_state
        .add_display(BUILTIN, builtin_bounds(), vec![EXT_SPACE, BUILTIN_SPACE]);
    carry(&harness, &ALL, builtin_alone_bounds(), builtin_bounds());
    harness
        .world()
        .write_message(Event::SpaceCreated { space_id: B_SPACE });
    harness.world().write_message(Event::DisplayAdded {
        display_id: RENUMBERED,
    });
    harness.advance(Duration::from_millis(100));
    harness.mock_state.os_activate_display(RENUMBERED);
    harness.advance(SETTLE);

    assert_eq!(
        layout_on(harness.world(), B_SPACE),
        (RENUMBERED, vec![vec![50], vec![51, 52], vec![53]]),
        "the same UUID is the same monitor, even without a transfer"
    );
    assert_reachable(harness.world());
}

fn monitor_c_bounds() -> IRect {
    IRect::new(2560, 0, 4480, 1080)
}

const MONITOR_C: u32 = 6;
const C_SPACE: WorkspaceId = 3001;
const NEW_C_SPACE: WorkspaceId = 3002;

/// `two_displays`, with monitor C right of monitor A showing `[70] [71]`.
fn three_displays(config: Config) -> TestHarness {
    let mut harness = TestHarness::new().with_config(config);
    harness.mock_state.add_display(
        BUILTIN,
        builtin_bounds(),
        vec![BUILTIN_SPACE, BUILTIN_EMPTY_SPACE],
    );
    harness
        .mock_state
        .add_display(EXT, ext_bounds(), vec![EXT_SPACE]);
    harness
        .mock_state
        .add_display(MONITOR_C, monitor_c_bounds(), vec![C_SPACE]);
    identify_displays(&harness);
    harness.mock_state.set_display_metadata(
        MONITOR_C,
        Some("MONITOR-C-UUID"),
        Some("Monitor C"),
        false,
    );
    harness.mock_state.activate_display(EXT);
    harness.mock_state.set_spaces_follow_frames(true);
    spawn_row(&harness, BUILTIN_SPACE, &[10, 11, 12], builtin_bounds());
    spawn_row(&harness, EXT_SPACE, &[50, 51, 52, 53], ext_bounds());
    spawn_row(&harness, C_SPACE, &[70, 71], monitor_c_bounds());
    harness.advance(Duration::from_secs(2));
    stack_onto_left(&mut harness, 12);
    stack_onto_left(&mut harness, 52);
    harness.advance(Duration::from_secs(2));
    assert_eq!(
        layout_on(harness.world(), C_SPACE),
        (MONITOR_C, vec![vec![70], vec![71]])
    );
    harness
}

/// A dock with monitors A and C goes: macOS moves both their Spaces to the
/// built-in display, which keeps its own windows.
fn undock(harness: &mut TestHarness) {
    harness
        .world()
        .write_message(Event::DisplayConfigured { display_id: EXT });
    harness.advance(Duration::from_millis(20));
    harness.mock_state.remove_display(EXT);
    harness.mock_state.remove_display(MONITOR_C);
    carry(
        harness,
        &[50, 51, 52, 53],
        ext_bounds(),
        builtin_alone_bounds(),
    );
    carry(
        harness,
        &[70, 71],
        monitor_c_bounds(),
        builtin_alone_bounds(),
    );
    carry(
        harness,
        &[10, 11, 12],
        builtin_bounds(),
        builtin_alone_bounds(),
    );
    harness.mock_state.add_display(
        BUILTIN,
        builtin_alone_bounds(),
        vec![BUILTIN_SPACE, EXT_SPACE, C_SPACE],
    );
    for event in [
        Event::SpaceDestroyed {
            space_id: BUILTIN_EMPTY_SPACE,
        },
        Event::DisplayRemoved { display_id: EXT },
        Event::DisplayRemoved {
            display_id: MONITOR_C,
        },
    ] {
        harness.world().write_message(event);
    }
    harness.advance(SETTLE);
}

/// Monitor C comes back alone, right of the built-in display, with a new
/// empty Space.
fn plug_monitor_c(harness: &mut TestHarness) {
    harness.world().write_message(Event::DisplayConfigured {
        display_id: MONITOR_C,
    });
    harness.advance(Duration::from_millis(20));
    let bounds = IRect::new(2048, 0, 3968, 1080);
    harness
        .mock_state
        .add_display(MONITOR_C, bounds, vec![NEW_C_SPACE]);
    for event in [
        Event::SpaceCreated {
            space_id: NEW_C_SPACE,
        },
        Event::DisplayAdded {
            display_id: MONITOR_C,
        },
    ] {
        harness.world().write_message(event);
    }
    harness.advance(SETTLE);
}

#[test]
fn a_monitor_own_layout_wins_over_a_transfer() {
    let mut harness = three_displays(config(
        "[options]\nportable_display_transfer = true\n[bindings]\n",
    ));
    undock(&mut harness);
    plug_monitor_c(&mut harness);

    assert_eq!(
        layout_on(harness.world(), NEW_C_SPACE),
        (MONITOR_C, vec![vec![70], vec![71]])
    );
    assert_eq!(
        layout_on(harness.world(), EXT_SPACE),
        (BUILTIN, vec![vec![50], vec![51, 52], vec![53]]),
        "monitor A's layout waits for a display of its own"
    );
    assert_reachable(harness.world());
}

#[test]
fn a_home_left_without_windows_does_not_keep_its_monitor_from_a_transfer() {
    let mut harness = three_displays(config(
        "[options]\nportable_display_transfer = true\n[bindings]\n",
    ));
    undock(&mut harness);
    harness.mock_state.os_close_window(70);
    harness.mock_state.os_close_window(71);
    harness.advance(SETTLE);
    plug_monitor_c(&mut harness);

    assert_eq!(
        layout_on(harness.world(), NEW_C_SPACE),
        (MONITOR_C, vec![vec![50], vec![51, 52], vec![53]])
    );
    assert_reachable(harness.world());
}

#[test]
fn a_monitor_that_enumerates_late_in_a_burst_keeps_its_own_layout() {
    let mut harness = two_displays_with(config(
        "[options]\nportable_display_transfer = true\n[bindings]\n",
    ));
    unplug_external(&mut harness, BuiltinSpace::Survives);

    // A dock brings monitor B first. Monitor A shows up after the first
    // pass of the same burst, with every Space macOS had.
    harness.world().write_message(Event::DisplayConfigured {
        display_id: MONITOR_B,
    });
    harness.advance(Duration::from_millis(20));
    let b_bounds = IRect::new(2560, 0, 4480, 1080);
    harness
        .mock_state
        .add_display(MONITOR_B, b_bounds, vec![B_SPACE]);
    harness
        .mock_state
        .add_display(BUILTIN, builtin_bounds(), vec![EXT_SPACE, BUILTIN_SPACE]);
    carry(&harness, &ALL, builtin_alone_bounds(), builtin_bounds());
    for event in [
        Event::SpaceCreated { space_id: B_SPACE },
        Event::DisplayAdded {
            display_id: MONITOR_B,
        },
    ] {
        harness.world().write_message(event);
    }
    harness.advance(Duration::from_millis(500));
    harness
        .mock_state
        .add_display(EXT, ext_bounds(), vec![EXT_SPACE, BUILTIN_SPACE]);
    harness
        .mock_state
        .add_display(BUILTIN, builtin_bounds(), vec![NEW_BUILTIN_SPACE]);
    carry(&harness, &ALL, builtin_bounds(), ext_bounds());
    harness.advance(SETTLE);

    assert_eq!(
        layout_on(harness.world(), EXT_SPACE),
        (EXT, vec![vec![50], vec![51, 52], vec![53]])
    );
    assert_eq!(layout_on(harness.world(), B_SPACE), (MONITOR_B, vec![]));
    assert_reachable(harness.world());
}

const KEEP: &str = "[options]\ndisplay_layout_policy = \"keep\"\n[bindings]\n";

#[test]
fn keep_leaves_windows_where_macos_puts_them_through_unplug_and_replug() {
    let mut harness = two_displays_with(config(KEEP));
    unplug_external(&mut harness, BuiltinSpace::Survives);
    assert_eq!(
        layout_on(harness.world(), EXT_SPACE),
        (BUILTIN, vec![vec![50], vec![51, 52], vec![53]])
    );
    assert_reachable(harness.world());

    replug_external(&mut harness, BuiltinSpace::Survives, &ALL);
    assert_eq!(
        layout_on(harness.world(), BUILTIN_SPACE),
        (EXT, vec![vec![10], vec![11, 12]]),
        "the built-in display's windows stay where macOS put them"
    );
    assert_eq!(
        layout_on(harness.world(), EXT_SPACE),
        (EXT, vec![vec![50], vec![51, 52], vec![53]])
    );
    assert_reachable(harness.world());
}

#[test]
fn keep_leaves_windows_where_macos_puts_them_through_a_monitor_swap() {
    let mut harness = two_displays_with(config(KEEP));
    unplug_external(&mut harness, BuiltinSpace::Survives);
    plug_monitor_b(&mut harness, vec![EXT_SPACE, BUILTIN_SPACE], &ALL);

    assert_eq!(layout_on(harness.world(), B_SPACE), (MONITOR_B, vec![]));
    assert_eq!(
        layout_on(harness.world(), EXT_SPACE),
        (BUILTIN, vec![vec![50], vec![51, 52], vec![53]])
    );
    assert_reachable(harness.world());
}

/// Rules for every kind of `display`, with a floating, a width, and an
/// index rule.
const RULES: &str = r#"
[options]
display_layout_policy = "rules"
[bindings]
[windows.w10]
title = "^Window 10$"
display = "main"
[windows.w11]
title = "^Window 11$"
floating = true
display = "built-in"
[windows.w12]
title = "^Window 12$"
width = 0.5
[windows.w50]
title = "^Window 50$"
display = "built-in"
[windows.w51]
title = "^Window 51$"
display = "built-in retina display"
[windows.w52]
title = "^Window 52$"
display = "builtin-uuid"
[windows.w53]
title = "^Window 53$"
display = "external"
index = 0
"#;

/// `two_displays`, with the rules taking effect only from the next display
/// change, as when they were set up while the displays were connected.
fn two_displays_with_rules() -> TestHarness {
    let mut harness = two_displays();
    harness.world().insert_resource(config(RULES));
    harness
}

fn display_of(world: &mut World, id: WinID) -> u32 {
    every_strip(world)
        .into_iter()
        .find(|(_, _, _, columns)| columns.iter().flatten().any(|window| *window == id))
        .and_then(|(_, _, display, _)| display)
        .unwrap_or_else(|| panic!("window {id} is in no strip on a display"))
}

fn is_floating(world: &mut World, id: WinID) -> bool {
    let entity = find_window_entity(id, world);
    matches!(world.get::<Unmanaged>(entity), Some(Unmanaged::Floating))
}

#[test]
fn rules_apply_when_a_monitor_disconnects_and_keep_windows_whose_display_is_gone() {
    let mut harness = two_displays_with_rules();
    unplug_external(&mut harness, BuiltinSpace::Survives);

    let world = harness.world();
    assert!(is_floating(world, 11));
    assert_eq!(
        layout_on(world, EXT_SPACE),
        (BUILTIN, vec![vec![53], vec![50], vec![51, 52]]),
        "window 53 takes index 0 and stays without its external display"
    );
    assert_widths_near(&harness, &[12], builtin_alone_bounds().width() / 2);
    assert_reachable(harness.world());
}

#[test]
fn rules_apply_when_a_monitor_reconnects() {
    let mut harness = two_displays_with_rules();
    unplug_external(&mut harness, BuiltinSpace::Survives);
    replug_external(&mut harness, BuiltinSpace::Survives, &ALL);

    let world = harness.world();
    for id in [50, 51, 52] {
        assert_eq!(display_of(world, id), BUILTIN, "window {id}");
    }
    for id in [10, 12, 53] {
        assert_eq!(display_of(world, id), EXT, "window {id}");
    }
    assert_eq!(layout_on(world, EXT_SPACE).1.first(), Some(&vec![53]));
    assert!(is_floating(world, 11));
    let center = window_frame(world, 11).center();
    assert!(
        builtin_bounds().contains(center),
        "window 11 floats at {center}"
    );
    assert_widths_near(&harness, &[12], ext_bounds().width() / 2);
    assert_reachable(harness.world());
}

#[test]
fn rules_apply_when_a_monitor_is_swapped_for_another() {
    let mut harness = two_displays_with_rules();
    unplug_external(&mut harness, BuiltinSpace::Survives);
    plug_monitor_b(&mut harness, vec![EXT_SPACE, BUILTIN_SPACE], &ALL);

    let world = harness.world();
    assert_eq!(
        display_of(world, 53),
        MONITOR_B,
        "external now means monitor B"
    );
    assert_eq!(display_of(world, 10), MONITOR_B, "main now means monitor B");
    for id in [50, 51, 52] {
        assert_eq!(display_of(world, id), BUILTIN, "window {id}");
    }
    assert_reachable(harness.world());
}

const TO_BUILTIN: &str = r#"
[options]
[bindings]
[windows.w50]
title = "^Window 50$"
display = "Built-in Retina Display"
[windows.w60]
title = "^Window 60$"
display = "builtin"
"#;

#[test]
fn a_reloaded_display_rule_moves_an_open_window_to_its_display() {
    let mut harness = two_displays();
    let rules = config(TO_BUILTIN);
    rules.mark_reloaded();
    harness.world().insert_resource(rules);
    harness.advance(SETTLE);

    let world = harness.world();
    assert_eq!(display_of(world, 50), BUILTIN);
    assert_eq!(
        layout_on(world, EXT_SPACE),
        (EXT, vec![vec![51, 52], vec![53]])
    );
    assert_reachable(harness.world());
}

#[test]
fn a_new_window_opens_on_the_display_its_rule_names() {
    let mut harness = two_displays();
    harness.world().insert_resource(config(TO_BUILTIN));
    let origin = ext_bounds().min + IVec2::new(100, TEST_MENUBAR_HEIGHT);
    let window = harness.mock_state.spawn_window(
        TEST_PROCESS_ID,
        EXT_SPACE,
        60,
        IRect::from_corners(origin, origin + IVec2::new(WIDTH, HEIGHT)),
    );
    harness
        .world()
        .trigger(crate::ecs::SpawnWindowTrigger(vec![window]));
    harness.advance(SETTLE);

    let world = harness.world();
    assert_eq!(display_of(world, 60), BUILTIN);
    assert_eq!(harness.mock_state.space_of(60), BUILTIN_SPACE);
    assert_reachable(harness.world());
}

#[test]
fn late_removal_in_same_burst_still_transfers_home_to_replacement_monitor() {
    let mut harness = two_displays_with(config(
        "[options]\nportable_display_transfer = true\n[bindings]\n",
    ));
    // First scan of the burst sees monitor B arrive while monitor A is still
    // reported; monitor A disappears before the final pass of the same burst.
    harness.world().write_message(Event::DisplayConfigured {
        display_id: MONITOR_B,
    });
    harness.advance(Duration::from_millis(20));
    harness
        .mock_state
        .add_display(MONITOR_B, monitor_b_bounds(), vec![B_SPACE]);
    harness
        .world()
        .write_message(Event::SpaceCreated { space_id: B_SPACE });
    harness.world().write_message(Event::DisplayAdded {
        display_id: MONITOR_B,
    });
    // Advance past Pass::First (350 ms) while still before Pass::Final, and
    // place a window on monitor B before monitor A disappears.
    harness.advance(Duration::from_millis(500));
    let extra = harness.mock_state.spawn_window(
        TEST_PROCESS_ID,
        B_SPACE,
        80,
        IRect::new(0, TEST_MENUBAR_HEIGHT, WIDTH, TEST_MENUBAR_HEIGHT + HEIGHT),
    );
    harness
        .world()
        .trigger(crate::ecs::SpawnWindowTrigger(vec![extra]));
    harness.advance(Duration::from_millis(50));

    // Now monitor A drops before Pass::Final and macOS moves its Space to BUILTIN.
    harness.mock_state.remove_display(EXT);
    carry(&harness, &[50, 51, 52, 53], ext_bounds(), builtin_bounds());
    harness
        .mock_state
        .add_display(BUILTIN, builtin_bounds(), vec![EXT_SPACE, BUILTIN_SPACE]);
    harness.advance(SETTLE);

    assert_eq!(
        layout_on(harness.world(), B_SPACE),
        (MONITOR_B, vec![vec![50], vec![51, 52], vec![53], vec![80]]),
        "orphaning monitor A must not freeze newly arrived monitor B into an exact-match home"
    );
    assert_reachable(harness.world());
}

#[test]
fn a_window_without_a_fullscreen_button_still_honors_its_display_rule() {
    let mut harness = two_displays();
    harness.world().insert_resource(config(TO_BUILTIN));
    let origin = ext_bounds().min + IVec2::new(100, TEST_MENUBAR_HEIGHT);
    let window = harness.mock_state.spawn_window(
        TEST_PROCESS_ID,
        EXT_SPACE,
        60,
        IRect::from_corners(origin, origin + IVec2::new(WIDTH, HEIGHT)),
    );
    harness
        .mock_state
        .update_window(60, |win| win.traits.no_full_screen_button = true);
    harness
        .world()
        .trigger(crate::ecs::SpawnWindowTrigger(vec![window]));
    harness.advance(SETTLE);

    let world = harness.world();
    assert_eq!(display_of(world, 60), BUILTIN);
    assert_eq!(harness.mock_state.space_of(60), BUILTIN_SPACE);
    assert_reachable(harness.world());
}

#[test]
fn reloaded_floating_grid_rule_on_inactive_named_display_stays_on_that_display() {
    let mut harness = two_displays();
    let rules = config(
        r#"
[options]
[bindings]
[windows.w10]
title = "^Window 10$"
floating = true
grid = "2:2:0:0:1:1"
display = "built-in"
"#,
    );
    rules.mark_reloaded();
    harness.world().insert_resource(rules);
    harness.advance(SETTLE);

    let world = harness.world();
    assert!(is_floating(world, 10));
    let center = window_frame(world, 10).center();
    assert!(
        builtin_bounds().contains(center),
        "floating window 10 should stay on built-in display, got {center:?}"
    );
}

#[test]
fn minimized_window_moves_to_its_rule_display_when_deminimized() {
    let mut harness = two_displays_with_rules();
    unplug_external(&mut harness, BuiltinSpace::Survives);
    harness
        .mock_state
        .update_window(53, |window| window.minimized = true);
    harness
        .world()
        .write_message(Event::WindowMinimized { window_id: 53 });
    harness.advance(Duration::from_millis(200));

    // External display returns while window 53 is minimized.
    plug_monitor_b(&mut harness, vec![EXT_SPACE, BUILTIN_SPACE], &ALL);

    // Deminimize window 53: its deferred external display rule must apply now.
    harness
        .mock_state
        .update_window(53, |window| window.minimized = false);
    harness
        .world()
        .write_message(Event::WindowDeminimized { window_id: 53 });
    harness.advance(SETTLE);

    assert_eq!(display_of(harness.world(), 53), MONITOR_B);
    assert_reachable(harness.world());
}

#[test]
fn minimized_floating_spawn_honors_display_rule_when_restored() {
    let mut harness = two_displays();
    harness.world().insert_resource(config(
        r#"
[options]
[bindings]
[windows.w61]
title = "^Window 61$"
floating = true
display = "built-in"
"#,
    ));
    let origin = ext_bounds().min + IVec2::new(100, TEST_MENUBAR_HEIGHT);
    let window = harness.mock_state.spawn_window(
        TEST_PROCESS_ID,
        EXT_SPACE,
        61,
        IRect::from_corners(origin, origin + IVec2::new(WIDTH, HEIGHT)),
    );
    harness
        .mock_state
        .update_window(61, |win| win.minimized = true);
    harness
        .world()
        .trigger(crate::ecs::SpawnWindowTrigger(vec![window]));
    harness.advance(Duration::from_millis(200));

    harness
        .mock_state
        .update_window(61, |win| win.minimized = false);
    harness
        .world()
        .write_message(Event::WindowDeminimized { window_id: 61 });
    harness.advance(SETTLE);

    let world = harness.world();
    assert!(is_floating(world, 61));
    let center = window_frame(world, 61).center();
    assert!(
        builtin_bounds().contains(center),
        "restored floating window 61 should move to built-in display, got {center:?}"
    );
}

#[test]
fn rules_width_is_not_overwritten_when_a_space_changes_display_on_final_pass() {
    let mut harness = two_displays_with_rules();
    unplug_external(&mut harness, BuiltinSpace::Survives);
    // Size window 12 on the narrower built-in display to 1280 px (exact half
    // of EXT's 2560 px viewport). Keep BUILTIN_SPACE on BUILTIN through
    // Pass::First, then move BUILTIN_SPACE onto EXT before Pass::Final so
    // refresh_display_layout queues a scaled ResizeMarker (~1600 px) in the
    // exact same frame that apply_after_display_change runs while Bounds.x is
    // still 1280.
    let target_half = ext_bounds().width() / 2;
    let entity = find_window_entity(12, harness.world());
    harness.mock_state.update_window(12, |window| {
        window.frame.max.x = window.frame.min.x + target_half;
    });
    if let Some(mut bounds) = harness.world().get_mut::<crate::ecs::Bounds>(entity) {
        bounds.0.x = target_half;
    }

    harness
        .world()
        .write_message(Event::DisplayConfigured { display_id: EXT });
    harness.advance(Duration::from_millis(20));
    harness
        .mock_state
        .add_display(EXT, ext_bounds(), vec![EXT_SPACE]);
    harness
        .mock_state
        .add_display(BUILTIN, builtin_bounds(), vec![BUILTIN_SPACE]);
    carry(
        &harness,
        &[50, 51, 52, 53],
        builtin_alone_bounds(),
        ext_bounds(),
    );
    carry(
        &harness,
        &[10, 11, 12],
        builtin_alone_bounds(),
        builtin_bounds(),
    );
    harness
        .world()
        .write_message(Event::DisplayAdded { display_id: EXT });
    // Advance past Pass::First (350 ms) while still before Pass::Final.
    harness.advance(Duration::from_millis(500));

    // Move BUILTIN_SPACE onto EXT right before Pass::Final runs.
    harness
        .mock_state
        .add_display(EXT, ext_bounds(), vec![EXT_SPACE, BUILTIN_SPACE]);
    harness
        .mock_state
        .add_display(BUILTIN, builtin_bounds(), vec![NEW_BUILTIN_SPACE]);
    carry(&harness, &[10, 11, 12], builtin_bounds(), ext_bounds());
    harness.advance(SETTLE);

    assert_widths_near(&harness, &[12], target_half);
}

#[test]
fn display_rule_does_not_insert_into_a_native_fullscreen_strip() {
    let mut harness = two_displays();
    let entity = find_window_entity(10, harness.world());
    let strip = harness
        .world()
        .query::<(Entity, &LayoutStrip)>()
        .iter(harness.world())
        .find(|(_, strip)| strip.contains(entity))
        .map(|(e, _)| e)
        .expect("builtin strip");
    harness
        .world()
        .entity_mut(strip)
        .insert(crate::ecs::NativeFullscreenMarker { origin: None });

    let rules = config(TO_BUILTIN);
    rules.mark_reloaded();
    harness.world().insert_resource(rules);
    harness.advance(SETTLE);

    // Window 50 must remain on EXT rather than corrupting the fullscreen strip.
    assert_eq!(display_of(harness.world(), 50), EXT);
}

// Columns that keep their share of the display when it changes width: the
// 50% and 50% layout of two columns, one of them a stack, must still fill the
// display exactly, never more.

/// A 27-inch monitor at 1920 points, as Sam's `ZEB-S27A` is.
fn zeb_bounds() -> IRect {
    IRect::new(0, 0, 1920, 1080)
}

/// The built-in display below the 27-inch monitor.
fn builtin_below_zeb() -> IRect {
    IRect::new(0, 1080, 2048, 2412)
}

/// A 24-inch monitor at a scaling of 1728 points.
fn monitor_c_scaled() -> IRect {
    IRect::new(0, 0, 1728, 972)
}

/// Built-in display below a monitor of `above`.
fn builtin_below(above: IRect) -> IRect {
    IRect::new(0, above.max.y, 2048, above.max.y + 1332)
}

fn spawn_columns(
    harness: &TestHarness,
    space: WorkspaceId,
    ids: &[WinID],
    bounds: IRect,
    width: i32,
) {
    for (i, &id) in (0..).zip(ids) {
        let x = bounds.min.x + i * width;
        let y = bounds.min.y + TEST_MENUBAR_HEIGHT;
        harness.mock_state.spawn_window(
            TEST_PROCESS_ID,
            space,
            id,
            IRect::new(x, y, x + width, bounds.max.y),
        );
    }
}

/// The 27-inch monitor, the main display, shows `[50] [51 52]` at 50% each.
/// The built-in display below it shows `[10]`.
fn half_and_half(config: Config) -> TestHarness {
    let mut harness = TestHarness::new().with_config(config);
    harness
        .mock_state
        .add_display(BUILTIN, builtin_below_zeb(), vec![BUILTIN_SPACE]);
    harness
        .mock_state
        .add_display(EXT, zeb_bounds(), vec![EXT_SPACE]);
    identify_displays(&harness);
    harness.mock_state.activate_display(EXT);
    harness.mock_state.set_spaces_follow_frames(true);
    spawn_columns(&harness, BUILTIN_SPACE, &[10], builtin_below_zeb(), 1024);
    spawn_columns(&harness, EXT_SPACE, &[50, 51, 52], zeb_bounds(), 960);
    harness.advance(Duration::from_secs(2));
    stack_onto_left(&mut harness, 52);
    harness.advance(Duration::from_secs(2));
    assert_eq!(
        layout_on(harness.world(), EXT_SPACE),
        (EXT, vec![vec![50], vec![51, 52]])
    );
    assert_widths_near(&harness, &[50, 51, 52], 960);
    harness
}

/// The width each column of `space`'s shown strip is taking, the target of
/// a resize still under way included.
fn column_widths(world: &mut World, space: WorkspaceId) -> Vec<i32> {
    let strip = world
        .query_filtered::<&LayoutStrip, With<SelectedVirtualMarker>>()
        .iter(world)
        .find(|strip| strip.id() == space)
        .unwrap_or_else(|| panic!("no shown strip for Space {space}"))
        .clone();
    strip
        .columns()
        .filter_map(|column| column.window_iter().next())
        .map(|top| {
            world
                .get::<crate::ecs::ResizeMarker>(top)
                .map(|resize| resize.0.x)
                .or_else(|| world.get::<crate::ecs::Bounds>(top).map(|b| b.0.x))
                .expect("a sized window")
        })
        .collect()
}

/// Every column of `space` is `expected` wide, and the columns together fit
/// the `viewport` width, both as the engine has them and as the app shows them.
#[track_caller]
fn assert_columns_fit(
    harness: &mut TestHarness,
    space: WorkspaceId,
    ids: &[WinID],
    expected: i32,
    viewport: i32,
) {
    let columns = column_widths(harness.world(), space);
    for width in &columns {
        assert!(
            (width - expected).abs() <= 2,
            "columns {columns:?} are not {expected} wide"
        );
    }
    let total: i32 = columns.iter().sum();
    assert!(
        total <= viewport,
        "columns {columns:?} take {total} of a {viewport} point display"
    );
    assert_widths_near(harness, ids, expected);
}

/// Starts each window of `ids` resizing to `target` from `from`, and keeps
/// the resize in flight, as when the app is too busy to take the write: the
/// engine has asked for `target`, and the window is still `from` wide.
fn resize_in_flight(harness: &mut TestHarness, ids: &[WinID], from: i32, target: i32) {
    for &id in ids {
        let world = harness.world();
        let entity = find_window_entity(id, world);
        let size = world.get::<crate::ecs::Bounds>(entity).expect("bounds").0;
        let viewport_width = {
            let config = world.resource::<Config>().clone();
            let display = world
                .query::<(&LayoutStrip, &ChildOf)>()
                .iter(world)
                .find_map(|(strip, parent)| strip.contains(entity).then_some(parent.parent()));
            display.and_then(|display_entity| {
                let display = world.get::<Display>(display_entity)?;
                let dock = world.get::<crate::ecs::DockPosition>(display_entity);
                Some(display.actual_display_bounds(dock, &config).width())
            })
        };
        let mut entity_mut = world.entity_mut(entity);
        entity_mut
            .insert((
                crate::ecs::Bounds(size.with_x(from)),
                crate::ecs::ResizeMarker(size.with_x(target)),
            ))
            .remove::<crate::ecs::ease::SizeEase>();
        if let Some(viewport_width) = viewport_width.filter(|&w| w > 0) {
            entity_mut.insert(crate::ecs::WidthRatio(
                f64::from(target) / f64::from(viewport_width),
            ));
        }
        harness.mock_state.update_window(id, |window| {
            window.frame.max.x = window.frame.min.x + from;
        });
    }
}

/// Lets every resize held by [`resize_in_flight`] go on.
fn release_resizes(harness: &mut TestHarness) {
    let world = harness.world();
    let held = world
        .query_filtered::<Entity, (
            With<crate::ecs::ResizeMarker>,
            Without<crate::ecs::ease::SizeEase>,
        )>()
        .iter(world)
        .collect::<Vec<_>>();
    for entity in held {
        world
            .entity_mut(entity)
            .insert(crate::ecs::ease::SizeEase::default());
    }
    harness.advance(SETTLE);
}

/// `monitor` goes, and macOS moves its Space to the built-in display, which
/// becomes the main display at the origin with `spaces`.
fn unplug_zeb(
    harness: &mut TestHarness,
    monitor: u32,
    bounds: IRect,
    spaces: Vec<WorkspaceId>,
    carried: &[WinID],
) {
    harness.world().write_message(Event::DisplayConfigured {
        display_id: monitor,
    });
    harness.advance(Duration::from_millis(20));
    harness.mock_state.remove_display(monitor);
    carry(harness, carried, bounds, builtin_alone_bounds());
    carry(
        harness,
        &[10],
        builtin_below(bounds),
        builtin_alone_bounds(),
    );
    harness
        .mock_state
        .add_display(BUILTIN, builtin_alone_bounds(), spaces);
    harness.world().write_message(Event::DisplayRemoved {
        display_id: monitor,
    });
    harness.advance(SETTLE);
}

/// `monitor` arrives as the main display with a new empty Space `space`, and
/// the built-in display moves below it with `builtin_spaces`.
fn plug_monitor(
    harness: &mut TestHarness,
    monitor: u32,
    bounds: IRect,
    space: WorkspaceId,
    builtin_spaces: Vec<WorkspaceId>,
) {
    harness.world().write_message(Event::DisplayConfigured {
        display_id: monitor,
    });
    harness.advance(Duration::from_millis(20));
    harness.mock_state.add_display(monitor, bounds, vec![space]);
    harness
        .mock_state
        .add_display(BUILTIN, builtin_below(bounds), builtin_spaces);
    carry(
        harness,
        &[10, 50, 51, 52],
        builtin_alone_bounds(),
        builtin_below(bounds),
    );
    harness
        .world()
        .write_message(Event::SpaceCreated { space_id: space });
    harness.world().write_message(Event::DisplayAdded {
        display_id: monitor,
    });
    harness.advance(Duration::from_millis(100));
    harness.mock_state.os_activate_display(monitor);
    harness.advance(SETTLE);
}

#[test]
fn half_and_half_columns_fit_each_monitor_a_transfer_gives_them_to() {
    let mut harness = half_and_half(config(
        "[options]\nportable_display_transfer = true\n[bindings]\n",
    ));
    unplug_zeb(
        &mut harness,
        EXT,
        zeb_bounds(),
        vec![EXT_SPACE, BUILTIN_SPACE],
        &[50, 51, 52],
    );
    assert_eq!(
        layout_on(harness.world(), EXT_SPACE),
        (BUILTIN, vec![vec![50], vec![51, 52]])
    );
    assert_columns_fit(&mut harness, EXT_SPACE, &[50, 51, 52], 1024, 2048);

    // The app is still 960 wide when a 27-inch monitor of the same width
    // takes the place of the first one.
    resize_in_flight(&mut harness, &[50, 51, 52], 960, 1024);
    harness.mock_state.set_display_metadata(
        MONITOR_B,
        Some("MONITOR-B-UUID"),
        Some("Monitor B"),
        false,
    );
    plug_monitor(
        &mut harness,
        MONITOR_B,
        zeb_bounds(),
        B_SPACE,
        vec![EXT_SPACE, BUILTIN_SPACE],
    );
    release_resizes(&mut harness);
    assert_eq!(
        layout_on(harness.world(), B_SPACE),
        (MONITOR_B, vec![vec![50], vec![51, 52]])
    );
    assert_columns_fit(&mut harness, B_SPACE, &[50, 51, 52], 960, 1920);

    // The 24-inch monitor at another scaling takes its place in turn.
    unplug_zeb(
        &mut harness,
        MONITOR_B,
        zeb_bounds(),
        vec![B_SPACE, EXT_SPACE, BUILTIN_SPACE],
        &[50, 51, 52],
    );
    assert_columns_fit(&mut harness, B_SPACE, &[50, 51, 52], 1024, 2048);
    harness.mock_state.set_display_metadata(
        MONITOR_C,
        Some("MONITOR-C-UUID"),
        Some("Monitor C"),
        false,
    );
    plug_monitor(
        &mut harness,
        MONITOR_C,
        monitor_c_scaled(),
        C_SPACE,
        vec![B_SPACE, EXT_SPACE, BUILTIN_SPACE],
    );
    assert_eq!(
        layout_on(harness.world(), C_SPACE),
        (MONITOR_C, vec![vec![50], vec![51, 52]])
    );
    assert_columns_fit(&mut harness, C_SPACE, &[50, 51, 52], 864, 1728);
    assert_reachable(harness.world());
}

#[test]
fn half_and_half_columns_fit_their_monitor_when_it_returns_during_a_resize() {
    let mut harness = half_and_half(Config::default());
    unplug_zeb(
        &mut harness,
        EXT,
        zeb_bounds(),
        vec![EXT_SPACE, BUILTIN_SPACE],
        &[50, 51, 52],
    );
    assert_columns_fit(&mut harness, EXT_SPACE, &[50, 51, 52], 1024, 2048);

    // The app is still 960 wide when the monitor returns. macOS leaves its
    // Space on the built-in display and gives it a new one.
    resize_in_flight(&mut harness, &[50, 51, 52], 960, 1024);
    plug_monitor(
        &mut harness,
        EXT,
        zeb_bounds(),
        NEW_BUILTIN_SPACE,
        vec![EXT_SPACE, BUILTIN_SPACE],
    );
    release_resizes(&mut harness);

    assert_eq!(
        layout_on(harness.world(), NEW_BUILTIN_SPACE),
        (EXT, vec![vec![50], vec![51, 52]])
    );
    assert_columns_fit(&mut harness, NEW_BUILTIN_SPACE, &[50, 51, 52], 960, 1920);
    assert_reachable(harness.world());
}

/// macOS gives the 27-inch monitor a new resolution or scaling in place: the
/// display keeps its id and Space, and only its size changes.
fn rescale_zeb(harness: &mut TestHarness, bounds: IRect) {
    harness.mock_state.set_display_bounds(EXT, bounds);
    harness
        .mock_state
        .set_display_bounds(BUILTIN, builtin_below(bounds));
    carry(harness, &[10], builtin_below_zeb(), builtin_below(bounds));
    harness
        .world()
        .write_message(Event::DisplayResized { display_id: EXT });
    harness.advance(SETTLE);
}

#[test]
fn half_and_half_columns_rescale_once_when_their_display_changes_scaling() {
    let mut harness = half_and_half(Config::default());

    rescale_zeb(&mut harness, monitor_c_scaled());
    assert_eq!(
        layout_on(harness.world(), EXT_SPACE),
        (EXT, vec![vec![50], vec![51, 52]])
    );
    assert_columns_fit(&mut harness, EXT_SPACE, &[50, 51, 52], 864, 1728);
    assert_widths_near(&harness, &[10], 1024);

    rescale_zeb(&mut harness, zeb_bounds());
    assert_columns_fit(&mut harness, EXT_SPACE, &[50, 51, 52], 960, 1920);
    assert_widths_near(&harness, &[10], 1024);
    assert_reachable(harness.world());
}

const SWAP_DISPLAYS: &str = r#"
[options]
display_layout_policy = "rules"
[bindings]
[windows.w10]
title = "^Window 10$"
display = "external"
[windows.w50]
title = "^Window 50$"
display = "built-in"
"#;

#[test]
fn a_rule_moves_a_window_at_the_width_it_is_resizing_to() {
    let mut harness = two_displays();
    harness.world().insert_resource(config(SWAP_DISPLAYS));
    // Window 10 is resizing to half the built-in display, and window 50 to
    // half the external display, when a display change applies the rules.
    resize_in_flight(&mut harness, &[10], 956, builtin_bounds().width() / 2);
    resize_in_flight(&mut harness, &[50], 1024, ext_bounds().width() / 2);
    harness
        .world()
        .write_message(Event::DisplayConfigured { display_id: EXT });
    harness.advance(SETTLE);
    release_resizes(&mut harness);

    let world = harness.world();
    assert_eq!(display_of(world, 10), EXT);
    assert_eq!(display_of(world, 50), BUILTIN);
    assert_widths_near(&harness, &[10], ext_bounds().width() / 2);
    assert_widths_near(&harness, &[50], builtin_bounds().width() / 2);
    assert_reachable(harness.world());
}

#[test]
fn a_window_macos_moves_to_a_wider_display_keeps_its_share_of_the_display() {
    let mut harness = half_and_half(Config::default());
    // The window menu's "Move to Built-in Retina Display" moves window 50
    // into the built-in display's Space, at the width it had.
    harness
        .mock_state
        .update_window(50, |window| window.workspace_id = BUILTIN_SPACE);
    let origin = builtin_below_zeb().min + IVec2::new(200, TEST_MENUBAR_HEIGHT);
    harness.mock_state.os_move_window(50, origin);
    harness.advance(SETTLE);

    assert_eq!(
        layout_on(harness.world(), BUILTIN_SPACE),
        (BUILTIN, vec![vec![10], vec![50]])
    );
    assert_widths_near(&harness, &[50], 1024);
    assert_eq!(
        layout_on(harness.world(), EXT_SPACE),
        (EXT, vec![vec![51, 52]])
    );
    assert_widths_near(&harness, &[51, 52], 960);
    assert_reachable(harness.world());
}

#[test]
fn a_width_set_while_unplugged_gives_way_to_the_width_the_monitor_had() {
    let mut harness = half_and_half(Config::default());
    unplug_zeb(
        &mut harness,
        EXT,
        zeb_bounds(),
        vec![EXT_SPACE, BUILTIN_SPACE],
        &[50, 51, 52],
    );
    let entity = find_window_entity(50, harness.world());
    let world = harness.world();
    let size = world.get::<crate::ecs::Bounds>(entity).expect("bounds").0;
    crate::ecs::SpawnCommandsExt::resize_entity(&mut world.commands(), entity, size.with_x(614));
    harness.advance(SETTLE);
    assert_widths_near(&harness, &[50], 614);

    // macOS gives the monitor back its own Space, with the windows.
    harness
        .world()
        .write_message(Event::DisplayConfigured { display_id: EXT });
    harness.advance(Duration::from_millis(20));
    harness
        .mock_state
        .add_display(EXT, zeb_bounds(), vec![EXT_SPACE]);
    harness
        .mock_state
        .add_display(BUILTIN, builtin_below_zeb(), vec![BUILTIN_SPACE]);
    carry(
        &harness,
        &[50, 51, 52],
        builtin_alone_bounds(),
        zeb_bounds(),
    );
    carry(&harness, &[10], builtin_alone_bounds(), builtin_below_zeb());
    harness
        .world()
        .write_message(Event::DisplayAdded { display_id: EXT });
    harness.advance(Duration::from_millis(100));
    harness.mock_state.os_activate_display(EXT);
    // The first pass of the burst already gives the windows their widths,
    // with no detour through the share window 50 had while unplugged.
    harness.advance(Duration::from_millis(500));
    assert_columns_fit(&mut harness, EXT_SPACE, &[50, 51, 52], 960, 1920);
    harness.advance(SETTLE);

    assert_eq!(
        layout_on(harness.world(), EXT_SPACE),
        (EXT, vec![vec![50], vec![51, 52]])
    );
    assert_columns_fit(&mut harness, EXT_SPACE, &[50, 51, 52], 960, 1920);
    assert_reachable(harness.world());
}

#[test]
fn a_width_that_already_matches_stays_when_the_monitor_returns_on_the_final_pass() {
    let mut harness = half_and_half(Config::default());
    unplug_zeb(
        &mut harness,
        EXT,
        zeb_bounds(),
        vec![EXT_SPACE, BUILTIN_SPACE],
        &[50, 51, 52],
    );
    // A width command sets window 50 to the width it had on the monitor.
    let entity = find_window_entity(50, harness.world());
    let world = harness.world();
    let size = world.get::<crate::ecs::Bounds>(entity).expect("bounds").0;
    crate::ecs::SpawnCommandsExt::resize_entity(&mut world.commands(), entity, size.with_x(960));
    harness.advance(SETTLE);
    assert_widths_near(&harness, &[50], 960);

    // The first pass of the burst still finds the monitor absent.
    harness
        .world()
        .write_message(Event::DisplayConfigured { display_id: EXT });
    harness.advance(Duration::from_millis(500));
    // macOS lists the monitor before the final pass, and gives it back its
    // own Space, with the windows.
    harness
        .mock_state
        .add_display(EXT, zeb_bounds(), vec![EXT_SPACE]);
    harness
        .mock_state
        .add_display(BUILTIN, builtin_below_zeb(), vec![BUILTIN_SPACE]);
    carry(
        &harness,
        &[50, 51, 52],
        builtin_alone_bounds(),
        zeb_bounds(),
    );
    carry(&harness, &[10], builtin_alone_bounds(), builtin_below_zeb());
    harness.advance(SETTLE);

    assert_eq!(
        layout_on(harness.world(), EXT_SPACE),
        (EXT, vec![vec![50], vec![51, 52]])
    );
    assert_columns_fit(&mut harness, EXT_SPACE, &[50, 51, 52], 960, 1920);
    assert_reachable(harness.world());
}

#[test]
fn a_monitor_that_goes_during_a_resize_comes_back_with_the_new_width() {
    let mut harness = half_and_half(Config::default());
    // A width command asked for a third of the monitor, and the app is still
    // 960 wide when the monitor goes.
    resize_in_flight(&mut harness, &[50], 960, 640);
    unplug_zeb(
        &mut harness,
        EXT,
        zeb_bounds(),
        vec![EXT_SPACE, BUILTIN_SPACE],
        &[50, 51, 52],
    );
    release_resizes(&mut harness);
    assert_widths_near(&harness, &[50], 683);

    plug_monitor(
        &mut harness,
        EXT,
        zeb_bounds(),
        NEW_BUILTIN_SPACE,
        vec![EXT_SPACE, BUILTIN_SPACE],
    );
    assert_eq!(
        layout_on(harness.world(), NEW_BUILTIN_SPACE),
        (EXT, vec![vec![50], vec![51, 52]])
    );
    assert_widths_near(&harness, &[50], 640);
    assert_widths_near(&harness, &[51, 52], 960);
    assert_reachable(harness.world());
}

#[test]
fn a_space_that_leaves_the_builtin_display_as_it_changes_scaling_keeps_its_share() {
    let mut harness = half_and_half(config(KEEP));
    // In one scan, the built-in display takes a scaling with less space, and
    // macOS moves its Space to the 27-inch monitor.
    let scaled = IRect::new(0, 1080, 1800, 2250);
    harness.world().write_message(Event::DisplayConfigured {
        display_id: BUILTIN,
    });
    harness.advance(Duration::from_millis(20));
    harness
        .mock_state
        .add_display(BUILTIN, scaled, vec![NEW_BUILTIN_SPACE]);
    harness
        .mock_state
        .add_display(EXT, zeb_bounds(), vec![EXT_SPACE, BUILTIN_SPACE]);
    carry(&harness, &[10], builtin_below_zeb(), zeb_bounds());
    harness.world().write_message(Event::SpaceCreated {
        space_id: NEW_BUILTIN_SPACE,
    });
    harness.world().write_message(Event::DisplayResized {
        display_id: BUILTIN,
    });
    harness.advance(SETTLE);

    assert_eq!(
        layout_on(harness.world(), BUILTIN_SPACE),
        (EXT, vec![vec![10]])
    );
    assert_widths_near(&harness, &[10], 960);
    assert_reachable(harness.world());
}

// A window that opens again, after its app quit or the window closed, goes to
// the display its rule names while the displays stay as they are.

const OPEN_ON_EXTERNAL: &str = r#"
[options]
[bindings]
[windows.reopened]
title = '^Window 6[0-9]$'
display = "external"
"#;

/// `half_and_half`, with `OPEN_ON_EXTERNAL` and `active` the active display.
fn reopen_harness(active: u32) -> TestHarness {
    let mut harness = half_and_half(config(OPEN_ON_EXTERNAL));
    harness.mock_state.activate_display(active);
    harness.advance(Duration::from_secs(1));
    harness
}

/// The frontmost app opens window `id` on the built-in display, at the frame
/// it had before, in `space`, and focuses it.
fn open_on_builtin(harness: &mut TestHarness, id: WinID, space: WorkspaceId, size: Size) {
    let origin = builtin_below_zeb().min + IVec2::new(100, TEST_MENUBAR_HEIGHT);
    let window = harness.mock_state.spawn_window(
        TEST_PROCESS_ID,
        space,
        id,
        IRect::from_corners(origin, origin + size),
    );
    harness.mock_state.focus_window_unreported(id);
    harness
        .world()
        .trigger(crate::ecs::SpawnWindowTrigger(vec![window]));
}

/// Window `id` is in a strip of the 27-inch monitor, in its Space, and fully
/// on screen there.
#[track_caller]
fn assert_shown_on_zeb(harness: &mut TestHarness, id: WinID) {
    assert_eq!(display_of(harness.world(), id), EXT, "window {id}'s strip");
    assert_eq!(
        harness.mock_state.space_of(id),
        EXT_SPACE,
        "window {id}'s Space"
    );
    let frame = harness.mock_state.ax_frame(id);
    let display = zeb_bounds();
    assert!(
        frame.min.x >= display.min.x && frame.max.x <= display.max.x,
        "window {id} at {frame:?} is not fully on the 27-inch monitor"
    );
    assert!(
        display.contains(frame.center()),
        "window {id} at {frame:?} is not on the 27-inch monitor"
    );
}

#[test]
fn a_reopened_window_goes_to_its_full_inactive_display_and_stays_there() {
    let mut harness = reopen_harness(BUILTIN);
    open_on_builtin(&mut harness, 60, BUILTIN_SPACE, Size::new(800, 900));
    harness.advance(Duration::from_secs(2));
    assert_shown_on_zeb(&mut harness, 60);

    // T3 Code closes and opens its window again, then puts it back on the
    // display it opened on 200 ms after the engine moved it.
    harness.mock_state.os_close_window(60);
    harness.advance(Duration::from_secs(1));
    open_on_builtin(&mut harness, 61, BUILTIN_SPACE, Size::new(800, 900));
    harness.advance(Duration::from_millis(200));
    let snapped = builtin_below_zeb().min + IVec2::new(100, TEST_MENUBAR_HEIGHT);
    harness
        .mock_state
        .update_window(61, |window| window.workspace_id = BUILTIN_SPACE);
    harness.mock_state.os_move_window(61, snapped);
    harness.advance(SETTLE);

    assert_shown_on_zeb(&mut harness, 61);
    assert_eq!(
        layout_on(harness.world(), EXT_SPACE),
        (EXT, vec![vec![50], vec![51, 52], vec![61]])
    );
    assert_reachable(harness.world());
}

#[test]
fn a_window_put_in_the_active_strip_moves_onto_its_rule_display() {
    let mut harness = TestHarness::new().with_config(config(OPEN_ON_EXTERNAL));
    harness
        .mock_state
        .add_display(BUILTIN, builtin_below_zeb(), vec![BUILTIN_SPACE]);
    harness
        .mock_state
        .add_display(EXT, zeb_bounds(), vec![EXT_SPACE]);
    identify_displays(&harness);
    harness.mock_state.activate_display(EXT);
    harness.mock_state.set_spaces_follow_frames(true);
    spawn_columns(&harness, BUILTIN_SPACE, &[10], builtin_below_zeb(), 1024);
    harness.advance(Duration::from_secs(2));

    // macOS has yet to list the new window in a Space, so the engine puts
    // it in the active strip, on the empty 27-inch monitor, while its frame
    // is still on the built-in display.
    open_on_builtin(&mut harness, 62, 0, Size::new(800, 900));
    harness.advance(Duration::from_millis(100));
    // macOS then lists the window in the Space of the display its frame is
    // on, unless a frame write already moved it to the 27-inch monitor.
    harness.mock_state.update_window(62, |window| {
        if window.workspace_id == 0 {
            window.workspace_id = BUILTIN_SPACE;
        }
    });
    harness.advance(Duration::from_millis(100));
    // The app puts the window back on the display it opened on.
    let snapped = builtin_below_zeb().min + IVec2::new(100, TEST_MENUBAR_HEIGHT);
    harness
        .mock_state
        .update_window(62, |window| window.workspace_id = BUILTIN_SPACE);
    harness.mock_state.os_move_window(62, snapped);
    harness.advance(SETTLE);

    assert_shown_on_zeb(&mut harness, 62);
    assert_eq!(
        layout_on(harness.world(), BUILTIN_SPACE),
        (BUILTIN, vec![vec![10]])
    );
    assert_reachable(harness.world());
}

#[test]
fn a_window_waiting_for_its_level_check_goes_to_its_rule_display() {
    for (id, sized) in [(63, true), (64, false)] {
        let mut harness = reopen_harness(BUILTIN);
        if sized {
            // A window without a full-screen button can be a
            // Picture-in-Picture window, so it waits for its level check.
            open_on_builtin(&mut harness, id, BUILTIN_SPACE, Size::new(800, 900));
            harness
                .mock_state
                .update_window(id, |window| window.traits.no_full_screen_button = true);
        } else {
            // A window that opens without a size waits for its level check.
            open_on_builtin(&mut harness, id, BUILTIN_SPACE, Size::ZERO);
        }
        harness.advance(Duration::from_millis(100));
        if !sized {
            harness.mock_state.update_window(id, |window| {
                window.frame.max = window.frame.min + Size::new(800, 900);
            });
        }
        // A native read during the wait finds the window in the built-in
        // display's Space.
        harness
            .world()
            .resource_mut::<crate::ecs::native_membership::NativeMembership>()
            .request(crate::ecs::native_membership::NativeScope::EverySpace);
        harness.advance(Duration::from_millis(300));
        let entity = find_window_entity(id, harness.world());
        let world = harness.world();
        assert!(
            !world
                .query::<&LayoutStrip>()
                .iter(world)
                .any(|strip| strip.contains(entity)),
            "window {id} waits for its level check outside every strip"
        );
        harness.advance(SETTLE);

        assert_shown_on_zeb(&mut harness, id);
        assert_reachable(harness.world());
    }
}

const BACKGROUND_TO_EXTERNAL: &str = r#"
[options]
[bindings]
[windows.background]
title = '^Window 65$'
display = "external"
"#;

/// The 27-inch monitor, the active display, shows the focused full-width
/// window 50 of the frontmost app. The built-in display below it shows that
/// app's window 10.
fn focused_full_width_on_zeb(config: Config) -> TestHarness {
    let mut harness = TestHarness::new().with_config(config);
    harness
        .mock_state
        .add_display(BUILTIN, builtin_below_zeb(), vec![BUILTIN_SPACE]);
    harness
        .mock_state
        .add_display(EXT, zeb_bounds(), vec![EXT_SPACE]);
    identify_displays(&harness);
    harness.mock_state.activate_display(EXT);
    harness.mock_state.set_spaces_follow_frames(true);
    spawn_columns(&harness, BUILTIN_SPACE, &[10], builtin_below_zeb(), 1024);
    spawn_columns(&harness, EXT_SPACE, &[50], zeb_bounds(), 1920);
    harness.advance(Duration::from_secs(2));
    harness.mock_state.focus_window(50);
    harness.advance(Duration::from_secs(1));
    assert_focused!(harness.world(), 50);
    assert_shown_on_zeb(&mut harness, 50);
    harness
}

/// An app in the background opens the full-width window `id` on the
/// built-in display. Returns the app's process id.
fn open_in_background(harness: &mut TestHarness, id: WinID) -> i32 {
    let pid = TEST_PROCESS_ID + 1;
    harness
        .mock_state
        .spawn_app(pid, "com.test.background", "Background");
    harness
        .mock_state
        .update_app(pid, |app| app.is_frontmost = false);
    let app = harness.mock_state.create_application(pid);
    harness.world().spawn(app);
    let origin = builtin_below_zeb().min + IVec2::new(0, TEST_MENUBAR_HEIGHT);
    let window = harness.mock_state.spawn_window(
        pid,
        BUILTIN_SPACE,
        id,
        IRect::from_corners(origin, builtin_below_zeb().max),
    );
    harness
        .world()
        .trigger(crate::ecs::SpawnWindowTrigger(vec![window]));
    harness.advance(SETTLE);
    pid
}

#[test]
fn a_window_a_rule_routes_to_the_active_display_keeps_the_focused_window_in_view() {
    let mut harness = focused_full_width_on_zeb(config(BACKGROUND_TO_EXTERNAL));
    let pid = open_in_background(&mut harness, 65);

    assert_eq!(
        layout_on(harness.world(), EXT_SPACE),
        (EXT, vec![vec![50], vec![65]]),
        "window 65 joins the strip of the 27-inch monitor"
    );
    assert_focused!(harness.world(), 50);
    assert_shown_on_zeb(&mut harness, 50);

    // Window 65 waits past the monitor's edge, and comes into view there, in
    // the monitor's Space, once it takes focus.
    harness.mock_state.activate_app(pid);
    harness.mock_state.focus_window(65);
    harness.advance(SETTLE);
    assert_focused!(harness.world(), 65);
    assert_shown_on_zeb(&mut harness, 65);
    assert_reachable(harness.world());
}

#[test]
fn a_window_a_rule_puts_first_on_the_active_display_keeps_the_focused_window_in_view() {
    let mut harness = focused_full_width_on_zeb(config(
        r#"
[options]
[bindings]
[windows.background]
title = '^Window 66$'
display = "external"
index = 0
"#,
    ));
    open_in_background(&mut harness, 66);

    assert_eq!(
        layout_on(harness.world(), EXT_SPACE),
        (EXT, vec![vec![66], vec![50]]),
        "window 66 takes the first column of the 27-inch monitor"
    );
    assert_focused!(harness.world(), 50);
    assert_shown_on_zeb(&mut harness, 50);
    assert_reachable(harness.world());
}

#[test]
fn a_reloaded_rule_that_moves_another_window_of_the_focused_app_keeps_the_focused_window_in_view() {
    for (index, expected) in [
        ("", vec![vec![50], vec![10]]),
        ("index = 0", vec![vec![10], vec![50]]),
    ] {
        let mut harness = focused_full_width_on_zeb(config("[options]\n[bindings]\n"));
        let rules = config(&format!(
            r#"
[options]
[bindings]
[windows.w10]
title = '^Window 10$'
display = "external"
{index}
"#
        ));
        rules.mark_reloaded();
        harness.world().insert_resource(rules);
        harness.advance(SETTLE);

        assert_eq!(
            layout_on(harness.world(), EXT_SPACE),
            (EXT, expected),
            "window 10 joins the strip of the 27-inch monitor ({index:?})"
        );
        assert_focused!(harness.world(), 50);
        assert_shown_on_zeb(&mut harness, 50);
        assert_reachable(harness.world());
    }
}

#[test]
fn a_reloaded_rule_that_moves_a_maximized_window_first_keeps_the_focused_window_in_view() {
    let mut harness = focused_full_width_on_zeb(config("[options]\n[bindings]\n"));
    harness.mock_state.activate_display(BUILTIN);
    harness.mock_state.focus_window(10);
    harness.advance(Duration::from_secs(1));
    harness.run(vec![Event::Command {
        command: crate::commands::Command::Window(crate::commands::Operation::Maximize),
    }]);
    harness.advance(Duration::from_secs(1));
    harness.mock_state.activate_display(EXT);
    harness.mock_state.focus_window(50);
    harness.advance(Duration::from_secs(1));
    assert_focused!(harness.world(), 50);

    let rules = config(
        r#"
[options]
[bindings]
[windows.w10]
title = '^Window 10$'
display = "external"
index = 0
width = 0.5
"#,
    );
    rules.mark_reloaded();
    harness.world().insert_resource(rules);
    harness.advance(SETTLE);

    assert_eq!(
        layout_on(harness.world(), EXT_SPACE),
        (EXT, vec![vec![10], vec![50]])
    );
    assert_focused!(harness.world(), 50);
    assert_shown_on_zeb(&mut harness, 50);
    assert_reachable(harness.world());
}

/// Enters native macOS fullscreen for `window_id` on `display_id` into `fs_space`.
fn enter_native_fullscreen(
    harness: &mut TestHarness,
    display_id: u32,
    bounds: IRect,
    window_id: WinID,
    fs_space: WorkspaceId,
) {
    harness.mock_state.update_window(window_id, |window| {
        window.workspace_id = fs_space;
        window.is_full_screen = true;
        window.frame = bounds;
    });
    harness
        .mock_state
        .activate_workspace(display_id, fs_space, true);
    harness.world().write_message(Event::SpaceChanged);
    harness.advance(Duration::from_millis(200));

    let entity = find_window_entity(window_id, harness.world());
    let has_fs = harness
        .world()
        .query::<(&LayoutStrip, Option<&crate::ecs::NativeFullscreenMarker>)>()
        .iter(harness.world())
        .any(|(strip, marker)| {
            strip.id() == fs_space && marker.is_some() && strip.contains(entity)
        });
    assert!(
        has_fs,
        "window {window_id} should move into NativeFullscreenMarker strip {fs_space}"
    );
}

#[test]
fn native_fullscreen_unplug_keeps_fullscreen_window_untouched_and_desktop_windows_reachable() {
    const FS_SPACE: WorkspaceId = 900;
    let mut harness = two_displays();
    enter_native_fullscreen(&mut harness, EXT, ext_bounds(), 53, FS_SPACE);
    assert_eq!(
        layout_on(harness.world(), EXT_SPACE),
        (EXT, vec![vec![50], vec![51, 52]])
    );

    // Unplug EXT while it shows FS_SPACE: macOS moves EXT_SPACE and FS_SPACE to BUILTIN
    // (destroying BUILTIN_SPACE as seen on a physical cable unplug), keeps 53 fullscreen at
    // builtin_alone_bounds, and fires SpaceChanged before reconcile_displays removes EXT.
    harness
        .world()
        .write_message(Event::DisplayConfigured { display_id: EXT });
    harness.advance(Duration::from_millis(20));
    harness.mock_state.remove_display(EXT);
    carry(
        &harness,
        &[50, 51, 52],
        ext_bounds(),
        builtin_alone_bounds(),
    );
    carry(
        &harness,
        &[10, 11, 12],
        builtin_bounds(),
        builtin_alone_bounds(),
    );
    harness.mock_state.update_window(53, |window| {
        window.frame = builtin_alone_bounds();
    });
    for id in [10, 11, 12] {
        harness
            .mock_state
            .update_window(id, |window| window.workspace_id = EXT_SPACE);
    }
    harness.world().write_message(Event::SpaceDestroyed {
        space_id: BUILTIN_SPACE,
    });
    harness
        .mock_state
        .add_display(BUILTIN, builtin_alone_bounds(), vec![EXT_SPACE, FS_SPACE]);
    harness.world().write_message(Event::SpaceDestroyed {
        space_id: BUILTIN_EMPTY_SPACE,
    });
    // Early SpaceChanged while ActiveDisplayMarker still points to the removed EXT display.
    harness.world().write_message(Event::SpaceChanged);
    harness
        .world()
        .write_message(Event::DisplayRemoved { display_id: EXT });
    harness.advance(SETTLE);

    // The native fullscreen window must never be resized to tiled viewport height or repositioned.
    let fs_entity = find_window_entity(53, harness.world());
    let fs_frame = harness
        .world()
        .get::<Window>(fs_entity)
        .expect("fullscreen window")
        .frame();
    assert_eq!(
        fs_frame,
        builtin_alone_bounds(),
        "unplugging display must not rewrite native fullscreen window bounds (causes jitter)"
    );
    assert!(
        harness
            .world()
            .get::<crate::ecs::VerifyWindowSize>(fs_entity)
            .is_none(),
        "native fullscreen window must not receive VerifyWindowSize"
    );
    assert!(
        harness
            .world()
            .get::<crate::ecs::RepositionMarker>(fs_entity)
            .is_none(),
        "native fullscreen window must not receive RepositionMarker"
    );
    assert_reachable(harness.world());
}

/// Unplugs EXT after `53` entered native fullscreen on `fs_space`: macOS destroys `EXT_SPACE`,
/// moves desktop windows `[50, 51, 52]` into `BUILTIN_SPACE`, and carries `fs_space` onto `BUILTIN`.
fn unplug_external_with_fullscreen(harness: &mut TestHarness, fs_space: WorkspaceId) {
    harness
        .world()
        .write_message(Event::DisplayConfigured { display_id: EXT });
    harness.advance(Duration::from_millis(20));
    harness.mock_state.remove_display(EXT);
    carry(harness, &[50, 51, 52], ext_bounds(), builtin_alone_bounds());
    carry(
        harness,
        &[10, 11, 12],
        builtin_bounds(),
        builtin_alone_bounds(),
    );
    harness.mock_state.update_window(53, |window| {
        window.frame = builtin_alone_bounds();
    });
    for id in [50, 51, 52] {
        harness
            .mock_state
            .update_window(id, |window| window.workspace_id = BUILTIN_SPACE);
    }
    harness.world().write_message(Event::SpaceDestroyed {
        space_id: EXT_SPACE,
    });
    harness.mock_state.add_display(
        BUILTIN,
        builtin_alone_bounds(),
        vec![BUILTIN_SPACE, fs_space],
    );
    harness.world().write_message(Event::SpaceDestroyed {
        space_id: BUILTIN_EMPTY_SPACE,
    });
    harness
        .world()
        .write_message(Event::DisplayRemoved { display_id: EXT });
    harness.advance(SETTLE);
}

#[test]
fn native_fullscreen_replug_defers_home_restore_and_reattaches_window_on_exit() {
    const FS_SPACE: WorkspaceId = 901;
    const NEW_EXT_SPACE: WorkspaceId = 1500;
    let mut harness = two_displays();
    enter_native_fullscreen(&mut harness, EXT, ext_bounds(), 53, FS_SPACE);
    unplug_external_with_fullscreen(&mut harness, FS_SPACE);
    assert_reachable(harness.world());

    // Replug EXT while macOS still shows FS_SPACE on EXT (and creates NEW_EXT_SPACE behind it).
    harness
        .world()
        .write_message(Event::DisplayConfigured { display_id: EXT });
    harness.advance(Duration::from_millis(20));
    harness
        .mock_state
        .add_display(EXT, ext_bounds(), vec![NEW_EXT_SPACE, FS_SPACE]);
    harness.mock_state.activate_workspace(EXT, FS_SPACE, true);
    harness
        .mock_state
        .add_display(BUILTIN, builtin_bounds(), vec![BUILTIN_SPACE]);
    carry(
        &harness,
        &[10, 11, 12, 50, 51, 52],
        builtin_alone_bounds(),
        builtin_bounds(),
    );
    harness.mock_state.update_window(53, |window| {
        window.frame = ext_bounds();
    });
    harness.world().write_message(Event::SpaceCreated {
        space_id: NEW_EXT_SPACE,
    });
    harness
        .world()
        .write_message(Event::DisplayAdded { display_id: EXT });
    harness.advance(Duration::from_millis(100));
    harness.mock_state.os_activate_display(EXT);
    harness.advance(SETTLE);

    // Exit native fullscreen on EXT: macOS switches EXT to NEW_EXT_SPACE, moves 53 there,
    // and destroys FS_SPACE. EXT_SPACE no longer exists!
    harness.mock_state.update_window(53, |window| {
        window.workspace_id = NEW_EXT_SPACE;
        window.is_full_screen = false;
        window.frame = IRect::new(0, TEST_MENUBAR_HEIGHT, WIDTH, TEST_MENUBAR_HEIGHT + HEIGHT);
    });
    harness
        .mock_state
        .activate_workspace(EXT, NEW_EXT_SPACE, false);
    harness
        .world()
        .write_message(Event::SpaceDestroyed { space_id: FS_SPACE });
    harness.world().write_message(Event::SpaceChanged);
    harness.advance(SETTLE);

    assert_reachable(harness.world());
    let (ext_disp, ext_cols) = layout_on(harness.world(), NEW_EXT_SPACE);
    assert_eq!(ext_disp, EXT);
    let ext_windows: Vec<WinID> = ext_cols.iter().flatten().copied().collect();
    assert!(
        ext_windows.contains(&53),
        "exiting fullscreen must re-attach window 53 to EXT's live desktop strip, got {ext_cols:?}"
    );
    assert!(
        ext_windows.contains(&50) && ext_windows.contains(&51) && ext_windows.contains(&52),
        "deferred DisplayHomes must restore EXT's windows [50, 51, 52] once fullscreen exits, got {ext_cols:?}"
    );
    assert_eq!(
        layout_on(harness.world(), BUILTIN_SPACE),
        (BUILTIN, vec![vec![10], vec![11, 12]]),
        "BUILTIN keeps only its own windows after EXT's deferred home restores"
    );
}

#[test]
fn native_fullscreen_exit_while_original_display_unplugged_reattaches_to_remaining_display() {
    const FS_SPACE: WorkspaceId = 902;
    let mut harness = two_displays();
    enter_native_fullscreen(&mut harness, EXT, ext_bounds(), 53, FS_SPACE);
    unplug_external_with_fullscreen(&mut harness, FS_SPACE);

    // Exit native fullscreen while EXT is still unplugged.
    harness.mock_state.update_window(53, |window| {
        window.workspace_id = BUILTIN_SPACE;
        window.is_full_screen = false;
        window.frame = IRect::new(0, TEST_MENUBAR_HEIGHT, WIDTH, TEST_MENUBAR_HEIGHT + HEIGHT);
    });
    harness
        .mock_state
        .activate_workspace(BUILTIN, BUILTIN_SPACE, false);
    harness
        .world()
        .write_message(Event::SpaceDestroyed { space_id: FS_SPACE });
    harness.world().write_message(Event::SpaceChanged);
    harness.advance(SETTLE);

    assert_reachable(harness.world());
    let (disp, cols) = layout_on(harness.world(), BUILTIN_SPACE);
    assert_eq!(disp, BUILTIN);
    assert!(
        cols.iter().flatten().any(|&id| id == 53),
        "exiting fullscreen while original display is unplugged must attach 53 to BUILTIN_SPACE, got {cols:?}"
    );
}

#[test]
fn native_fullscreen_exit_skips_orphaned_original_strip() {
    const FS_SPACE: WorkspaceId = 903;
    let mut harness = two_displays();
    enter_native_fullscreen(&mut harness, EXT, ext_bounds(), 53, FS_SPACE);

    // Simulate EXT_SPACE still existing in ECS as an orphan (detached from any Display)
    // while FS_SPACE was reparented to BUILTIN.
    let builtin_entity = harness
        .world()
        .query::<(Entity, &Display)>()
        .iter(harness.world())
        .find_map(|(e, d)| (d.id() == BUILTIN).then_some(e))
        .expect("builtin display");
    let ext_strip = harness
        .world()
        .query::<(Entity, &LayoutStrip)>()
        .iter(harness.world())
        .find_map(|(e, s)| (s.id() == EXT_SPACE).then_some(e))
        .expect("ext strip");
    let fs_strip = harness
        .world()
        .query::<(Entity, &LayoutStrip)>()
        .iter(harness.world())
        .find_map(|(e, s)| (s.id() == FS_SPACE).then_some(e))
        .expect("fs strip");
    harness.world().entity_mut(ext_strip).remove::<ChildOf>();
    harness
        .world()
        .entity_mut(fs_strip)
        .insert(ChildOf(builtin_entity));

    harness.mock_state.update_window(53, |window| {
        window.workspace_id = BUILTIN_SPACE;
        window.is_full_screen = false;
    });
    harness
        .mock_state
        .activate_workspace(BUILTIN, BUILTIN_SPACE, false);
    harness
        .world()
        .write_message(Event::SpaceDestroyed { space_id: FS_SPACE });
    harness.world().write_message(Event::SpaceChanged);
    harness.advance(Duration::from_secs(1));

    let entity_53 = find_window_entity(53, harness.world());
    let in_orphan = harness
        .world()
        .get::<LayoutStrip>(ext_strip)
        .is_some_and(|s| s.contains(entity_53));
    assert!(
        !in_orphan,
        "exiting fullscreen must not re-insert window 53 into an orphaned strip"
    );
    let (disp, cols) = layout_on(harness.world(), BUILTIN_SPACE);
    assert_eq!(disp, BUILTIN);
    assert!(
        cols.iter().flatten().any(|&id| id == 53),
        "window 53 must attach to BUILTIN_SPACE instead of the orphaned strip, got {cols:?}"
    );
}
