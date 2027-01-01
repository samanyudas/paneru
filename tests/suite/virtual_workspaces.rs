//! Several numbered desktops on one display inside one native Space.

use std::time::Duration;

use bevy::ecs::system::SystemState;
use bevy::prelude::*;

use crate::commands::{Direction, Operation};
use crate::config::{Config, MainOptions};
use crate::ecs::ActiveWorkspaceMarker;
use crate::ecs::layout::LayoutStrip;
use crate::ecs::state::{PaneruQueryState, QueryStateParams};
use crate::events::Event;
use crate::manager::{Origin, Window};
use crate::platform::{WinID, WorkspaceId};
use crate::types::argv::parse_command;

use super::*;

/// Every strip of the Space with its windows and whether it is active, in order.
pub(super) fn desktops(harness: &mut TestHarness) -> Vec<(Vec<WinID>, bool)> {
    desktops_of(harness, TEST_WORKSPACE_ID)
}

pub(super) fn desktops_of(
    harness: &mut TestHarness,
    space: WorkspaceId,
) -> Vec<(Vec<WinID>, bool)> {
    let world = harness.world();
    let mut strips = world
        .query::<(&LayoutStrip, Has<ActiveWorkspaceMarker>)>()
        .iter(world)
        .filter(|(strip, _)| strip.id() == space)
        .map(|(strip, active)| (strip.virtual_index, strip.all_windows(), active))
        .collect::<Vec<_>>();
    strips.sort();
    for (index, (number, ..)) in (0..).zip(&strips) {
        assert_eq!(index, *number, "the desktops are numbered without a gap");
    }
    let mut id = |window| world.get::<Window>(window).expect("a window").id();
    strips
        .into_iter()
        .map(|(_, windows, active)| (windows.into_iter().map(&mut id).collect(), active))
        .collect()
}

/// Runs a command as a client sends it, and lets everything settle.
pub(super) fn run(harness: &mut TestHarness, argv: &str) {
    let words = format!("window {argv}");
    let words = words.split(' ').collect::<Vec<_>>();
    let command = parse_command(&words).expect("a command");
    harness.run(vec![Event::Command { command }]);
    harness.advance(Duration::from_secs(1));
}

pub(super) fn query_state(harness: &mut TestHarness) -> PaneruQueryState {
    let world = harness.world();
    let mut query = SystemState::<QueryStateParams>::new(world);
    query.get(world).expect("the state").extract()
}

pub(super) fn focused(harness: &mut TestHarness) -> Option<WinID> {
    focused_window_id(harness.world())
}

pub(super) fn focus_window(harness: &mut TestHarness, id: WinID) {
    harness.run_cmd(Operation::FocusId(id));
    harness.advance(Duration::from_secs(1));
    assert_eq!(focused(harness), Some(id), "the focus goes to window {id}");
}

/// `count` windows, the first one focused.
fn windows(count: i32) -> TestHarness {
    let mut harness = TestHarness::new().with_windows(count);
    harness.run(vec![Event::MenuOpened { window_id: 0 }]);
    run(&mut harness, "focus first");
    harness
}

/// Commands that have nothing to act on, or that no desktop supports, change
/// nothing.
#[test]
fn commands_without_a_desktop_to_go_to_change_nothing() {
    let mut harness = windows(3);
    // Window 1 is under window 0 in a stack, so a `virtualfocus south` that
    // focused stack neighbours would move focus.
    run(&mut harness, "focus east");
    run(&mut harness, "stack west");
    run(&mut harness, "focus north");
    let before = (desktops(&mut harness), frames(&harness, 0..3));
    assert_eq!(before.0, [(vec![0, 1, 2], true)]);

    for argv in [
        "virtualnum 2",
        "virtualnum 1",
        "virtual south",
        "virtual north",
        "virtual first",
        "virtual last",
        "virtual 2",
        "virtualclose",
        "virtualfocus south",
        "virtualfocus north",
        "virtualmove south",
        "virtualmove 2",
        "virtualmovenum 2",
        "virtualsend south",
        "virtualsend 1",
        "virtualsendnum 2",
    ] {
        run(&mut harness, argv);
        assert_eq!(
            (desktops(&mut harness), frames(&harness, 0..3)),
            before,
            "`{argv}` must change nothing"
        );
        assert_eq!(focused(&mut harness), Some(0), "`{argv}`");
    }
}

