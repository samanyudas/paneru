use std::time::Duration;

use super::placement::*;
use super::*;
use crate::ecs::{LayoutPosition, Position, RepositionMarker, Scrolling, WidthAnchor};
use crate::manager::Origin;
use bevy::ecs::entity::EntityHashMap;
use bevy::prelude::*;

fn harness_with_orphaned_display() -> crate::tests::TestHarness {
    use std::time::Duration;

    use crate::events::Event;
    use crate::tests::{
        EXT_DISPLAY_HEIGHT, EXT_DISPLAY_ID, EXT_DISPLAY_WIDTH, EXT_WORKSPACE_ID,
        TEST_DISPLAY_HEIGHT, TEST_DISPLAY_ID, TEST_DISPLAY_WIDTH, TEST_WORKSPACE_ID, TestHarness,
    };

    let mut harness = TestHarness::new()
        .with_display(
            EXT_DISPLAY_ID,
            IRect::new(0, -EXT_DISPLAY_HEIGHT, EXT_DISPLAY_WIDTH, 0),
            vec![EXT_WORKSPACE_ID],
        )
        .with_workspace_window(100, EXT_WORKSPACE_ID, |_| {})
        .with_window(0, |_| {});
    // Make the external display active, matching a disconnection while
    // one of its windows is focused.
    harness.mock_state.remove_display(TEST_DISPLAY_ID);
    harness.mock_state.remove_display(EXT_DISPLAY_ID);
    harness.mock_state.add_display(
        EXT_DISPLAY_ID,
        IRect::new(0, -EXT_DISPLAY_HEIGHT, EXT_DISPLAY_WIDTH, 0),
        vec![EXT_WORKSPACE_ID],
    );
    harness.mock_state.add_display(
        TEST_DISPLAY_ID,
        IRect::new(0, 0, TEST_DISPLAY_WIDTH, TEST_DISPLAY_HEIGHT),
        vec![TEST_WORKSPACE_ID],
    );
    harness.advance(Duration::from_millis(500));

    harness.mock_state.remove_display(EXT_DISPLAY_ID);
    harness
        .world()
        .write_message::<Event>(Event::DisplayRemoved {
            display_id: EXT_DISPLAY_ID,
        });
    harness.advance(Duration::from_millis(650));
    harness
}

#[test]
fn orphaned_window_does_not_block_other_display_positions() {
    use bevy::ecs::change_detection::DetectChangesMut;

    use crate::tests::{EXT_WORKSPACE_ID, TEST_WORKSPACE_ID, find_window_entity};

    let mut harness = harness_with_orphaned_display();

    // Keep one system instance so its Changed<LayoutPosition> filter sees
    // only the changes below, as it would in the normal schedule.
    let layout_system = harness.world().register_system(position_layout_windows);
    harness.world().run_system(layout_system).unwrap();

    let orphan = find_window_entity(100, harness.world());
    let survivor = find_window_entity(0, harness.world());
    let survivor_strip = harness
        .world()
        .query::<(&LayoutStrip, Entity)>()
        .iter(harness.world())
        .find(|(strip, _)| strip.id() == TEST_WORKSPACE_ID)
        .unwrap()
        .1;
    harness
        .world()
        .get_mut::<Position>(survivor_strip)
        .unwrap()
        .0
        .x += 80;
    harness
        .world()
        .entity_mut(survivor)
        .remove::<RepositionMarker>();
    harness
        .world()
        .get_mut::<LayoutPosition>(orphan)
        .unwrap()
        .set_changed();
    harness
        .world()
        .get_mut::<LayoutPosition>(survivor)
        .unwrap()
        .set_changed();
    harness.world().run_system(layout_system).unwrap();

    assert_eq!(
        harness
            .world()
            .get::<RepositionMarker>(survivor)
            .map(|marker| marker.0),
        Some(Origin::new(80, 20)),
        "an orphaned window must not stop another display's layout update"
    );

    // A strip may also retain a parent whose display entity is no longer
    // available while reconciliation is in flight.
    let orphan_strip = harness
        .world()
        .query::<(&LayoutStrip, Entity)>()
        .iter(harness.world())
        .find(|(strip, _)| strip.id() == EXT_WORKSPACE_ID)
        .unwrap()
        .1;
    let stale_parent = harness.world().spawn_empty().id();
    harness
        .world()
        .entity_mut(orphan_strip)
        .insert(ChildOf(stale_parent));
    harness
        .world()
        .get_mut::<Position>(survivor_strip)
        .unwrap()
        .0
        .x += 40;
    harness
        .world()
        .entity_mut(survivor)
        .remove::<RepositionMarker>();
    harness
        .world()
        .get_mut::<LayoutPosition>(orphan)
        .unwrap()
        .set_changed();
    harness
        .world()
        .get_mut::<LayoutPosition>(survivor)
        .unwrap()
        .set_changed();
    harness.world().run_system(layout_system).unwrap();

    assert_eq!(
        harness
            .world()
            .get::<RepositionMarker>(survivor)
            .map(|marker| marker.0),
        Some(Origin::new(120, 20)),
        "a stale display parent must not stop another display's layout update"
    );
}

#[test]
fn top_bar_refresh_stays_idle_without_changes() {
    let mut harness = crate::tests::TestHarness::new().with_windows(1);
    harness.settle();
    harness.advance(Duration::from_secs(2));
    let system_type = refresh_top_bars.system_type_id();
    let last_run = |world: &World| {
        world
            .resource::<bevy::ecs::schedule::Schedules>()
            .get(Update)
            .unwrap()
            .systems()
            .unwrap()
            .find(|(_, system)| system.system_type() == system_type)
            .unwrap()
            .1
            .get_last_run()
    };
    let before = last_run(harness.world());
    harness.advance(Duration::from_millis(200));
    assert_eq!(last_run(harness.world()), before);
}

#[test]
fn fitting_origin_moves_only_to_the_nearest_fitting_edge() {
    assert_eq!(fitting_origin_x(-500, 0..1906, 4..2044), Some(4));
    assert_eq!(fitting_origin_x(500, 0..1906, 4..2044), Some(138));
    assert_eq!(fitting_origin_x(100, 0..1906, 4..2044), Some(100));
    assert_eq!(fitting_origin_x(-2500, 20..1926, -2044..-4), Some(-2064));
    assert_eq!(fitting_origin_x(100, 0..2040, 4..2044), Some(4));
    assert_eq!(fitting_origin_x(100, 0..2041, 4..2044), None);
}

#[test]
fn signature_tolerates_pixel_drift_but_not_a_reshape() {
    let mut world = World::new();
    let first = world.spawn_empty().id();
    let second = world.spawn_empty().id();
    let stored = vec![(first, 400), (second, 400)];

    assert!(signature_matches(&[(first, 401), (second, 399)], &stored));
    assert!(!signature_matches(&[(first, 420), (second, 400)], &stored));
    assert!(!signature_matches(&[(second, 400), (first, 400)], &stored));
    assert!(!signature_matches(&[(first, 400)], &stored));
}

#[test]
fn origin_exposing_moves_only_by_the_shortfall() {
    let viewport = IRect::new(0, 0, 1000, 800);
    let size = Size::new(400, 700);

    // Window at layout x 0 with the strip scrolled 600px to the left sits
    // entirely off-screen; the strip has to come back to 0.
    assert_eq!(
        origin_exposing(Origin::new(0, 0), size, Origin::new(-600, 0), viewport),
        Origin::new(0, 0)
    );

    // A window past the right edge only moves by what hangs over it.
    assert_eq!(
        origin_exposing(Origin::new(800, 0), size, Origin::ZERO, viewport),
        Origin::new(-200, 0)
    );

    // Already fully visible: the offset is left alone.
    assert_eq!(
        origin_exposing(Origin::new(100, 0), size, Origin::new(50, 0), viewport),
        Origin::new(50, 0)
    );
}

#[test]
fn clamp_origin_supports_oversized_windows() {
    let viewport = IRect::new(0, 20, 1024, 768);
    let size = Size::new(2048, 748);

    assert_eq!(
        clamp_origin_to_viewport(Origin::new(300, 20), size, viewport),
        Origin::new(0, 20)
    );
    assert_eq!(
        clamp_origin_to_viewport(Origin::new(-1600, 20), size, viewport),
        Origin::new(-1024, 20)
    );
    assert_eq!(
        clamp_origin_to_viewport(Origin::new(-600, 20), size, viewport),
        Origin::new(-600, 20)
    );
}

#[test]
fn clamp_origin_keeps_regular_windows_inside_viewport() {
    let viewport = IRect::new(0, 20, 1024, 768);
    let size = Size::new(400, 300);

    assert_eq!(
        clamp_origin_to_viewport(Origin::new(-100, 900), size, viewport),
        Origin::new(0, 468)
    );
}

fn setup_world_and_strip() -> (World, LayoutStrip, Vec<Entity>) {
    let mut world = World::new();
    let entities = world.spawn_batch(vec![(), (), ()]).collect::<Vec<Entity>>();

    let mut strip = LayoutStrip::default();
    strip.append(entities[0]);
    strip.append(entities[1]);
    strip.append(entities[2]);

    (world, strip, entities)
}

