//! Several numbered desktops on one display inside one native Space.

use std::time::Duration;

use bevy::prelude::*;

use crate::commands::{Direction, Operation, Side};
use crate::config::{Config, MainOptions};
use crate::ecs::ActiveWorkspaceMarker;
use crate::ecs::layout::LayoutStrip;
use crate::events::Event;
use crate::manager::Origin;
use crate::platform::{WinID, WorkspaceId};
use crate::types::argv::parse_command;

use super::*;

type Layout = (Vec<(WorkspaceId, u32, Vec<Entity>, bool)>, Vec<IRect>);

/// Every strip with its windows and whether it is active, then every window's
/// frame as macOS has it.
fn layout(harness: &mut TestHarness) -> Layout {
    let world = harness.world();
    let mut strips = world
        .query::<(&LayoutStrip, Has<ActiveWorkspaceMarker>)>()
        .iter(world)
        .map(|(strip, active)| (strip.id(), strip.virtual_index, strip.all_windows(), active))
        .collect::<Vec<_>>();
    strips.sort();
    let frames = (0..3).map(|id| harness.mock_state.ax_frame(id)).collect();
    (strips, frames)
}

#[test]
fn virtual_workspace_commands_change_nothing() {
    let mut harness = TestHarness::new().with_windows(3);
    // Window 1 is under window 0 in a stack, so a `virtualfocus south` that
    // still focused stack neighbours would move focus.
    harness.run(vec![
        Event::MenuOpened { window_id: 0 },
        window_command(Operation::Focus(Direction::East)),
        window_command(Operation::Stack(Side::West)),
        window_command(Operation::Focus(Direction::North)),
    ]);
    harness.advance(Duration::from_secs(1));
    let before = layout(&mut harness);
    assert_eq!(before.0.len(), 1, "the test starts with one strip");
    assert_eq!(before.0[0].2.len(), 3);
    crate::assert_focused!(harness.world(), 0);

    for argv in [
        "window virtualnum 2",
        "window virtualnum 1",
        "window virtual south",
        "window virtual 2",
        "window virtualadd",
        "window virtualfocus south",
        "window virtualfocus north",
        "window virtualmove south",
        "window virtualmove 2",
        "window virtualmovenum 2",
        "window virtualsend south",
        "window virtualsend 2",
        "window virtualsendnum 2",
    ] {
        let words = argv.split(' ').collect::<Vec<_>>();
        let command = parse_command(&words).expect("a virtual workspace command still parses");
        harness.run(vec![Event::Command { command }]);
        harness.advance(Duration::from_secs(1));

        assert_eq!(layout(&mut harness), before, "`{argv}` must change nothing");
        crate::assert_focused!(harness.world(), 0);
    }
}

/// Where the first parked window has its top left corner. The others are a few
/// points further out.
const CORNER: IVec2 = IVec2::new(
    TEST_DISPLAY_WIDTH - crate::ecs::layout::PARKED_STRIP_SLIVER,
    TEST_DISPLAY_HEIGHT - crate::ecs::layout::PARKED_STRIP_SLIVER,
);

fn strip_entity(harness: &mut TestHarness, number: u32) -> Entity {
    let world = harness.world();
    world
        .query::<(Entity, &LayoutStrip)>()
        .iter(world)
        .find(|(_, strip)| strip.id() == TEST_WORKSPACE_ID && strip.virtual_index == number)
        .map(|(entity, _)| entity)
        .expect("the desktop exists")
}

/// Adds a hidden, empty desktop with index `number` to the Space.
fn add_hidden_desktop(harness: &mut TestHarness, number: u32) {
    let first = strip_entity(harness, 0);
    let world = harness.world();
    let display = world.get::<ChildOf>(first).expect("a display").parent();
    world.spawn((
        LayoutStrip::new(TEST_WORKSPACE_ID, number),
        crate::ecs::Position(CORNER),
        ChildOf(display),
    ));
    harness.settle();
}

/// Shows desktop `number` and gives the switch two frames, so windows that
/// slide there are still on their way.
fn show_desktop(harness: &mut TestHarness, number: u32) {
    let entity = strip_entity(harness, number);
    harness
        .world()
        .entity_mut(entity)
        .insert(ActiveWorkspaceMarker);
    harness.advance(Duration::from_millis(48));
}

fn frames(harness: &TestHarness, windows: impl IntoIterator<Item = WinID>) -> Vec<IRect> {
    windows
        .into_iter()
        .map(|id| harness.mock_state.ax_frame(id))
        .collect()
}

fn all_parked(harness: &TestHarness, windows: impl IntoIterator<Item = WinID>) -> bool {
    frames(harness, windows)
        .iter()
        .all(|frame| frame.min.y == CORNER.y && frame.min.x >= CORNER.x)
}

fn sliding_config() -> Config {
    (
        MainOptions {
            swipe_gesture_fingers: Some(3),
            animation_speed: Some(14.0),
            reap_empty_workspaces: Some(true),
            ..Default::default()
        },
        vec![],
    )
        .into()
}

/// Five windows in columns that do not fit the display, with the strip
/// scrolled to the third, and an empty second desktop.
fn scrolled_desktop() -> TestHarness {
    let mut harness = TestHarness::new()
        .with_config(sliding_config())
        .with_windows(5);
    harness.run(vec![
        Event::MenuOpened { window_id: 0 },
        window_command(Operation::Focus(Direction::First)),
        window_command(Operation::Focus(Direction::East)),
        window_command(Operation::Focus(Direction::East)),
    ]);
    harness.advance(Duration::from_secs(2));
    add_hidden_desktop(&mut harness, 1);
    harness
}