/// A window goes to a desktop by its ID, whether it has the focus or not, and
/// whether its desktop or the other one is in view. The view stays, and the focus
/// leaves only a window that goes.
#[test]
fn a_window_goes_to_a_desktop_by_its_id() {
    let mut harness = windows(4);
    run(&mut harness, "virtualadd");
    run(&mut harness, "virtualadd");
    run(&mut harness, "virtual first");
    focus_window(&mut harness, 1);
    for (argv, expected, focus) in [
        // One of the desktop in view without the focus.
        ("2 2", [vec![0, 1, 3], vec![2], vec![]], 1),
        // From one hidden desktop to another.
        ("2 3", [vec![0, 1, 3], vec![], vec![2]], 1),
        // From a hidden one into view.
        ("2 1", [vec![0, 1, 3, 2], vec![], vec![]], 1),
        // The one with the focus. The window on its left takes over.
        ("1 2", [vec![0, 3, 2], vec![1], vec![]], 0),
        // It is there, no window has the ID, and there is no such desktop.
        ("1 2", [vec![0, 3, 2], vec![1], vec![]], 0),
        ("99 2", [vec![0, 3, 2], vec![1], vec![]], 0),
        ("3 4", [vec![0, 3, 2], vec![1], vec![]], 0),
    ] {
        run(&mut harness, &format!("virtualsendid {argv}"));
        let all = desktops(&mut harness);
        let (windows, shown): (Vec<_>, Vec<_>) = all.into_iter().unzip();
        assert_eq!(windows, expected, "`{argv}`");
        assert_eq!(shown, [true, false, false], "`{argv}`");
        assert_eq!(focused(&mut harness), Some(focus), "`{argv}`");
        assert!(!all_parked(&harness, expected[0].iter().copied()));
        for hidden in &expected[1..] {
            assert!(all_parked(&harness, hidden.iter().copied()), "`{argv}`");
        }
    }
}

/// Adding a desktop shows it. Next and previous stop at the ends, and empty
/// desktops stay.
#[test]
fn commands_add_desktops_and_go_to_them() {
    let mut harness = windows(2);
    let shown = |harness: &mut TestHarness| {
        let all = desktops(harness);
        (all.len(), all.iter().position(|(_, shown)| *shown))
    };
    for (argv, expected) in [
        ("virtualadd", (2, Some(1))),
        ("virtualadd", (3, Some(2))),
        ("virtual east", (3, Some(2))),
        ("virtual west", (3, Some(1))),
        ("virtual north", (3, Some(0))),
        ("virtual west", (3, Some(0))),
        ("virtual south", (3, Some(1))),
        ("virtual last", (3, Some(2))),
        ("virtual first", (3, Some(0))),
        ("virtualnum 3", (3, Some(2))),
        ("virtualnum 4", (3, Some(2))),
        ("virtual 2", (3, Some(1))),
    ] {
        run(&mut harness, argv);
        assert_eq!(shown(&mut harness), expected, "`{argv}`");
        assert_eq!(
            all_parked(&harness, 0..2),
            expected.1 != Some(0),
            "`{argv}`: {:?}",
            frames(&harness, 0..2)
        );
    }
    assert_eq!(desktops(&mut harness)[0], (vec![0, 1], false));
}

/// A sent window parks at the right end of the other desktop. The user stays,
/// with the window on its left, or else on its right.
#[test]
fn a_sent_window_leaves_the_focus_to_the_window_beside_it() {
    let mut harness = windows(4);
    run(&mut harness, "virtualadd");
    run(&mut harness, "virtual first");

    for (sent, next, here, there) in [
        (2, Some(1), vec![0, 1, 3], vec![2]),
        (0, Some(1), vec![1, 3], vec![2, 0]),
        (3, Some(1), vec![1], vec![2, 0, 3]),
    ] {
        focus_window(&mut harness, sent);
        run(&mut harness, "virtualsendnum 2");
        assert_eq!(
            desktops(&mut harness),
            [(here.clone(), true), (there.clone(), false)],
            "window {sent} goes to the right end"
        );
        assert_eq!(focused(&mut harness), next, "after window {sent}");
        assert!(all_parked(&harness, there), "window {sent} is hidden");
        assert!(!here.iter().any(|id| all_parked(&harness, [*id])));
    }

    run(&mut harness, "virtual last");
    assert_eq!(
        focused(&mut harness),
        Some(2),
        "the first window that came has the focus there"
    );
}

