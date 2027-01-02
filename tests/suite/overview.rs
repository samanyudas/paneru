//! The window overview: one row of cards on every display (miri#809).

use std::cell::RefCell;
use std::collections::HashSet;
use std::rc::Rc;
use std::time::Duration;

use bevy::math::{DVec2, IRect, IVec2};
use objc2_core_foundation::CGPoint;
use objc2_core_graphics::CGDirectDisplayID;

use super::*;
use crate::commands::{Command, Direction, Operation, Reach, Side};
use crate::config::Config;
use crate::ecs::Unmanaged;
use crate::ecs::overview::{
    CardHit, CardScene, Input, Motion, Overview, OverviewScreen, OverviewScreenHandle, RowScene,
    Scene,
};
use crate::ecs::slice_photos::{Photo, PhotoError};
use crate::events::Event;
use crate::platform::WinID;
use paneru_engine::{assert_focused, assert_on_workspace};

pub(super) const SETTLE: Duration = Duration::from_secs(2);
pub(super) const ONE_FRAME: Duration = Duration::from_millis(20);
const NO_WINDOWS: [WinID; 0] = [];
const PREVIEWS: &str = "[overview]\npreviews = true\n";
const NO_PREVIEWS: &str = "[overview]\npreviews = false\n";
pub(super) const EXT_BOUNDS: IRect = IRect {
    min: IVec2::new(TEST_DISPLAY_WIDTH, 0),
    max: IVec2::new(TEST_DISPLAY_WIDTH + EXT_DISPLAY_WIDTH, EXT_DISPLAY_HEIGHT),
};

/// What the engine asked of the overview's screen.
#[derive(Default)]
pub(super) struct Screen {
    pub(super) denied: bool,
    pub(super) reduced: bool,
    pub(super) presented_hit: Option<CardHit>,
    /// Desktops that macOS lets no panel on while they are not shown.
    pub(super) refused: Vec<WorkspaceId>,
    /// The desktops that have a panel.
    pub(super) panels: HashSet<(CGDirectDisplayID, WorkspaceId)>,
    pub(super) shown: Vec<(Scene, Motion)>,
    pub(super) hidden: Vec<(Scene, Motion)>,
    pub(super) asked: Vec<(WinID, u32)>,
    pub(super) photos: Vec<WinID>,
    pub(super) asked_wallpapers: Vec<(CGDirectDisplayID, u32)>,
    pub(super) wallpapers: Vec<CGDirectDisplayID>,
    pub(super) live: Vec<WinID>,
    pub(super) live_history: Vec<Vec<WinID>>,
    pub(super) cleared: usize,
    pub(super) keyboard: usize,
}

pub(super) type Log = Rc<RefCell<Screen>>;

struct RecordingScreen(Log);

impl OverviewScreen for RecordingScreen {
    fn may_photograph(&self) -> bool {
        !self.0.borrow().denied
    }

    fn reduces_motion(&self) -> bool {
        self.0.borrow().reduced
    }

    fn hit_card(
        &self,
        _display: CGDirectDisplayID,
        _space: WorkspaceId,
        _point: DVec2,
    ) -> Option<CardHit> {
        self.0.borrow().presented_hit
    }

    fn take_keyboard(&mut self) {
        self.0.borrow_mut().keyboard += 1;
    }

    /// Like the real one, it keeps the panel of a desktop with a row, and
    /// makes one on a desktop that is shown or takes it before that.
    fn show(&mut self, scene: &Scene, motion: Motion) {
        let mut screen = self.0.borrow_mut();
        let place = |row: &RowScene| (row.display, row.space);
        let beside =
            scene.beside.iter().map(place).filter(|place| {
                screen.panels.contains(place) || !screen.refused.contains(&place.1)
            });
        let panels = scene.rows.iter().map(place).chain(beside).collect();
        screen.panels = panels;
        screen.shown.push((scene.clone(), motion));
    }

    /// Like the real one, it stops every stream and drops every picture.
    fn hide(&mut self, scene: &Scene, motion: Motion) {
        let mut screen = self.0.borrow_mut();
        screen.hidden.push((scene.clone(), motion));
        screen.live.clear();
        screen.photos.clear();
        screen.wallpapers.clear();
        screen.panels.clear();
    }

    fn has_panel(&self, display: CGDirectDisplayID, space: WorkspaceId) -> bool {
        self.0.borrow().panels.contains(&(display, space))
    }

    fn photograph(
        &mut self,
        window: WinID,
        size: IVec2,
        _display: CGDirectDisplayID,
        generation: u32,
    ) {
        assert!(size.cmpgt(IVec2::ZERO).all(), "a picture has a size");
        self.0.borrow_mut().asked.push((window, generation));
    }

    fn photograph_wallpaper(&mut self, display: CGDirectDisplayID, size: IVec2, generation: u32) {
        assert!(size.cmpgt(IVec2::ZERO).all(), "a picture has a size");
        let mut screen = self.0.borrow_mut();
        screen.asked_wallpapers.push((display, generation));
    }

    fn set_wallpaper(&mut self, display: CGDirectDisplayID, _photo: &Photo) {
        self.0.borrow_mut().wallpapers.push(display);
    }

    fn set_photo(&mut self, window: WinID, _photo: &Photo) {
        self.0.borrow_mut().photos.push(window);
    }

    fn set_live(&mut self, windows: &[WinID]) {
        let mut screen = self.0.borrow_mut();
        screen.live = windows.to_vec();
        screen.live_history.push(windows.to_vec());
    }

    fn clear_photos(&mut self) {
        let mut screen = self.0.borrow_mut();
        screen.cleared += 1;
        screen.photos.clear();
        screen.wallpapers.clear();
    }

    fn ready(&mut self) {}
}

pub(super) fn config(text: &str) -> Config {
    Config::try_from(text).expect("a valid config")
}

pub(super) fn overview() -> Event {
    Event::Command {
        command: Command::Overview,
    }
}

pub(super) fn focus(direction: Direction) -> Event {
    window_command(Operation::Focus(direction))
}

/// Gives the overview of `harness` a screen that writes down what it is asked.
pub(super) fn record(harness: &mut TestHarness) -> Log {
    let log = Log::default();
    harness
        .world()
        .insert_non_send(OverviewScreenHandle(Box::new(RecordingScreen(log.clone()))));
    log
}

pub(super) fn install(mut harness: TestHarness) -> (TestHarness, Log) {
    let log = record(&mut harness);
    harness.run(vec![
        Event::MenuOpened { window_id: 0 },
        focus(Direction::First),
    ]);
    harness.advance(SETTLE);
    (harness, log)
}

/// `count` 400-point columns on the 1024-point test display, the first
/// focused, with a recording screen.
fn harness(text: &str, count: i32) -> (TestHarness, Log) {
    install(
        TestHarness::new()
            .with_config(config(text))
            .with_windows(count),
    )
}

/// As [`harness`] with three windows, beside a display with windows 10 and 11.
pub(super) fn two_displays() -> (TestHarness, Log) {
    install(
        TestHarness::new()
            .with_display(EXT_DISPLAY_ID, EXT_BOUNDS, vec![EXT_WORKSPACE_ID])
            .with_windows(3)
            .with_workspace_window(10, EXT_WORKSPACE_ID, |_| {})
            .with_workspace_window(11, EXT_WORKSPACE_ID, |_| {}),
    )
}

pub(super) const OTHER_DESKTOP: WorkspaceId = 77;
/// The desktop of a full-screen app.
const FULL_SCREEN: WorkspaceId = 900;

