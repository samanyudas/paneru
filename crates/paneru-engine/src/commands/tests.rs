use super::*;
use bevy::prelude::*;

fn setup_world_with_layout() -> (World, LayoutStrip, Vec<Entity>) {
    let mut world = World::new();
    // e0, e1 are stacked, e2 is single, e3 is single
    let entities = world
        .spawn_batch(vec![(), (), (), ()])
        .collect::<Vec<Entity>>();

    let mut strip = LayoutStrip::default();
    strip.append(entities[0]); // This will become a stack
    strip.append(entities[1]);
    strip.append(entities[2]);
    strip.append(entities[3]);
    strip.stack(entities[1], Side::West).unwrap(); // Stack e1 onto e0

    (world, strip, entities)
}

#[test]
fn edge_step_reaches_the_end_column_before_the_display() {
    let (mut world, strip, entities) = setup_world_with_layout();
    let (e0, e1, e2, e3) = (entities[0], entities[1], entities[2], entities[3]);

    // [e0, e1] is the first column, e3 the last.
    assert_eq!(edge_step(&strip, Some(e2), Side::West), EdgeStep::Column(0));
    assert_eq!(edge_step(&strip, Some(e2), Side::East), EdgeStep::Column(2));
    assert_eq!(edge_step(&strip, Some(e1), Side::West), EdgeStep::Display);
    assert_eq!(edge_step(&strip, Some(e0), Side::West), EdgeStep::Display);
    assert_eq!(edge_step(&strip, Some(e3), Side::East), EdgeStep::Display);
    assert_eq!(edge_step(&strip, Some(e1), Side::East), EdgeStep::Column(2));
    // A window outside the strip, or none, reaches the end column first.
    let floating = world.spawn_empty().id();
    assert_eq!(
        edge_step(&strip, Some(floating), Side::West),
        EdgeStep::Column(0)
    );
    assert_eq!(edge_step(&strip, None, Side::East), EdgeStep::Column(2));
    // An empty strip has no column to reach.
    let empty = LayoutStrip::default();
    assert_eq!(edge_step(&empty, Some(e0), Side::West), EdgeStep::Display);
    assert_eq!(edge_step(&empty, None, Side::East), EdgeStep::Display);
}

#[test]
fn swap_to_an_end_moves_the_whole_stack() {
    let (_world, mut strip, entities) = setup_world_with_layout();
    let (e0, e1, e3) = (entities[0], entities[1], entities[3]);

    assert_eq!(swap_in_strip(&mut strip, e1, &Direction::Last), Some(()));
    assert_eq!(strip.index_of(e0).ok(), Some(2));
    assert_eq!(strip.index_of(e1).ok(), Some(2));
    assert_eq!(
        strip.first().ok().and_then(|column| column.top()),
        Some(entities[2])
    );
    assert!(matches!(strip.last(), Ok(Column::Stack(items)) if items.len() == 2));
    assert_eq!(strip.index_of(e3).ok(), Some(1));
}

#[test]
fn test_get_window_in_direction_simple() {
    let (_world, strip, entities) = setup_world_with_layout();
    let e0 = entities[0];
    let e2 = entities[2];
    let e3 = entities[3];
    let east = Direction::East;
    let west = Direction::West;

    // From e2, east should be e3, west should be e0 (top of stack)
    assert_eq!(get_window_in_direction(&east, e2, &strip), Some(e3));
    assert_eq!(get_window_in_direction(&west, e2, &strip), Some(e0));

    // From e3, west is e2, east is None
    assert_eq!(get_window_in_direction(&west, e3, &strip), Some(e2));
    assert_eq!(get_window_in_direction(&east, e3, &strip), None);

    // From e0, east is e2, west is None
    assert_eq!(get_window_in_direction(&east, e0, &strip), Some(e2));
    assert_eq!(get_window_in_direction(&west, e0, &strip), None);
}

#[test]
fn test_get_window_in_direction_stacked() {
    let (_world, strip, entities) = setup_world_with_layout();
    let e0 = entities[0];
    let e1 = entities[1];
    let north = Direction::North;
    let south = Direction::South;

    // From e0 (top of stack), south should be e1, north is None
    assert_eq!(get_window_in_direction(&south, e0, &strip), Some(e1));
    assert_eq!(get_window_in_direction(&north, e0, &strip), None);

    // From e1 (bottom of stack), north should be e0, south is None
    assert_eq!(get_window_in_direction(&north, e1, &strip), Some(e0));
    assert_eq!(get_window_in_direction(&south, e1, &strip), None);
}