/// The user can go along with a sent window, which keeps the focus and is in
/// view.
#[test]
fn a_followed_window_shows_its_new_desktop() {
    let mut harness = windows(5);
    run(&mut harness, "virtualadd");
    run(&mut harness, "virtual first");
    for sent in [1, 2, 3] {
        focus_window(&mut harness, sent);
        run(&mut harness, "virtualsend south");
    }
    focus_window(&mut harness, 4);
    run(&mut harness, "virtualmove south");

    assert_eq!(
        desktops(&mut harness),
        [(vec![0], false), (vec![1, 2, 3, 4], true)]
    );
    assert_eq!(focused(&mut harness), Some(4));
    assert!(all_parked(&harness, [0]));
    let frame = harness.mock_state.ax_frame(4);
    assert!(
        frame.min.x >= 0 && frame.max.x <= TEST_DISPLAY_WIDTH,
        "the window is in view: {frame:?}"
    );
}

/// A window leaves its stack alone, and native tabs go together.
#[test]
fn a_window_leaves_its_stack_and_takes_its_tabs_along() {
    let mut harness = windows(3);
    run(&mut harness, "focus east");
    run(&mut harness, "stack west");
    run(&mut harness, "virtualadd");
    run(&mut harness, "virtual first");
    assert_eq!(focused(&mut harness), Some(1), "test setup");
    run(&mut harness, "virtualsendnum 2");
    assert_eq!(
        desktops(&mut harness),
        [(vec![0, 2], true), (vec![1], false)]
    );
    assert_eq!(focused(&mut harness), Some(0));
    assert_eq!(
        harness.mock_state.ax_frame(0).height(),
        harness.mock_state.ax_frame(2).height(),
        "the window it left has the column to itself"
    );

    let (first, tab) = (harness.window_entity(0), harness.window_entity(2));
    let strip = strip_entity(&mut harness, 0);
    harness
        .world()
        .get_mut::<LayoutStrip>(strip)
        .expect("the strip")
        .convert_to_tabs(first, tab)
        .expect("two tabs");
    harness.settle();
    let tabs = desktops(&mut harness)[0].0.clone();
    run(&mut harness, "virtualsendnum 2");
    assert_eq!(
        desktops(&mut harness),
        [(vec![], true), ([vec![1], tabs].concat(), false)]
    );
    assert!(all_parked(&harness, 0..3));
}

/// The windows of a closed desktop go to the right end of the one on its left,
/// or on its right when it is the first, in their order. That one shows with
/// the focus it had. The last desktop stays.
#[test]
fn a_closed_desktop_leaves_its_windows_to_its_neighbour() {
    let mut harness = windows(6);
    run(&mut harness, "virtualadd");
    run(&mut harness, "virtualadd");
    run(&mut harness, "virtual first");
    for (sent, number) in [(2, 2), (3, 2), (4, 3), (5, 3)] {
        focus_window(&mut harness, sent);
        run(&mut harness, &format!("virtualsendnum {number}"));
    }
    focus_window(&mut harness, 1);
    run(&mut harness, "virtualnum 2");
    focus_window(&mut harness, 3);
    assert_eq!(
        desktops(&mut harness),
        [(vec![0, 1], false), (vec![2, 3], true), (vec![4, 5], false)]
    );

    harness
        .world()
        .write_message(window_command(Operation::VirtualClose));
    harness.app.update();
    let all = desktops(&mut harness).into_iter();
    assert_eq!(all.flat_map(|(windows, _)| windows).count(), 6);
    harness.advance(Duration::from_secs(1));
    assert_eq!(
        desktops(&mut harness),
        [(vec![0, 1, 2, 3], true), (vec![4, 5], false)]
    );
    assert_eq!(focused(&mut harness), Some(1), "the heir keeps its focus");
    assert!(all_parked(&harness, 4..6));
    assert!((0..4).all(|id| !all_parked(&harness, [id])));

    run(&mut harness, "virtualclose");
    assert_eq!(desktops(&mut harness), [(vec![4, 5, 0, 1, 2, 3], true)]);
    assert_eq!(focused(&mut harness), Some(4));
    assert!((0..6).all(|id| !all_parked(&harness, [id])));

    run(&mut harness, "virtualclose");
    assert_eq!(desktops(&mut harness), [(vec![4, 5, 0, 1, 2, 3], true)]);
}