/// The strip an empty desktop replaces parks at once, windows included, and
/// comes back at once with every window where it was.
#[test]
fn an_empty_desktop_hides_the_windows_and_going_back_restores_them() {
    let mut harness = scrolled_desktop();
    let before = frames(&harness, 0..5);

    show_desktop(&mut harness, 1);
    assert!(
        all_parked(&harness, 0..5),
        "the windows left at once: {:?}",
        frames(&harness, 0..5)
    );
    harness.advance(Duration::from_secs(2));
    assert!(all_parked(&harness, 0..5), "and they stay away");

    show_desktop(&mut harness, 0);
    assert_eq!(
        frames(&harness, 0..5),
        before,
        "each window is back at once"
    );
    harness.advance(Duration::from_secs(2));
    assert_eq!(frames(&harness, 0..5), before, "and it stays there");
}

/// An empty desktop stays when the user leaves it, also with the option that
/// once removed empty workspaces.
#[test]
fn an_empty_desktop_stays_until_it_is_closed() {
    let mut harness = scrolled_desktop();
    show_desktop(&mut harness, 1);
    show_desktop(&mut harness, 0);
    harness.advance(Duration::from_secs(2));

    let (strips, _) = layout(&mut harness);
    assert_eq!(
        strips
            .iter()
            .map(|(_, number, windows, active)| (*number, windows.len(), *active))
            .collect::<Vec<_>>(),
        [(0, 5, true), (1, 0, false)]
    );
}

/// A strip that is on its way when its desktop hides comes back where it was
/// headed, and nothing moves it out of the corner in between: neither its
/// momentum nor a late cancel of the swipe.
#[test]
fn a_strip_hidden_on_its_way_parks_and_comes_back_where_it_was_headed() {
    for touch in [false, true] {
        let start = || {
            let mut harness = scrolled_desktop();
            if touch {
                harness.world().write_message(Event::TouchpadDown);
            }
            harness.world().write_message(Event::Swipe {
                delta: 0.05,
                fingers: 3,
                distance_cm: 0.0,
            });
            if touch {
                harness.advance(Duration::from_millis(32));
                harness.world().write_message(Event::TouchpadUp);
            }
            harness.advance(Duration::from_millis(80));
            harness
        };
        let mut stays = start();
        let moving = frames(&stays, 0..5);
        stays.advance(Duration::from_secs(3));
        let headed = frames(&stays, 0..5);
        assert_ne!(moving, headed, "test setup: the strip is on its way");

        let mut harness = start();
        show_desktop(&mut harness, 1);
        assert!(
            all_parked(&harness, 0..5),
            "touch {touch}: it parks at once"
        );
        harness.world().write_message(Event::SwipeCancel);
        harness.advance(Duration::from_secs(3));
        assert!(all_parked(&harness, 0..5), "touch {touch}: it stays parked");

        show_desktop(&mut harness, 0);
        harness.world().write_message(Event::SwipeCancel);
        harness.advance(Duration::from_secs(3));
        assert_eq!(frames(&harness, 0..5), headed, "touch {touch}");
    }
}

/// Windows that arrive already parked, in a strip that merges into the Space's
/// existing empty strip, come back on screen, although neither that strip's
/// position nor their slot in it changes.
#[test]
fn parked_windows_merged_into_an_existing_empty_strip_come_back_on_screen() {
    const ELSEWHERE: WorkspaceId = 999;
    let mut harness = TestHarness::new().with_windows(1);
    harness.settle();
    harness.advance(Duration::from_secs(1));

    let parked = Origin::new(
        TEST_DISPLAY_WIDTH - crate::ecs::layout::PARKED_STRIP_SLIVER,
        TEST_DISPLAY_HEIGHT - crate::ecs::layout::PARKED_STRIP_SLIVER,
    );
    let world = harness.world();
    let window = find_window_entity(0, world);
    let display = {
        let (child, mut strip) = world
            .query::<(&ChildOf, &mut LayoutStrip)>()
            .iter_mut(world)
            .find(|(_, strip)| strip.id() == TEST_WORKSPACE_ID)
            .expect("the Space's strip");
        strip.remove(window);
        child.parent()
    };
    let mut elsewhere = LayoutStrip::new(ELSEWHERE, 0);
    elsewhere.append(window);
    let elsewhere = world
        .spawn((elsewhere, crate::ecs::Position(parked), ChildOf(display)))
        .id();
    harness.advance(Duration::from_secs(1));
    assert_eq!(
        harness.mock_state.ax_frame(0).min,
        parked,
        "test setup: the window is parked"
    );

    let world = harness.world();
    world
        .get_mut::<LayoutStrip>(elsewhere)
        .expect("the parked strip")
        .remove(window);
    let mut arriving = LayoutStrip::new(TEST_WORKSPACE_ID, 0);
    arriving.append(window);
    world.spawn((arriving, crate::ecs::Position(parked), ChildOf(display)));
    harness.advance(Duration::from_secs(1));

    let world = harness.world();
    let strips = world
        .query::<&LayoutStrip>()
        .iter(world)
        .filter(|strip| strip.id() == TEST_WORKSPACE_ID)
        .count();
    let frame = harness.mock_state.ax_frame(0);
    assert_eq!(strips, 1, "the Space keeps one strip");
    assert_eq!(
        frame.min.y, TEST_MENUBAR_HEIGHT,
        "the window is back on screen: {frame:?}"
    );
}