/// As [`harness`] with three windows, on a display with another desktop that
/// has windows 10 and 11.
pub(super) fn two_desktops() -> (TestHarness, Log) {
    let bounds = IRect::new(0, 0, TEST_DISPLAY_WIDTH, TEST_DISPLAY_HEIGHT);
    let mut harness = TestHarness::new().with_windows(3);
    let desktops = vec![TEST_WORKSPACE_ID, OTHER_DESKTOP];
    let state = &mut harness.mock_state;
    state.add_display(TEST_DISPLAY_ID, bounds, desktops);
    install(
        harness
            .with_workspace_window(10, OTHER_DESKTOP, |_| {})
            .with_workspace_window(11, OTHER_DESKTOP, |_| {}),
    )
}

/// Swipes to desktop `space`, before macOS tells of it.
fn go_to(harness: &mut TestHarness, space: WorkspaceId) {
    let state = &harness.mock_state;
    state.activate_workspace(TEST_DISPLAY_ID, space, false);
    harness.advance(ONE_FRAME);
}

pub(super) fn is_open(harness: &mut TestHarness) -> bool {
    harness.world().resource::<Overview>().is_open()
}

pub(super) fn selected(harness: &mut TestHarness) -> Option<WinID> {
    harness.world().resource::<Overview>().selected()
}

pub(super) fn shown(log: &Log) -> Scene {
    log.borrow().shown.last().expect("a scene").0.clone()
}

pub(super) fn cards(scene: &Scene) -> Vec<(CGDirectDisplayID, Vec<WinID>)> {
    let row = |row: &RowScene| {
        let windows = row.cards.iter().map(|card| card.window).collect();
        (row.display, windows)
    };
    scene.rows.iter().map(row).collect()
}

pub(super) fn card(scene: &Scene, window: WinID) -> CardScene {
    let mut cards = scene.rows.iter().flat_map(|row| &row.cards);
    cards.find(|card| card.window == window).unwrap().clone()
}

fn frames(harness: &mut TestHarness, count: i32) -> Vec<IRect> {
    (0..count)
        .map(|id| window_frame(harness.world(), id))
        .collect()
}

fn sorted(mut windows: Vec<WinID>) -> Vec<WinID> {
    windows.sort_unstable();
    windows
}

fn answer(window_id: WinID, generation: u32, result: Result<Photo, PhotoError>) -> Event {
    Event::OverviewPhoto {
        window_id,
        generation,
        result,
    }
}

/// The overview shows every window of the strip in strip order with its
/// title, and moves none of them.
#[test]
fn it_shows_every_window_in_strip_order() {
    let (mut harness, log) = harness("", 6);
    let before = frames(&mut harness, 6);
    let strip = {
        let mut by_x = (0..6).collect::<Vec<WinID>>();
        by_x.sort_by_key(|id| before[usize::try_from(*id).unwrap()].min.x);
        by_x
    };
    harness.run(vec![overview()]);

    assert!(is_open(&mut harness));
    let scene = shown(&log);
    assert_eq!(cards(&scene), [(TEST_DISPLAY_ID, strip.clone())]);
    let first = strip[0];
    assert_eq!(scene.selected, Some(first), "the focused window");
    let card = card(&scene, first);
    assert_ne!(card.title, "");
    assert_eq!(card.real, before[usize::try_from(first).unwrap()]);
    assert_eq!(frames(&mut harness, 6), before);
}

/// The cards keep the windows' places in the strip, also those of windows off
/// the display, which macOS holds at its edge.
#[test]
fn cards_keep_the_places_of_windows_off_the_display() {
    let (mut harness, log) = harness("", 6);
    harness.run(vec![overview()]);

    let scene = shown(&log);
    let mut places = scene.rows[0].cards.iter().map(|card| card.real);
    let first = places.next().unwrap();
    for (place, index) in places.zip(1..) {
        assert_eq!(place.min.x, first.min.x + index * first.width());
    }
}

/// The shortcut that opened the overview closes it, and the focus stays.
#[test]
fn the_shortcut_closes_it_again() {
    let (mut harness, log) = harness("", 3);
    harness.run(vec![overview(), focus(Direction::East), overview()]);

    assert!(!is_open(&mut harness));
    assert_eq!(log.borrow().hidden.len(), 1);
    harness.advance(SETTLE);
    let first = cards(&shown(&log))[0].1[0];
    assert_focused!(harness.world(), first);
}

/// Focus shortcuts step between cards. Other window shortcuts do nothing, so
/// no window under the overview moves or gets the focus.
#[test]
fn window_shortcuts_only_step_between_cards() {
    let (mut harness, log) = harness("", 4);
    let before = frames(&mut harness, 4);
    harness.run(vec![overview()]);
    let strip = cards(&shown(&log))[0].1.clone();
    harness.run(vec![
        focus(Direction::East),
        window_command(Operation::FocusStep(Side::East, Reach::Display)),
        window_command(Operation::Swap(Direction::East)),
        window_command(Operation::Center),
        window_command(Operation::Manage),
    ]);

    assert_eq!(selected(&mut harness), Some(strip[2]));
    assert_eq!(frames(&mut harness, 4), before);
    assert_focused!(harness.world(), strip[0]);
}

/// Escape closes the overview and changes nothing.
#[test]
fn escape_leaves_everything_as_it_was() {
    let (mut harness, log) = harness("", 6);
    let before = frames(&mut harness, 6);
    harness.run(vec![
        overview(),
        focus(Direction::Last),
        Event::Overview(Input::Close),
    ]);
    harness.advance(SETTLE);

    assert!(!is_open(&mut harness));
    assert_eq!(frames(&mut harness, 6), before);
    let first = cards(&shown(&log))[0].1[0];
    assert_focused!(harness.world(), first);
}

/// Return focuses the selected window, and its card ends where the strip
/// takes the window.
#[test]
fn return_focuses_the_selected_window() {
    let (mut harness, log) = harness("", 6);
    harness.run(vec![overview(), focus(Direction::Last)]);
    let last = selected(&mut harness).unwrap();
    harness.run(vec![Event::Overview(Input::Pick)]);
    harness.advance(SETTLE);

    assert!(!is_open(&mut harness));
    assert_focused!(harness.world(), last);
    let frame = window_frame(harness.world(), last);
    assert!(frame.min.x >= 0 && frame.max.x <= TEST_DISPLAY_WIDTH);
    let (scene, _) = log.borrow().hidden[0].clone();
    assert_eq!(card(&scene, last).real, frame);
}

/// While a picked window gets its place the overview takes no more input.
#[test]
fn a_second_return_does_nothing() {
    let (mut harness, log) = harness("", 3);
    harness.run(vec![overview(), focus(Direction::East)]);
    let target = selected(&mut harness).unwrap();
    for _ in 0..2 {
        harness.world().write_message(Event::Overview(Input::Pick));
    }
    harness.advance(SETTLE);

    assert_eq!(log.borrow().hidden.len(), 1);
    assert_focused!(harness.world(), target);
}

/// A click focuses the window whose card is there, and one beside every card
/// closes the overview.
#[test]
fn a_click_picks_a_card_or_closes() {
    let (mut harness, log) = harness("", 3);
    harness.run(vec![overview()]);
    let scene = shown(&log);
    let target = cards(&scene)[0].1[1];
    let centre = card(&scene, target).frame.center();
    harness.run(vec![Event::Overview(Input::Click(CGPoint::new(
        centre.x - scene.rows[0].pan,
        centre.y,
    )))]);
    harness.advance(SETTLE);
    assert!(!is_open(&mut harness));
    assert_focused!(harness.world(), target);

    harness.run(vec![
        overview(),
        Event::Overview(Input::Click(CGPoint::new(1.0, 700.0))),
    ]);
    harness.advance(SETTLE);
    assert!(!is_open(&mut harness));
    assert_focused!(harness.world(), target);
}