/// Closing a desktop next to an empty one leaves everything in view as it is,
/// and closing an empty one goes back to its neighbour.
#[test]
fn closing_beside_an_empty_desktop_moves_nothing() {
    let mut harness = scrolled_desktop();
    let before = frames(&harness, 0..5);
    for close_the_empty_one in [false, true] {
        if close_the_empty_one {
            run(&mut harness, "virtualadd");
        }
        run(&mut harness, "virtualclose");
        assert_eq!(desktops(&mut harness), [(vec![0, 1, 2, 3, 4], true)]);
        assert_eq!(focused(&mut harness), Some(2));
        assert_eq!(frames(&harness, 0..5), before, "{close_the_empty_one}");
    }
}

/// A window gets the focus as it comes out of the Dock, or as its app is no
/// longer hidden, before macOS says that it is back. Its desktop shows.
#[test]
fn a_window_with_the_focus_that_comes_back_shows_its_desktop() {
    for hidden in [false, true] {
        println!("its app was hidden: {hidden}");
        let mut harness = windows(2).with_finder();
        focus_window(&mut harness, 1);
        run(&mut harness, "virtualadd");
        run(&mut harness, "virtualnum 1");
        let (away, back) = if hidden {
            let pid = TEST_PROCESS_ID;
            (
                Event::ApplicationHidden { pid },
                Event::ApplicationVisible { pid },
            )
        } else {
            (
                Event::WindowMinimized { window_id: 1 },
                Event::WindowDeminimized { window_id: 1 },
            )
        };
        harness.run(vec![away]);
        run(&mut harness, "virtualnum 2");
        let state = harness.mock_state.clone();
        state.focus_window(1);
        harness.advance(Duration::from_millis(100));
        harness.run(vec![back]);
        harness.advance(Duration::from_secs(1));
        assert_eq!(
            desktops(&mut harness),
            [(vec![0, 1], true), (vec![], false)]
        );
        assert_eq!(focused(&mut harness), Some(1));
    }
}

/// Each display has its own desktops, and a command acts on the display with
/// the focus, wherever the pointer is.
#[test]
fn each_display_switches_on_its_own() {
    const RIGHT: i32 = TEST_DISPLAY_WIDTH;
    let bounds = IRect::new(RIGHT, 0, RIGHT + EXT_DISPLAY_WIDTH, EXT_DISPLAY_HEIGHT);
    let mut harness = TestHarness::new()
        .with_display(EXT_DISPLAY_ID, bounds, vec![EXT_WORKSPACE_ID])
        .with_windows(2)
        .with_workspace_window(10, EXT_WORKSPACE_ID, |window| {
            window.frame = IRect::new(RIGHT, 20, RIGHT + 400, 768);
        });
    harness.run(vec![Event::MenuOpened { window_id: 0 }]);
    focus_window(&mut harness, 0);
    harness.mock_state.set_cursor_position(bounds.center());
    let other = harness.mock_state.ax_frame(10);

    run(&mut harness, "virtualadd");
    assert_eq!(
        desktops(&mut harness),
        [(vec![0, 1], false), (vec![], true)],
        "the display with the focus switched"
    );
    assert_eq!(
        desktops_of(&mut harness, EXT_WORKSPACE_ID),
        [(vec![10], false)]
    );
    assert_eq!(harness.mock_state.ax_frame(10), other);

    focus_window(&mut harness, 10);
    run(&mut harness, "virtualadd");
    assert_eq!(
        desktops(&mut harness),
        [(vec![0, 1], false), (vec![], false)]
    );
    assert_eq!(
        desktops_of(&mut harness, EXT_WORKSPACE_ID),
        [(vec![10], false), (vec![], true)]
    );
    // The corner on the left: the other display is on the right.
    assert!(
        frames(&harness, 0..2)
            .iter()
            .all(|frame| frame.min.y >= TEST_DISPLAY_HEIGHT - 40 && frame.max.x <= 10),
        "the other display stays there: {:?}",
        frames(&harness, 0..2)
    );
    let parked = harness.mock_state.ax_frame(10);
    assert!(
        parked.min.x >= bounds.max.x - 10 && parked.min.y >= bounds.max.y - 40,
        "the window parks on its own display: {parked:?}"
    );

    let hidden = frames(&harness, 0..2);
    run(&mut harness, "virtualnum 1");
    assert_eq!(harness.mock_state.ax_frame(10), other);
    assert_eq!(frames(&harness, 0..2), hidden, "the other display stays");
}