#[test]
fn test_get_window_in_direction_adjacent_stacks() {
    // Layout: [Stack(e0, e1), Stack(e2, e3)]
    let mut world = World::new();
    let entities = world
        .spawn_batch(vec![(), (), (), ()])
        .collect::<Vec<Entity>>();

    let mut strip = LayoutStrip::default();
    strip.append(entities[0]);
    strip.append(entities[1]);
    strip.append(entities[2]);
    strip.append(entities[3]);
    strip.stack(entities[1], Side::West).unwrap(); // Stack e1 onto e0: [Stack(e0, e1), e2, e3]
    strip.stack(entities[3], Side::West).unwrap(); // Stack e3 onto e2: [Stack(e0, e1), Stack(e2, e3)]

    let east = Direction::East;
    let west = Direction::West;

    // From e0 (top-left), east should go to e2 (top-right)
    assert_eq!(
        get_window_in_direction(&east, entities[0], &strip),
        Some(entities[2])
    );
    // From e1 (bottom-left), east should go to e3 (bottom-right)
    assert_eq!(
        get_window_in_direction(&east, entities[1], &strip),
        Some(entities[3])
    );
    // From e2 (top-right), west should go to e0 (top-left)
    assert_eq!(
        get_window_in_direction(&west, entities[2], &strip),
        Some(entities[0])
    );
    // From e3 (bottom-right), west should go to e1 (bottom-left)
    assert_eq!(
        get_window_in_direction(&west, entities[3], &strip),
        Some(entities[1])
    );
}

#[test]
fn display_in_direction_follows_a_horizontal_arrangement() {
    let built_in = IRect::new(0, 0, 1512, 982);
    let right = IRect::new(1512, -200, 1512 + 2560, 1240);
    let displays = [(2, right)];

    assert_eq!(
        display_in_direction(&Direction::East, built_in, displays),
        Some(2)
    );
    assert_eq!(
        display_in_direction(&Direction::West, right, [(1, built_in)]),
        Some(1)
    );
    for direction in [Direction::West, Direction::North, Direction::South] {
        assert_eq!(display_in_direction(&direction, built_in, displays), None);
    }
}

#[test]
fn display_in_direction_follows_a_vertical_arrangement() {
    let built_in = IRect::new(0, 0, 1512, 982);
    // A wider display above, offset to the left.
    let above = IRect::new(-500, -1440, 2060, 0);
    let displays = [(2, above)];

    assert_eq!(
        display_in_direction(&Direction::North, built_in, displays),
        Some(2)
    );
    assert_eq!(
        display_in_direction(&Direction::South, above, [(1, built_in)]),
        Some(1)
    );
    for direction in [Direction::South, Direction::West, Direction::East] {
        assert_eq!(display_in_direction(&direction, built_in, displays), None);
    }
}

#[test]
fn display_in_direction_prefers_an_overlapping_display_then_the_nearest() {
    let center = IRect::new(0, 0, 1000, 800);
    let beside = IRect::new(3000, 0, 4000, 800);
    let diagonal = IRect::new(1000, -900, 2000, -100);
    let near = IRect::new(1000, 100, 2000, 900);

    assert_eq!(
        display_in_direction(&Direction::East, center, [(1, diagonal), (2, beside)]),
        Some(2)
    );
    assert_eq!(
        display_in_direction(&Direction::East, center, [(2, beside), (3, near)]),
        Some(3)
    );
    assert_eq!(
        display_in_direction(&Direction::First, center, [(3, near)]),
        None
    );
}

#[test]
fn pick_nearest_in_direction_east_picks_closer() {
    let mut world = World::new();
    let near = world.spawn(()).id();
    let far = world.spawn(()).id();
    let focused = bevy::math::IVec2::new(0, 0);
    let candidates = vec![
        (near, bevy::math::IVec2::new(10, 0)),
        (far, bevy::math::IVec2::new(50, 0)),
    ];
    assert_eq!(
        pick_nearest_in_direction(&Direction::East, focused, candidates),
        Some(near),
    );
}

#[test]
fn pick_nearest_in_direction_respects_cone() {
    let mut world = World::new();
    let candidate = world.spawn(()).id();
    let focused = bevy::math::IVec2::new(0, 0);
    // y/x ratio > 1 → outside the 45° east cone.
    let candidates = vec![(candidate, bevy::math::IVec2::new(10, 20))];
    assert_eq!(
        pick_nearest_in_direction(&Direction::East, focused, candidates),
        None,
    );
}

#[test]
fn pick_nearest_in_direction_ignores_wrong_side() {
    let mut world = World::new();
    let west_one = world.spawn(()).id();
    let focused = bevy::math::IVec2::new(0, 0);
    let candidates = vec![(west_one, bevy::math::IVec2::new(-10, 0))];
    assert_eq!(
        pick_nearest_in_direction(&Direction::East, focused, candidates),
        None,
    );
}

#[test]
fn pick_nearest_in_direction_first_last_return_none() {
    let mut world = World::new();
    let any = world.spawn(()).id();
    let focused = bevy::math::IVec2::new(0, 0);
    let candidates = vec![(any, bevy::math::IVec2::new(10, 0))];
    assert_eq!(
        pick_nearest_in_direction(&Direction::First, focused, candidates.clone()),
        None,
    );
    assert_eq!(
        pick_nearest_in_direction(&Direction::Last, focused, candidates),
        None,
    );
}