/// The selected card is in the middle. A scroll selects the card it brings
/// there, which then moves the rest of the way, and a swipe down focuses it.
#[test]
fn a_scroll_picks_the_card_in_the_middle() {
    let (mut harness, log) = harness("[options]\nanimation_speed = 14\n", 16);
    harness.run(vec![overview()]);
    let strip = cards(&shown(&log))[0].1.clone();
    let off = |window| {
        let scene = shown(&log);
        let middle = card(&scene, window).frame.center().x - scene.rows[0].pan;
        middle - f64::from(TEST_DISPLAY_WIDTH) / 2.0
    };
    let step = card(&shown(&log), strip[1]).frame.center().x
        - card(&shown(&log), strip[0]).frame.center().x;
    assert!(off(strip[0]).abs() < 1e-9);
    let pan = |delta| {
        Event::Overview(Input::Pan {
            point: CGPoint::new(500.0, 400.0),
            delta,
            coasting: false,
        })
    };
    harness.run(vec![pan(0.4 * step)]);
    assert_eq!(selected(&mut harness), Some(strip[0]));
    harness.world().write_message(pan(1.8 * step));
    harness.advance(ONE_FRAME);
    assert_eq!(selected(&mut harness), Some(strip[2]));
    assert!(
        (off(strip[2]) - 0.2 * step).abs() < 1e-6,
        "it stays under the fingers"
    );
    assert_eq!(log.borrow().shown.last().unwrap().1, Motion::Instant);

    harness.advance(SETTLE);
    assert!(off(strip[2]).abs() < 1e-9);
    assert_ne!(log.borrow().shown.last().unwrap().1, Motion::Instant);
    harness.run(vec![pan(100_000.0)]);
    assert_eq!(selected(&mut harness), strip.last().copied());
    assert!(off(strip[15]).abs() < 1e-9);

    harness.run(vec![pan(-3.0 * step)]);
    harness.run(vec![Event::Overview(Input::Pick)]);
    harness.advance(SETTLE);
    assert!(!is_open(&mut harness));
    assert_focused!(harness.world(), strip[12]);
}

/// A scroll that coasts goes to the card it would stop at as soon as it is
/// slow, in one move, and the rest of it does nothing.
#[test]
fn a_coasting_scroll_lands_on_a_card() {
    let (mut harness, log) = harness("[options]\nanimation_speed = 14\n", 16);
    harness.run(vec![overview()]);
    let strip = cards(&shown(&log))[0].1.clone();
    let coast = |delta| {
        Event::Overview(Input::Pan {
            point: CGPoint::new(500.0, 400.0),
            delta,
            coasting: true,
        })
    };
    harness.world().write_message(coast(20.0));
    harness.advance(ONE_FRAME);
    assert_eq!(selected(&mut harness), Some(strip[0]));
    assert_eq!(log.borrow().shown.last().unwrap().1, Motion::Instant);

    harness.world().write_message(coast(7.0));
    harness.advance(ONE_FRAME);
    let landed = shown(&log);
    assert_eq!(landed.selected, Some(strip[1]));
    let middle = card(&landed, strip[1]).frame.center().x - landed.rows[0].pan;
    assert!((middle - f64::from(TEST_DISPLAY_WIDTH) / 2.0).abs() < 1e-9);
    assert_ne!(log.borrow().shown.last().unwrap().1, Motion::Instant);

    harness.run(vec![coast(6.0), coast(0.0)]);
    assert_eq!(shown(&log), landed);
}

/// A floating window gets a card on the shelf.
#[test]
fn a_floating_window_is_on_the_shelf() {
    let (mut harness, log) = harness("", 3);
    let float = find_window_entity(2, harness.world());
    harness
        .world()
        .entity_mut(float)
        .insert(Unmanaged::Floating);
    harness.advance(SETTLE);
    harness.run(vec![overview(), focus(Direction::North)]);

    let scene = shown(&log);
    assert!(card(&scene, 2).floating);
    assert!(!card(&scene, 0).floating);
    assert_eq!(cards(&scene)[0].1.len(), 3);
    assert_eq!(selected(&mut harness), Some(2));
}

/// Every display gets its own row, a step crosses to the next one, and a pick
/// there strands no window.
#[test]
fn every_display_has_a_row() {
    let (mut harness, log) = two_displays();
    harness.run(vec![overview()]);
    let rows = cards(&shown(&log));
    assert_eq!(rows[0].0, TEST_DISPLAY_ID);
    assert_eq!(sorted(rows[0].1.clone()), [0, 1, 2]);
    assert_eq!(rows[1].0, EXT_DISPLAY_ID);
    assert_eq!(sorted(rows[1].1.clone()), [10, 11]);

    harness.run(vec![focus(Direction::Last), focus(Direction::East)]);
    let target = rows[1].1[0];
    assert_eq!(selected(&mut harness), Some(target));
    harness.run(vec![Event::Overview(Input::Pick)]);
    harness.advance(SETTLE);
    assert_focused!(harness.world(), target);
    for id in [10, 11] {
        assert_on_workspace!(harness.world(), id, EXT_WORKSPACE_ID);
    }
    for id in 0..3 {
        assert_on_workspace!(harness.world(), id, TEST_WORKSPACE_ID);
    }
}

/// A display that shows a full-screen app keeps showing it.
#[test]
fn a_full_screen_display_is_left_alone() {
    let (mut harness, log) = two_displays();
    harness
        .mock_state
        .activate_workspace(EXT_DISPLAY_ID, 900, true);
    harness.run(vec![overview()]);

    let rows = cards(&shown(&log));
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].0, TEST_DISPLAY_ID);
}

/// With `previews` off, or without macOS's permission, no window is ever
/// photographed.
#[test]
fn it_takes_no_pictures_unless_it_may() {
    for (text, denied) in [(NO_PREVIEWS, false), (PREVIEWS, true), ("", true)] {
        let (mut harness, log) = harness(text, 3);
        log.borrow_mut().denied = denied;
        harness.run(vec![overview(), focus(Direction::East), overview()]);

        let screen = log.borrow();
        assert_ne!(screen.shown.len(), 0);
        assert!(screen.asked.is_empty(), "{:?}", screen.asked);
        assert_eq!(screen.live, NO_WINDOWS);
    }
}

/// By default every window is photographed once, and those nearest the
/// selection are live, up to the limit, until the overview closes.
#[test]
fn it_photographs_each_window_and_streams_a_few() {
    let (mut harness, log) = harness("", 8);
    harness.run(vec![overview()]);
    let strip = cards(&shown(&log))[0].1.clone();
    {
        let screen = log.borrow();
        let asked = screen.asked.iter().map(|(id, _)| *id).collect();
        assert_eq!(sorted(asked), (0..8).collect::<Vec<_>>());
        assert_eq!(screen.asked[0].0, strip[0], "the selection first");
        assert_eq!(sorted(screen.live.clone()), sorted(strip[..4].to_vec()));
    }
    let (_, generation) = log.borrow().asked[0];
    harness.run(vec![answer(strip[0], generation, Ok(test_photo(1)))]);
    assert_eq!(log.borrow().photos, [strip[0]]);

    harness.run(vec![focus(Direction::Last)]);
    {
        let screen = log.borrow();
        assert_eq!(sorted(screen.live.clone()), sorted(strip[4..].to_vec()));
        assert_eq!(screen.asked.len(), 8, "a step takes no new pictures");
    }
    harness.run(vec![Event::Overview(Input::Close)]);
    assert_eq!(log.borrow().live, NO_WINDOWS);
    // One that comes too late is dropped.
    harness.run(vec![answer(strip[1], generation, Ok(test_photo(1)))]);
    assert_eq!(log.borrow().photos, NO_WINDOWS);
}