/// A full-screen Space is no desktop, so the commands change nothing there.
#[test]
fn a_full_screen_space_has_no_desktops() {
    const FULL_SCREEN: WorkspaceId = 77;
    let mut harness = windows(2);
    harness
        .mock_state
        .activate_workspace(TEST_DISPLAY_ID, FULL_SCREEN, true);
    harness.advance(Duration::from_secs(1));
    let before = (desktops(&mut harness), frames(&harness, 0..2));
    for argv in ["virtualadd", "virtualclose", "virtual south"] {
        run(&mut harness, argv);
        assert_eq!(
            (desktops(&mut harness), frames(&harness, 0..2)),
            before,
            "`{argv}` must change nothing"
        );
    }
}

/// Where the first parked window has its top left corner. The others are a few
/// points further out.
const CORNER: IVec2 = IVec2::new(
    TEST_DISPLAY_WIDTH - crate::ecs::layout::PARKED_STRIP_SLIVER,
    TEST_DISPLAY_HEIGHT - crate::ecs::layout::PARKED_STRIP_SLIVER,
);

pub(super) fn strip_entity(harness: &mut TestHarness, number: u32) -> Entity {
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

pub(super) fn frames(
    harness: &TestHarness,
    windows: impl IntoIterator<Item = WinID>,
) -> Vec<IRect> {
    windows
        .into_iter()
        .map(|id| harness.mock_state.ax_frame(id))
        .collect()
}

pub(super) fn all_parked(harness: &TestHarness, windows: impl IntoIterator<Item = WinID>) -> bool {
    frames(harness, windows)
        .iter()
        .all(|frame| frame.min.y == CORNER.y && frame.min.x >= CORNER.x)
}

fn sliding_config() -> Config {
    (
        MainOptions {
            swipe_gesture_fingers: Some(3),
            animation_speed: Some(14.0),
            ..Default::default()
        },
        vec![],
    )
        .into()
}

/// Five windows in columns that do not fit the display, with the strip
/// scrolled to the third, and an empty second desktop.
pub(super) fn scrolled_desktop() -> TestHarness {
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

/// An empty desktop stays when the user leaves it.
#[test]
fn an_empty_desktop_stays_until_it_is_closed() {
    let mut harness = scrolled_desktop();
    show_desktop(&mut harness, 1);
    show_desktop(&mut harness, 0);
    harness.advance(Duration::from_secs(2));

    assert_eq!(
        desktops(&mut harness),
        [(vec![0, 1, 2, 3, 4], true), (vec![], false)]
    );
}

/// With `reap_empty_workspaces`, an empty desktop goes once the user leaves it,
/// or once a hidden one loses its last window. The last desktop stays.
#[test]
fn an_empty_desktop_goes_when_the_user_asked_for_that() {
    let mut harness = TestHarness::new()
        .with_config(
            (
                MainOptions {
                    reap_empty_workspaces: Some(true),
                    ..Default::default()
                },
                vec![],
            )
                .into(),
        )
        .with_windows(2);
    harness.run(vec![Event::MenuOpened { window_id: 0 }]);
    run(&mut harness, "virtualadd");
    assert_eq!(
        desktops(&mut harness),
        [(vec![0, 1], false), (vec![], true)],
        "it stays while it is in view"
    );
    run(&mut harness, "virtual first");
    assert_eq!(desktops(&mut harness), [(vec![0, 1], true)]);

    run(&mut harness, "virtualadd");
    let frame = IRect::new(0, 0, TEST_WINDOW_WIDTH, TEST_WINDOW_HEIGHT);
    let window = harness
        .mock_state
        .spawn_window(TEST_PROCESS_ID, TEST_WORKSPACE_ID, 2, frame);
    harness
        .world()
        .trigger(crate::ecs::SpawnWindowTrigger(vec![window]));
    harness.mock_state.focus_window(2);
    harness.advance(Duration::from_secs(1));
    for id in [0, 1] {
        harness.mock_state.os_close_window(id);
        harness.advance(Duration::from_secs(1));
    }
    assert_eq!(desktops(&mut harness), [(vec![2], true)]);

    harness.mock_state.os_close_window(2);
    harness.advance(Duration::from_secs(1));
    assert_eq!(desktops(&mut harness), [(vec![], true)]);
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