/// Renders the strip with each window named by its letter in `names`:
/// `A | [B, {C D}] | !E`, where `[..]` is a stack, `{..}` native tabs and
/// `!` a fullscreen column.
fn render(strip: &LayoutStrip, names: &[Entity]) -> String {
    let name = |entity: &Entity| {
        let index = names.iter().position(|e| e == entity).unwrap();
        char::from(b'A' + u8::try_from(index).unwrap()).to_string()
    };
    let tabs = |tabs: &[Entity]| {
        format!(
            "{{{}}}",
            tabs.iter().map(name).collect::<Vec<_>>().join(" ")
        )
    };
    strip
        .columns()
        .map(|column| match column {
            Column::Single(entity) => name(entity),
            Column::Fullscreen(entity) => format!("!{}", name(entity)),
            Column::Tabs(entities) => tabs(entities),
            Column::Maximized(maximized) => match &maximized.item {
                StackItem::Single(entity) => format!("^{}", name(entity)),
                StackItem::Tabs(entities) => format!("^{}", tabs(entities)),
            },
            Column::Stack(items) => format!(
                "[{}]",
                items
                    .iter()
                    .map(|item| match item {
                        StackItem::Single(entity) => name(entity),
                        StackItem::Tabs(entities) => tabs(entities),
                    })
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        })
        .collect::<Vec<_>>()
        .join(" | ")
}

fn strip_of(count: usize) -> (World, LayoutStrip, Vec<Entity>) {
    let mut world = World::new();
    let entities = world
        .spawn_batch(std::iter::repeat_n((), count))
        .collect::<Vec<Entity>>();
    let mut strip = LayoutStrip::default();
    for entity in &entities {
        strip.append(*entity);
    }
    (world, strip, entities)
}

/// What a window half the viewport wide and tall restores to.
fn half() -> Before {
    Before::new(ViewportShare(0.5), ViewportShare(0.5), ViewportAnchor::Left)
}

#[test]
fn a_maximized_column_takes_the_viewport_whatever_its_bounds() {
    let (_world, mut strip, e) = strip_of(3);
    strip.maximize(e[1], Side::East, half()).unwrap();
    let frame = |_| Some(IRect::new(0, 0, 300, 500));

    let frames = strip
        .relative_positions(Size::new(1000, 700), &frame)
        .collect::<Vec<_>>();
    assert_eq!(
        frames,
        vec![
            (e[0], IRect::new(0, 0, 300, 700)),
            (e[1], IRect::new(300, 0, 1300, 700)),
            (e[2], IRect::new(1300, 0, 1600, 700)),
        ]
    );
}

#[test]
fn maximizing_twice_changes_nothing() {
    let (_world, mut strip, e) = strip_of(2);
    assert!(strip.maximize(e[0], Side::East, half()).unwrap());
    assert!(!strip.maximize(e[0], Side::East, half()).unwrap());
    assert_eq!(render(&strip, &e), "^A | B");
    assert_eq!(strip.maximized(e[0]), Some(&half()));
}

#[test]
fn a_stacked_window_maximizes_beside_its_stack_and_restores_into_it() {
    let (_world, mut strip, e) = strip_of(4);
    strip.stack(e[1], Side::West).unwrap();
    strip.stack(e[2], Side::West).unwrap();
    assert_eq!(render(&strip, &e), "[A, B, C] | D");

    strip.maximize(e[1], Side::East, half()).unwrap();
    assert_eq!(render(&strip, &e), "[A, C] | ^B | D");
    strip.maximize(e[3], Side::West, half()).unwrap();
    assert_eq!(render(&strip, &e), "[A, C] | ^B | ^D");

    let restored = strip.unmaximize(e[1], home(3)).unwrap();
    assert_eq!(render(&strip, &e), "[A, B, C] | ^D");
    assert_eq!(restored.height, Some(ViewportShare(0.5)));
    assert_eq!(strip.unmaximize(e[1], home(3)), None, "no longer maximized");
}

fn home(limit: usize) -> RestoreTo {
    RestoreTo::Home { limit }
}

#[test]
fn a_window_restored_here_stays_a_column_where_it_stands() {
    let (_world, mut strip, e) = strip_of(3);
    strip.stack(e[1], Side::West).unwrap();
    strip.maximize(e[1], Side::East, half()).unwrap();
    let restored = strip.unmaximize(e[1], RestoreTo::Here).unwrap();
    assert_eq!(render(&strip, &e), "A | B | C");
    assert_eq!(restored.height, None);
}

#[test]
fn a_restored_window_stays_a_column_when_its_stack_is_gone_or_full() {
    let (_world, mut strip, e) = strip_of(3);
    strip.stack(e[1], Side::West).unwrap();
    strip.maximize(e[1], Side::East, half()).unwrap();
    strip.remove(e[0]);
    let restored = strip.unmaximize(e[1], home(3)).unwrap();
    assert_eq!(render(&strip, &e), "B | C");
    assert_eq!(restored.height, None);
}

/// Window A, B's mate, moves into C's column while B is maximized.
fn a_mate_moved_away() -> (World, LayoutStrip, Vec<Entity>) {
    let (world, mut strip, e) = strip_of(4);
    strip.stack(e[1], Side::West).unwrap();
    strip.maximize(e[1], Side::East, half()).unwrap();
    strip.insert_as_column(e[0], 3).unwrap();
    strip.stack(e[0], Side::West).unwrap();
    assert_eq!(render(&strip, &e), "^B | [C, A] | D");
    (world, strip, e)
}

#[test]
fn a_restored_window_goes_back_to_a_mate_that_moved() {
    let (_world, mut strip, e) = a_mate_moved_away();
    strip.unmaximize(e[1], home(3));
    assert_eq!(render(&strip, &e), "[C, B, A] | D");
}

#[test]
fn a_restored_window_stays_a_column_when_its_mates_column_is_full() {
    let (_world, mut strip, e) = a_mate_moved_away();
    strip.unmaximize(e[1], home(2));
    assert_eq!(render(&strip, &e), "B | [C, A] | D");
}

#[test]
fn nothing_joins_a_maximized_column() {
    let (_world, mut strip, e) = strip_of(3);
    strip.maximize(e[1], Side::East, half()).unwrap();
    strip.stack(e[0], Side::East).unwrap();
    strip.stack(e[2], Side::West).unwrap();
    assert_eq!(render(&strip, &e), "A | ^B | C");
    assert!(strip.join_column(&[e[0]], 1, 0).is_err());
}

#[test]
fn a_reorder_keeps_a_column_maximized() {
    let (_world, mut strip, e) = strip_of(3);
    strip.maximize(e[1], Side::East, half()).unwrap();
    strip.insert_as_column(e[1], 3).unwrap();
    assert_eq!(render(&strip, &e), "A | C | ^B");
    strip.insert_as_column(e[1], 0).unwrap();
    assert_eq!(render(&strip, &e), "^B | A | C");
    assert_eq!(strip.maximized(e[1]), Some(&half()));
}

#[test]
fn an_adopted_window_restores_what_it_carried() {
    let (_world, mut strip, e) = strip_of(2);
    assert!(strip.adopt_maximized(e[1], half()));
    assert_eq!(render(&strip, &e), "A | ^B");
    let restored = strip.unmaximize(e[1], home(3)).unwrap();
    assert_eq!(restored.width, ViewportShare(0.5));
    assert_eq!(render(&strip, &e), "A | B");
}

#[test]
fn a_column_anchor_carries_to_another_viewport() {
    let small = IRect::new(0, 0, 1000, 700);
    let large = IRect::new(1000, 0, 3000, 1200);
    let middle = ViewportAnchor::of(IRect::new(400, 0, 600, 700), small, false, false, false);
    assert_eq!(middle.in_viewport(large), WidthAnchor::Center(2000));
    let left = ViewportAnchor::of(IRect::new(0, 0, 600, 700), small, true, false, false);
    assert_eq!(left.in_viewport(large), WidthAnchor::Left);
}

#[test]
fn stacking_next_to_a_fullscreen_column_keeps_every_window() {
    let (_world, mut strip, e) = strip_of(3);
    *strip.get_column_mut(1).unwrap() = Column::Fullscreen(e[1]);

    strip.stack(e[1], Side::West).unwrap();
    assert_eq!(render(&strip, &e), "A | !B | C");

    strip.stack(e[2], Side::West).unwrap();
    assert_eq!(render(&strip, &e), "A | !B | C");

    strip.stack(e[0], Side::East).unwrap();
    assert_eq!(render(&strip, &e), "A | !B | C");
}

#[test]
fn stacking_west_moves_only_the_window_one_column_per_press() {
    let (_world, mut strip, e) = strip_of(4);

    strip.stack(e[3], Side::West).unwrap();
    assert_eq!(render(&strip, &e), "A | B | [C, D]");
    strip.stack(e[3], Side::West).unwrap();
    assert_eq!(render(&strip, &e), "A | [B, D] | C");
    strip.stack(e[3], Side::West).unwrap();
    assert_eq!(render(&strip, &e), "[A, D] | B | C");
    strip.stack(e[3], Side::West).unwrap();
    assert_eq!(render(&strip, &e), "[A, D] | B | C");
}

#[test]
fn stacking_east_moves_only_the_window_one_column_per_press() {
    let (_world, mut strip, e) = strip_of(4);

    strip.stack(e[0], Side::East).unwrap();
    assert_eq!(render(&strip, &e), "[B, A] | C | D");
    strip.stack(e[0], Side::East).unwrap();
    assert_eq!(render(&strip, &e), "B | [C, A] | D");
    strip.stack(e[0], Side::East).unwrap();
    assert_eq!(render(&strip, &e), "B | C | [D, A]");
    strip.stack(e[0], Side::East).unwrap();
    assert_eq!(render(&strip, &e), "B | C | [D, A]");
}

#[test]
fn stacking_from_inside_a_stack_leaves_the_rest_in_place() {
    let (_world, mut strip, e) = strip_of(4);
    strip.stack(e[2], Side::West).unwrap();
    strip.stack(e[3], Side::West).unwrap();
    assert_eq!(render(&strip, &e), "A | [B, C, D]");

    strip.stack(e[2], Side::West).unwrap();
    assert_eq!(render(&strip, &e), "[A, C] | [B, D]");

    strip.stack(e[1], Side::West).unwrap();
    assert_eq!(render(&strip, &e), "[A, C, B] | D");

    strip.stack(e[2], Side::East).unwrap();
    assert_eq!(render(&strip, &e), "[A, B] | [D, C]");
}

#[test]
fn stacking_a_native_tab_moves_its_whole_tab_group() {
    let (_world, mut strip, e) = strip_of(4);
    strip.stack(e[2], Side::West).unwrap();
    strip.convert_to_tabs(e[2], e[3]).unwrap();
    assert_eq!(render(&strip, &e), "A | [B, {D C}]");

    strip.stack(e[2], Side::West).unwrap();
    assert_eq!(render(&strip, &e), "[A, {D C}] | B");
}

/// A strip holding only `column`.
fn strip_with(column: DetachedColumn) -> LayoutStrip {
    let mut strip = LayoutStrip::default();
    strip.insert_column(0, column);
    strip
}

#[test]
fn a_copied_column_arrives_as_a_taken_one_would() {
    let (_world, mut strip, e) = strip_of(3);
    strip.stack(e[2], Side::West).unwrap();
    strip.toggle_tabbed_display(e[1]);

    let copy = strip.copy_column(1).unwrap();
    assert_eq!(render(&strip, &e), "A | [B, C]", "the source is unchanged");
    assert!(strip.column_is(1, &copy));

    let arrived = strip_with(copy);
    assert_eq!(render(&arrived, &e), "[B, C]");
    assert!(arrived.is_tabbed_display(e[1]));
    assert!(arrived.is_tabbed_display(e[2]));
}

#[test]
fn a_column_is_its_copy_only_while_unchanged() {
    let (_world, mut strip, e) = strip_of(3);
    strip.stack(e[2], Side::West).unwrap();
    let copy = strip.copy_column(1).unwrap();

    assert!(!strip.column_is(0, &copy));
    assert!(!strip.column_is(2, &copy), "no column 2");
    strip.toggle_tabbed_display(e[1]);
    assert!(!strip.column_is(1, &copy), "now tabbed");
    strip.toggle_tabbed_display(e[1]);
    strip.insert_into_column(e[2], 1, 0).unwrap();
    assert_eq!(render(&strip, &e), "A | [C, B]");
    assert!(!strip.column_is(1, &copy), "reordered");
}

#[test]
fn a_fullscreen_column_has_no_copy() {
    let mut world = World::new();
    let window = world.spawn_empty().id();
    assert!(LayoutStrip::fullscreen(1, window).copy_column(0).is_none());
}

#[test]
fn a_stack_that_keeps_one_window_becomes_its_column() {
    let (_world, mut strip, e) = strip_of(2);
    strip.stack(e[1], Side::West).unwrap();
    strip.toggle_tabbed_display(e[0]);
    let column = strip.copy_column(0).unwrap();

    let kept = strip_with(column.retain(|window| window == e[0]).unwrap());
    assert_eq!(render(&kept, &e), "A");
    assert!(!kept.is_tabbed_display(e[0]));
}

#[test]
fn a_kept_stack_keeps_its_order_and_native_tabs() {
    let (_world, mut strip, e) = strip_of(4);
    strip.stack(e[1], Side::West).unwrap();
    strip.stack(e[2], Side::West).unwrap();
    strip.convert_to_tabs(e[2], e[3]).unwrap();
    assert_eq!(render(&strip, &e), "[A, B, {D C}]");
    let column = strip.copy_column(0).unwrap();

    let without_top = column.clone().retain(|window| window != e[0]).unwrap();
    assert_eq!(render(&strip_with(without_top), &e), "[B, {D C}]");

    let without_tab = column.retain(|window| window != e[2]).unwrap();
    strip.remove(e[2]);
    assert_eq!(
        render(&strip_with(without_tab), &e),
        render(&strip, &e),
        "a closed tab leaves the copy as it leaves the strip"
    );
}

#[test]
fn a_maximized_column_stays_maximized_while_it_keeps_a_window() {
    let (_world, mut strip, e) = strip_of(2);
    strip.convert_to_tabs(e[0], e[1]).unwrap();
    strip.maximize(e[0], Side::East, half()).unwrap();
    let column = strip.copy_column(0).unwrap();
    assert_eq!(render(&strip_with(column.clone()), &e), "^{B A}");

    let kept = strip_with(column.clone().retain(|window| window == e[0]).unwrap());
    assert_eq!(render(&kept, &e), "^A");
    assert_eq!(kept.maximized(e[0]), Some(&half()));
    assert!(column.retain(|_| false).is_none());
}

#[test]
fn unstacking_opens_a_column_on_the_chosen_side() {
    let (_world, mut strip, e) = strip_of(4);
    strip.stack(e[1], Side::West).unwrap();
    strip.stack(e[2], Side::West).unwrap();
    assert_eq!(render(&strip, &e), "[A, B, C] | D");

    strip.unstack(e[1], Side::West).unwrap();
    assert_eq!(render(&strip, &e), "B | [A, C] | D");

    strip.unstack(e[2], Side::East).unwrap();
    assert_eq!(render(&strip, &e), "B | A | C | D");

    strip.unstack(e[2], Side::West).unwrap();
    assert_eq!(render(&strip, &e), "B | A | C | D");
}

#[test]
fn a_drop_into_a_column_lands_at_the_slot() {
    let (_world, mut strip, e) = strip_of(4);

    strip.insert_into_column(e[3], 0, 0).unwrap();
    assert_eq!(render(&strip, &e), "[D, A] | B | C");
    strip.insert_into_column(e[2], 0, 1).unwrap();
    assert_eq!(render(&strip, &e), "[D, C, A] | B");
    strip.insert_into_column(e[1], 0, 3).unwrap();
    assert_eq!(render(&strip, &e), "[D, C, A, B]");
}

#[test]
fn a_drop_into_a_column_right_of_a_vanishing_column_finds_it() {
    let (_world, mut strip, e) = strip_of(3);

    strip.insert_into_column(e[0], 2, 0).unwrap();
    assert_eq!(render(&strip, &e), "B | [A, C]");
}

#[test]
fn a_slot_past_the_bottom_makes_the_bottom_window() {
    let (_world, mut strip, e) = strip_of(3);

    strip.insert_into_column(e[2], 0, 9).unwrap();
    assert_eq!(render(&strip, &e), "[A, C] | B");
}

#[test]
fn a_drop_into_its_own_stack_reorders_it() {
    let (_world, mut strip, e) = strip_of(4);
    strip.stack(e[1], Side::West).unwrap();
    strip.stack(e[2], Side::West).unwrap();
    assert_eq!(render(&strip, &e), "[A, B, C] | D");

    strip.insert_into_column(e[0], 0, 2).unwrap();
    assert_eq!(render(&strip, &e), "[B, C, A] | D");
    strip.insert_into_column(e[0], 0, 0).unwrap();
    assert_eq!(render(&strip, &e), "[A, B, C] | D");
    strip.insert_into_column(e[2], 0, 1).unwrap();
    assert_eq!(render(&strip, &e), "[A, C, B] | D");
}

#[test]
fn a_drop_out_of_a_stack_leaves_the_rest_in_place() {
    let (_world, mut strip, e) = strip_of(3);
    strip.stack(e[1], Side::West).unwrap();
    assert_eq!(render(&strip, &e), "[A, B] | C");

    strip.insert_into_column(e[1], 1, 0).unwrap();
    assert_eq!(render(&strip, &e), "A | [B, C]");
    assert!(strip.even_splits.contains(&e[0]), "the column it left");
    assert!(strip.even_splits.contains(&e[1]), "the column it joined");
}

#[test]
fn a_dropped_native_tab_moves_its_whole_tab_group() {
    let (_world, mut strip, e) = strip_of(4);
    strip.stack(e[2], Side::West).unwrap();
    strip.convert_to_tabs(e[2], e[3]).unwrap();
    assert_eq!(render(&strip, &e), "A | [B, {D C}]");

    strip.insert_into_column(e[2], 0, 0).unwrap();
    assert_eq!(render(&strip, &e), "[{D C}, A] | B");
}

#[test]
fn a_fullscreen_column_takes_no_drop() {
    let (_world, mut strip, e) = strip_of(3);
    *strip.get_column_mut(1).unwrap() = Column::Fullscreen(e[1]);

    strip.insert_into_column(e[0], 1, 0).unwrap();
    assert_eq!(render(&strip, &e), "A | !B | C");
    strip.insert_into_column(e[1], 0, 0).unwrap();
    assert_eq!(render(&strip, &e), "A | !B | C");
    strip.insert_as_column(e[1], 0).unwrap();
    assert_eq!(render(&strip, &e), "A | !B | C");
}

#[test]
fn a_drop_into_a_tabbed_stack_joins_its_tabs() {
    let (_world, mut strip, e) = strip_of(4);
    strip.stack(e[2], Side::West).unwrap();
    assert_eq!(strip.toggle_tabbed_display(e[1]), Some(true));

    strip.insert_into_column(e[3], 1, 1).unwrap();
    assert_eq!(render(&strip, &e), "A | [B, D, C]");
    assert!(strip.is_tabbed_display(e[3]));
}

#[test]
fn reordering_a_tabbed_stack_of_two_keeps_it_tabbed() {
    let (_world, mut strip, e) = strip_of(2);
    strip.stack(e[1], Side::West).unwrap();
    assert_eq!(strip.toggle_tabbed_display(e[0]), Some(true));

    strip.insert_into_column(e[1], 0, 0).unwrap();
    assert_eq!(render(&strip, &e), "[B, A]");
    assert!(strip.is_tabbed_display(e[0]));
    assert!(strip.is_tabbed_display(e[1]));
}

#[test]
fn a_drop_between_columns_opens_a_column_there() {
    let (_world, mut strip, e) = strip_of(3);

    strip.insert_as_column(e[0], 3).unwrap();
    assert_eq!(render(&strip, &e), "B | C | A");
    strip.insert_as_column(e[0], 0).unwrap();
    assert_eq!(render(&strip, &e), "A | B | C");
    strip.insert_as_column(e[0], 2).unwrap();
    assert_eq!(render(&strip, &e), "B | A | C");
}

#[test]
fn a_drop_between_columns_takes_a_window_out_of_its_stack() {
    let (_world, mut strip, e) = strip_of(4);
    strip.stack(e[1], Side::West).unwrap();
    strip.convert_to_tabs(e[2], e[3]).unwrap();
    assert_eq!(render(&strip, &e), "[A, B] | {D C}");

    strip.insert_as_column(e[1], 0).unwrap();
    assert_eq!(render(&strip, &e), "B | A | {D C}");
    assert!(strip.even_splits.contains(&e[0]), "the column it left");

    strip.stack(e[0], Side::West).unwrap();
    strip.insert_as_column(e[0], 2).unwrap();
    assert_eq!(render(&strip, &e), "B | {D C} | A");

    strip.insert_as_column(e[2], 0).unwrap();
    assert_eq!(render(&strip, &e), "{D C} | B | A");
}

#[test]
fn stacking_carries_tabbed_display_membership_with_the_stack() {
    let (_world, mut strip, e) = strip_of(5);
    strip.stack(e[2], Side::West).unwrap();
    strip.stack(e[3], Side::West).unwrap();
    assert_eq!(strip.toggle_tabbed_display(e[1]), Some(true));

    strip.stack(e[4], Side::West).unwrap();
    assert_eq!(render(&strip, &e), "A | [B, C, D, E]");
    assert!(strip.is_tabbed_display(e[4]), "joining a tabbed stack");

    strip.stack(e[1], Side::West).unwrap();
    assert_eq!(render(&strip, &e), "[A, B] | [C, D, E]");
    assert!(!strip.is_tabbed_display(e[0]));
    assert!(!strip.is_tabbed_display(e[1]), "leaving a tabbed stack");
    assert!(strip.is_tabbed_display(e[2]));

    strip.stack(e[2], Side::West).unwrap();
    strip.stack(e[3], Side::West).unwrap();
    assert_eq!(render(&strip, &e), "[A, B, C, D] | E");
    assert!(!strip.is_tabbed_display(e[3]), "joining a split stack");
    assert!(!strip.is_tabbed_display(e[4]), "a lone survivor");
}

#[test]
fn strip_has_changed_window_matches_nested_entities() {
    let (mut world, mut strip, entities) = setup_world_and_strip();
    strip.stack(entities[1], Side::West).unwrap();
    strip.convert_to_tabs(entities[0], entities[1]).unwrap();

    let mut changed = EntityHashSet::default();
    changed.insert(entities[1]);

    assert!(strip_has_changed_window(&strip, &changed));

    changed.clear();
    changed.insert(world.spawn_empty().id());

    assert!(!strip_has_changed_window(&strip, &changed));
}

#[test]
fn strip_window_contexts_capture_stack_membership_once() {
    let (mut world, mut strip, entities) = setup_world_and_strip();
    strip.stack(entities[1], Side::West).unwrap();
    let display_entity = world.spawn_empty().id();
    let strip_position = Origin::new(10, 20);
    let mut contexts = EntityHashMap::default();

    insert_strip_window_contexts(
        &mut contexts,
        &strip,
        strip_position,
        true,
        display_entity,
        false,
    );

    let stacked_leader = contexts.get(&entities[0]).unwrap();
    let stacked_follower = contexts.get(&entities[1]).unwrap();
    let single_window = contexts.get(&entities[2]).unwrap();

    assert_eq!(stacked_leader.strip_position, strip_position);
    assert_eq!(stacked_leader.display_entity, display_entity);
    assert!(stacked_leader.swiping);
    assert!(stacked_leader.stacked);
    assert!(stacked_follower.stacked);
    assert!(!single_window.stacked);
}

#[test]
fn test_window_pane_index_of() {
    let (_world, strip, entities) = setup_world_and_strip();
    assert_eq!(strip.index_of(entities[0]).unwrap(), 0);
    assert_eq!(strip.index_of(entities[1]).unwrap(), 1);
    assert_eq!(strip.index_of(entities[2]).unwrap(), 2);
}

#[test]
fn test_window_pane_swap() {
    let (_world, mut strip, entities) = setup_world_and_strip();
    strip.swap(0, 2);
    assert_eq!(strip.index_of(entities[2]).unwrap(), 0);
    assert_eq!(strip.index_of(entities[0]).unwrap(), 2);
}

#[test]
fn test_window_pane_stack_and_unstack() {
    let (_world, mut strip, entities) = setup_world_and_strip();

    // Stack [1] onto [0]
    strip.stack(entities[1], Side::West).unwrap();
    assert_eq!(strip.len(), 2);
    assert_eq!(strip.index_of(entities[0]).unwrap(), 0);
    assert_eq!(strip.index_of(entities[1]).unwrap(), 0); // Both in the same panel

    // Check internal structure
    match strip.get(0).unwrap() {
        Column::Stack(stack) => {
            assert_eq!(stack.len(), 2);
            assert_eq!(stack[0], StackItem::Single(entities[0]));
            assert_eq!(stack[1], StackItem::Single(entities[1]));
        }
        Column::Single(_) | Column::Fullscreen(_) | Column::Tabs(_) | Column::Maximized(_) => {
            panic!("Expected a stack")
        }
    }

    // Unstack [0]
    strip.unstack(entities[0], Side::East).unwrap();
    assert_eq!(strip.len(), 3);
    assert_eq!(strip.index_of(entities[1]).unwrap(), 0);
    assert_eq!(strip.index_of(entities[0]).unwrap(), 1);
    assert_eq!(strip.index_of(entities[2]).unwrap(), 2);
}

/// A short window that cannot be resized counts at its own height when
/// deciding whether a stack fits, not at the minimum window height.
#[test]
fn a_short_fixed_height_counts_at_its_height_when_fitting() {
    let (_world, mut strip, e) = strip_of(2);
    strip.stack(e[1], Side::West).unwrap();
    let frame = |entity| {
        let height = if entity == e[0] { 100 } else { 700 };
        Some(IRect::new(0, 0, 400, height))
    };
    let minimum = |entity| Some(if entity == e[0] { 100 } else { 700 });
    let maximum = |entity| (entity == e[0]).then_some(100);
    let frames = strip.relative_positions_with_minimums(
        Size::new(1000, 848),
        &frame,
        &minimum,
        &maximum,
        &|_| FALLBACK_TOP_BAR_HEIGHT,
        &|_| WidthLimits::default(),
        &|_| false,
    );
    let rows = frames
        .iter()
        .map(|(_, frame)| (frame.min.y, frame.height()))
        .collect::<Vec<_>>();
    assert_eq!(rows, vec![(0, 100), (100, 748)]);
}

#[test]
fn minimum_heights_take_room_evenly_from_the_other_windows() {
    let mut heights = vec![423, 423, 424];
    hold_minimum_heights(&mut heights, &[0, 0, 500], MIN_WINDOW_HEIGHT, 1270);
    assert_eq!(heights, vec![385, 385, 500]);

    // A window already at the floor gives nothing.
    let mut heights = vec![200, 500, 570];
    hold_minimum_heights(&mut heights, &[0, 0, 700], MIN_WINDOW_HEIGHT, 1270);
    assert_eq!(heights, vec![200, 370, 700]);

    // A window with a smaller minimum above its share keeps an even share.
    let mut heights = vec![426, 426, 426];
    hold_minimum_heights(&mut heights, &[308, 628, 0], MIN_WINDOW_HEIGHT, 1278);
    assert_eq!(heights, vec![325, 628, 325]);

    // Minimums that cannot all fit overflow instead of overlapping.
    let mut heights = vec![400, 400];
    hold_minimum_heights(&mut heights, &[600, 600], MIN_WINDOW_HEIGHT, 800);
    assert_eq!(heights, vec![600, 600]);
}

fn rows(rows: &[(i32, i32)]) -> Vec<Row> {
    rows.iter().map(|&(y, height)| Row { y, height }).collect()
}

/// The last window ends at the column bottom, and the upper windows share
/// what it leaves above evenly, each strip at least its top bar. Every
/// window reaches the column bottom.
#[test]
fn overlapping_rows_share_the_space_above_the_last_window() {
    // 548 above the last window: 260 of top bars and 288 shared, 57 each
    // with the 3 left over going to the first windows.
    assert_eq!(
        overlapping_rows(748, &[200; 6], &[52; 6]),
        rows(&[
            (0, 748),
            (110, 638),
            (220, 528),
            (330, 418),
            (439, 309),
            (548, 200),
        ])
    );
}

/// A window starts high enough to fit above the column bottom at its
/// floor, which leaves the window above it a smaller strip.
#[test]
fn overlapping_rows_fit_a_tall_window_above_the_bottom() {
    assert_eq!(
        overlapping_rows(1270, &[200, 900, 200], &[60, 40, 52]),
        rows(&[(0, 1270), (370, 900), (1070, 200)])
    );
}

/// Top bars that leave no room to share sit back to back.
#[test]
fn overlapping_rows_stack_top_bars_when_nothing_is_left() {
    assert_eq!(
        overlapping_rows(1270, &[1200; 3], &[52; 3]),
        rows(&[(0, 1270), (52, 1218), (104, 1200)])
    );
}

/// The stack runs past the column bottom only from the window whose top
/// bars above it and floor no longer fit.
#[test]
fn overlapping_rows_spill_only_when_top_bars_do_not_fit() {
    let spilled = overlapping_rows(500, &[200; 8], &[52; 8]);
    assert_eq!(
        spilled.iter().map(|row| row.y).collect::<Vec<_>>(),
        vec![0, 52, 104, 156, 208, 260, 312, 364]
    );
    let bottoms = spilled
        .iter()
        .map(|row| row.y + row.height)
        .collect::<Vec<_>>();
    assert_eq!(bottoms, vec![500, 500, 500, 500, 500, 500, 512, 564]);
}

#[test]
fn overlapping_rows_give_a_lone_window_its_floor() {
    assert_eq!(overlapping_rows(700, &[900], &[52]), rows(&[(0, 900)]));
    assert_eq!(overlapping_rows(700, &[], &[]), vec![]);
}

/// Binpack gives up on these heights, though an even split fits every
/// floor. The column is still laid out instead of being left out.
#[test]
fn a_stack_binpack_gives_up_on_is_split_evenly() {
    assert_eq!(
        binpack_heights(&[900, 50, 50], MIN_WINDOW_HEIGHT, 1000),
        None
    );

    let mut world = World::new();
    let entities = world.spawn_batch(vec![(), (), ()]).collect::<Vec<Entity>>();
    let mut strip = LayoutStrip::default();
    for &entity in &entities {
        strip.append(entity);
    }
    strip.stack(entities[1], Side::West).unwrap();
    strip.stack(entities[2], Side::West).unwrap();
    strip.take_even_splits();
    let heights = [900, 50, 50];
    let frame = |entity: Entity| {
        let index = entities.iter().position(|e| *e == entity)?;
        Some(IRect::new(0, 0, 300, heights[index]))
    };

    let out = strip
        .relative_positions(Size::new(1000, 1000), &frame)
        .collect::<Vec<_>>();
    assert_eq!(
        out.iter()
            .map(|(_, frame)| (frame.min.y, frame.height()))
            .collect::<Vec<_>>(),
        vec![(0, 333), (333, 333), (666, 334)]
    );
}

/// Windows too many for the minimum window height shrink below it, with
/// no known minimum of their own, instead of leaving the layout.
#[test]
fn a_stack_too_tall_for_the_minimum_window_height_is_laid_out() {
    let mut world = World::new();
    let entities = world
        .spawn_batch(vec![(), (), (), ()])
        .collect::<Vec<Entity>>();
    let mut strip = LayoutStrip::default();
    for &entity in &entities {
        strip.append(entity);
    }
    for &entity in &entities[1..] {
        strip.stack(entity, Side::West).unwrap();
    }
    let frame = |_| Some(IRect::new(0, 0, 300, 300));

    let out = strip
        .relative_positions(Size::new(1000, 700), &frame)
        .collect::<Vec<_>>();
    assert_eq!(
        out.iter()
            .map(|(_, frame)| (frame.min.y, frame.height()))
            .collect::<Vec<_>>(),
        vec![(0, 175), (175, 175), (350, 175), (525, 175)]
    );
}

#[test]
fn test_binpack() {
    const MIN_HEIGHT: i32 = 100;
    let heights = [300, 300, 300, 300];

    let out = binpack_heights(&heights, MIN_HEIGHT, 1500).unwrap();
    assert_eq!(out, vec![300, 300, 300, 600]);

    let out = binpack_heights(&heights, MIN_HEIGHT, 1024).unwrap();
    assert_eq!(out, vec![300, 300, 300, 124]);

    let out = binpack_heights(&heights, MIN_HEIGHT, 800).unwrap();
    assert_eq!(out, vec![300, 300, 100, 100]);

    let out = binpack_heights(&heights, MIN_HEIGHT, 440).unwrap();
    assert_eq!(out, vec![110, 110, 110, 110]);

    let out = binpack_heights(&heights, MIN_HEIGHT, 390);
    assert_eq!(out, None);
}

#[test]
fn test_layout_positioning() {
    let mut world = World::new();
    let entities = world
        .spawn_batch(vec![(), (), (), ()])
        .collect::<Vec<Entity>>();
    let sizes = [
        IRect::new(0, 0, 300, 300),
        IRect::new(0, 0, 300, 300),
        IRect::new(0, 0, 300, 300),
        IRect::new(0, 0, 300, 300),
    ];

    let mut strip = LayoutStrip::default();
    strip.append(entities[0]);
    strip.append(entities[1]);
    strip.append(entities[2]);
    strip.append(entities[3]);

    _ = strip.stack(entities[2], Side::West);
    let get_window_frame = |_| Some(sizes[0]);
    let out = strip
        .relative_positions(Size::new(1000, 500), &get_window_frame)
        .collect::<Vec<_>>();

    let xpos = out.iter().map(|(_, frame)| frame.min.x).collect::<Vec<_>>();
    assert_eq!(xpos, vec![0, 300, 300, 600]);

    let height = out
        .iter()
        .map(|(_, frame)| frame.height())
        .collect::<Vec<_>>();
    // The window that joined the stack splits the column evenly.
    assert_eq!(height, vec![500, 250, 250, 500]);
}

/// Every single-column window must fill the full viewport height.
#[test]
fn test_layout_singles_get_full_viewport_height() {
    let mut world = World::new();
    let entities = world.spawn_batch(vec![(), (), ()]).collect::<Vec<Entity>>();

    let mut strip = LayoutStrip::default();
    for &e in &entities {
        strip.append(e);
    }

    let get_window_frame = |_| Some(IRect::new(0, 0, 300, 400));
    let out: Vec<_> = strip
        .relative_positions(Size::new(1000, 800), &get_window_frame)
        .collect();

    assert_eq!(out.len(), 3);
    for (_, f) in &out {
        assert_eq!(f.height(), 800, "single window should fill viewport height");
        assert_eq!(f.min.y, 0);
    }
    // x positions: 0, 300, 600
    let xs: Vec<_> = out.iter().map(|(_, f)| f.min.x).collect();
    assert_eq!(xs, vec![0, 300, 600]);
}

/// Stacked windows share the viewport height; all use the top window's width.
#[test]
fn test_layout_stack_shares_height_and_width() {
    let mut world = World::new();
    let entities = world
        .spawn_batch(vec![(), (), (), ()])
        .collect::<Vec<Entity>>();

    let mut strip = LayoutStrip::default();
    for &e in &entities {
        strip.append(e);
    }
    // Stack e1, e2 onto e0: [Stack(e0, e1, e2), Single(e3)]
    strip.stack(entities[1], Side::West).unwrap();
    strip.stack(entities[2], Side::West).unwrap();

    // Give the master (e0) a distinct width so we can verify children
    // adopt it. Here e0 is 500px while its stacked children are 300px;
    // children must widen to the master's 500, not keep their own width.
    let get_window_frame = |e: Entity| {
        if e == entities[0] {
            Some(IRect::new(0, 0, 500, 200))
        } else if e == entities[1] || e == entities[2] {
            Some(IRect::new(0, 0, 300, 200))
        } else {
            Some(IRect::new(0, 0, 400, 500))
        }
    };

    let out: Vec<_> = strip
        .relative_positions(Size::new(1000, 600), &get_window_frame)
        .collect();
    assert_eq!(out.len(), 4);

    // Every window in the stacked column must adopt the master's width.
    for e in [entities[0], entities[1], entities[2]] {
        let frame = out.iter().find(|(entity, _)| *entity == e).unwrap().1;
        assert_eq!(
            frame.width(),
            500,
            "stacked window must share the master's (top) width"
        );
    }

    // Stacked heights should sum to viewport height.
    let stack_heights: i32 = out
        .iter()
        .filter(|(e, _)| *e != entities[3])
        .map(|(_, f)| f.height())
        .sum();
    assert_eq!(stack_heights, 600, "stack heights must sum to viewport");

    // Stacked y positions should be contiguous from 0.
    let stack_frames: Vec<_> = out
        .iter()
        .filter(|(e, _)| *e != entities[3])
        .map(|(_, f)| *f)
        .collect();
    assert_eq!(stack_frames[0].min.y, 0);
    assert_eq!(stack_frames[0].max.y, stack_frames[1].min.y);
    assert_eq!(stack_frames[1].max.y, stack_frames[2].min.y);
    assert_eq!(stack_frames[2].max.y, 600);

    // e3 (single) gets full viewport height.
    let e3_frame = out.iter().find(|(e, _)| *e == entities[3]).unwrap().1;
    assert_eq!(e3_frame.height(), 600);
}

#[test]
fn test_toggle_tabbed_display_marks_and_unmarks_all_stack_members() {
    let mut world = World::new();
    let entities = world.spawn_batch(vec![(), (), ()]).collect::<Vec<Entity>>();

    let mut strip = LayoutStrip::default();
    for &e in &entities {
        strip.append(e);
    }
    strip.stack(entities[1], Side::West).unwrap();
    strip.stack(entities[2], Side::West).unwrap();

    assert!(entities.iter().all(|&e| !strip.is_tabbed_display(e)));

    let now_tabbed = strip.toggle_tabbed_display(entities[1]);
    assert_eq!(now_tabbed, Some(true));
    assert!(entities.iter().all(|&e| strip.is_tabbed_display(e)));

    let now_tabbed = strip.toggle_tabbed_display(entities[0]);
    assert_eq!(now_tabbed, Some(false));
    assert!(entities.iter().all(|&e| !strip.is_tabbed_display(e)));
}

#[test]
fn test_toggle_tabbed_display_noop_on_single_column() {
    let mut world = World::new();
    let entity = world.spawn_empty().id();

    let mut strip = LayoutStrip::default();
    strip.append(entity);

    assert_eq!(
        strip.toggle_tabbed_display(entity),
        None,
        "toggling a lone Single column must be a no-op, not report 'off'"
    );
    assert!(!strip.is_tabbed_display(entity));
}

#[test]
fn test_tabbed_stack_shares_full_column_frame() {
    let mut world = World::new();
    let entities = world.spawn_batch(vec![(), (), ()]).collect::<Vec<Entity>>();

    let mut strip = LayoutStrip::default();
    for &e in &entities {
        strip.append(e);
    }
    strip.stack(entities[1], Side::West).unwrap();
    strip.stack(entities[2], Side::West).unwrap();
    strip.toggle_tabbed_display(entities[1]);

    let get_window_frame = |_| Some(IRect::new(0, 0, 400, 300));
    let out: Vec<_> = strip
        .relative_positions(Size::new(1000, 700), &get_window_frame)
        .collect();

    assert_eq!(out.len(), 3);
    for (_, frame) in &out {
        assert_eq!(frame.min.y, 0, "every tab must start at the column's top");
        assert_eq!(
            frame.height(),
            700,
            "every tab must fill the full column height"
        );
        assert_eq!(frame.width(), 400);
    }
    // All three must be at the identical x too (same column slot).
    let xs: std::collections::HashSet<_> = out.iter().map(|(_, f)| f.min.x).collect();
    assert_eq!(xs.len(), 1, "every tab must share the same column x");
}

#[test]
fn test_tabbed_stack_untoggle_restores_split_heights() {
    let mut world = World::new();
    let entities = world.spawn_batch(vec![(), (), ()]).collect::<Vec<Entity>>();

    let mut strip = LayoutStrip::default();
    for &e in &entities {
        strip.append(e);
    }
    strip.stack(entities[1], Side::West).unwrap();
    strip.stack(entities[2], Side::West).unwrap();

    let get_window_frame = |_| Some(IRect::new(0, 0, 400, 200));

    strip.toggle_tabbed_display(entities[1]);
    strip.toggle_tabbed_display(entities[1]);

    let out: Vec<_> = strip
        .relative_positions(Size::new(1000, 600), &get_window_frame)
        .collect();
    let heights: Vec<_> = out.iter().map(|(_, f)| f.height()).collect();
    assert_eq!(
        heights.iter().sum::<i32>(),
        600,
        "heights must fill the viewport"
    );
    assert!(
        heights.iter().any(|&h| h != 600),
        "split display must not leave every window at full column height"
    );
}

/// Regression: an earlier version of tabbed-display support reordered
/// the outer `Vec<StackItem>` on every focus change (mirroring how
/// native-tab `Column::move_to_front` reorders `StackItem::Tabs`), so
/// `Column::top()` would track the active tab. That broke cycling:
/// `get_window_in_direction`'s North/South arms walk the stack purely by
/// stable index, so reordering it out from under them made focus jump
/// unpredictably instead of advancing. Tabbed-display columns must never
/// reorder — `Column::top()` intentionally stays whatever the first item
/// was, and the true "active tab" is tracked only by `FocusedMarker`.
#[test]
fn test_toggle_tabbed_display_never_reorders_the_stack() {
    let mut world = World::new();
    let entities = world.spawn_batch(vec![(), (), ()]).collect::<Vec<Entity>>();

    let mut strip = LayoutStrip::default();
    for &e in &entities {
        strip.append(e);
    }
    strip.stack(entities[1], Side::West).unwrap();
    strip.stack(entities[2], Side::West).unwrap();
    strip.toggle_tabbed_display(entities[1]);

    let index = strip.index_of(entities[2]).unwrap();
    let Column::Stack(items) = strip.get(index).unwrap() else {
        panic!("expected a Stack column");
    };
    let order: Vec<_> = items.iter().filter_map(StackItem::top).collect();
    assert_eq!(
        order, entities,
        "toggling tabbed display must not reorder the stack"
    );
}

#[test]
fn test_tab_display_sibling_falls_back_at_ends() {
    let mut world = World::new();
    let entities = world.spawn_batch(vec![(), (), ()]).collect::<Vec<Entity>>();

    let mut strip = LayoutStrip::default();
    for &e in &entities {
        strip.append(e);
    }
    strip.stack(entities[1], Side::West).unwrap();
    strip.stack(entities[2], Side::West).unwrap();
    strip.toggle_tabbed_display(entities[1]);

    assert_eq!(strip.tab_display_sibling(entities[0]), Some(entities[1]));
    assert_eq!(strip.tab_display_sibling(entities[1]), Some(entities[2]));
    // Last item falls back to the previous one instead of wrapping.
    assert_eq!(strip.tab_display_sibling(entities[2]), Some(entities[1]));
}

#[test]
fn test_removing_from_tabbed_stack_collapsing_to_single_clears_membership() {
    let mut world = World::new();
    let entities = world.spawn_batch(vec![(), ()]).collect::<Vec<Entity>>();

    let mut strip = LayoutStrip::default();
    for &e in &entities {
        strip.append(e);
    }
    strip.stack(entities[1], Side::West).unwrap();
    strip.toggle_tabbed_display(entities[1]);
    assert!(strip.is_tabbed_display(entities[0]));

    strip.remove(entities[1]);

    assert!(
        !strip.is_tabbed_display(entities[0]),
        "a lone surviving window can't remain a tabbed display"
    );
    let index = strip.index_of(entities[0]).unwrap();
    assert!(matches!(strip.get(index).unwrap(), Column::Single(_)));
}

#[test]
fn a_column_mate_is_outside_the_native_tab_group() {
    let mut world = World::new();
    let e1 = world.spawn_empty().id();
    let e2 = world.spawn_empty().id();
    let e4 = world.spawn_empty().id();

    let mut strip = LayoutStrip::default();
    strip.append(e1);
    strip.append(e2);
    strip.stack(e2, Side::West).unwrap();
    strip.convert_to_tabs(e1, e4).unwrap();
    // [Stack([Tabs([e4, e1]), Single(e2)])]

    assert_eq!(strip.column_mate(e1), Some(e2));
    assert_eq!(strip.column_mate(e4), Some(e2));
    assert_eq!(strip.column_mate(e2), Some(e4));
}

#[test]
fn only_a_whole_stack_item_leaving_splits_the_column_evenly() {
    let mut world = World::new();
    let e1 = world.spawn_empty().id();
    let e2 = world.spawn_empty().id();
    let e3 = world.spawn_empty().id();
    let e4 = world.spawn_empty().id();

    let mut strip = LayoutStrip::default();
    strip.append(e1);
    strip.append(e2);
    strip.append(e3);
    strip.stack(e2, Side::West).unwrap();
    strip.stack(e3, Side::West).unwrap();
    strip.convert_to_tabs(e1, e4).unwrap();
    // [Stack([Tabs([e4, e1]), Single(e2), Single(e3)])]
    strip.take_even_splits();

    // A closed native tab leaves its item in place.
    strip.remove(e4);
    assert!(strip.even_splits.is_empty());

    // A whole item leaving does not.
    strip.remove(e3);
    assert!(!strip.even_splits.is_empty());
}

#[test]
fn test_tabs_in_stack() {
    let mut world = World::new();
    let e1 = world.spawn_empty().id();
    let e2 = world.spawn_empty().id();
    let e3 = world.spawn_empty().id();
    let e4 = world.spawn_empty().id();

    let mut strip = LayoutStrip::default();
    strip.append(e1);
    strip.append(e2);
    strip.append(e3);

    // [Single(e1), Single(e2), Single(e3)]
    strip.stack(e2, Side::West).unwrap();
    // [Stack([Single(e1), Single(e2)]), Single(e3)]

    // Convert e1 (in stack) to tabs with e4
    strip.convert_to_tabs(e1, e4).unwrap();
    // [Stack([Tabs([e1, e4]), Single(e2)]), Single(e3)]

    assert_eq!(strip.len(), 2);
    match strip.get(0).unwrap() {
        Column::Stack(items) => {
            assert_eq!(items.len(), 2);
            match &items[0] {
                StackItem::Tabs(tabs) => assert_eq!(tabs, &vec![e4, e1]),
                StackItem::Single(_) => panic!("Expected Tabs in stack"),
            }
        }
        _ => panic!("Expected Stack"),
    }

    // relative_positions should yield e1, e4 (same frame) and e2
    let get_window_frame = |_| Some(IRect::new(0, 0, 100, 100));
    let out: Vec<_> = strip
        .relative_positions(Size::new(1000, 400), &get_window_frame)
        .collect();

    // We expect e1, e4, e2 from the first column, and e3 from the second.
    assert_eq!(out.len(), 4);

    let e1_frame = out.iter().find(|(e, _)| *e == e1).unwrap().1;
    let e4_frame = out.iter().find(|(e, _)| *e == e4).unwrap().1;
    let e2_frame = out.iter().find(|(e, _)| *e == e2).unwrap().1;

    assert_eq!(e1_frame, e4_frame);
    assert_eq!(e1_frame.max.y, e2_frame.min.y);
}

/// Unstacking a window from a stack gives it its own column with full height.
#[test]
fn test_layout_unstack_gives_full_height() {
    let mut world = World::new();
    let entities = world.spawn_batch(vec![(), (), ()]).collect::<Vec<Entity>>();

    let mut strip = LayoutStrip::default();
    for &e in &entities {
        strip.append(e);
    }
    // [Stack(e0, e1), Single(e2)]
    strip.stack(entities[1], Side::West).unwrap();

    let get_window_frame = |_| Some(IRect::new(0, 0, 300, 250));

    // Before unstack: e0 and e1 share 500px height.
    let out: Vec<_> = strip
        .relative_positions(Size::new(1000, 500), &get_window_frame)
        .collect();
    let e1_height = out
        .iter()
        .find(|(e, _)| *e == entities[1])
        .unwrap()
        .1
        .height();
    assert!(e1_height < 500, "stacked e1 should not have full height");

    // Unstack e1: [Single(e0), Single(e1), Single(e2)]
    strip.unstack(entities[1], Side::East).unwrap();
    assert_eq!(strip.len(), 3);

    let out: Vec<_> = strip
        .relative_positions(Size::new(1000, 500), &get_window_frame)
        .collect();
    for (_, f) in &out {
        assert_eq!(
            f.height(),
            500,
            "after unstack every single column gets full viewport height"
        );
    }
}

/// Re-stacking after unstack restores shared height distribution.
#[test]
fn test_layout_restack_restores_shared_heights() {
    let mut world = World::new();
    let entities = world.spawn_batch(vec![(), ()]).collect::<Vec<Entity>>();

    let mut strip = LayoutStrip::default();
    strip.append(entities[0]);
    strip.append(entities[1]);

    let get_window_frame = |_| Some(IRect::new(0, 0, 300, 250));

    // Stack: [Stack(e0, e1)]
    strip.stack(entities[1], Side::West).unwrap();
    let out: Vec<_> = strip
        .relative_positions(Size::new(1000, 500), &get_window_frame)
        .collect();
    let heights: Vec<_> = out.iter().map(|(_, f)| f.height()).collect();
    assert_eq!(heights.iter().sum::<i32>(), 500);
    assert_eq!(heights.len(), 2);

    // Unstack: [Single(e0), Single(e1)]
    strip.unstack(entities[1], Side::East).unwrap();
    let out: Vec<_> = strip
        .relative_positions(Size::new(1000, 500), &get_window_frame)
        .collect();
    for (_, f) in &out {
        assert_eq!(f.height(), 500);
    }

    // Re-stack: [Stack(e0, e1)] — e1 stacks onto left neighbor e0
    strip.stack(entities[1], Side::West).unwrap();
    let out: Vec<_> = strip
        .relative_positions(Size::new(1000, 500), &get_window_frame)
        .collect();
    let heights: Vec<_> = out.iter().map(|(_, f)| f.height()).collect();
    assert_eq!(heights.iter().sum::<i32>(), 500);
    assert_eq!(heights.len(), 2);
}

/// When window frames include padding (logical frame is wider than the visual
/// window), columns must be placed edge-to-edge using the full logical width.
/// This ensures the visual gap between windows equals the sum of their padding.
#[test]
fn test_column_positions_with_padded_frames() {
    let mut world = World::new();
    let entities = world.spawn_batch(vec![(), (), ()]).collect::<Vec<Entity>>();

    let mut strip = LayoutStrip::default();
    for &e in &entities {
        strip.append(e);
    }

    // Simulate windows with padding=8: logical width = OS_width + 2*8.
    // Window 0: OS width 284, logical width 300
    // Window 1: OS width 384, logical width 400
    // Window 2: OS width 484, logical width 500
    let padded_frames = [
        IRect::new(0, 0, 300, 600), // logical frame with padding included
        IRect::new(0, 0, 400, 600),
        IRect::new(0, 0, 500, 600),
    ];

    let get_window_frame = |e: Entity| {
        if e == entities[0] {
            Some(padded_frames[0])
        } else if e == entities[1] {
            Some(padded_frames[1])
        } else {
            Some(padded_frames[2])
        }
    };

    let out: Vec<_> = strip
        .relative_positions(Size::new(1000, 600), &get_window_frame)
        .collect();
    assert_eq!(out.len(), 3);

    // Columns must be edge-to-edge: each column starts where the previous ends.
    let xs: Vec<_> = out.iter().map(|(_, f)| f.min.x).collect();
    assert_eq!(
        xs,
        vec![0, 300, 700],
        "columns must be edge-to-edge using logical widths"
    );

    // Right edge of each window must equal left edge of the next.
    for i in 0..out.len() - 1 {
        assert_eq!(
            out[i].1.max.x,
            out[i + 1].1.min.x,
            "window {} right edge must equal window {} left edge",
            i,
            i + 1
        );
    }
}

/// Frames with no padding (padding=0) should still produce edge-to-edge layout.
#[test]
fn test_column_positions_no_padding() {
    let mut world = World::new();
    let entities = world.spawn_batch(vec![(), (), ()]).collect::<Vec<Entity>>();

    let mut strip = LayoutStrip::default();
    for &e in &entities {
        strip.append(e);
    }

    let get_window_frame = |_| Some(IRect::new(0, 0, 300, 600));

    let out: Vec<_> = strip
        .relative_positions(Size::new(1000, 600), &get_window_frame)
        .collect();
    let xs: Vec<_> = out.iter().map(|(_, f)| f.min.x).collect();
    assert_eq!(xs, vec![0, 300, 600]);

    // No gaps or overlaps.
    for i in 0..out.len() - 1 {
        assert_eq!(out[i].1.max.x, out[i + 1].1.min.x);
    }
}

#[test]
fn test_convert_to_tabs() {
    let mut world = World::new();
    let e1 = world.spawn_empty().id();
    let e2 = world.spawn_empty().id();
    let e3 = world.spawn_empty().id();

    let mut strip = LayoutStrip::default();
    strip.append(e1);
    strip.append(e3);

    // Convert e1 to a tab group with follower e2
    strip.convert_to_tabs(e1, e2).unwrap();

    assert_eq!(strip.len(), 2);
    match strip.get(0).unwrap() {
        Column::Tabs(tabs) => {
            assert_eq!(tabs, vec![e2, e1]);
        }
        _ => panic!("Expected Tabs column"),
    }

    // Add another tab e4
    let e4 = world.spawn_empty().id();
    strip.convert_to_tabs(e1, e4).unwrap();
    assert_eq!(strip.len(), 2);
    match strip.get(0).unwrap() {
        Column::Tabs(tabs) => {
            assert_eq!(tabs, vec![e4, e2, e1]);
        }
        _ => panic!("Expected Tabs column"),
    }
}

#[test]
fn test_remove_from_tabs() {
    let mut world = World::new();
    let e1 = world.spawn_empty().id();
    let e2 = world.spawn_empty().id();
    let e3 = world.spawn_empty().id();

    let mut strip = LayoutStrip::default();
    strip.append(e1);
    strip.convert_to_tabs(e1, e2).unwrap();
    strip.convert_to_tabs(e1, e3).unwrap();

    assert_eq!(strip.len(), 1);

    // Remove e2 (follower)
    strip.remove(e2);
    assert_eq!(strip.len(), 1);
    match strip.get(0).unwrap() {
        Column::Tabs(tabs) => assert_eq!(tabs, vec![e3, e1]),
        _ => panic!(),
    }

    // Remove e1 (leader)
    strip.remove(e1);
    assert_eq!(strip.len(), 1);
    // Should convert back to Single since only e3 remains
    match strip.get(0).unwrap() {
        Column::Single(id) => assert_eq!(id, e3),
        _ => panic!("Expected Single column after removing all but one tab"),
    }
}

#[test]
fn test_tab_group_returns_all_siblings() {
    let mut world = World::new();
    let e1 = world.spawn_empty().id();
    let e2 = world.spawn_empty().id();
    let e3 = world.spawn_empty().id();

    let mut strip = LayoutStrip::default();
    strip.append(e1);
    strip.convert_to_tabs(e1, e2).unwrap();
    strip.append(e3);

    assert_eq!(strip.tab_group(e1), Some(vec![e2, e1]));
    assert_eq!(strip.tab_group(e2), Some(vec![e2, e1]));
    assert_eq!(strip.tab_group(e3), None);
}

#[test]
fn test_append_tab_group_merges_existing_members_without_duplicate_columns() {
    let mut world = World::new();
    let e1 = world.spawn_empty().id();
    let e2 = world.spawn_empty().id();
    let e3 = world.spawn_empty().id();

    let mut strip = LayoutStrip::default();
    strip.append(e2);
    strip.append(e3);

    strip.append_tab_group(&[e1, e2]);

    assert_eq!(strip.len(), 2);
    match strip.get(0).unwrap() {
        Column::Tabs(tabs) => assert_eq!(tabs, vec![e1, e2]),
        _ => panic!("Expected merged Tabs column"),
    }
    assert_eq!(strip.index_of(e1).unwrap(), 0);
    assert_eq!(strip.index_of(e2).unwrap(), 0);
    assert_eq!(strip.index_of(e3).unwrap(), 1);
    assert_eq!(strip.all_windows(), vec![e1, e2, e3]);
}

#[test]
fn test_tab_relative_positions_use_stable_slot_representative() {
    let mut world = World::new();
    let e1 = world.spawn_empty().id();
    let e2 = world.spawn_empty().id();

    let mut strip = LayoutStrip::default();
    strip.append(e1);
    strip.convert_to_tabs(e1, e2).unwrap();
    strip
        .get_column_mut(0)
        .expect("tab column")
        .move_to_front(e2);

    let get_window_frame = |entity| {
        if entity == e1 {
            Some(IRect::new(0, 0, 300, 600))
        } else {
            Some(IRect::new(900, 0, 1200, 400))
        }
    };

    let out = strip
        .relative_positions(Size::new(1000, 600), &get_window_frame)
        .collect::<Vec<_>>();

    assert_eq!(out.len(), 2);
    assert!(
        out.iter()
            .all(|(_, frame)| *frame == IRect::new(0, 0, 300, 600))
    );
}

#[test]
fn test_overlapping_frame_strategy_simulation() {
    let mut world = World::new();
    let e1 = world.spawn_empty().id();
    let e2 = world.spawn_empty().id();

    let mut strip = LayoutStrip::default();
    strip.append(e1);

    // Simulate detection logic from spawn_window_trigger
    let leader_match = Some(e1); // Mocked match from frame comparison

    if let Some(leader) = leader_match {
        strip.convert_to_tabs(leader, e2).unwrap();
    } else {
        strip.append(e2);
    }

    assert_eq!(strip.len(), 1);
    match strip.get(0).unwrap() {
        Column::Tabs(tabs) => assert_eq!(tabs, vec![e2, e1]),
        _ => panic!(),
    }
}

// Mirrors the real `detect_tabbed_windows` flow: spawn_window_trigger
// appends the new window to the strip first, and only then does the
// tab detector merge it into the leader's column. Before the fix, the
// follower was left in both columns, and right_neighbour from the
// duplicated entity would self-loop because index_of returned the Tabs
// column index, while the column at the next index was the orphaned
// Single(follower).
#[test]
fn test_convert_to_tabs_removes_pre_existing_follower_column() {
    let mut world = World::new();
    let leader = world.spawn_empty().id();
    let follower = world.spawn_empty().id();

    let mut strip = LayoutStrip::default();
    strip.append(leader);
    strip.append(follower);

    strip.convert_to_tabs(leader, follower).unwrap();

    assert_eq!(
        strip.len(),
        1,
        "follower must not remain in its own column after being tabbed onto leader",
    );
    match strip.get(0).unwrap() {
        Column::Tabs(tabs) => assert_eq!(tabs, vec![follower, leader]),
        other => panic!("expected Tabs column, got {other:?}"),
    }
}

#[test]
fn test_convert_to_tabs_no_self_loop_on_neighbour() {
    let mut world = World::new();
    let a = world.spawn_empty().id();
    let leader = world.spawn_empty().id();
    let follower = world.spawn_empty().id();
    let b = world.spawn_empty().id();

    let mut strip = LayoutStrip::default();
    strip.append(a);
    strip.append(leader);
    strip.append(follower);
    strip.append(b);

    strip.convert_to_tabs(leader, follower).unwrap();

    // Both leader-as-focus and follower-as-focus must navigate to `b`
    // east, not back onto themselves.
    assert_eq!(strip.right_neighbour(leader), Some(b));
    assert_eq!(strip.right_neighbour(follower), Some(b));
    assert_eq!(strip.left_neighbour(leader), Some(a));
    assert_eq!(strip.left_neighbour(follower), Some(a));
}

#[test]
fn test_convert_to_tabs_handles_follower_left_of_leader() {
    let mut world = World::new();
    let follower = world.spawn_empty().id();
    let leader = world.spawn_empty().id();
    let b = world.spawn_empty().id();

    let mut strip = LayoutStrip::default();
    strip.append(follower);
    strip.append(leader);
    strip.append(b);

    strip.convert_to_tabs(leader, follower).unwrap();

    assert_eq!(strip.len(), 2);
    match strip.get(0).unwrap() {
        Column::Tabs(tabs) => assert_eq!(tabs, vec![follower, leader]),
        other => panic!("expected Tabs column, got {other:?}"),
    }
    assert_eq!(strip.right_neighbour(leader), Some(b));
    assert_eq!(strip.right_neighbour(follower), Some(b));
}

#[test]
fn test_resolve_column_skips_stale_members() {
    let mut world = World::new();
    let stack_stale = world.spawn_empty().id();
    let stack_live = world.spawn_empty().id();
    let native_stale = world.spawn_empty().id();
    let native_live = world.spawn_empty().id();
    let single_stale = world.spawn_empty().id();

    let mut strip = LayoutStrip::default();
    strip.append(stack_stale);
    strip.append(stack_live);
    strip.stack(stack_live, Side::West).unwrap();
    strip.append_tab_group(&[native_stale, native_live]);
    strip.append(single_stale);

    let columns: Vec<_> = strip.columns().collect();

    // Plain stack: falls back to a lower member when `top()` is stale.
    let resolved =
        LayoutStrip::resolve_column(columns[0], |entity| (entity == stack_live).then_some(250));
    assert_eq!(resolved, Some(250));

    // Native tab group: falls back to a surviving tab when `top()` is stale.
    let resolved =
        LayoutStrip::resolve_column(columns[1], |entity| (entity == native_live).then_some(300));
    assert_eq!(resolved, Some(300));

    // Single stale column: resolves to None so callers skip it.
    assert_eq!(
        LayoutStrip::resolve_column(columns[2], |_| Option::<i32>::None),
        None
    );
}

#[test]
fn test_shift_origin_after_left_removal() {
    // Enough off-screen left strip: shifts by the full removed width.
    assert_eq!(shift_origin_after_left_removal(-800, 500, 0, true), -300);
    // Partial off-screen left strip in edge-invariant mode: clamps at viewport min x.
    assert_eq!(shift_origin_after_left_removal(-200, 500, 0, true), 0);
    // Leftmost column closed when clamped: stays pinned at viewport min x.
    assert_eq!(shift_origin_after_left_removal(0, 500, 0, true), 0);
    // Strip already scrolled past viewport min x (e.g. continuous swipe): neither snaps left nor widens the gap.
    assert_eq!(shift_origin_after_left_removal(150, 500, 0, true), 150);
    // Unclamped (auto_center or ManualStripOffset): preserves exact screen x.
    assert_eq!(shift_origin_after_left_removal(-238, 500, 0, false), 262);
    // Secondary displays with non-zero viewport origins clamp to their own min x.
    assert_eq!(shift_origin_after_left_removal(1600, 500, 1920, true), 1920);
    assert_eq!(
        shift_origin_after_left_removal(-2420, 500, -1920, true),
        -1920
    );
}

fn test_scrolling_with_ease(position: f64, settle: f64, ease: crate::ecs::SettleEase) -> Scrolling {
    Scrolling {
        velocity: 0.0,
        position,
        is_user_swiping: false,
        last_event: Duration::ZERO,
        moved_at: Duration::ZERO,
        input: crate::ecs::ScrollInput::Gesture,
        anchor: -800.0,
        settle: Some(settle),
        ease: Some(ease),
        detent: None,
        origin: -800.0,
        landing_focus: None,
        focus_at_start: None,
        start: None,
        fingers_down: false,
        lifted_at: None,
        caught: None,
        slope: 1.0,
        excess: None,
    }
}

#[test]
fn test_compensate_left_removal_preserves_and_retargets_settle_ease() {
    let config: Config = (
        crate::config::MainOptions {
            auto_center: Some(crate::config::AutoCenter::Off),
            animation_speed: Some(14.0),
            ..Default::default()
        },
        vec![],
    )
        .into();
    let shift = LeftRemovalShift {
        removed_width: 400,
        shift_settle: true,
        has_manual_offset: false,
        display_bounds: IRect::new(0, 0, 1920, 1080),
        viewport_min_x: 0,
    };

    // Case 1: unclamped translation shifts `from` and `settle` identically.
    let mut pos = Position(Origin::new(-900, 0));
    let mut scrolling = test_scrolling_with_ease(
        -900.0,
        -1100.0,
        crate::ecs::SettleEase {
            from: -800.0,
            start: 0.1,
            elapsed: 0.04,
            animation_speed: 14.0,
            flick: Some(-1200.0),
        },
    );
    compensate_left_removal(shift, &mut pos, None, Some(&mut scrolling), &config);
    let ease = scrolling.ease.expect("unclamped ease must be preserved");
    assert_eq!(ease.from, -400.0);
    assert_eq!(ease.elapsed, 0.04);
    assert_eq!(ease.flick, Some(-1200.0));
    assert_eq!(scrolling.settle, Some(-700.0));

    // Case 2: clamping changes the remaining distance, retargeting from rest velocity.
    let mut pos = Position(Origin::new(-100, 0));
    let mut scrolling = test_scrolling_with_ease(
        -100.0,
        -600.0,
        crate::ecs::SettleEase {
            from: -50.0,
            start: 0.0,
            elapsed: 0.05,
            animation_speed: 14.0,
            flick: None,
        },
    );
    compensate_left_removal(shift, &mut pos, None, Some(&mut scrolling), &config);
    let ease = scrolling.ease.expect("clamped ease must retarget");
    assert_eq!(scrolling.position, 0.0);
    assert_eq!(scrolling.settle, Some(-200.0));
    assert_eq!(ease.from, 0.0);
    assert_eq!(ease.elapsed, 0.0);
    assert!(
        ease.start > 0.0,
        "retargeted ease must carry positive curve entry for in-flight velocity, got {}",
        ease.start
    );

    // Case 3: clamping collapses distance to zero so ease marks finished immediately.
    let mut pos = Position(Origin::new(-100, 0));
    let mut scrolling = test_scrolling_with_ease(
        -100.0,
        -200.0,
        crate::ecs::SettleEase {
            from: -50.0,
            start: 0.0,
            elapsed: 0.02,
            animation_speed: 14.0,
            flick: None,
        },
    );
    compensate_left_removal(shift, &mut pos, None, Some(&mut scrolling), &config);
    let ease = scrolling.ease.expect("zero-distance settle marks finished");
    assert_eq!(scrolling.position, 0.0);
    assert_eq!(scrolling.settle, Some(0.0));
    assert_eq!(ease.start, 1.0);
    assert_eq!(ease.flick, None);
}

#[test]
fn test_compensate_left_removal_wide_mode_depends_on_display_aspect_ratio() {
    let config: Config = (
        crate::config::MainOptions {
            auto_center: Some(crate::config::AutoCenter::Wide),
            ..Default::default()
        },
        vec![],
    )
        .into();

    // Narrow 16:10 display (2048x1332): clamps rightward shift to viewport_min_x.
    let mut narrow_pos = Position(Origin::new(-200, 0));
    compensate_left_removal(
        LeftRemovalShift {
            removed_width: 500,
            shift_settle: true,
            has_manual_offset: false,
            display_bounds: IRect::new(0, 0, 2048, 1332),
            viewport_min_x: 0,
        },
        &mut narrow_pos,
        None,
        None,
        &config,
    );
    assert_eq!(narrow_pos.0.x, 0);

    // Wide 21:9 display (3440x1440): leaves centered strip unclamped.
    let mut wide_pos = Position(Origin::new(-200, 0));
    compensate_left_removal(
        LeftRemovalShift {
            removed_width: 500,
            shift_settle: true,
            has_manual_offset: false,
            display_bounds: IRect::new(0, 0, 3440, 1440),
            viewport_min_x: 0,
        },
        &mut wide_pos,
        None,
        None,
        &config,
    );
    assert_eq!(wide_pos.0.x, 300);
}

#[test]
fn binpack_heights_distributes_remainder_and_handles_count_zero() {
    assert_eq!(
        binpack_heights(&[600, 600, 600], MIN_WINDOW_HEIGHT, 800),
        Some(vec![267, 267, 266])
    );
    assert_eq!(
        binpack_heights(&[800, 800, 800], MIN_WINDOW_HEIGHT, 800),
        Some(vec![267, 267, 266])
    );
    assert_eq!(
        binpack_heights(&[100, 600, 600, 600], MIN_WINDOW_HEIGHT, 800),
        Some(vec![100, 234, 233, 233])
    );
    assert_eq!(binpack_heights(&[400, 400, 400, 400], 100, 390), None);
    assert_eq!(binpack_heights(&[350, 350], MIN_WINDOW_HEIGHT, 350), None);
    assert_eq!(binpack_heights(&[], MIN_WINDOW_HEIGHT, 800), Some(vec![]));
}

#[test]
fn short_non_overflowing_stack_with_capped_window_keeps_all_windows() {
    let (_world, mut strip, e) = strip_of(2);
    strip.stack(e[1], Side::West).unwrap();
    strip.take_even_splits();

    let frame = |entity| {
        let h = if entity == e[0] { 100 } else { 350 };
        Some(IRect::new(0, 0, 400, h))
    };
    let min_h = |entity| (entity == e[0]).then_some(100);
    let max_h = |entity| (entity == e[0]).then_some(100);

    let frames = strip.relative_positions_with_minimums(
        Size::new(1000, 350),
        &frame,
        &min_h,
        &max_h,
        &|_| FALLBACK_TOP_BAR_HEIGHT,
        &|_| WidthLimits::default(),
        &|_| false,
    );
    let heights: Vec<_> = frames.iter().map(|(_, f)| f.height()).collect();
    assert_eq!(heights, vec![100, 250]);
}

fn assert_positions_match_frames(
    strip: &LayoutStrip,
    widths: &std::collections::HashMap<Entity, i32>,
    limits: &std::collections::HashMap<Entity, WidthLimits>,
    expected_positions: &[i32],
) -> std::collections::HashMap<Entity, IRect> {
    let get_frame = |entity| widths.get(&entity).map(|&w| IRect::new(0, 0, w, 600));
    let get_limits = |entity| limits.get(&entity).copied().unwrap_or_default();
    let positions: Vec<_> = strip
        .column_positions_with_limits(&get_frame, 1200, get_limits, |_| false)
        .map(|(_, x)| x)
        .collect();
    assert_eq!(positions, expected_positions);
    strip
        .relative_positions_with_minimums(
            Size::new(1200, 800),
            &get_frame,
            &|_| None,
            &|_| None,
            &|_| FALLBACK_TOP_BAR_HEIGHT,
            &get_limits,
            &|_| false,
        )
        .into_iter()
        .collect()
}

#[test]
fn column_positions_and_relative_positions_match_across_width_limits() {
    let (_world, mut strip, e) = strip_of(3);
    strip.stack(e[1], Side::West).unwrap();
    let base_widths = std::collections::HashMap::from([(e[0], 350), (e[1], 650), (e[2], 400)]);

    // Wider uncapped under narrower uncapped -> master width (350).
    let frames = assert_positions_match_frames(
        &strip,
        &base_widths,
        &std::collections::HashMap::new(),
        &[0, 350],
    );
    assert_eq!(
        (
            frames[&e[0]].max.x,
            frames[&e[1]].max.x,
            frames[&e[2]].min.x
        ),
        (350, 350, 350)
    );

    // Max-capped narrow top above uncapped wide sibling -> next column at 512.
    let capped_widths = std::collections::HashMap::from([(e[0], 300), (e[1], 512), (e[2], 400)]);
    let capped_limits = std::collections::HashMap::from([(
        e[0],
        WidthLimits {
            min: None,
            max: Some(300),
        },
    )]);
    let frames = assert_positions_match_frames(&strip, &capped_widths, &capped_limits, &[0, 512]);
    assert_eq!(
        (
            frames[&e[0]].max.x,
            frames[&e[1]].max.x,
            frames[&e[2]].min.x
        ),
        (300, 512, 512)
    );

    // Min-width widening in Stack -> both widened to 500, next column at 500.
    let min_limits = std::collections::HashMap::from([(
        e[1],
        WidthLimits {
            min: Some(500),
            max: None,
        },
    )]);
    let frames = assert_positions_match_frames(&strip, &base_widths, &min_limits, &[0, 500]);
    assert_eq!(
        (
            frames[&e[0]].max.x,
            frames[&e[1]].max.x,
            frames[&e[2]].min.x
        ),
        (500, 500, 500)
    );

    // All-capped stack -> column advances by widest capped member (350).
    let all_capped_widths =
        std::collections::HashMap::from([(e[0], 500), (e[1], 500), (e[2], 400)]);
    let all_capped_limits = std::collections::HashMap::from([
        (
            e[0],
            WidthLimits {
                min: None,
                max: Some(300),
            },
        ),
        (
            e[1],
            WidthLimits {
                min: None,
                max: Some(350),
            },
        ),
    ]);
    let frames =
        assert_positions_match_frames(&strip, &all_capped_widths, &all_capped_limits, &[0, 350]);
    assert_eq!(
        (
            frames[&e[0]].max.x,
            frames[&e[1]].max.x,
            frames[&e[2]].min.x
        ),
        (300, 350, 350)
    );
}

#[test]
fn single_column_positions_match_relative_positions_across_width_limits() {
    let (_world2, single_strip, s) = strip_of(2);
    let frames = assert_positions_match_frames(
        &single_strip,
        &std::collections::HashMap::from([(s[0], 300), (s[1], 400)]),
        &std::collections::HashMap::from([(
            s[0],
            WidthLimits {
                min: Some(400),
                max: None,
            },
        )]),
        &[0, 400],
    );
    assert_eq!((frames[&s[0]].max.x, frames[&s[1]].min.x), (400, 400));

    let frames = assert_positions_match_frames(
        &single_strip,
        &std::collections::HashMap::from([(s[0], 500), (s[1], 400)]),
        &std::collections::HashMap::from([(
            s[0],
            WidthLimits {
                min: None,
                max: Some(300),
            },
        )]),
        &[0, 300],
    );
    assert_eq!((frames[&s[0]].max.x, frames[&s[1]].min.x), (300, 300));
}

#[test]
fn stack_with_missing_top_frame_aligns_rows_and_column_width() {
    const DISPLAY_WIDTH: i32 = 1024;
    const DISPLAY_HEIGHT: i32 = 768;

    let mut world = World::new();
    let s: Vec<Entity> = (0..4).map(|_| world.spawn_empty().id()).collect();
    // Build stack [s[0], s[1], s[2]] in column 0 followed by s[3] in column 1.
    let mut ordered = LayoutStrip::new(0, 0);
    ordered.insert_at(0, s[0]);
    ordered.insert_at(1, s[1]);
    ordered.stack(s[1], Side::West).unwrap();
    ordered.insert_at(1, s[2]);
    ordered.stack(s[2], Side::West).unwrap();
    ordered.insert_at(1, s[3]);

    // s[0] has no frame yet (None) with a 700px minimum (Sol R2 S3), s[1] is capped at 300,
    // s[2] is 512 uncapped, s[3] is 400.
    let widths = std::collections::HashMap::from([(s[1], 300), (s[2], 512), (s[3], 400)]);
    let limits = std::collections::HashMap::from([
        (
            s[0],
            WidthLimits {
                min: Some(700),
                max: None,
            },
        ),
        (
            s[1],
            WidthLimits {
                min: None,
                max: Some(300),
            },
        ),
    ]);
    let get_frame = |e: Entity| {
        widths
            .get(&e)
            .map(|w| IRect::new(0, 0, *w, DISPLAY_HEIGHT / 3))
    };
    let get_limits = |e: Entity| limits.get(&e).copied().unwrap_or_default();

    let frames: std::collections::HashMap<Entity, IRect> = ordered
        .relative_positions_with_minimums(
            IVec2::new(DISPLAY_WIDTH, DISPLAY_HEIGHT),
            &get_frame,
            &|_| None,
            &|_| None,
            &|_| 30,
            &get_limits,
            &|_| false,
        )
        .into_iter()
        .collect();
    let positions: Vec<(i32, i32)> = ordered
        .column_positions_with_limits(&get_frame, DISPLAY_WIDTH, get_limits, |_| false)
        .map(|(col, x)| {
            (
                x,
                col.effective_width(DISPLAY_WIDTH, &get_frame, &get_limits, &|_| false)
                    .unwrap(),
            )
        })
        .collect();

    assert!(frames.contains_key(&s[1]));
    assert!(
        frames.contains_key(&s[2]),
        "third window with frame must still be placed"
    );
    assert_eq!(frames[&s[1]].width(), 300);
    assert_eq!(frames[&s[2]].width(), 512);
    assert_eq!(positions, vec![(0, 512), (512, 400)]);
    assert_eq!(frames[&s[3]].min.x, 512);
}

#[test]
fn layout_clamps_non_oversized_columns_to_viewport_before_minimums() {
    const VIEWPORT_W: i32 = 1914;
    const VIEWPORT_H: i32 = 1044;

    let mut world = World::new();
    let e: Vec<Entity> = (0..6).map(|_| world.spawn_empty().id()).collect();

    // col 0: Single(e[0]) oversized (2042) -> clamps to 1914
    // col 1: Stack([e[1], e[2]]) oversized (2042) -> clamps to 1914
    // col 2: Single(e[3]) oversized with WidthLimits.min = 2000 -> widens to 2000
    // col 3: Single(e[4]) oversized with allow_oversized = true -> stays 2400
    // col 4: Fullscreen(e[5]) at 2048 -> stays 2048 (native fullscreen)
    let mut strip = LayoutStrip::new(0, 0);
    strip.append(e[0]);
    strip.append(e[1]);
    strip.append(e[2]);
    strip.stack(e[2], Side::West).unwrap();
    strip.append(e[3]);
    strip.append(e[4]);
    strip.append(e[5]);
    *strip.get_column_mut(4).unwrap() = Column::Fullscreen(e[5]);

    let widths = std::collections::HashMap::from([
        (e[0], 2042),
        (e[1], 2042),
        (e[2], 2042),
        (e[3], 2000),
        (e[4], 2400),
        (e[5], 2048),
    ]);
    let limits = std::collections::HashMap::from([(
        e[3],
        WidthLimits {
            min: Some(2000),
            max: None,
        },
    )]);
    let get_frame = |entity: Entity| {
        widths
            .get(&entity)
            .map(|w| IRect::new(0, 0, *w, VIEWPORT_H / 2))
    };
    let get_limits = |entity: Entity| limits.get(&entity).copied().unwrap_or_default();
    let allow_oversized = |entity: Entity| entity == e[4];

    let frames: std::collections::HashMap<Entity, IRect> = strip
        .relative_positions_with_minimums(
            Size::new(VIEWPORT_W, VIEWPORT_H),
            &get_frame,
            &|_| None,
            &|_| None,
            &|_| FALLBACK_TOP_BAR_HEIGHT,
            &get_limits,
            &allow_oversized,
        )
        .into_iter()
        .collect();
    let col_widths: Vec<i32> = strip
        .columns()
        .map(|col| {
            col.effective_width(VIEWPORT_W, &get_frame, &get_limits, &allow_oversized)
                .unwrap()
        })
        .collect();

    assert_eq!(frames[&e[0]].width(), VIEWPORT_W);
    assert_eq!(frames[&e[1]].width(), VIEWPORT_W);
    assert_eq!(frames[&e[2]].width(), VIEWPORT_W);
    assert_eq!(frames[&e[3]].width(), 2000);
    assert_eq!(frames[&e[4]].width(), 2400);
    assert_eq!(frames[&e[5]].width(), 2048);
    assert_eq!(col_widths, vec![VIEWPORT_W, VIEWPORT_W, 2000, 2400, 2048]);
}

#[test]
fn contradictory_min_exceeding_max_height_respects_maximum() {
    // Both the single-window fast path and the stacked path must cap
    // contradictory MinimumHeight > MaximumHeight at MaximumHeight,
    // and ignore non-positive MaximumHeight.
    let (_world, single_strip, single_e) = strip_of(2);
    let frame = |_| Some(IRect::new(0, 0, 400, 400));
    let single_min = |entity| (entity == single_e[0]).then_some(350);
    let single_max = |entity| {
        if entity == single_e[0] {
            Some(150)
        } else {
            Some(0)
        }
    };
    let single_frames: std::collections::HashMap<Entity, IRect> = single_strip
        .relative_positions_with_minimums(
            Size::new(1000, 800),
            &frame,
            &single_min,
            &single_max,
            &|_| FALLBACK_TOP_BAR_HEIGHT,
            &|_| WidthLimits::default(),
            &|_| false,
        )
        .into_iter()
        .collect();
    assert_eq!(single_frames[&single_e[0]].height(), 150);
    assert_eq!(single_frames[&single_e[1]].height(), 800);

    let (_world, mut strip, e) = strip_of(2);
    strip.stack(e[1], Side::West).unwrap();
    // Window 0 reports contradictory MinimumHeight(350) > MaximumHeight(150).
    let min_h = |entity| (entity == e[0]).then_some(350);
    let max_h = |entity| (entity == e[0]).then_some(150);

    let frames: std::collections::HashMap<Entity, IRect> = strip
        .relative_positions_with_minimums(
            Size::new(1000, 800),
            &frame,
            &min_h,
            &max_h,
            &|_| FALLBACK_TOP_BAR_HEIGHT,
            &|_| WidthLimits::default(),
            &|_| false,
        )
        .into_iter()
        .collect();
    assert_eq!(frames[&e[0]].height(), 150);
    assert_eq!(frames[&e[1]].height(), 650);
    assert_eq!(frames[&e[0]].max.y, frames[&e[1]].min.y);
}

#[test]
fn binpack_heights_rejects_non_positive_inputs() {
    assert_eq!(binpack_heights(&[-50, 500], MIN_WINDOW_HEIGHT, 800), None);
    assert_eq!(binpack_heights(&[0, 500], MIN_WINDOW_HEIGHT, 800), None);
    assert_eq!(binpack_heights(&[300, 300], MIN_WINDOW_HEIGHT, 0), None);
    assert_eq!(binpack_heights(&[300, 300], 0, 800), None);
    assert_eq!(binpack_heights(&[], MIN_WINDOW_HEIGHT, 800), Some(vec![]));
}

fn assert_constrained_heights_seed(
    seed: u64,
    total_height: i32,
    effective_mins: &[i32],
    maximums: &[Option<i32>],
    top_bars: &[i32],
) {
    let count = effective_mins.len();
    if effective_mins.iter().sum::<i32>() <= total_height {
        let mut h = even_heights(count, total_height);
        hold_maximum_heights(&mut h, maximums);
        hold_minimum_heights(&mut h, effective_mins, 0, total_height);
        for (i, &height) in h.iter().enumerate() {
            assert!(
                height >= effective_mins[i],
                "seed={seed}: window {i} height {height} < effective min {}",
                effective_mins[i]
            );
            if let Some(max_h) = maximums[i] {
                assert!(
                    height <= max_h,
                    "seed={seed}: window {i} height {height} > max {max_h}"
                );
            }
        }
        if maximums.iter().any(Option::is_none) {
            assert_eq!(
                h.iter().sum::<i32>(),
                total_height,
                "seed={seed}: stack with uncapped window must fill total_height"
            );
        } else {
            assert!(
                h.iter().sum::<i32>() <= total_height,
                "seed={seed}: all-capped stack must not exceed total_height"
            );
        }
    }

    let floors: Vec<i32> = effective_mins
        .iter()
        .zip(maximums)
        .map(|(&m, &max_v)| {
            let f = m.max(MIN_WINDOW_HEIGHT);
            max_v.map_or(f, |cap| f.min(cap))
        })
        .collect();
    let rows = overlapping_rows(total_height, &floors, top_bars);
    assert_eq!(rows.len(), count);
    for (i, row) in rows.iter().enumerate() {
        assert!(
            row.height >= floors[i],
            "seed={seed}: overlapping row {i} height {} < floor {}",
            row.height,
            floors[i]
        );
        if i > 0 {
            assert!(
                row.y >= rows[i - 1].y + top_bars[i - 1],
                "seed={seed}: overlapping row {i} covered row {}'s top bar",
                i - 1
            );
        }
    }
}

#[test]
fn prop_constrained_stack_height_invariants() {
    let multiplier = std::env::var("PANERU_PROP_MULTIPLIER")
        .ok()
        .and_then(|raw| raw.parse::<u64>().ok())
        .map_or(1, |value| value.clamp(1, 100));
    let mut state: u64 = 0x4249_4E50_4143;
    let next_u64 = |state: &mut u64| {
        *state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = *state;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    };
    let range_i32 = |state: &mut u64, lo: i32, hi: i32| {
        let span = u64::try_from(i64::from(hi) - i64::from(lo) + 1).unwrap();
        lo + i32::try_from(next_u64(state) % span).unwrap()
    };

    for seed in 0..(200 * multiplier) {
        let count = usize::try_from(1 + (next_u64(&mut state) % 7)).unwrap();
        let total_height = range_i32(&mut state, 150, 2200);
        let raw_heights: Vec<i32> = (0..count)
            .map(|_| range_i32(&mut state, -20, 1400))
            .collect();
        let min_height = range_i32(&mut state, 0, 300);

        if let Some(packed) = binpack_heights(&raw_heights, min_height, total_height) {
            assert_eq!(packed.len(), count, "seed={seed}: packed length mismatch");
            assert_eq!(
                packed.iter().sum::<i32>(),
                total_height,
                "seed={seed}: binpack_heights sum must equal total_height"
            );
            for &h in &packed {
                assert!(
                    h > 0,
                    "seed={seed}: binpack_heights produced non-positive height {h}"
                );
            }
        }

        let maximums: Vec<Option<i32>> = (0..count)
            .map(|_| ((next_u64(&mut state) % 3) == 0).then(|| range_i32(&mut state, 40, 900)))
            .collect();
        let effective_mins: Vec<i32> = (0..count)
            .map(|i| {
                let raw = if (next_u64(&mut state) % 2) == 0 {
                    range_i32(&mut state, 0, 600)
                } else {
                    0
                };
                maximums[i].map_or(raw, |m| raw.min(m))
            })
            .collect();
        let top_bars: Vec<i32> = (0..count).map(|_| range_i32(&mut state, 24, 96)).collect();
        assert_constrained_heights_seed(seed, total_height, &effective_mins, &maximums, &top_bars);
    }
}

#[test]
fn relative_positions_widens_extreme_floor_sums_without_overflow() {
    let mut world = World::new();
    let w1 = world.spawn_empty().id();
    let w2 = world.spawn_empty().id();
    let mut strip = LayoutStrip::new(1, 0);
    strip.append(w1);
    strip.append(w2);
    strip
        .stack(w2, crate::commands::Side::West)
        .expect("stack two windows");

    let viewport = Size::new(1200, 800);
    let frames = std::collections::HashMap::from([
        (w1, IRect::new(0, 0, 600, 400)),
        (w2, IRect::new(0, 400, 600, 800)),
    ]);
    let minimums = std::collections::HashMap::from([(w1, 200), (w2, i32::MAX)]);

    let positions = strip.relative_positions_with_minimums(
        viewport,
        &|e| frames.get(&e).copied(),
        &|e| minimums.get(&e).copied(),
        &|_| None,
        &|_| FALLBACK_TOP_BAR_HEIGHT,
        &|_| WidthLimits::default(),
        &|_| false,
    );
    assert_eq!(positions.len(), 2);
    assert_eq!(positions[0].1.min.y, 0);
    assert!(positions[1].1.min.y >= FALLBACK_TOP_BAR_HEIGHT);
    assert!(positions[0].1.max.y >= positions[0].1.min.y);
    assert_eq!(
        positions[1].1.max.y,
        i32::MAX,
        "second row with y > 0 and i32::MAX minimum must saturate its bottom at i32::MAX"
    );
}