#[test]
fn the_user_sets_how_many_pictures_are_live() {
    for count in [0, 2] {
        let text = format!("{PREVIEWS}live_previews = {count}\n");
        let (mut harness, log) = harness(&text, 5);
        harness.run(vec![overview()]);
        assert_eq!(log.borrow().live.len(), count);
        assert_eq!(log.borrow().asked.len(), 5);
    }
}

/// Turning previews off while the overview is open stops every stream and
/// drops every picture at once, and turning them on takes pictures.
#[test]
fn the_switch_works_while_it_is_open() {
    let (mut harness, log) = harness(PREVIEWS, 3);
    harness.run(vec![overview()]);
    let generation = log.borrow().asked[0].1;
    harness.world().insert_resource(config(NO_PREVIEWS));
    harness.advance(ONE_FRAME);
    assert!(is_open(&mut harness));
    assert_eq!(log.borrow().cleared, 1);
    assert_eq!(log.borrow().live, NO_WINDOWS);
    harness.run(vec![answer(0, generation, Ok(test_photo(1)))]);
    assert_eq!(log.borrow().photos, NO_WINDOWS, "a late picture is dropped");

    harness.world().insert_resource(config(PREVIEWS));
    harness.advance(ONE_FRAME);
    assert_eq!(log.borrow().live.len(), 3);
    assert_eq!(log.borrow().asked.len(), 6);
}

/// When macOS refuses a picture the cards go back to icons.
#[test]
fn a_refused_picture_ends_the_previews() {
    let (mut harness, log) = harness(PREVIEWS, 3);
    harness.run(vec![overview()]);
    let (window, generation) = log.borrow().asked[0];
    harness.run(vec![answer(window, generation, Err(PhotoError::Refused))]);

    assert!(is_open(&mut harness));
    assert_eq!(log.borrow().cleared, 1);
    assert_eq!(log.borrow().live, NO_WINDOWS);
}

/// Nothing moves when the user turned window movement off, in Miri or in
/// macOS.
#[test]
fn it_moves_only_when_windows_do() {
    let quick = "[options]\nanimation_speed = 20.0\n";
    for (text, reduced, wanted) in [
        (quick, false, Motion::Spring(20.0)),
        (quick, true, Motion::Instant),
        ("", false, Motion::Instant),
    ] {
        let (mut harness, log) = harness(text, 3);
        log.borrow_mut().reduced = reduced;
        harness.run(vec![overview(), focus(Direction::East), overview()]);
        let screen = log.borrow();
        let motions = screen.shown.iter().chain(&screen.hidden);
        for (_, motion) in motions {
            assert_eq!(*motion, wanted, "{text:?} {reduced}");
        }
    }
}

/// Windows that open and close while the overview is open come and go, and
/// the selection moves to a neighbour of a closed one.
#[test]
fn it_follows_windows_that_come_and_go() {
    let (mut harness, log) = harness(PREVIEWS, 4);
    harness.run(vec![overview(), focus(Direction::East)]);
    let strip = cards(&shown(&log))[0].1.clone();
    let closed = selected(&mut harness).unwrap();
    assert_eq!(closed, strip[1]);
    harness.mock_state.os_close_window(closed);
    harness.advance(SETTLE);

    let left = cards(&shown(&log))[0].1.clone();
    assert_eq!(left, [strip[0], strip[2], strip[3]]);
    let next = selected(&mut harness).unwrap();
    assert!([strip[0], strip[2]].contains(&next), "{next}");
    assert!(!log.borrow().live.contains(&closed));

    let frame = IRect::new(0, 0, TEST_WINDOW_WIDTH, TEST_WINDOW_HEIGHT);
    let window = harness
        .mock_state
        .spawn_window(TEST_PROCESS_ID, TEST_WORKSPACE_ID, 9, frame);
    harness
        .world()
        .trigger(crate::ecs::SpawnWindowTrigger(vec![window]));
    harness.advance(SETTLE);
    assert!(cards(&shown(&log))[0].1.contains(&9));
    let asked = log.borrow().asked.clone();
    assert_eq!(asked.iter().filter(|(id, _)| *id == 9).count(), 1);
    assert_eq!(asked.iter().filter(|(id, _)| *id == strip[0]).count(), 1);
}

/// It shows a desktop that has no windows, and opens on one.
#[test]
fn it_stays_open_without_windows() {
    let (mut harness, log) = harness("", 1);
    harness.run(vec![overview()]);
    harness.mock_state.os_close_window(0);
    harness.advance(SETTLE);
    assert!(is_open(&mut harness));
    assert_empty(&shown(&log));

    for input in [Input::Close, Input::Pick] {
        harness.run(vec![Event::Overview(input)]);
        assert!(!is_open(&mut harness));
        harness.run(vec![overview()]);
        assert!(is_open(&mut harness));
        assert_empty(&shown(&log));
    }
}

/// Checks that `scene` has a row with its bar on one display, and no card.
#[track_caller]
fn assert_empty(scene: &Scene) {
    let rows = scene.rows.iter();
    let rows = rows.map(|row| (row.cards.len(), row.bar.tabs.len(), row.selected));
    assert_eq!(rows.collect::<Vec<_>>(), [(0, 1, None)]);
    assert_eq!(scene.selected, None);
}

/// A title that changes shows on its card.
#[test]
fn a_new_title_shows_on_the_card() {
    let (mut harness, log) = harness("", 2);
    harness.run(vec![overview()]);
    let updates = log.borrow().shown.len();
    harness.advance(SETTLE);
    assert_eq!(log.borrow().shown.len(), updates, "nothing changed");
    harness
        .mock_state
        .update_window(1, |window| window.title = "Renamed".into());
    harness.run(vec![Event::WindowTitleChanged { window_id: 1 }]);
    assert_eq!(card(&shown(&log), 1).title, "Renamed");
}

/// Every desktop has its row before the display goes there: macOS tells of
/// another one only once it has slid all the way in.
#[test]
fn it_shows_the_windows_of_another_desktop() {
    let (mut harness, log) = two_desktops();
    harness.run(vec![overview()]);
    let opened = shown(&log);
    let strip = cards(&opened)[0].1.clone();
    assert_eq!(sorted(strip.clone()), [0, 1, 2]);
    let ready = opened.beside[0].clone();
    assert_eq!((opened.beside.len(), ready.space), (1, OTHER_DESKTOP));
    let there = ready.cards.iter().map(|card| card.window);
    let there = there.collect::<Vec<_>>();
    assert_eq!(sorted(there.clone()), [10, 11]);

    go_to(&mut harness, OTHER_DESKTOP);
    assert!(is_open(&mut harness));
    let turned = shown(&log);
    assert_eq!(turned.rows, vec![ready.clone()], "nothing moves");
    assert_eq!(selected(&mut harness), ready.selected);
    let left = turned.beside.iter().map(|row| row.space);
    assert_eq!(left.collect::<Vec<_>>(), [TEST_WORKSPACE_ID]);

    harness.run(vec![Event::SpaceChanged]);
    assert_eq!(cards(&shown(&log))[0].1, there);
    harness.run(vec![focus(Direction::Last), Event::Overview(Input::Pick)]);
    harness.advance(SETTLE);
    assert!(!is_open(&mut harness));
    assert_focused!(harness.world(), there[1]);

    harness.run(vec![overview()]);
    go_to(&mut harness, TEST_WORKSPACE_ID);
    assert_eq!(cards(&shown(&log))[0].1, strip);
    assert_eq!(selected(&mut harness), Some(strip[0]), "it had the focus");
}

/// Steps, scrolls and clicks reach only the desktop that is shown. Its
/// pictures come first, and only those are live.
#[test]
fn a_desktop_that_is_not_shown_takes_no_input() {
    let (mut harness, log) = two_desktops();
    let text = "[overview]\npreviews = true\nlive_previews = 9\n";
    harness.world().insert_resource(config(text));
    harness.run(vec![overview()]);
    let strip = cards(&shown(&log))[0].1.clone();
    let (asked, asks) = log
        .borrow()
        .asked
        .iter()
        .copied()
        .unzip::<_, _, Vec<_>, Vec<_>>();
    assert_eq!(sorted(asked[..3].to_vec()), [0, 1, 2]);
    assert_eq!(sorted(asked[3..].to_vec()), [10, 11]);
    assert_eq!(sorted(log.borrow().live.clone()), [0, 1, 2]);

    let generation = asks[3];
    harness.run(vec![answer(asked[3], generation, Ok(test_photo(1)))]);
    assert_eq!(log.borrow().photos, [asked[3]]);

    harness.run(vec![focus(Direction::Last), focus(Direction::East)]);
    assert_eq!(selected(&mut harness), strip.last().copied());

    go_to(&mut harness, OTHER_DESKTOP);
    assert_eq!(sorted(log.borrow().live.clone()), [10, 11]);
}

/// macOS tells of a new Space only later. The overview shows it as an empty
/// desktop at once, and stays open.
#[test]
fn it_shows_an_empty_desktop_at_once() {
    let (mut harness, log) = harness("", 3);
    let bounds = IRect::new(0, 0, TEST_DISPLAY_WIDTH, TEST_DISPLAY_HEIGHT);
    let desktops = vec![TEST_WORKSPACE_ID, OTHER_DESKTOP];
    let state = &mut harness.mock_state;
    state.add_display(TEST_DISPLAY_ID, bounds, desktops);
    harness.run(vec![overview()]);

    go_to(&mut harness, OTHER_DESKTOP);
    for wait in [ONE_FRAME, SETTLE] {
        harness.advance(wait);
        assert!(is_open(&mut harness));
        assert_empty(&shown(&log));
    }
    harness.run(vec![Event::SpaceChanged]);
    assert!(is_open(&mut harness));
    assert_empty(&shown(&log));
}

/// Another app that takes the keyboard closes the overview, unless macOS gave
/// it the keyboard because of a change of desktop.
#[test]
fn it_keeps_the_keyboard_only_over_a_change_of_desktop() {
    let (mut harness, log) = two_desktops();
    harness.run(vec![overview()]);
    harness
        .world()
        .write_message(Event::Overview(Input::LostKeyboard));
    harness.advance(ONE_FRAME);
    go_to(&mut harness, OTHER_DESKTOP);
    assert_eq!(log.borrow().keyboard, 1);
    harness.advance(SETTLE);
    assert!(is_open(&mut harness));

    harness.run(vec![Event::Overview(Input::LostKeyboard)]);
    harness.advance(SETTLE);
    assert!(!is_open(&mut harness));
    assert_eq!(log.borrow().keyboard, 1);
}

/// It shows each desktop of a quick swipe, also when macOS has yet to tell of
/// the one before.
#[test]
fn it_shows_each_desktop_of_a_quick_swipe() {
    const EMPTY_DESKTOP: WorkspaceId = 78;
    let (mut harness, log) = two_desktops();
    let bounds = IRect::new(0, 0, TEST_DISPLAY_WIDTH, TEST_DISPLAY_HEIGHT);
    let desktops = vec![TEST_WORKSPACE_ID, OTHER_DESKTOP, EMPTY_DESKTOP];
    let state = &mut harness.mock_state;
    state.add_display(TEST_DISPLAY_ID, bounds, desktops);
    harness.run(vec![overview()]);
    go_to(&mut harness, OTHER_DESKTOP);
    harness.advance(Duration::from_millis(700));
    go_to(&mut harness, EMPTY_DESKTOP);
    harness.advance(Duration::from_millis(150));
    assert!(is_open(&mut harness));
    assert_empty(&shown(&log));
    go_to(&mut harness, TEST_WORKSPACE_ID);
    assert!(is_open(&mut harness));
    assert_eq!(sorted(cards(&shown(&log))[0].1.clone()), [0, 1, 2]);
}

/// The word of macOS on a change of desktop comes late, and gives an app that
/// takes the keyboard after it no more time.
#[test]
fn late_news_of_a_desktop_keeps_no_overview_open() {
    let (mut harness, log) = two_desktops();
    harness.run(vec![overview()]);
    go_to(&mut harness, OTHER_DESKTOP);
    harness.advance(Duration::from_millis(900));
    harness.run(vec![
        Event::SpaceChanged,
        Event::Overview(Input::LostKeyboard),
    ]);
    harness.advance(SETTLE);
    assert!(!is_open(&mut harness));
    assert_eq!(log.borrow().keyboard, 0);
}

/// A full-screen app has no row, on its own desktop or beside the others, and
/// the overview stays open when its display comes back from it.
#[test]
fn a_full_screen_desktop_has_no_row() {
    let (mut harness, log) = two_displays();
    let state = &harness.mock_state;
    state.activate_workspace(EXT_DISPLAY_ID, EXT_WORKSPACE_ID, true);
    harness.run(vec![overview()]);
    let scene = shown(&log);
    assert_eq!((scene.rows.len(), scene.beside.len()), (1, 0));

    harness
        .world()
        .write_message(Event::Overview(Input::LostKeyboard));
    let state = &harness.mock_state;
    state.activate_workspace(EXT_DISPLAY_ID, EXT_WORKSPACE_ID, false);
    harness.advance(SETTLE);
    assert!(is_open(&mut harness));
    assert_eq!(log.borrow().keyboard, 1);
    assert_eq!(cards(&shown(&log)).len(), 2);
}

/// Goes to a full-screen app on the test display: macOS takes the keyboard for
/// it, and `input` comes in the same update.
fn go_to_full_screen(harness: &mut TestHarness, input: Option<Input>) {
    let state = &harness.mock_state;
    state.activate_workspace(TEST_DISPLAY_ID, FULL_SCREEN, true);
    for input in [Some(Input::LostKeyboard), input].into_iter().flatten() {
        harness.world().write_message(Event::Overview(input));
    }
    harness.advance(ONE_FRAME);
}

/// Where `window`'s card is on its display.
pub(super) fn on_card(scene: &Scene, window: WinID) -> CGPoint {
    let mut rows = scene.rows.iter();
    let row = rows.find(|row| row.cards.iter().any(|card| card.window == window));
    let row = row.expect("a row with the card");
    let at = card(scene, window).frame.center() - DVec2::new(row.pan, 0.0);
    let at = at + row.bounds.min.as_dvec2();
    CGPoint::new(at.x, at.y)
}

/// A full-screen app gets the keyboard at once when no other display is left,
/// and an input of the same update picks nothing.
#[test]
fn it_closes_at_once_when_its_only_display_goes_to_full_screen() {
    for input in ["none", "pick", "click"] {
        let (mut harness, log) = harness("", 3);
        harness.run(vec![overview(), focus(Direction::East)]);
        let scene = shown(&log);
        let strip = cards(&scene)[0].1.clone();
        let event = match input {
            "pick" => Some(Input::Pick),
            "click" => Some(Input::Click(on_card(&scene, strip[1]))),
            _ => None,
        };

        go_to_full_screen(&mut harness, event);
        assert!(!is_open(&mut harness), "{input}");
        harness.advance(SETTLE);
        assert_eq!(log.borrow().keyboard, 0, "{input}");
        assert_eq!(log.borrow().hidden.len(), 1, "{input}");
        assert_focused!(harness.world(), strip[0]);
    }
}

/// An empty desktop on another display is enough for it to stay open.
#[test]
fn it_stays_open_beside_an_empty_display() {
    let start = TestHarness::new().with_windows(3).with_display(
        EXT_DISPLAY_ID,
        EXT_BOUNDS,
        vec![EXT_WORKSPACE_ID],
    );
    let (mut harness, log) = install(start);
    harness.run(vec![overview()]);
    go_to_full_screen(&mut harness, None);
    harness.advance(SETTLE);
    assert!(is_open(&mut harness));
    let scene = shown(&log);
    assert_eq!(scene.rows[0].display, EXT_DISPLAY_ID);
    assert_empty(&scene);
}

/// With another display left the overview stays open there. The selection goes
/// there at once, and so does what the user types.
#[test]
fn another_display_keeps_it_when_one_goes_to_full_screen() {
    let (mut harness, log) = two_displays();
    harness.run(vec![overview()]);
    let rows = cards(&shown(&log));
    let there = rows[1].1.clone();
    assert!(rows[0].1.contains(&selected(&mut harness).unwrap()));

    go_to_full_screen(&mut harness, None);
    assert!(is_open(&mut harness));
    assert_eq!(cards(&shown(&log)), [(EXT_DISPLAY_ID, there.clone())]);
    assert_eq!(selected(&mut harness), Some(there[0]));
    assert_eq!(log.borrow().keyboard, 1);
    harness
        .world()
        .write_message(Event::Overview(Input::Step(Direction::East)));
    harness.advance(ONE_FRAME);
    assert_eq!(selected(&mut harness), Some(there[1]));
    harness.run(vec![Event::Overview(Input::Pick)]);
    harness.advance(SETTLE);
    assert!(!is_open(&mut harness));
    assert_focused!(harness.world(), there[1]);
}

/// Return in the update that takes a display to full screen picks the card
/// that is selected then, and a click on the row that left picks none.
#[test]
fn an_input_as_a_display_goes_to_full_screen_picks_no_window_there() {
    let (mut harness, log) = two_displays();
    harness.run(vec![overview()]);
    let there = cards(&shown(&log))[1].1.clone();
    go_to_full_screen(&mut harness, Some(Input::Pick));
    harness.advance(SETTLE);
    assert!(!is_open(&mut harness));
    assert_focused!(harness.world(), there[0]);

    let (mut harness, log) = two_displays();
    harness.run(vec![overview()]);
    let scene = shown(&log);
    let strip = cards(&scene)[0].1.clone();
    let click = Input::Click(on_card(&scene, strip[1]));
    go_to_full_screen(&mut harness, Some(click));
    harness.advance(SETTLE);
    assert!(!is_open(&mut harness), "it is beside every card");
    assert_focused!(harness.world(), strip[0]);
}

/// The display that goes to another desktop takes the selection, also from
/// another display, and only that display's row moves.
#[test]
fn the_display_that_changes_takes_the_selection() {
    let bounds = IRect::new(0, 0, TEST_DISPLAY_WIDTH, TEST_DISPLAY_HEIGHT);
    let desktops = vec![TEST_WORKSPACE_ID, OTHER_DESKTOP];
    let mut harness = TestHarness::new()
        .with_display(EXT_DISPLAY_ID, EXT_BOUNDS, vec![EXT_WORKSPACE_ID])
        .with_windows(3);
    let state = &mut harness.mock_state;
    state.add_display(TEST_DISPLAY_ID, bounds, desktops);
    let (mut harness, log) = install(
        harness
            .with_workspace_window(10, EXT_WORKSPACE_ID, |_| {})
            .with_workspace_window(11, EXT_WORKSPACE_ID, |_| {})
            .with_workspace_window(20, OTHER_DESKTOP, |_| {})
            .with_workspace_window(21, OTHER_DESKTOP, |_| {}),
    );
    harness.run(vec![overview(), focus(Direction::Last)]);
    harness.run(vec![focus(Direction::East)]);
    let before = shown(&log);
    let on_other = before.rows[1].selected;
    assert!(on_other.is_some(), "the selection is on the second display");
    let ready = before.beside[0].clone();

    go_to(&mut harness, OTHER_DESKTOP);
    let after = shown(&log);
    assert_eq!(after.selected, ready.selected);
    assert_eq!(after.rows[0], ready, "nothing moves on it");
    assert_eq!(after.rows[1].pan, before.rows[1].pan);
    harness.advance(SETTLE);
    assert_eq!(selected(&mut harness), ready.selected);
}

/// A window that comes to a desktop that is not shown gets a picture, and no
/// window gets a second one when its desktop is shown.
#[test]
fn it_photographs_a_window_once_on_any_desktop() {
    let (mut harness, log) = two_desktops();
    harness.run(vec![overview()]);
    let mut harness = harness.with_workspace_window(12, OTHER_DESKTOP, |_| {});
    harness.run(vec![Event::WindowFocused { window_id: 0 }]);
    harness.advance(SETTLE);
    let asked = || log.borrow().asked.iter().map(|(id, _)| *id).collect();
    assert_eq!(sorted(asked()), [0, 1, 2, 10, 11, 12]);

    go_to(&mut harness, OTHER_DESKTOP);
    go_to(&mut harness, TEST_WORKSPACE_ID);
    assert_eq!(sorted(asked()), [0, 1, 2, 10, 11, 12]);
}

/// macOS can let no panel on a desktop that is not shown. Its windows are
/// photographed once it has one, as the user goes there, and then only once.
#[test]
fn it_photographs_the_windows_of_a_desktop_once_that_has_a_panel() {
    let (mut harness, log) = two_desktops();
    log.borrow_mut().refused.push(OTHER_DESKTOP);
    harness.run(vec![overview()]);
    let asked = || sorted(log.borrow().asked.iter().map(|(id, _)| *id).collect());
    assert_eq!(asked(), [0, 1, 2], "no card would take the others");

    go_to(&mut harness, OTHER_DESKTOP);
    assert_eq!(asked(), [0, 1, 2, 10, 11]);
    go_to(&mut harness, TEST_WORKSPACE_ID);
    go_to(&mut harness, OTHER_DESKTOP);
    assert_eq!(asked(), [0, 1, 2, 10, 11]);
}

/// Mission Control or a display change takes it down at once.
#[test]
fn it_gives_way_when_the_desktop_changes() {
    for event in [
        Event::MissionControlShowAllWindows,
        Event::MissionControlShowDesktop,
        Event::DisplayRemoved { display_id: 77 },
    ] {
        let (mut harness, log) = harness("[options]\nanimation_speed = 20.0\n", 3);
        harness.run(vec![overview(), event.clone()]);
        assert!(!is_open(&mut harness), "{event:?}");
        assert_eq!(log.borrow().hidden[0].1, Motion::Instant, "{event:?}");
    }
}

#[test]
fn it_does_not_open_over_mission_control_or_a_locked_screen() {
    let (mut harness, log) = harness("", 3);
    harness.run(vec![Event::MissionControlShowAllWindows, overview()]);
    assert!(!is_open(&mut harness));
    harness.run(vec![Event::MissionControlExit]);
    harness.mock_state.os_lock_screen(true);
    harness.run(vec![overview()]);
    assert!(!is_open(&mut harness));
    assert_eq!(log.borrow().shown.len(), 0);
}

/// `VoiceOver` selects a card as it moves to it, and picks the one it presses.
#[test]
fn voiceover_selects_and_picks_cards() {
    let (mut harness, log) = harness("", 4);
    harness.run(vec![overview()]);
    let strip = cards(&shown(&log))[0].1.clone();
    harness.run(vec![Event::Overview(Input::Select(strip[2]))]);
    assert_eq!(selected(&mut harness), Some(strip[2]));
    harness.run(vec![Event::Overview(Input::PickWindow(strip[1]))]);
    harness.advance(SETTLE);
    assert_focused!(harness.world(), strip[1]);
}

/// Putting the windows back can take over a second, and the panels would cover
/// them meanwhile.
#[test]
fn it_closes_before_the_engine_stops() {
    let (mut harness, log) = harness("", 3);
    harness.run(vec![overview()]);
    assert!(is_open(&mut harness));

    harness.world().write_message(bevy::app::AppExit::Success);
    harness.advance(ONE_FRAME);

    assert!(!is_open(&mut harness));
    let log = log.borrow();
    assert_eq!(
        log.hidden
            .iter()
            .map(|(_, motion)| *motion)
            .collect::<Vec<_>>(),
        [Motion::Instant]
    );
}

/// A pick or click that arrives in the same update as a desktop switch acts on
/// the incoming desktop's row rather than the outgoing one.
#[test]
fn a_pick_or_click_on_the_first_frame_of_another_desktop_uses_its_row() {
    let (mut harness, log) = two_desktops();
    harness.run(vec![overview()]);
    let ready = shown(&log).beside[0].clone();
    let expected = ready.selected.unwrap();

    harness
        .mock_state
        .activate_workspace(TEST_DISPLAY_ID, OTHER_DESKTOP, false);
    harness.run(vec![Event::Overview(Input::Pick)]);
    harness.advance(SETTLE);
    assert!(!is_open(&mut harness));
    assert_focused!(harness.world(), expected);

    // Also verify a click on the first frame after switching back.
    harness.run(vec![overview()]);
    let back = shown(&log).beside[0].clone();
    let target = back.cards[1].window;
    let centre = back.cards[1].frame.center();
    harness
        .mock_state
        .activate_workspace(TEST_DISPLAY_ID, TEST_WORKSPACE_ID, false);
    harness.run(vec![Event::Overview(Input::Click(CGPoint::new(
        centre.x - back.pan,
        centre.y,
    )))]);
    harness.advance(SETTLE);
    assert!(!is_open(&mut harness));
    assert_focused!(harness.world(), target);
}

/// A click during animation uses the screen's presented card bounds (including
/// animated scale and pan), closes when presented bounds miss, and still lets
/// map icons take precedence.
#[test]
fn a_click_during_a_centring_spring_hits_the_visible_card() {
    let (mut harness, log) = harness("[options]\nanimation_speed = 14\n", 4);
    harness.run(vec![overview()]);
    let before = shown(&log);
    let strip = cards(&before)[0].1.clone();
    let first_centre = card(&before, strip[0]).frame.center();
    let click_at = CGPoint::new(first_centre.x - before.rows[0].pan, first_centre.y);

    harness.run(vec![focus(Direction::East)]);
    assert_eq!(selected(&mut harness), Some(strip[1]));
    // Presented bounds report the visibly hit card (e.g. enlarged/in-flight card 0).
    log.borrow_mut().presented_hit = Some(CardHit::Card(strip[0]));
    harness.run(vec![Event::Overview(Input::Click(click_at))]);
    harness.advance(SETTLE);
    assert!(!is_open(&mut harness));
    assert_focused!(harness.world(), strip[0]);

    // When presented bounds report a miss (card still sliding away), close
    // rather than falling back to the destination layout.
    harness.run(vec![overview()]);
    log.borrow_mut().presented_hit = Some(CardHit::Miss);
    let after = shown(&log);
    let dst = card(&after, strip[0]).frame.center();
    harness.run(vec![Event::Overview(Input::Click(CGPoint::new(
        dst.x - after.rows[0].pan,
        dst.y,
    )))]);
    harness.advance(SETTLE);
    assert!(!is_open(&mut harness));
    assert_focused!(harness.world(), strip[0]);

    // Map icon clicks still take precedence even when presented card hit misses.
    harness.run(vec![overview()]);
    let map_target = strip[2];
    let map_icon = shown(&log).rows[0]
        .map
        .as_ref()
        .unwrap()
        .slots
        .iter()
        .flat_map(|slot| &slot.tiles)
        .find(|tile| tile.windows == [map_target])
        .unwrap()
        .frame
        .center();
    harness.run(vec![Event::Overview(Input::Click(CGPoint::new(
        map_icon.x, map_icon.y,
    )))]);
    harness.advance(SETTLE);
    assert!(!is_open(&mut harness));
    assert_focused!(harness.world(), map_target);
}

/// An input in the update in which an empty desktop comes into view is for that
/// desktop, and picks no window of the one before.
#[test]
fn input_picks_nothing_of_the_desktop_that_just_left() {
    for (input, stays) in [("step", true), ("pick", false), ("click", false)] {
        let (mut harness, log) = harness("", 3);
        let bounds = IRect::new(0, 0, TEST_DISPLAY_WIDTH, TEST_DISPLAY_HEIGHT);
        let desktops = vec![TEST_WORKSPACE_ID, OTHER_DESKTOP];
        let state = &mut harness.mock_state;
        state.add_display(TEST_DISPLAY_ID, bounds, desktops);
        harness.run(vec![overview(), focus(Direction::East)]);
        let scene = shown(&log);
        let strip = cards(&scene)[0].1.clone();
        let event = match input {
            "step" => Input::Step(Direction::East),
            "pick" => Input::Pick,
            _ => Input::Click(on_card(&scene, strip[1])),
        };

        let state = &harness.mock_state;
        state.activate_workspace(TEST_DISPLAY_ID, OTHER_DESKTOP, false);
        harness.run(vec![Event::Overview(event)]);
        assert_eq!(is_open(&mut harness), stays, "{input}");
        assert_eq!(selected(&mut harness), None, "{input}");
        assert_focused!(harness.world(), strip[0]);
    }
}

/// Revoking Screen Recording permission while the overview is open clears
/// existing previews even without a config reload, including when a desktop
/// switch and Pick arrive on the first denied frame.
#[test]
fn revoking_permission_while_open_clears_previews() {
    let (mut harness, log) = harness(PREVIEWS, 3);
    harness.run(vec![overview()]);
    let asked = log.borrow().asked.clone();
    let replies = asked
        .into_iter()
        .map(|(window, generation)| answer(window, generation, Ok(test_photo(1))))
        .collect();
    harness.run(replies);
    assert_eq!(log.borrow().photos.len(), 3);

    log.borrow_mut().denied = true;
    harness.advance(ONE_FRAME);
    assert!(is_open(&mut harness));
    assert_eq!(log.borrow().cleared, 1);
    assert_eq!(log.borrow().live, NO_WINDOWS);
    assert_eq!(log.borrow().photos, NO_WINDOWS);

    // Also verify a desktop switch + Pick on the first denied frame drops
    // previews before queuing any capture for the incoming desktop.
    let (mut harness, log) = two_desktops();
    harness.run(vec![overview()]);
    let asked_before = log.borrow().asked.len();
    log.borrow_mut().denied = true;
    harness
        .mock_state
        .activate_workspace(TEST_DISPLAY_ID, OTHER_DESKTOP, false);
    harness.world().write_message(Event::Overview(Input::Pick));
    harness.advance(ONE_FRAME);
    assert_eq!(log.borrow().cleared, 1);
    assert_eq!(log.borrow().asked.len(), asked_before);
    assert_eq!(log.borrow().live, NO_WINDOWS);
    harness.advance(SETTLE);
    assert!(!is_open(&mut harness));
}

/// A settling scroll on an input-free denied tick checks permission before
/// settling and queues no live preview for the newly selected card.
#[test]
fn revoking_permission_before_scroll_settles_queues_no_live_preview() {
    let (mut harness, log) = harness(
        "[options]\nanimation_speed = 14\n[overview]\npreviews = true\n",
        8,
    );
    harness.run(vec![overview()]);
    let strip = cards(&shown(&log))[0].1.clone();
    let step = card(&shown(&log), strip[1]).frame.center().x
        - card(&shown(&log), strip[0]).frame.center().x;
    harness.world().write_message(Event::Overview(Input::Pan {
        point: CGPoint::new(500.0, 400.0),
        delta: 1.4 * step,
        coasting: false,
    }));
    harness.advance(ONE_FRAME);
    let chosen = selected(&mut harness).unwrap();
    let off = |log: &Log| {
        let scene = shown(log);
        let middle = card(&scene, chosen).frame.center().x - scene.rows[0].pan;
        (middle - f64::from(TEST_DISPLAY_WIDTH) / 2.0).abs()
    };
    // Advance just short of SCROLL_PAUSE (120 ms) so the next single frame is
    // both the first denied frame and the frame that settles the scroll.
    harness.advance(Duration::from_millis(100));
    assert!(
        off(&log) > 1.0,
        "scroll must not have settled before denial"
    );
    assert_eq!(log.borrow().shown.last().unwrap().1, Motion::Instant);

    log.borrow_mut().live_history.clear();
    log.borrow_mut().denied = true;
    harness.advance(Duration::from_millis(20));

    assert!(is_open(&mut harness));
    assert!(
        off(&log) < 1e-6,
        "scroll must settle on the first denied frame"
    );
    assert_ne!(log.borrow().shown.last().unwrap().1, Motion::Instant);
    assert_eq!(log.borrow().cleared, 1);
    assert_eq!(log.borrow().live, NO_WINDOWS);
    assert!(
        log.borrow().live_history.iter().all(Vec::is_empty),
        "no non-empty live set may be queued after permission is revoked: {:?}",
        log.borrow().live_history
    );
}

/// A scroll of `cards` cards in a row of 16, which has yet to settle.
fn scrolled(harness: &mut TestHarness, log: &Log, cards: f64) {
    let scene = shown(log);
    let middle = |index: usize| scene.rows[0].cards[index].frame.center().x;
    let delta = cards * (middle(1) - middle(0));
    harness.world().write_message(Event::Overview(Input::Pan {
        point: CGPoint::new(500.0, 400.0),
        delta,
        coasting: false,
    }));
    harness.advance(ONE_FRAME);
    assert_eq!(log.borrow().shown.last().unwrap().1, Motion::Instant);
}

const SPRINGS: &str = "[options]\nanimation_speed = 14\n[overview]\npreviews = true\n";

/// A scroll does not settle on the row of a desktop that the display left. Once
/// the display is back, the selected card is in the middle.
#[test]
fn a_scroll_settles_only_on_the_desktop_that_is_shown() {
    let (mut harness, log) = harness(SPRINGS, 16);
    let bounds = IRect::new(0, 0, TEST_DISPLAY_WIDTH, TEST_DISPLAY_HEIGHT);
    let desktops = vec![TEST_WORKSPACE_ID, OTHER_DESKTOP];
    let state = &mut harness.mock_state;
    state.add_display(TEST_DISPLAY_ID, bounds, desktops);
    harness.run(vec![overview()]);
    scrolled(&mut harness, &log, 5.4);

    go_to(&mut harness, OTHER_DESKTOP);
    let count = || (log.borrow().shown.len(), log.borrow().live_history.len());
    let before = count();
    harness.advance(Duration::from_millis(160));
    assert!(is_open(&mut harness));
    assert_eq!(count(), before, "the outgoing row moves or goes live");

    go_to(&mut harness, TEST_WORKSPACE_ID);
    let chosen = selected(&mut harness).unwrap();
    let (scene, motion) = log.borrow().shown.last().unwrap().clone();
    let middle = card(&scene, chosen).frame.center().x - scene.rows[0].pan;
    assert!((middle - f64::from(TEST_DISPLAY_WIDTH) / 2.0).abs() < 1e-6);
    assert_ne!(motion, Motion::Instant);
}

/// Whenever the selected window closes, also in the update that settles a
/// scroll, no scene marks it once its card is gone.
#[test]
fn a_scroll_never_settles_on_a_window_that_closed() {
    for wait in 0..8 {
        let (mut harness, log) = harness(SPRINGS, 16);
        harness.run(vec![overview()]);
        scrolled(&mut harness, &log, 5.4);
        let closed = selected(&mut harness).unwrap();
        for _ in 0..wait {
            harness.advance(ONE_FRAME);
        }
        harness.mock_state.os_close_window(closed);
        log.borrow_mut().shown.clear();
        harness.advance(SETTLE);

        let screen = log.borrow();
        assert_ne!(screen.shown.len(), 0);
        for (scene, _) in &screen.shown {
            let mut cards = scene.rows[0].cards.iter();
            let marked = cards.any(|card| Some(card.window) == scene.selected);
            assert!(marked, "closed after {wait} frames: {:?}", scene.selected);
        }
        assert!(!screen.live.contains(&closed));
    }
}

/// Pan updates reconcile once per tick rather than re-running off-desktop
/// enumeration in `follow`, while still applying same-tick title changes.
#[test]
fn pan_update_reconciles_once_per_tick() {
    let (mut harness, log) = two_desktops();
    harness.run(vec![overview()]);
    let shown_before = log.borrow().shown.len();
    harness.world().write_message(Event::Overview(Input::Pan {
        point: CGPoint::new(500.0, 400.0),
        delta: 40.0,
        coasting: false,
    }));
    harness.advance(ONE_FRAME);
    assert_eq!(log.borrow().shown.len(), shown_before + 1);

    harness
        .mock_state
        .update_window(1, |window| window.title = "Panned".into());
    harness.world().write_message(Event::Overview(Input::Pan {
        point: CGPoint::new(500.0, 400.0),
        delta: 10.0,
        coasting: false,
    }));
    harness
        .world()
        .write_message(Event::WindowTitleChanged { window_id: 1 });
    harness.advance(ONE_FRAME);
    assert_eq!(card(&shown(&log), 1).title, "Panned");
}

/// A desktop with only floating windows opens on the shelf, keeps selection
/// across pans, steps along the shelf, and picks the selected window.
#[test]
fn a_floating_only_desktop_opens_steps_and_picks_on_the_shelf() {
    let (mut harness, log) = harness("", 2);
    for id in 0..2 {
        let entity = find_window_entity(id, harness.world());
        harness
            .world()
            .entity_mut(entity)
            .insert(Unmanaged::Floating);
    }
    harness.advance(SETTLE);
    harness.run(vec![overview()]);
    let scene = shown(&log);
    assert!(scene.rows[0].cards.iter().all(|card| card.floating));
    let first = selected(&mut harness).unwrap();
    harness.run(vec![Event::Overview(Input::Pan {
        point: CGPoint::new(500.0, 400.0),
        delta: 120.0,
        coasting: false,
    })]);
    assert_eq!(selected(&mut harness), Some(first));
    let other = scene.rows[0]
        .cards
        .iter()
        .find(|card| card.window != first)
        .unwrap()
        .window;
    let step = if scene.rows[0].cards[0].window == first {
        Direction::East
    } else {
        Direction::West
    };
    harness.run(vec![focus(step), Event::Overview(Input::Pick)]);
    harness.advance(SETTLE);
    assert!(!is_open(&mut harness));
    assert_focused!(harness.world(), other);
}
