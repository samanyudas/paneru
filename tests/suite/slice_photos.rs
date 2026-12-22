//! The panels on edges shared with another display: which show, when the
//! engine photographs the windows behind them, and when it repaints.

use std::cell::RefCell;
use std::collections::{BTreeMap, HashSet};
use std::rc::Rc;
use std::time::Duration;

use bevy::ecs::system::RunSystemOnce as _;
use bevy::math::{IRect, IVec2};
use bevy::prelude::{IntoScheduleConfigs as _, PostUpdate, ResMut, Resource, World};
use bevy::time::{Time, TimeUpdateStrategy, Virtual};
use objc2_core_foundation::CFRetained;
use objc2_core_graphics::{
    CGBitmapContextCreate, CGBitmapContextCreateImage, CGColorSpace, CGImage, CGImageAlphaInfo,
};

use super::*;
use crate::commands::{Direction, Operation, Side};
use crate::config::{Config, MainOptions};
use crate::ecs::shared_edge::{EdgeSlice, showing_edge_slices};
use crate::ecs::slice_photos::{
    Digest, Lookup, Photo, PhotoError, QUEUED_SPACING, REFRESH, SliceScreen, SliceScreenHandle,
    Ticket,
};
use crate::platform::WinID;

const SETTLE: Duration = Duration::from_secs(2);
const RIGHT: IRect = IRect {
    min: IVec2::new(TEST_DISPLAY_WIDTH, 0),
    max: IVec2::new(TEST_DISPLAY_WIDTH + EXT_DISPLAY_WIDTH, EXT_DISPLAY_HEIGHT),
};
const LEFT: IRect = IRect {
    min: IVec2::new(-EXT_DISPLAY_WIDTH, 0),
    max: IVec2::new(0, EXT_DISPLAY_HEIGHT),
};

/// What the engine asked of the slice screen, and what the screen answers.
#[derive(Default)]
pub(super) struct Screen {
    denied: bool,
    checks: usize,
    unseen: HashSet<WinID>,
    pub(super) placed: Vec<(WinID, EdgeSlice)>,
    asked: Vec<(WinID, IRect, u32)>,
    tickets: BTreeMap<u32, Ticket>,
    lookups: Vec<WinID>,
    painted: Vec<(WinID, Digest)>,
    /// The panels that show a photo: painted since they were placed.
    showing_photo: HashSet<WinID>,
    /// If set, the panels that showed a photo after the last frame. The
    /// window server shows a new panel one frame late, so only these show.
    shown_last_frame: Option<HashSet<WinID>>,
    /// Counts the position writes apps have taken, if set.
    count_writes: Option<Box<dyn Fn() -> usize>>,
    /// How many position writes apps had taken at each placement.
    writes_at_place: Vec<usize>,
    /// The windows whose lookups the last placement kept without a slice.
    remembered: Vec<WinID>,
}

pub(super) type ScreenLog = Rc<RefCell<Screen>>;

struct RecordingScreen(ScreenLog);

impl SliceScreen for RecordingScreen {
    fn may_photograph(&self) -> bool {
        let mut screen = self.0.borrow_mut();
        screen.checks += 1;
        !screen.denied
    }

    fn place(&mut self, slices: &[(WinID, EdgeSlice)], remembered: &[WinID]) {
        let mut screen = self.0.borrow_mut();
        if let Some(writes) = screen.count_writes.as_ref().map(|count| count()) {
            screen.writes_at_place.push(writes);
        }
        screen
            .showing_photo
            .retain(|id| slices.iter().any(|(placed, _)| placed == id));
        screen.placed = slices.to_vec();
        screen.remembered = remembered.to_vec();
    }

    fn photograph(
        &mut self,
        window: WinID,
        slice: &EdgeSlice,
        generation: u32,
        ticket: Ticket,
        lookup: Lookup,
    ) {
        let mut screen = self.0.borrow_mut();
        screen.asked.push((window, slice.in_window, generation));
        screen.tickets.insert(generation, ticket);
        if lookup == Lookup::Fresh {
            screen.lookups.push(window);
        }
    }

    fn paint(&mut self, window: WinID, photo: &Photo) {
        let mut screen = self.0.borrow_mut();
        screen.painted.push((window, photo.digest));
        if screen.placed.iter().any(|(placed, _)| *placed == window) {
            screen.showing_photo.insert(window);
        }
    }

    fn seen(&self, window: WinID) -> bool {
        !self.0.borrow().unseen.contains(&window)
    }
}

use super::window_command as command;

/// Slices on, with windows moving as fast as Sam has them.
pub(super) fn animated() -> Config {
    (
        MainOptions {
            shared_edge_slices: Some(true),
            animation_speed: Some(14.0),
            ..MainOptions::default()
        },
        vec![],
    )
        .into()
}

fn switch(on: bool) -> Config {
    (
        MainOptions {
            shared_edge_slices: Some(on),
            ..MainOptions::default()
        },
        vec![],
    )
        .into()
}

/// The test display beside the empty displays `others`, holding `count`
/// windows with focus moved by `focus` from the first, drawing on a
/// recording screen that starts as `screen`.
fn laid_out(
    config: Config,
    screen: Screen,
    others: &[IRect],
    count: i32,
    focus: Option<Direction>,
) -> (TestHarness, ScreenLog) {
    laid_out_padded(config, screen, others, count, focus, 0)
}

/// `laid_out` with each window's padding `pad`, as Miri's gaps set it.
fn laid_out_padded(
    config: Config,
    screen: Screen,
    others: &[IRect],
    count: i32,
    focus: Option<Direction>,
    pad: i32,
) -> (TestHarness, ScreenLog) {
    let log = Rc::new(RefCell::new(screen));
    let mut harness = TestHarness::new().with_config(config);
    for (offset, bounds) in (0..).zip(others) {
        harness = harness.with_display(
            EXT_DISPLAY_ID + offset,
            *bounds,
            vec![EXT_WORKSPACE_ID + u64::from(offset)],
        );
    }
    let mut harness = harness.with_windows(count);
    for id in 0..count {
        harness.mock_state.update_window(id, |window| {
            window.horizontal_padding = pad;
            window.vertical_padding = pad;
        });
    }
    harness
        .world()
        .insert_non_send(SliceScreenHandle(Box::new(RecordingScreen(log.clone()))));
    let mut events = vec![
        Event::MenuOpened { window_id: 0 },
        command(Operation::Focus(Direction::First)),
    ];
    events.extend(focus.map(|direction| command(Operation::Focus(direction))));
    harness.run(events);
    harness.advance(SETTLE);
    (harness, log)
}

/// Window 3 shows a slice on the edge shared with the display to the right.
fn beside(config: Config, screen: Screen) -> (TestHarness, ScreenLog) {
    laid_out(config, screen, &[RIGHT], 4, None)
}

/// Window 1 shows a slice on the left edge and window 5 on the right one.
fn between() -> (TestHarness, ScreenLog) {
    laid_out(
        switch(true),
        Screen::default(),
        &[LEFT, RIGHT],
        7,
        Some(Direction::Nth(4)),
    )
}

fn showing(world: &mut World) -> Vec<(WinID, EdgeSlice)> {
    world
        .run_system_cached(showing_edge_slices)
        .expect("the showing slices")
}

fn placed_ids(log: &ScreenLog) -> Vec<WinID> {
    log.borrow().placed.iter().map(|(id, _)| *id).collect()
}

fn asks_for(log: &ScreenLog, window: WinID) -> Vec<u32> {
    log.borrow()
        .asked
        .iter()
        .filter(|(id, _, _)| *id == window)
        .map(|(_, _, generation)| *generation)
        .collect()
}

fn last_ask(log: &ScreenLog, window: WinID) -> u32 {
    *asks_for(log, window)
        .last()
        .unwrap_or_else(|| panic!("window {window} was photographed"))
}

fn lookups_for(log: &ScreenLog, window: WinID) -> usize {
    log.borrow()
        .lookups
        .iter()
        .filter(|id| **id == window)
        .count()
}

/// Whether the engine called off the photo of ask `generation`, so its
/// capture never starts.
fn called_off(log: &ScreenLog, generation: u32) -> bool {
    log.borrow().tickets[&generation].called_off()
}

/// Windows 3 and 4 stacked in the column on the edge shared with the
/// display to the right, each showing half a slice.
fn stacked_beside() -> (TestHarness, ScreenLog) {
    let (mut harness, log) = laid_out(switch(true), Screen::default(), &[RIGHT], 5, None);
    harness.run(vec![
        command(Operation::Focus(Direction::Last)),
        command(Operation::Stack(Side::West)),
        command(Operation::Focus(Direction::First)),
    ]);
    harness.advance(SETTLE);
    assert_eq!(placed_ids(&log), vec![3, 4]);
    (harness, log)
}

/// Closes window 4, which grows the slice of window 3 without hiding it.
fn close_four(harness: &mut TestHarness) {
    let before = showing(harness.world());
    harness.mock_state.os_close_window(4);
    harness.run(vec![]);
    harness.advance(SETTLE);
    let after = showing(harness.world());
    assert_eq!(after.len(), 1, "{after:?}");
    assert_eq!(after[0].0, 3);
    assert_ne!(after[0], before[0], "window 3's slice grew");
}

/// A one-pixel image, standing in for a photo's pixels.
fn pixel() -> CFRetained<CGImage> {
    let space = CGColorSpace::new_device_rgb();
    // SAFETY: a null buffer asks Core Graphics to allocate its own.
    let context = unsafe {
        CGBitmapContextCreate(
            std::ptr::null_mut(),
            1,
            1,
            8,
            4,
            space.as_deref(),
            CGImageAlphaInfo::PremultipliedLast.0,
        )
    }
    .expect("a bitmap context");
    CGBitmapContextCreateImage(Some(&context)).expect("an image")
}

fn photo(digest: u64) -> Photo {
    Photo {
        digest: Digest(digest),
        image: pixel(),
        edge_color: None,
    }
}

/// Delivers the answer to the ask `generation` for `window`, as the
/// capture callback would.
fn arrive(
    harness: &mut TestHarness,
    window: WinID,
    generation: u32,
    result: Result<Photo, PhotoError>,
) {
    harness.world().write_message(Event::SlicePhoto {
        window_id: window,
        generation,
        result,
    });
    harness.app.update();
}

/// `beside` with the first photo of window 3 painted.
fn painted_beside() -> (TestHarness, ScreenLog) {
    painted_beside_with(switch(true))
}

/// `painted_beside` with `config`, which turns slices on.
pub(super) fn painted_beside_with(config: Config) -> (TestHarness, ScreenLog) {
    painted(beside(config, Screen::default()), 3)
}

/// Window 0 shows a slice on the edge shared with the display to the left,
/// with its first photo painted, under `config`, which turns slices on.
pub(super) fn painted_west_with(config: Config) -> (TestHarness, ScreenLog) {
    painted(west(config), 0)
}

/// Window 0 shows a slice on the edge shared with the display to the left,
/// under `config`, which turns slices on. Its first photo is on its way.
fn west(config: Config) -> (TestHarness, ScreenLog) {
    laid_out(config, Screen::default(), &[LEFT], 4, Some(Direction::Last))
}

fn painted(
    (mut harness, log): (TestHarness, ScreenLog),
    window: WinID,
) -> (TestHarness, ScreenLog) {
    let first = last_ask(&log, window);
    arrive(&mut harness, window, first, Ok(photo(7)));
    assert_eq!(log.borrow().painted, vec![(window, Digest(7))]);
    (harness, log)
}

#[test]
fn a_showing_slice_gets_a_panel_at_its_place_and_a_photo_of_its_window() {
    let (mut harness, log) = beside(switch(true), Screen::default());

    let showing = showing(harness.world());
    assert_eq!(showing.len(), 1, "window 3 shows a slice: {showing:?}");
    let (id, slice) = showing[0];
    assert_eq!(log.borrow().placed, showing, "one panel at the slice");
    assert_eq!(
        log.borrow()
            .asked
            .iter()
            .rfind(|(asked, _, _)| *asked == id)
            .map(|(id, crop, _)| (*id, *crop)),
        Some((id, slice.in_window)),
        "a photo of window 3 for its slice"
    );
    assert!(log.borrow().painted.is_empty(), "nothing to paint yet");

    arrive(&mut harness, 3, last_ask(&log, 3), Ok(photo(7)));
    assert_eq!(log.borrow().painted, vec![(3, Digest(7))]);
}

#[test]
fn a_shown_slice_is_photographed_again_after_the_refresh_period() {
    let (mut harness, log) = painted_beside();
    let asks = asks_for(&log, 3).len();

    harness.advance(REFRESH);

    assert_eq!(asks_for(&log, 3).len(), asks + 1);
}

/// `ScreenCaptureKit` answers one capture at a time. When the refresh asked
/// for every slice's photo at once, a window leaving across the edge a
/// moment later waited behind all of them, up to 640 ms on Sam's Mac with
/// 13 refresh photos (miri#502). The refresh now photographs one window at a
/// time, so a photo the engine waits for queues behind at most one.
#[test]
fn the_refresh_photographs_one_window_at_a_time() {
    let (mut harness, log) = stacked_beside();
    for id in [3, 4] {
        arrive(&mut harness, id, last_ask(&log, id), Ok(photo(7)));
    }
    let before = log.borrow().asked.len();

    harness.advance(REFRESH);
    let asked: Vec<_> = log.borrow().asked[before..]
        .iter()
        .map(|(id, _, generation)| (*id, *generation))
        .collect();
    assert_eq!(asked.len(), 1, "one photo on its way at a time: {asked:?}");

    let (id, generation) = asked[0];
    arrive(&mut harness, id, generation, Ok(photo(7)));
    harness.advance(Duration::from_millis(20));
    assert_eq!(
        log.borrow().asked.len(),
        before + 1,
        "next queued photo waits for QUEUED_SPACING"
    );

    harness.advance(QUEUED_SPACING);
    let next: Vec<_> = log.borrow().asked[before + 1..]
        .iter()
        .map(|(id, _, _)| *id)
        .collect();
    assert_eq!(
        next.len(),
        1,
        "the next photo once QUEUED_SPACING elapses: {next:?}"
    );
    assert_ne!(next[0], id, "of the other window");
}

/// A capture that has to look its window up gives no answer once it is
/// called off, so a refresh photo that never answers holds the next one
/// back for a second at most.
#[test]
fn a_refresh_photo_that_never_answers_lets_the_next_one_start_after_a_second() {
    let (mut harness, log) = stacked_beside();
    for id in [3, 4] {
        arrive(&mut harness, id, last_ask(&log, id), Ok(photo(7)));
    }
    let before = log.borrow().asked.len();

    let step = Duration::from_millis(20);
    let mut waited = Duration::ZERO;
    while log.borrow().asked.len() == before && waited < REFRESH * 2 {
        harness.advance(step);
        waited += step;
    }
    assert_eq!(log.borrow().asked.len(), before + 1, "one on its way");
    harness.advance(Duration::from_millis(900));
    assert_eq!(log.borrow().asked.len(), before + 1, "still waiting for it");
    harness.advance(Duration::from_millis(200));
    assert_eq!(
        log.borrow().asked.len(),
        before + 2,
        "the next one starts after a second"
    );
}

/// Turning slices off in the frame a refresh photo answers starts no queued
/// one.
#[test]
fn turning_the_switch_off_starts_no_queued_refresh_photo() {
    let (mut harness, log) = stacked_beside();
    for id in [3, 4] {
        arrive(&mut harness, id, last_ask(&log, id), Ok(photo(7)));
    }
    let before = log.borrow().asked.len();
    let step = Duration::from_millis(20);
    let mut waited = Duration::ZERO;
    while log.borrow().asked.len() == before && waited < REFRESH * 2 {
        harness.advance(step);
        waited += step;
    }
    let (id, _, generation) = *log.borrow().asked.last().expect("a refresh photo");

    harness.world().insert_resource(switch(false));
    arrive(&mut harness, id, generation, Ok(photo(7)));
    harness.advance(step);

    assert_eq!(
        log.borrow().asked.len(),
        before + 1,
        "no queued photo starts once slices are off"
    );
}

#[test]
fn an_unchanged_photo_does_not_repaint_and_a_changed_one_does() {
    let (mut harness, log) = painted_beside();

    harness.advance(REFRESH);
    arrive(&mut harness, 3, last_ask(&log, 3), Ok(photo(7)));
    assert_eq!(log.borrow().painted, vec![(3, Digest(7))], "unchanged");

    harness.advance(REFRESH);
    arrive(&mut harness, 3, last_ask(&log, 3), Ok(photo(8)));
    assert_eq!(
        log.borrow().painted,
        vec![(3, Digest(7)), (3, Digest(8))],
        "changed"
    );
}

#[test]
fn a_blank_photo_leaves_the_panel_with_the_photo_it_shows() {
    let (mut harness, log) = painted_beside();

    harness.advance(REFRESH);
    arrive(&mut harness, 3, last_ask(&log, 3), Err(PhotoError::Blank));

    assert_eq!(placed_ids(&log), vec![3], "the panel stays");
    assert_eq!(log.borrow().painted, vec![(3, Digest(7))], "no repaint");
    let asks = asks_for(&log, 3).len();
    harness.advance(REFRESH);
    assert_eq!(asks_for(&log, 3).len(), asks + 1, "photographed again");
}

#[test]
fn a_photo_from_an_earlier_ask_is_dropped() {
    let (mut harness, log) = painted_beside();
    let earlier = last_ask(&log, 3);
    harness.advance(REFRESH);
    let latest = last_ask(&log, 3);
    assert_ne!(earlier, latest);

    arrive(&mut harness, 3, earlier, Ok(photo(9)));
    assert_eq!(log.borrow().painted, vec![(3, Digest(7))], "stale photo");

    arrive(&mut harness, 3, latest, Ok(photo(8)));
    assert_eq!(log.borrow().painted, vec![(3, Digest(7)), (3, Digest(8))]);
}

#[test]
fn no_photo_is_taken_while_no_one_can_see_the_panel() {
    let (mut harness, log) = painted_beside();
    let asks = asks_for(&log, 3).len();

    log.borrow_mut().unseen.insert(3);
    harness.advance(REFRESH * 2);
    assert_eq!(asks_for(&log, 3).len(), asks, "unseen");

    log.borrow_mut().unseen.clear();
    harness.advance(REFRESH);
    assert_eq!(asks_for(&log, 3).len(), asks + 1, "seen again");
}

#[test]
fn with_the_switch_off_no_panel_shows_and_no_photo_is_taken() {
    let (mut harness, log) = beside(switch(false), Screen::default());

    assert_eq!(showing(harness.world()).len(), 1, "window 3 still hides");
    assert_eq!(log.borrow().placed, [] as [(WinID, EdgeSlice); 0]);
    assert_eq!(log.borrow().asked, [] as [(WinID, IRect, u32); 0]);
}

#[test]
fn turning_the_switch_off_closes_the_panels() {
    let (mut harness, log) = painted_beside();
    let asks = log.borrow().asked.len();

    harness.world().insert_resource(switch(false));
    harness.advance(REFRESH * 2);

    assert_eq!(log.borrow().placed, [] as [(WinID, EdgeSlice); 0]);
    assert_eq!(log.borrow().asked.len(), asks, "no photo after the switch");
}

#[test]
fn turning_the_switch_back_on_shows_no_photo_from_before() {
    let (mut harness, log) = painted_beside();
    harness.world().insert_resource(switch(false));
    harness.advance(REFRESH);
    let asks = asks_for(&log, 3).len();

    harness.world().insert_resource(switch(true));
    harness.advance(SETTLE);

    assert_eq!(placed_ids(&log), vec![3]);
    assert_eq!(panel_photo(&log, 3), None, "the old photo is gone");
    assert_eq!(asks_for(&log, 3).len(), asks + 1, "a new photo of window 3");
}

#[test]
fn without_permission_no_panel_shows_until_it_is_granted() {
    let denied = Screen {
        denied: true,
        ..Screen::default()
    };
    let (mut harness, log) = beside(switch(true), denied);
    harness.advance(REFRESH * 2);
    assert_eq!(log.borrow().placed, [] as [(WinID, EdgeSlice); 0]);
    assert_eq!(log.borrow().asked, [] as [(WinID, IRect, u32); 0]);

    log.borrow_mut().denied = false;
    harness.advance(REFRESH);

    assert_eq!(placed_ids(&log), vec![3]);
    assert_eq!(asks_for(&log, 3).len(), 1, "a photo once granted");
}

#[test]
fn a_slice_that_stops_showing_closes_its_panel() {
    let (mut harness, log) = painted_beside();
    let asked = last_ask(&log, 3);

    harness.run(vec![command(Operation::Focus(Direction::Last))]);
    harness.advance(SETTLE);
    assert_eq!(showing(harness.world()), [] as [(WinID, EdgeSlice); 0]);
    assert_eq!(log.borrow().placed, [] as [(WinID, EdgeSlice); 0]);

    arrive(&mut harness, 3, asked, Ok(photo(8)));
    assert_eq!(log.borrow().painted, vec![(3, Digest(7))], "a late photo");
}

#[test]
fn a_window_gone_closes_only_its_panel() {
    let (mut harness, log) = between();
    assert_eq!(placed_ids(&log), vec![0, 1, 6, 5]);
    let asks = asks_for(&log, 1).len();

    arrive(
        &mut harness,
        1,
        last_ask(&log, 1),
        Err(PhotoError::WindowGone),
    );
    harness.advance(REFRESH * 2);

    assert_eq!(placed_ids(&log), vec![0, 6, 5]);
    assert_eq!(asks_for(&log, 1).len(), asks, "no photo of window 1 again");
}

#[test]
fn a_refused_photo_closes_every_panel_until_the_config_changes() {
    let (mut harness, log) = between();
    let (one, five) = (last_ask(&log, 1), last_ask(&log, 5));
    let asks = log.borrow().asked.len();

    arrive(&mut harness, 1, one, Err(PhotoError::Refused));
    assert_eq!(log.borrow().placed, [] as [(WinID, EdgeSlice); 0]);
    arrive(&mut harness, 5, five, Ok(photo(7)));
    harness.advance(REFRESH * 2);
    assert!(log.borrow().painted.is_empty(), "no photo after a refusal");
    assert_eq!(
        log.borrow().asked.len(),
        asks,
        "no photo asked after a refusal"
    );

    harness.world().insert_resource(switch(true));
    harness.app.update();
    assert_eq!(placed_ids(&log), vec![0, 1, 6, 5]);
    assert_eq!(
        log.borrow().asked.len(),
        asks + 4,
        "all four photographed again"
    );
}

#[test]
fn a_refused_renewal_stops_queued_and_future_photos_until_config_changes() {
    let (mut harness, log) = revealed(painted_beside_with(animated()), 3, Direction::Last);
    // Start a refresh that queues a renewal of window 3's kept photo.
    let before = log.borrow().asked.len();
    harness.advance(REFRESH);
    assert!(
        asks_for(&log, 3).len() > 1,
        "refresh asks to renew window 3's kept photo"
    );
    let renewal = last_ask(&log, 3);
    let asks = log.borrow().asked.len();
    assert!(asks > before);

    arrive(&mut harness, 3, renewal, Err(PhotoError::Refused));
    harness.advance(REFRESH * 2);
    assert_eq!(
        log.borrow().asked.len(),
        asks,
        "refused renewal stops further queued and refresh captures"
    );

    harness.world().insert_resource(switch(true));
    harness.advance(REFRESH);
    assert!(
        log.borrow().asked.len() > asks,
        "config reload lets captures resume"
    );
}

#[test]
fn a_refused_photo_does_not_reopen_when_preflight_flaps_false_then_true() {
    let (mut harness, log) = between();
    let one = last_ask(&log, 1);
    let asks = log.borrow().asked.len();

    // Simulate transient tccd EMFILE where preflight also answers false during refusal.
    log.borrow_mut().denied = true;
    arrive(&mut harness, 1, one, Err(PhotoError::Refused));
    assert_eq!(log.borrow().placed, [] as [(WinID, EdgeSlice); 0]);

    // Simulate tccd recovering on the next check without any config change.
    log.borrow_mut().denied = false;
    harness.advance(REFRESH * 3);
    assert_eq!(
        log.borrow().placed,
        [] as [(WinID, EdgeSlice); 0],
        "preflight flapping false -> true does not reopen slices"
    );
    assert_eq!(
        log.borrow().asked.len(),
        asks,
        "preflight flapping false -> true triggers no new captures"
    );

    harness.world().insert_resource(switch(true));
    harness.app.update();
    assert_eq!(placed_ids(&log), vec![0, 1, 6, 5]);
}

#[test]
fn a_refused_photo_for_a_superseded_ask_in_the_current_epoch_still_latches_refusal() {
    let (mut harness, log) = between();
    let one = last_ask(&log, 1);

    // Focus moves window 1 back into view so its slice leaves `showing`
    // before its in-flight ask returns `PhotoError::Refused`.
    harness.run(vec![command(Operation::Focus(Direction::First))]);
    harness.advance(SETTLE);
    // Scroll back so slices show again on the same active epoch (new asks issued).
    harness.run(vec![command(Operation::Focus(Direction::Last))]);
    harness.advance(SETTLE);
    let asks_before = log.borrow().asked.len();

    // Delayed refusal from the superseded generation in the current epoch must
    // still latch `SliceAccess::Refused` and stop all future captures.
    arrive(&mut harness, 1, one, Err(PhotoError::Refused));
    assert_eq!(log.borrow().placed, [] as [(WinID, EdgeSlice); 0]);
    harness.advance(REFRESH * 2);
    assert_eq!(
        log.borrow().asked.len(),
        asks_before,
        "delayed refusal from a superseded ask in the current epoch must latch Refused"
    );

    // After reloading config, a stale pre-reload `Refused` from `one` must NOT
    // re-latch refusal on the fresh session.
    harness.world().insert_resource(switch(true));
    harness.app.update();
    let placed_after_reload = placed_ids(&log);
    assert!(
        !placed_after_reload.is_empty(),
        "config reload reopens slices"
    );
    arrive(&mut harness, 1, one, Err(PhotoError::Refused));
    assert_eq!(
        placed_ids(&log),
        placed_after_reload,
        "pre-reload stale refusal must not kill the freshly reloaded session"
    );
}

#[test]
fn kept_photo_on_inactive_space_is_not_renewed_during_refresh() {
    let (mut harness, log) = revealed(painted_beside_with(animated()), 3, Direction::Last);
    let asks = asks_for(&log, 3).len();

    // Switch the display to another Space so window 3's strip is inactive.
    harness.mock_state.show_space(TEST_DISPLAY_ID, 99);
    harness.advance(REFRESH * 2);

    assert_eq!(
        asks_for(&log, 3).len(),
        asks,
        "window on an inactive Space is not re-photographed during refresh"
    );
}

#[test]
fn a_refused_photo_still_latches_when_false_preflight_runs_on_same_or_earlier_tick() {
    // Subcase 1: false preflight runs on the exact same update tick right before receive_photos.
    let (mut harness, log) = between();
    let one = last_ask(&log, 1);

    // Sync to a REFRESH boundary, then step just shy of the next REFRESH deadline.
    let initial_checks = log.borrow().checks;
    while log.borrow().checks == initial_checks {
        harness.advance(Duration::from_millis(100));
    }
    let checks_after_sync = log.borrow().checks;
    harness.advance(REFRESH.saturating_sub(Duration::from_millis(100)));
    assert_eq!(
        log.borrow().checks,
        checks_after_sync,
        "must still be strictly before the next REFRESH preflight check"
    );

    let asks = log.borrow().asked.len();
    log.borrow_mut().denied = true;
    harness.world().write_message(Event::SlicePhoto {
        window_id: 1,
        generation: one,
        result: Err(PhotoError::Refused),
    });
    harness
        .world()
        .insert_resource(TimeUpdateStrategy::ManualDuration(Duration::from_millis(
            200,
        )));
    harness.app.update();
    assert_eq!(
        log.borrow().checks,
        checks_after_sync + 1,
        "false preflight must run on the exact same update as the refusal reply"
    );
    assert_eq!(log.borrow().placed, [] as [(WinID, EdgeSlice); 0]);

    harness
        .world()
        .insert_resource(TimeUpdateStrategy::ManualDuration(Duration::from_millis(
            16,
        )));
    log.borrow_mut().denied = false;
    harness.advance(REFRESH * 2);
    assert_eq!(
        log.borrow().placed,
        [] as [(WinID, EdgeSlice); 0],
        "same-tick false preflight must not bypass refusal latch"
    );
    assert_eq!(
        log.borrow().asked.len(),
        asks,
        "no captures may resume after same-tick refusal + false preflight"
    );

    // Subcase 2: false preflight flips access to Off one tick before the refusal arrives.
    let (mut harness, log) = between();
    let one = last_ask(&log, 1);
    let asks = log.borrow().asked.len();

    log.borrow_mut().denied = true;
    harness.advance(REFRESH);
    assert_eq!(log.borrow().placed, [] as [(WinID, EdgeSlice); 0]);

    arrive(&mut harness, 1, one, Err(PhotoError::Refused));
    log.borrow_mut().denied = false;
    harness.advance(REFRESH * 2);
    assert_eq!(
        log.borrow().placed,
        [] as [(WinID, EdgeSlice); 0],
        "prior-tick false preflight must not bypass refusal latch"
    );
    assert_eq!(
        log.borrow().asked.len(),
        asks,
        "no captures may resume after prior-tick false preflight + refusal"
    );

    // Config reload opens a fresh epoch and ignores stale refusals from before the reload.
    harness.world().insert_resource(switch(true));
    harness.app.update();
    let placed_after_reload = placed_ids(&log);
    assert_ne!(placed_after_reload, [] as [WinID; 0]);
    arrive(&mut harness, 1, one, Err(PhotoError::Refused));
    assert_eq!(
        placed_ids(&log),
        placed_after_reload,
        "stale refusal from before config reload must not poison fresh epoch"
    );
}

#[test]
fn config_reload_while_on_retires_prior_refusals_and_reepochs_queued_captures() {
    // Part 1: A delayed refusal from before an On->On config reload retires without latching.
    let (mut harness, log) = between();
    for id in [0, 1, 6, 5] {
        arrive(&mut harness, id, last_ask(&log, id), Ok(photo(1)));
    }
    harness.advance(REFRESH);
    let pre_reload = *log.borrow().asked.last().expect("refresh started an ask");

    // Reload config while still On (shared_edge_slices stays true, preflight stays true).
    harness.world().insert_resource(switch(true));
    harness.app.update();

    // Delayed refusal from the pre-reload in-flight ask must NOT latch Refused.
    let placed_before = placed_ids(&log);
    assert_ne!(placed_before, [] as [WinID; 0]);
    arrive(
        &mut harness,
        pre_reload.0,
        pre_reload.2,
        Err(PhotoError::Refused),
    );
    assert_eq!(
        placed_ids(&log),
        placed_before,
        "pre-reload refusal must not poison an On->On reloaded session"
    );

    // Part 2: A queued capture started after that reload gets a fresh generation
    // in the new epoch so a refusal for it DOES latch Refused.
    harness.advance(QUEUED_SPACING * 2);
    let post_reload = *log
        .borrow()
        .asked
        .last()
        .expect("next queued capture started after reload");
    assert_ne!(
        post_reload.2, pre_reload.2,
        "post-reload queued capture started with a fresh generation"
    );
    arrive(
        &mut harness,
        post_reload.0,
        post_reload.2,
        Err(PhotoError::Refused),
    );
    assert_eq!(
        log.borrow().placed,
        [] as [(WinID, EdgeSlice); 0],
        "queued capture started after reload belongs to the new epoch and latches refusal"
    );
}

#[test]
fn same_frame_config_reload_and_swipe_renewal_keeps_swipe_capture_in_new_epoch() {
    let (mut harness, log) = revealed(painted_beside_with(animated_swipes()), 3, Direction::Last);
    let asks = asks_for(&log, 3).len();

    // Same frame: Config reloads (with preflight flipping false in PostUpdate)
    // AND a swipe starts a renewal in Update before PostUpdate::update_access runs.
    harness.world().insert_resource(animated_swipes());
    harness.world().write_message(Event::Swipe {
        delta: 0.05,
        fingers: 3,
        distance_cm: 0.0,
    });
    log.borrow_mut().denied = true;
    harness.app.update();

    assert_eq!(
        asks_for(&log, 3).len(),
        asks + 1,
        "swipe renewal started after reload in the same frame"
    );
    let swiped = last_ask(&log, 3);
    let total_asks = log.borrow().asked.len();

    arrive(&mut harness, 3, swiped, Err(PhotoError::Refused));
    log.borrow_mut().denied = false;
    harness.advance(REFRESH * 2);
    assert_eq!(
        log.borrow().placed,
        [] as [(WinID, EdgeSlice); 0],
        "same-frame post-reload swipe refusal must latch Refused even after false preflight"
    );
    assert_eq!(
        log.borrow().asked.len(),
        total_asks,
        "no captures may resume after the post-reload swipe refusal latched"
    );
}

#[test]
fn stale_refusal_for_first_slice_photo_reschedules_in_current_epoch() {
    let (mut harness, log) = between();
    let one = last_ask(&log, 1);

    // Reload config while window 1's first photo (last: None) is still unanswered.
    harness.world().insert_resource(switch(true));
    harness.app.update();

    // Stale refusal from before the reload retires the old ask without closing
    // window 1's panel and schedules a replacement capture in the current epoch.
    arrive(&mut harness, 1, one, Err(PhotoError::Refused));
    assert!(
        placed_ids(&log).contains(&1),
        "stale refusal for a first photo must not close the slice panel"
    );
    harness.advance(QUEUED_SPACING * 2);
    let replacement = last_ask(&log, 1);
    assert_ne!(
        replacement, one,
        "replacement capture for window 1 must start in the current epoch"
    );

    let painted_before = log.borrow().painted.len();
    arrive(&mut harness, 1, replacement, Ok(photo(42)));
    assert!(
        log.borrow().painted[painted_before..]
            .iter()
            .any(|(id, digest)| *id == 1 && *digest == Digest(42)),
        "replacement capture paints window 1's panel"
    );
}

fn stacked_beside_with_slices_painted() -> (TestHarness, ScreenLog) {
    let (mut harness, log) = stacked_beside();
    for id in [3, 4] {
        arrive(&mut harness, id, last_ask(&log, id), Ok(photo(7)));
    }
    (harness, log)
}

fn advance_to_next_ask(harness: &mut TestHarness, log: &ScreenLog) -> (WinID, IRect, u32) {
    let before = log.borrow().asked.len();
    for _ in 0..80 {
        harness.advance(Duration::from_millis(100));
        if log.borrow().asked.len() > before {
            return log.borrow().asked[before];
        }
    }
    panic!("expected a queued refresh ask within 8 seconds");
}

#[test]
fn a_queued_renewal_is_dropped_when_space_changes_before_it_starts() {
    // Control run: draining the same refresh queue without switching Spaces starts window 2's renewal.
    let (mut control, control_log) = stacked_beside_with_slices_painted();
    let control_asks_2 = asks_for(&control_log, 2).len();
    let first = advance_to_next_ask(&mut control, &control_log);
    assert_ne!(first.0, 2, "showing slice queues ahead of renewal");
    arrive(&mut control, first.0, first.2, Ok(photo(8)));
    for _ in 0..4 {
        control.advance(QUEUED_SPACING);
        let last = control_log.borrow().asked.last().copied();
        if let Some((id, _, generation)) = last {
            arrive(&mut control, id, generation, Ok(photo(9)));
        }
    }
    assert!(
        asks_for(&control_log, 2).len() > control_asks_2,
        "control fixture must queue and start window 2's renewal when Space stays active"
    );

    // Switched run: switching Space before window 2's queued renewal dequeues drops it.
    let (mut harness, log) = stacked_beside_with_slices_painted();
    let asks_2 = asks_for(&log, 2).len();
    let first_started = advance_to_next_ask(&mut harness, &log);
    assert_ne!(first_started.0, 2);

    harness.mock_state.show_space(TEST_DISPLAY_ID, 99);
    arrive(&mut harness, first_started.0, first_started.2, Ok(photo(8)));
    for _ in 0..4 {
        harness.advance(QUEUED_SPACING);
        let last = log.borrow().asked.last().copied();
        if let Some((id, _, generation)) = last {
            arrive(&mut harness, id, generation, Ok(photo(9)));
        }
    }
    assert_eq!(
        asks_for(&log, 2).len(),
        asks_2,
        "queued renewal must be dropped once its Space is no longer active"
    );
}

fn tabbed_stack_beside_slices() -> (TestHarness, ScreenLog, WinID) {
    // 6 windows: stack 5 onto 4 (east-edge slices), then stack 3 onto 2 as a
    // tabbed column right beside the east shared edge, and scroll back so [4, 5]
    // rest off the east shared edge while [2, 3] is focused in view beside it.
    let (mut harness, log) = laid_out(switch(true), Screen::default(), &[RIGHT], 6, None);
    harness.run(vec![
        command(Operation::Focus(Direction::Last)),
        command(Operation::Stack(Side::West)),
        command(Operation::Focus(Direction::West)),
        command(Operation::Stack(Side::West)),
        command(Operation::ToggleTabbedDisplay),
        command(Operation::Focus(Direction::First)),
        command(Operation::Focus(Direction::East)),
        command(Operation::Focus(Direction::East)),
    ]);
    harness.advance(SETTLE);
    assert_eq!(placed_ids(&log), vec![4, 5]);
    for id in [4, 5] {
        arrive(&mut harness, id, last_ask(&log, id), Ok(photo(7)));
    }
    let front_tab = harness
        .world()
        .query_filtered::<&crate::manager::Window, bevy::ecs::query::With<crate::ecs::FocusedMarker>>()
        .single(harness.world())
        .expect("focused front tab")
        .id();
    (harness, log, front_tab)
}

#[test]
fn a_queued_renewal_is_dropped_when_tab_changes_before_it_starts() {
    // Control run: draining the same queue without switching tabs starts `front_tab`'s renewal.
    let (mut control, control_log, control_front) = tabbed_stack_beside_slices();
    let control_asks = asks_for(&control_log, control_front).len();
    let first = advance_to_next_ask(&mut control, &control_log);
    assert_ne!(first.0, control_front);
    arrive(&mut control, first.0, first.2, Ok(photo(8)));
    for _ in 0..4 {
        control.advance(QUEUED_SPACING);
        let last = control_log.borrow().asked.last().copied();
        if let Some((id, _, generation)) = last {
            arrive(&mut control, id, generation, Ok(photo(9)));
        }
    }
    assert!(
        asks_for(&control_log, control_front).len() > control_asks,
        "control fixture must queue and start the front tab's renewal when it stays active"
    );

    // Switched run: switching to the other tab before `front_tab`'s renewal dequeues drops it.
    let (mut harness, log, front_tab) = tabbed_stack_beside_slices();
    let asks_before = asks_for(&log, front_tab).len();
    let first_started = advance_to_next_ask(&mut harness, &log);
    assert_ne!(first_started.0, front_tab);

    harness.run(vec![command(Operation::Focus(Direction::North))]);
    let now_focused = harness
        .world()
        .query_filtered::<&crate::manager::Window, bevy::ecs::query::With<crate::ecs::FocusedMarker>>()
        .single(harness.world())
        .expect("focused tab")
        .id();
    if now_focused == front_tab {
        harness.run(vec![command(Operation::Focus(Direction::South))]);
    }
    let after_switch = harness
        .world()
        .query_filtered::<&crate::manager::Window, bevy::ecs::query::With<crate::ecs::FocusedMarker>>()
        .single(harness.world())
        .expect("focused tab after switch")
        .id();
    assert_ne!(
        after_switch, front_tab,
        "fixture must switch away from the front tab before draining the queue"
    );
    arrive(&mut harness, first_started.0, first_started.2, Ok(photo(8)));
    for _ in 0..4 {
        harness.advance(QUEUED_SPACING);
        let last = log.borrow().asked.last().copied();
        if let Some((id, _, generation)) = last {
            arrive(&mut harness, id, generation, Ok(photo(9)));
        }
    }
    assert_eq!(
        asks_for(&log, front_tab).len(),
        asks_before,
        "queued renewal for a hidden background tab must be dropped before starting"
    );
}

#[test]
fn turning_the_switch_off_calls_off_a_photo_on_its_way() {
    let (mut harness, log) = beside(switch(true), Screen::default());
    let asked = last_ask(&log, 3);
    assert!(!called_off(&log, asked), "wanted while the switch is on");

    harness.world().insert_resource(switch(false));
    harness.app.update();

    assert!(called_off(&log, asked));
}

#[test]
fn a_slice_that_stops_showing_calls_off_its_photo_on_its_way() {
    let (mut harness, log) = beside(switch(true), Screen::default());
    let asked = last_ask(&log, 3);

    harness.run(vec![command(Operation::Focus(Direction::Last))]);
    harness.advance(SETTLE);

    assert_eq!(showing(harness.world()), [] as [(WinID, EdgeSlice); 0]);
    assert!(called_off(&log, asked));
}

#[test]
fn a_newer_ask_calls_off_the_one_before() {
    let (mut harness, log) = stacked_beside();
    let earlier = last_ask(&log, 3);

    close_four(&mut harness);
    let latest = last_ask(&log, 3);

    assert_ne!(earlier, latest);
    assert!(called_off(&log, earlier));
    assert!(!called_off(&log, latest), "the newer ask stays wanted");
}

#[test]
fn a_slice_that_moves_while_no_one_can_see_its_panel_waits_to_be_seen() {
    let (mut harness, log) = stacked_beside();
    arrive(&mut harness, 3, last_ask(&log, 3), Ok(photo(7)));
    let asks = asks_for(&log, 3).len();

    log.borrow_mut().unseen.insert(3);
    close_four(&mut harness);
    harness.advance(REFRESH * 2);
    assert_eq!(asks_for(&log, 3).len(), asks, "unseen");

    log.borrow_mut().unseen.clear();
    harness.advance(REFRESH);
    let moved = showing(harness.world())[0].1;
    assert!(
        asks_for(&log, 3).len() > asks,
        "seen again, window 3 is photographed"
    );
    assert_eq!(
        log.borrow()
            .asked
            .iter()
            .rev()
            .find(|(id, _, _)| *id == 3)
            .map(|(id, crop, _)| (*id, *crop)),
        Some((3, moved.in_window)),
        "seen again, a photo of the moved slice"
    );
}

#[test]
fn a_slice_looks_its_window_up_once_until_it_moves() {
    let (mut harness, log) = stacked_beside();
    let (asks, lookups) = (asks_for(&log, 3).len(), lookups_for(&log, 3));
    arrive(&mut harness, 3, last_ask(&log, 3), Ok(photo(7)));
    for digest in 8..11 {
        harness.advance(REFRESH);
        arrive(&mut harness, 3, last_ask(&log, 3), Ok(photo(digest)));
    }
    assert_eq!(asks_for(&log, 3).len(), asks + 3, "three refreshes");
    assert_eq!(lookups_for(&log, 3), lookups, "no lookup for a refresh");

    close_four(&mut harness);
    assert_eq!(
        lookups_for(&log, 3),
        lookups + 1,
        "a lookup for the moved slice"
    );
}

#[test]
fn focus_on_a_tucked_window_slides_its_photo_in_without_a_new_photo() {
    let (mut harness, log) = painted(beside(animated(), Screen::default()), 3);
    let asks = log.borrow().asked.len();

    harness
        .world()
        .write_message(command(Operation::Focus(Direction::Last)));
    let mut places = Vec::new();
    let mut asks_while_sliding = asks;
    for _ in 0..60 {
        harness.advance(Duration::from_millis(20));
        if let Some((_, slice)) = log.borrow().placed.iter().find(|(id, _)| *id == 3) {
            places.push(slice.on_screen);
            asks_while_sliding = log.borrow().asked.len();
        }
    }

    let rest = harness.mock_state.ax_frame(3);
    assert!(
        rest.min.x >= 0 && rest.max.x <= TEST_DISPLAY_WIDTH,
        "{rest:?} in view"
    );
    assert!(placed_ids(&log).is_empty(), "the panel closed");
    places.dedup();
    assert!(places.len() >= 5, "the photo slides through {places:?}");
    assert_eq!(
        places.last(),
        Some(&rest),
        "the photo stops where window 3 rests"
    );
    assert_eq!(asks_while_sliding, asks, "the photo it had slides");
    assert_eq!(log.borrow().painted, vec![(3, Digest(7))]);
}

/// The panel of a photo sliding in takes its place for a frame before the
/// windows ahead of it take their moves of that frame, so no desktop shows
/// between them while the window server has the windows' moves and not yet
/// the panel's.
#[test]
fn a_sliding_photo_takes_its_place_before_the_windows_ahead_move() {
    let (mut harness, log) = painted(beside(animated(), Screen::default()), 3);
    let state = harness.mock_state.clone();
    log.borrow_mut().count_writes = Some(Box::new(move || state.position_writes()));

    harness
        .world()
        .write_message(command(Operation::Focus(Direction::Last)));
    let mut together = 0;
    for frame in 0..60 {
        let writes = harness.mock_state.position_writes();
        let earlier = log.borrow().writes_at_place.len();
        harness.advance(Duration::from_millis(20));
        let this_frame = log.borrow().writes_at_place[earlier..].to_vec();
        if harness.mock_state.position_writes() > writes && !this_frame.is_empty() {
            assert!(
                this_frame.iter().all(|&at| at == writes),
                "frame {frame}: the panel took its place after windows moved: {this_frame:?} from {writes}"
            );
            together += 1;
        }
    }
    assert!(together >= 3, "the photo slid beside moving windows");
}

/// Slides window 3 in from its tuck while the window server keeps showing
/// it tucked, and returns once its app has taken the move to where it rests.
fn slide_in_shown_late() -> (TestHarness, ScreenLog) {
    let (mut harness, log) = painted(beside(animated(), Screen::default()), 3);
    harness.mock_state.show_late(3);
    harness
        .world()
        .write_message(command(Operation::Focus(Direction::Last)));
    for _ in 0..60 {
        harness.advance(Duration::from_millis(20));
        if in_view(harness.mock_state.ax_frame(3)) {
            return (harness, log);
        }
    }
    panic!("window 3 never moved into view");
}

/// macOS shows a window a moment after its app has taken a move. The photo
/// of a window sliding in stays up until the window server shows the window
/// where it rests, so no desktop shows in its place.
#[test]
fn a_photo_sliding_in_stays_up_until_its_window_shows_where_it_rests() {
    let (mut harness, log) = slide_in_shown_late();

    for frame in 0..5 {
        assert!(
            panel_photo(&log, 3).is_some(),
            "the photo shows while window 3 shows tucked, frame {frame}"
        );
        harness.advance(Duration::from_millis(20));
    }
    harness.mock_state.show_now(3);
    harness.advance(Duration::from_millis(20));
    harness.advance(Duration::from_millis(20));

    assert_eq!(
        panel_photo(&log, 3),
        None,
        "the photo closes once window 3 shows where it rests"
    );
}

/// A window the window server does not show where it rests keeps its photo
/// up only for a while.
#[test]
fn a_photo_sliding_in_closes_after_a_while_when_its_window_does_not_show() {
    let (mut harness, log) = slide_in_shown_late();

    harness.advance(SETTLE);

    assert_eq!(panel_photo(&log, 3), None, "the photo closed");
    assert!(
        in_view(harness.mock_state.ax_frame(3)),
        "window 3 rests in view"
    );
}

const DISPLAY: IRect = IRect {
    min: IVec2::ZERO,
    max: IVec2::new(TEST_DISPLAY_WIDTH, TEST_DISPLAY_HEIGHT),
};

/// Whether most of `frame` is on the test display, where macOS shows it.
fn in_view(frame: IRect) -> bool {
    frame.intersect(DISPLAY).width() * 2 > frame.width()
}

/// What the user sees of a window after one frame: where it is, and its
/// panel if the panel shows a photo.
#[derive(Debug)]
struct Seen {
    window: IRect,
    photo: Option<IRect>,
}

/// Focuses with `reveal` until window `id` rests in view, then focuses
/// with `leave`, which moves it past the shared edge, for `frames` frames.
/// The photo of window `id` arrives after `photo_after` frames, if at all,
/// and `then` focuses again after its frames.
fn leave(
    (mut harness, log): (TestHarness, ScreenLog),
    id: WinID,
    (reveal, leave): (Direction, Direction),
    photo_after: Option<usize>,
    mut then: Option<(usize, Direction)>,
) -> (Vec<Seen>, IRect, TestHarness) {
    harness
        .world()
        .write_message(command(Operation::Focus(reveal)));
    harness.advance(SETTLE);
    let start = harness.mock_state.ax_frame(id);
    assert!(in_view(start), "window {id} rests in view at {start:?}");
    assert!(placed_ids(&log).is_empty(), "no panel while it is in view");
    let (asks, paints) = (asks_for(&log, id).len(), log.borrow().painted.len());

    harness
        .world()
        .write_message(command(Operation::Focus(leave)));
    let mut seen = Vec::new();
    for step in 0..100 {
        if photo_after == Some(step) {
            assert_eq!(asks_for(&log, id).len(), asks + 1, "one photo of {id}");
            let asked = last_ask(&log, id);
            arrive(&mut harness, id, asked, Ok(photo(8)));
        }
        if let Some((_, direction)) = then.take_if(|(after, _)| *after == step) {
            harness
                .world()
                .write_message(command(Operation::Focus(direction)));
        }
        harness.advance(Duration::from_millis(20));
        let photo = (log.borrow().painted.len() > paints)
            .then(|| {
                log.borrow()
                    .placed
                    .iter()
                    .find(|(placed, _)| *placed == id)
                    .map(|(_, slice)| slice.on_screen)
            })
            .flatten();
        seen.push(Seen {
            window: harness.mock_state.ax_frame(id),
            photo,
        });
    }
    (seen, start, harness)
}

fn assert_shown_every_frame(id: WinID, seen: &[Seen]) {
    for (step, frame) in seen.iter().enumerate() {
        assert!(
            in_view(frame.window) || frame.photo.is_some(),
            "window {id} or its photo shows after step {step}: window at {:?}",
            frame.window
        );
    }
}

/// Window `id`, with no photo yet, slides out past the shared edge with its
/// first photo arriving after 5 frames, as fast as photos arrive on Sam's
/// Mac.
fn assert_slides_out(laid_out: (TestHarness, ScreenLog), id: WinID, focus: (Direction, Direction)) {
    let (seen, start, mut harness) = leave(laid_out, id, focus, Some(5), None);

    let rest = showing(harness.world());
    let [(shown, slice)] = rest.as_slice() else {
        panic!("one slice shows at rest: {rest:?}")
    };
    assert_eq!(*shown, id, "the slice of window {id} shows");
    let end = seen.last().expect("steps");
    assert!(!in_view(end.window), "window {id} tucks: {:?}", end.window);
    assert_eq!(
        end.photo,
        Some(slice.on_screen),
        "the photo rests as the slice"
    );
    assert_shown_every_frame(id, &seen);
    let waiting = seen
        .iter()
        .take_while(|frame| frame.photo.is_none())
        .count();
    assert!(
        waiting >= 5,
        "window {id} shows itself until its photo arrives: {waiting} steps"
    );
    let on_display = |frame: IRect| frame.intersect(DISPLAY).width();
    assert!(
        on_display(seen[0].window) < on_display(start),
        "window {id} moves with the row before its photo arrives: {:?} from {start:?}",
        seen[0].window
    );
    // The window still moves when its photo arrives, so the photo first
    // shows where it was or one step of its slide on, where the engine
    // last asked for it.
    let was = seen[waiting - 1].window.intersect(DISPLAY);
    let step = seen[waiting - 2].window.intersect(DISPLAY).width() - was.width();
    let first = seen[waiting].photo.expect("the photo shows");
    assert!(
        (first.min.x == was.min.x || first.max.x == was.max.x)
            && (first.min.y, first.max.y) == (was.min.y, was.max.y)
            && (0..=2 * step + 1).contains(&(was.width() - first.width())),
        "the photo first shows where window {id} was, {was:?}, or a step of {step} on: {first:?}"
    );
    let mut places = seen[waiting..]
        .iter()
        .filter_map(|frame| frame.photo)
        .collect::<Vec<_>>();
    for pair in places.windows(2) {
        assert!(
            pair[1].width() <= pair[0].width(),
            "the photo only moves out: {places:?}"
        );
    }
    places.dedup();
    // The window covers most of its way in the 5 frames before its photo
    // arrives, so the photo slides the rest in a few steps.
    assert!(places.len() >= 3, "the photo slides through {places:?}");
}

#[test]
fn focus_away_from_a_window_at_the_shared_edge_slides_it_out_under_its_photo() {
    assert_slides_out(
        beside(animated(), Screen::default()),
        3,
        (Direction::Last, Direction::First),
    );
    assert_slides_out(west(animated()), 0, (Direction::First, Direction::Last));
}

#[test]
fn focus_back_during_a_slide_out_slides_the_photo_back_in() {
    let laid_out = beside(animated(), Screen::default());
    let focus = (Direction::Last, Direction::First);
    let (seen, _, harness) = leave(laid_out, 3, focus, Some(5), Some((8, Direction::Last)));

    assert_shown_every_frame(3, &seen);
    let rest = harness.mock_state.ax_frame(3);
    assert!(in_view(rest), "window 3 rests in view at {rest:?}");
    let end = seen.last().expect("steps");
    assert_eq!(end.photo, None, "the photo closed");
    let turned = seen
        .windows(2)
        .filter_map(|pair| Some((pair[0].photo?, pair[1].photo?)))
        .any(|(was, now)| now.width() > was.width());
    assert!(turned, "the photo turns back");
}

/// Sam's run (#503): the two windows of a stack leave across the shared edge,
/// and the photo of one arrives a few frames before the other's. The stack
/// leaves as one column, so what shows of each window starts at the same x.
#[test]
fn a_stack_leaving_across_the_shared_edge_slides_out_as_one_column() {
    assert_stack_leaves_together(5, 12, None);
    assert_stack_leaves_together(12, 5, None);
    // A photo that arrives while the column still slides toward the edge.
    for first in 1..4 {
        assert_stack_leaves_together(first, 12, None);
        assert_stack_leaves_together(12, first, None);
    }
}

/// The window whose photo arrives last belongs to an app that takes its tuck
/// a few frames late, so it still waits once both photos have arrived.
#[test]
fn a_stack_leaving_across_the_shared_edge_waits_for_a_slow_tuck() {
    assert_stack_leaves_together(5, 12, Some(4));
    assert_stack_leaves_together(12, 5, Some(3));
    // The later photo arrives after the other columns have settled, so no
    // moving neighbour holds the photo that slides.
    assert_stack_leaves_together(5, 40, Some(4));
    assert_stack_leaves_together(40, 5, Some(3));
}

/// As above, but with both windows of the stack in apps of their own, so the
/// window that is ready steps before the one whose app is slow.
#[test]
fn a_stack_leaving_across_the_shared_edge_waits_for_a_slow_tuck_stepped_last() {
    assert_stack_leaves_together_in(5, 40, Some(4), true);
    assert_stack_leaves_together_in(40, 5, Some(3), true);
}

/// Windows 3 and 4, stacked at the shared edge, leave it with their photos
/// arriving after `three` and `four` frames. Window `slow`, if any, belongs
/// to another app, which takes its tuck 4 frames late.
fn assert_stack_leaves_together(three: usize, four: usize, slow: Option<WinID>) {
    assert_stack_leaves_together_in(three, four, slow, false);
}

/// `assert_stack_leaves_together`, with windows 3 and 4 each in an app of its
/// own if `own_apps`. The slow app takes its tuck between two frames, and then
/// in the middle of one.
fn assert_stack_leaves_together_in(three: usize, four: usize, slow: Option<WinID>, own_apps: bool) {
    assert_stack_leaves_together_when(three, four, slow, own_apps, false);
    if slow.is_some() {
        assert_stack_leaves_together_when(three, four, slow, own_apps, true);
    }
}

/// Lets the app `pid` take its held writes once.
#[derive(Resource)]
struct TakesHeldWrites {
    state: MockState,
    pid: Option<crate::platform::Pid>,
}

impl TakesHeldWrites {
    fn take(&mut self) {
        if let Some(pid) = self.pid.take() {
            self.state.release_writes(pid);
            assert!(self.state.flush_writes(Duration::from_secs(5)));
        }
    }
}

/// Lets the app `pid` take its held writes, now or in the middle of the next frame.
fn take_writes(harness: &mut TestHarness, pid: crate::platform::Pid, mid_frame: bool) {
    let mut takes = TakesHeldWrites {
        state: harness.mock_state.clone(),
        pid: Some(pid),
    };
    if mid_frame {
        harness.app.insert_resource(takes);
        harness.app.add_systems(
            PostUpdate,
            take_writes_mid_frame
                .after(crate::ecs::shared_edge::step_slides)
                .before(crate::ecs::pacing::pace_rows),
        );
    } else {
        takes.take();
    }
}

/// Runs after the slides' eases step and before the photos do.
fn take_writes_mid_frame(mut takes: ResMut<TakesHeldWrites>) {
    takes.take();
}

fn assert_stack_leaves_together_when(
    three: usize,
    four: usize,
    slow: Option<WinID>,
    own_apps: bool,
    mid_frame: bool,
) {
    const SLOW_APP: crate::platform::Pid = 2;
    const OTHER_APP: crate::platform::Pid = 3;
    let log = Rc::new(RefCell::new(Screen::default()));
    let mut harness = TestHarness::new()
        .with_config(animated())
        .with_display(EXT_DISPLAY_ID, RIGHT, vec![EXT_WORKSPACE_ID])
        .with_app(SLOW_APP, "slow", "SlowApp", |_| {})
        .with_app(OTHER_APP, "other", "OtherApp", |_| {});
    harness.mock_state.queue_writes(SLOW_APP);
    harness.mock_state.queue_writes(OTHER_APP);
    for id in 0..5 {
        let pid = if slow == Some(id) {
            SLOW_APP
        } else if own_apps && (id == 3 || id == 4) {
            OTHER_APP
        } else {
            TEST_PROCESS_ID
        };
        let frame = IRect::new(0, 0, TEST_WINDOW_WIDTH, TEST_WINDOW_HEIGHT);
        let window = harness
            .mock_state
            .spawn_window(pid, TEST_WORKSPACE_ID, id, frame);
        harness.existed_at_launch([id]);
        harness
            .world()
            .trigger(crate::ecs::SpawnWindowTrigger(vec![window]));
    }
    harness
        .world()
        .insert_non_send(SliceScreenHandle(Box::new(RecordingScreen(log.clone()))));
    harness.run(vec![
        Event::MenuOpened { window_id: 0 },
        command(Operation::Focus(Direction::Last)),
        command(Operation::Stack(Side::West)),
    ]);
    for _ in 0..100 {
        harness.advance(Duration::from_millis(20));
        harness.mock_state.flush_writes(Duration::from_secs(1));
    }
    for id in [3, 4] {
        let rest = harness.mock_state.ax_frame(id);
        assert!(in_view(rest), "window {id} rests in view at {rest:?}");
    }
    let asks = (asks_for(&log, 3).len(), asks_for(&log, 4).len());

    harness
        .world()
        .write_message(command(Operation::Focus(Direction::First)));
    let left = |harness: &TestHarness, id: WinID| {
        panel_photo(&log, id).map_or(harness.mock_state.ax_frame(id).min.x, |photo| photo.min.x)
    };
    let mut apart = Vec::new();
    for frame in 0..100 {
        for (id, after, asked) in [(3, three, asks.0), (4, four, asks.1)] {
            if frame == after {
                assert_eq!(asks_for(&log, id).len(), asked + 1, "one photo of {id}");
                let generation = last_ask(&log, id);
                arrive(&mut harness, id, generation, Ok(photo(8)));
            }
        }
        let held = slow.map(|slow| if slow == 3 { three } else { four });
        if held == Some(frame) {
            harness.mock_state.hold_writes(SLOW_APP);
        }
        if held.map(|held| held + 4) == Some(frame) {
            take_writes(&mut harness, SLOW_APP, mid_frame);
        }
        harness.advance(Duration::from_millis(20));
        if held.is_none_or(|held| !(held..held + 4).contains(&frame)) {
            assert!(harness.mock_state.flush_writes(Duration::from_secs(5)));
        }
        apart.push((left(&harness, 3) - left(&harness, 4)).abs());
    }

    assert!(
        apart.iter().all(|apart| *apart <= 20),
        "the two windows of the stack show at most 20 pt apart sideways, photos after {three} and {four} frames, slow tuck {slow:?}, taken mid-frame {mid_frame}: {apart:?}"
    );
    let rest = showing(harness.world());
    assert_eq!(
        rest.iter().map(|(id, _)| *id).collect::<Vec<_>>(),
        vec![3, 4],
        "the stack rests as two slices"
    );
    for (id, slice) in rest {
        assert!(
            !in_view(harness.mock_state.ax_frame(id)),
            "window {id} tucks"
        );
        assert_eq!(panel_photo(&log, id), Some(slice.on_screen), "window {id}");
    }
}

/// The first photo after the engine starts took a second on Sam's Mac, so a
/// window waits that long for its photo before it tucks without one.
#[test]
fn a_window_whose_photo_never_arrives_tucks_after_a_wait_of_a_second_and_a_half() {
    let laid_out = beside(animated(), Screen::default());
    let focus = (Direction::Last, Direction::First);
    let (seen, _, _) = leave(laid_out, 3, focus, None, None);

    let waited = seen
        .iter()
        .take_while(|frame| in_view(frame.window))
        .count();
    assert!(
        (70..=80).contains(&waited),
        "window 3 shows itself for {waited} frames, then tucks"
    );
    assert!(seen[waited..].iter().all(|frame| !in_view(frame.window)));
}

/// Window `id`, with the switch off, slides out past the shared edge with
/// the row until most of it would leave its display, then tucks.
fn assert_slides_to_the_edge(laid_out: (TestHarness, ScreenLog), id: WinID) {
    let focus = (Direction::Last, Direction::First);
    let (seen, start, _) = leave(laid_out, id, focus, None, None);

    let on_display = |frame: IRect| frame.intersect(DISPLAY).width();
    let sliding = seen
        .iter()
        .take_while(|frame| in_view(frame.window))
        .map(|frame| on_display(frame.window))
        .collect::<Vec<_>>();
    assert!(
        !sliding.is_empty(),
        "window {id} slides with the row before it tucks: {sliding:?} from {}",
        on_display(start)
    );
    let mut places = vec![on_display(start)];
    places.extend(&sliding);
    for pair in places.windows(2) {
        assert!(pair[1] < pair[0], "window {id} only moves out: {places:?}");
    }
    let rest = &seen[sliding.len()..];
    assert!(!rest.is_empty(), "window {id} tucks");
    assert!(
        rest.iter()
            .all(|frame| !in_view(frame.window) && frame.photo.is_none()),
        "window {id} stays tucked with no photo"
    );
}

#[test]
fn with_the_switch_off_a_window_slides_to_the_shared_edge_then_tucks() {
    let off = (
        MainOptions {
            shared_edge_slices: Some(false),
            animation_speed: Some(14.0),
            ..MainOptions::default()
        },
        vec![],
    )
        .into();
    assert_slides_to_the_edge(beside(off, Screen::default()), 3);
}

/// Sam's run: the column coming in belongs to an app that takes its first
/// move late, so pacing holds the leaving column still for a few frames. A
/// held column has not reached the edge, so it waits in view, then slides.
#[test]
fn with_the_switch_off_a_column_held_by_a_slow_neighbour_waits_in_view() {
    const OTHER_APP: crate::platform::Pid = 2;
    let off = (
        MainOptions {
            shared_edge_slices: Some(false),
            animation_speed: Some(14.0),
            ..MainOptions::default()
        },
        vec![],
    )
        .into();
    let mut harness = TestHarness::new()
        .with_config(off)
        .with_display(EXT_DISPLAY_ID, LEFT, vec![EXT_WORKSPACE_ID])
        .with_app(OTHER_APP, "other", "OtherApp", |_| {});
    harness.mock_state.queue_writes(TEST_PROCESS_ID);
    for (id, width) in (0..).zip([800, 800, 300]) {
        let pid = if id == 1 { TEST_PROCESS_ID } else { OTHER_APP };
        let frame = IRect::new(0, 0, width, TEST_WINDOW_HEIGHT);
        let window = harness
            .mock_state
            .spawn_window(pid, TEST_WORKSPACE_ID, id, frame);
        harness.existed_at_launch([id]);
        harness
            .world()
            .trigger(crate::ecs::SpawnWindowTrigger(vec![window]));
    }
    harness.run(vec![
        Event::MenuOpened { window_id: 0 },
        command(Operation::Focus(Direction::First)),
    ]);
    for _ in 0..100 {
        harness.advance(Duration::from_millis(20));
        harness.mock_state.flush_writes(Duration::from_secs(1));
    }
    let start = harness.mock_state.ax_frame(0);
    assert!(in_view(start), "window 0 rests in view at {start:?}");

    harness.mock_state.hold_writes(TEST_PROCESS_ID);
    harness
        .world()
        .write_message(command(Operation::Focus(Direction::East)));
    for frame in 0..5 {
        harness.advance(Duration::from_millis(20));
        let held = harness.mock_state.ax_frame(0);
        assert!(
            in_view(held),
            "window 0 waits in view after frame {frame}: {held:?}"
        );
    }
    harness.mock_state.release_writes(TEST_PROCESS_ID);
    let mut sliding = 0;
    for _ in 0..100 {
        harness.advance(Duration::from_millis(20));
        harness.mock_state.flush_writes(Duration::from_secs(1));
        let frame = harness.mock_state.ax_frame(0);
        if in_view(frame) && frame.min.x < start.min.x {
            sliding += 1;
        }
    }
    assert!(sliding > 0, "window 0 slides out in view");
    let end = harness.mock_state.ax_frame(0);
    assert!(!in_view(end), "window 0 tucks: {end:?}");
}

/// An app that is still starting may draw nothing yet, so its first photo
/// comes out blank while its window still shows.
#[test]
fn a_blank_first_photo_of_a_window_still_in_view_asks_for_another() {
    let (mut harness, log) = beside(animated(), Screen::default());
    harness.run(vec![command(Operation::Focus(Direction::Last))]);
    harness.advance(SETTLE);
    let asks = asks_for(&log, 3).len();

    harness
        .world()
        .write_message(command(Operation::Focus(Direction::First)));
    while asks_for(&log, 3).len() == asks {
        harness.advance(Duration::from_millis(20));
    }
    arrive(&mut harness, 3, last_ask(&log, 3), Err(PhotoError::Blank));
    assert_eq!(asks_for(&log, 3).len(), asks + 2, "a second photo of 3");
    harness.advance(Duration::from_millis(20));
    assert!(
        in_view(harness.mock_state.ax_frame(3)),
        "window 3 waits in view for it"
    );

    arrive(&mut harness, 3, last_ask(&log, 3), Ok(photo(8)));
    harness.advance(SETTLE);
    assert_eq!(log.borrow().painted, vec![(3, Digest(8))]);
    assert_eq!(placed_ids(&log), vec![3], "the photo shows on the edge");
    assert!(!in_view(harness.mock_state.ax_frame(3)), "window 3 tucked");
}

#[test]
fn a_photo_asked_for_in_a_long_frame_still_gets_its_whole_wait() {
    let (mut harness, log) = beside(animated(), Screen::default());
    harness.run(vec![command(Operation::Focus(Direction::Last))]);
    harness.advance(SETTLE);
    let asks = asks_for(&log, 3).len();

    harness
        .world()
        .write_message(command(Operation::Focus(Direction::First)));
    while asks_for(&log, 3).len() == asks {
        harness.advance(Duration::from_millis(20));
    }
    harness
        .app
        .world_mut()
        .resource_mut::<Time<Virtual>>()
        .set_max_delta(Duration::from_secs(2));
    let frame = std::mem::replace(
        &mut *harness.app.world_mut().resource_mut::<TimeUpdateStrategy>(),
        TimeUpdateStrategy::ManualDuration(Duration::from_millis(1490)),
    );
    harness.app.update();
    *harness.app.world_mut().resource_mut::<TimeUpdateStrategy>() = frame;
    harness.advance(Duration::from_millis(60));
    let waiting = harness.mock_state.ax_frame(3);
    assert!(
        waiting.intersect(DISPLAY).height() * 2 > waiting.height(),
        "window 3 waits for its photo untucked at {waiting:?}"
    );

    arrive(&mut harness, 3, last_ask(&log, 3), Ok(photo(8)));
    harness.advance(SETTLE);
    assert_eq!(log.borrow().painted, vec![(3, Digest(8))]);
    assert_eq!(placed_ids(&log), vec![3], "the photo shows on the edge");
}

#[test]
fn focus_away_during_a_slide_in_slides_the_photo_back_out() {
    let (mut harness, log) = painted(beside(animated(), Screen::default()), 3);
    let panel = || {
        log.borrow()
            .placed
            .iter()
            .find(|(id, _)| *id == 3)
            .map(|(_, slice)| slice.on_screen)
    };
    harness
        .world()
        .write_message(command(Operation::Focus(Direction::Last)));
    // Halfway along the curve, which starts gently, the photo is well in.
    harness.advance(Duration::from_millis(160));
    let turned_at = panel().expect("the photo slides in");

    harness
        .world()
        .write_message(command(Operation::Focus(Direction::First)));
    let mut places = Vec::new();
    for step in 0..40 {
        harness.advance(Duration::from_millis(20));
        let window = harness.mock_state.ax_frame(3);
        let photo = panel();
        assert!(
            in_view(window) || photo.is_some(),
            "window 3 or its photo shows after step {step}: window at {window:?}"
        );
        let two = harness.mock_state.ax_frame(2);
        assert!(
            photo.is_none_or(|photo| photo.width() <= 5 || (photo.min.x - two.max.x).abs() <= 1),
            "the photo shows window 3 beside window 2, where the row puts it, after step {step}: {photo:?}, window 2 at {two:?}"
        );
        places.extend(photo);
    }

    let rest = showing(harness.world());
    let [(3, slice)] = rest.as_slice() else {
        panic!("window 3 shows a slice at rest: {rest:?}")
    };
    assert!(
        !in_view(harness.mock_state.ax_frame(3)),
        "window 3 stays tucked"
    );
    assert_eq!(
        places.last(),
        Some(&slice.on_screen),
        "the photo rests as the slice"
    );
    let widths = std::iter::once(turned_at.width())
        .chain(places.iter().map(IRect::width))
        .collect::<Vec<_>>();
    assert!(
        widths.windows(2).all(|pair| pair[1] <= pair[0]),
        "the photo turns back out at once: {widths:?}"
    );
    places.dedup();
    assert!(places.len() >= 2, "the photo slides through {places:?}");
}

/// The place of the panel of window `id`, if the panel shows a photo.
fn panel_photo(log: &ScreenLog, id: WinID) -> Option<IRect> {
    let screen = log.borrow();
    screen
        .placed
        .iter()
        .find(|(placed, _)| *placed == id && screen.showing_photo.contains(placed))
        .map(|(_, slice)| slice.on_screen)
}

/// What the user sees of window `id` after each of `frames` frames, while
/// each of `presses` focuses at its frame and no photo arrives.
fn drive(
    harness: &mut TestHarness,
    log: &ScreenLog,
    id: WinID,
    presses: &[(usize, Direction)],
    frames: usize,
) -> Vec<Seen> {
    (0..frames)
        .map(|frame| {
            for (_, direction) in presses.iter().filter(|(at, _)| *at == frame) {
                harness
                    .world()
                    .write_message(command(Operation::Focus(direction.clone())));
            }
            harness.advance(Duration::from_millis(20));
            Seen {
                window: harness.mock_state.ax_frame(id),
                photo: panel_photo(log, id),
            }
        })
        .collect()
}

/// Reveals window `id`, whose slice shows its painted photo, with focus
/// `reveal`, and checks that it rests in view with its panel closed.
fn revealed(
    (mut harness, log): (TestHarness, ScreenLog),
    id: WinID,
    reveal: Direction,
) -> (TestHarness, ScreenLog) {
    harness
        .world()
        .write_message(command(Operation::Focus(reveal)));
    harness.advance(SETTLE);
    let rest = harness.mock_state.ax_frame(id);
    assert!(in_view(rest), "window {id} rests in view at {rest:?}");
    assert_eq!(
        panel_photo(&log, id),
        None,
        "the panel of window {id} closed"
    );
    (harness, log)
}

/// Asserts that window `id` rests tucked, with its photo as its slice.
fn assert_rests_tucked(harness: &mut TestHarness, id: WinID, seen: &[Seen]) {
    let rest = showing(harness.world());
    let [(shown, slice)] = rest.as_slice() else {
        panic!("one slice shows at rest: {rest:?}")
    };
    assert_eq!(*shown, id, "the slice of window {id} shows");
    let end = seen.last().expect("frames");
    assert!(!in_view(end.window), "window {id} tucks: {:?}", end.window);
    assert_eq!(
        end.photo,
        Some(slice.on_screen),
        "the photo rests as the slice"
    );
}

/// Sam switched a browser tab while its window was on screen, and its slice
/// went on showing the tab from before (#451): a tucked window photographs
/// blank, so only a photo taken as it leaves can show what it shows now.
#[test]
fn a_window_that_slid_in_slides_back_out_under_a_new_photo() {
    for (laid_out, id, (reveal, leave)) in [
        (
            painted_beside_with(animated()),
            3,
            (Direction::Last, Direction::First),
        ),
        (
            painted_west_with(animated()),
            0,
            (Direction::First, Direction::Last),
        ),
    ] {
        let (mut harness, log) = revealed(laid_out, id, reveal);
        let asked = asks_for(&log, id).len();

        let mut seen = drive(&mut harness, &log, id, &[(0, leave)], 5);
        assert!(
            asks_for(&log, id).len() > asked,
            "window {id} is photographed again as it leaves"
        );
        assert!(
            seen.iter().all(|frame| frame.photo.is_none()),
            "the photo from before never covers window {id}: {seen:?}"
        );
        arrive(&mut harness, id, last_ask(&log, id), Ok(photo(8)));
        seen.extend(drive(&mut harness, &log, id, &[], 40));

        assert_shown_every_frame(id, &seen);
        assert_rests_tucked(&mut harness, id, &seen);
        assert_eq!(
            log.borrow().painted.last(),
            Some(&(id, Digest(8))),
            "the new photo shows"
        );
    }
}

/// Helium's photo took up to 276 ms with a lookup on Sam's Mac, and 110 ms
/// without one (#451).
#[test]
fn a_window_that_slid_in_keeps_its_lookup_and_reuses_it_as_it_leaves() {
    let (mut harness, log) = revealed(painted_beside_with(animated()), 3, Direction::Last);
    assert!(
        log.borrow().remembered.contains(&3),
        "the screen remembers the lookup of window 3 while it is in view"
    );
    let (asks, lookups) = (asks_for(&log, 3).len(), lookups_for(&log, 3));

    drive(&mut harness, &log, 3, &[(0, Direction::First)], 5);

    assert!(
        asks_for(&log, 3).len() > asks,
        "window 3 is photographed again"
    );
    assert_eq!(lookups_for(&log, 3), lookups, "without a new lookup");
}

#[test]
fn a_window_leaving_whose_new_photo_is_late_tucks_under_its_kept_photo_until_it_arrives() {
    let (mut harness, log) = revealed(painted_beside_with(animated()), 3, Direction::Last);

    let mut seen = drive(&mut harness, &log, 3, &[(0, Direction::First)], 30);
    assert!(
        seen.iter().all(|frame| frame.photo.is_none()),
        "the kept photo waits 750 ms for a new one: {seen:?}"
    );
    seen.extend(drive(&mut harness, &log, 3, &[], 40));
    assert_shown_every_frame(3, &seen);
    assert_rests_tucked(&mut harness, 3, &seen);
    assert_eq!(
        log.borrow().painted.last(),
        Some(&(3, Digest(7))),
        "the kept photo shows once the new one is late"
    );

    arrive(&mut harness, 3, last_ask(&log, 3), Ok(photo(9)));
    assert_eq!(
        log.borrow().painted.last(),
        Some(&(3, Digest(9))),
        "the late new photo replaces it"
    );
}

#[test]
fn a_window_leaving_in_a_long_frame_still_waits_for_its_new_photo() {
    let (mut harness, log) = revealed(painted_beside_with(animated()), 3, Direction::Last);
    let asks = asks_for(&log, 3).len();

    harness
        .world()
        .write_message(command(Operation::Focus(Direction::First)));
    while asks_for(&log, 3).len() == asks {
        harness.advance(Duration::from_millis(20));
    }
    harness
        .app
        .world_mut()
        .resource_mut::<Time<Virtual>>()
        .set_max_delta(Duration::from_secs(2));
    let frame = std::mem::replace(
        &mut *harness.app.world_mut().resource_mut::<TimeUpdateStrategy>(),
        TimeUpdateStrategy::ManualDuration(Duration::from_millis(600)),
    );
    harness.app.update();
    *harness.app.world_mut().resource_mut::<TimeUpdateStrategy>() = frame;
    harness.advance(Duration::from_millis(60));
    assert_eq!(
        log.borrow().painted,
        vec![(3, Digest(7))],
        "the kept photo waits for the new one"
    );

    arrive(&mut harness, 3, last_ask(&log, 3), Ok(photo(8)));
    harness.advance(SETTLE);
    assert_eq!(log.borrow().painted.last(), Some(&(3, Digest(8))));
}

#[test]
fn a_window_leaving_whose_new_photo_is_blank_tucks_under_its_kept_photo() {
    let (mut harness, log) = revealed(painted_beside_with(animated()), 3, Direction::Last);

    let mut seen = drive(&mut harness, &log, 3, &[(0, Direction::First)], 2);
    arrive(&mut harness, 3, last_ask(&log, 3), Err(PhotoError::Blank));
    assert_eq!(
        log.borrow().painted.last(),
        Some(&(3, Digest(7))),
        "the kept photo shows at once"
    );
    seen.extend(drive(&mut harness, &log, 3, &[], 40));
    assert_shown_every_frame(3, &seen);
    assert_rests_tucked(&mut harness, 3, &seen);
}

/// `animated` with three-finger swipes on.
fn animated_swipes() -> Config {
    (
        MainOptions {
            shared_edge_slices: Some(true),
            animation_speed: Some(14.0),
            swipe_gesture_fingers: Some(3),
            ..MainOptions::default()
        },
        vec![],
    )
        .into()
}

/// Swipes the strip with three fingers for `frames` frames, toward its
/// start, so the last column moves out past the right edge.
fn swipe_back(harness: &mut TestHarness, frames: usize) {
    for _ in 0..frames {
        harness.world().write_message(Event::Swipe {
            delta: -0.05,
            fingers: 3,
            distance_cm: 0.0,
        });
        harness.advance(Duration::from_millis(20));
    }
}

/// Sam's Helium window kept an old photo after a swipe, which tucks a window
/// the moment it crosses the edge, with no time for a new photo (#451).
#[test]
fn a_swipe_renews_the_kept_photo_of_a_window_in_view_before_it_crosses() {
    let (mut harness, log) = revealed(painted_beside_with(animated_swipes()), 3, Direction::Last);
    let (asks, lookups) = (asks_for(&log, 3).len(), lookups_for(&log, 3));

    swipe_back(&mut harness, 1);
    assert!(
        asks_for(&log, 3).len() > asks,
        "window 3 is photographed as the swipe starts"
    );
    assert_eq!(lookups_for(&log, 3), lookups, "without a new lookup");
    arrive(&mut harness, 3, last_ask(&log, 3), Ok(photo(9)));

    swipe_back(&mut harness, 30);
    harness.advance(SETTLE);
    assert!(
        showing(harness.world()).iter().any(|(id, _)| *id == 3),
        "window 3 shows a slice"
    );
    assert_eq!(
        log.borrow().painted.last(),
        Some(&(3, Digest(9))),
        "its slice shows the renewed photo"
    );
}

/// A refresh in the middle of a swipe leaves the photo the swipe asked for
/// on its way, rather than replacing it with one that starts later, after
/// the window may have crossed the edge.
#[test]
fn a_refresh_keeps_the_photo_a_swipe_asked_for() {
    let (mut harness, log) = revealed(painted_beside_with(animated_swipes()), 3, Direction::Last);
    let asks = asks_for(&log, 3).len();
    // A swipe away from the edge, so window 3 stays in view.
    harness.world().write_message(Event::Swipe {
        delta: 0.05,
        fingers: 3,
        distance_cm: 0.0,
    });
    harness.advance(Duration::from_millis(20));
    assert_eq!(asks_for(&log, 3).len(), asks + 1, "the swipe asks for one");
    let swiped = last_ask(&log, 3);

    harness.advance(REFRESH);
    assert!(
        in_view(harness.mock_state.ax_frame(3)),
        "window 3 stays in view"
    );

    assert!(
        !called_off(&log, swiped),
        "the swipe's photo is still wanted"
    );
}

#[test]
fn a_renewed_photo_that_arrives_after_the_window_crossed_repaints_its_slice() {
    let (mut harness, log) = revealed(painted_beside_with(animated_swipes()), 3, Direction::Last);
    swipe_back(&mut harness, 1);
    let renewal = last_ask(&log, 3);

    swipe_back(&mut harness, 30);
    harness.advance(SETTLE);
    assert_eq!(
        log.borrow().painted.last(),
        Some(&(3, Digest(7))),
        "the kept photo shows while the renewal is on its way"
    );

    arrive(&mut harness, 3, renewal, Ok(photo(9)));
    assert_eq!(
        log.borrow().painted.last(),
        Some(&(3, Digest(9))),
        "the renewed photo replaces it"
    );
}

#[test]
fn a_swipe_whose_first_step_carries_a_window_past_the_edge_still_renews_its_photo() {
    let (mut harness, log) = revealed(painted_beside_with(animated_swipes()), 3, Direction::Last);
    let asks = asks_for(&log, 3).len();

    harness.world().write_message(Event::Swipe {
        delta: -0.6,
        fingers: 3,
        distance_cm: 0.0,
    });
    harness.advance(Duration::from_millis(20));

    assert!(
        asks_for(&log, 3).len() > asks,
        "window 3 is photographed as the swipe starts"
    );
}

#[test]
fn a_renewal_older_than_the_slice_photo_does_not_replace_it() {
    let (mut harness, log) = revealed(painted_beside_with(animated()), 3, Direction::Last);
    harness.advance(REFRESH);
    let renewal = last_ask(&log, 3);

    drive(&mut harness, &log, 3, &[(0, Direction::First)], 3);
    let leave = last_ask(&log, 3);
    assert_ne!(leave, renewal, "window 3 is photographed as it leaves");
    arrive(&mut harness, 3, leave, Ok(photo(8)));
    arrive(&mut harness, 3, renewal, Ok(photo(9)));

    assert_eq!(
        log.borrow().painted.last(),
        Some(&(3, Digest(8))),
        "the photo taken as it left stays"
    );
}

/// Reveals window 3 with swipes on, then grows it, as Sam maximized Helium,
/// so its kept photo no longer has its size.
fn revealed_and_grown() -> (TestHarness, ScreenLog) {
    let (mut harness, log) = revealed(painted_beside_with(animated_swipes()), 3, Direction::Last);
    let before = harness.mock_state.ax_frame(3).size();
    harness.world().write_message(command(Operation::Resize(
        crate::commands::ResizeDirection::Grow,
    )));
    harness.advance(SETTLE);
    assert_ne!(
        harness.mock_state.ax_frame(3).size(),
        before,
        "window 3 grew"
    );
    (harness, log)
}

#[test]
fn a_window_grown_in_view_swipes_past_the_edge_under_its_renewed_photo() {
    let (mut harness, log) = revealed_and_grown();

    swipe_back(&mut harness, 1);
    arrive(&mut harness, 3, last_ask(&log, 3), Ok(photo(9)));
    swipe_back(&mut harness, 30);
    harness.advance(SETTLE);

    assert!(placed_ids(&log).contains(&3), "window 3 keeps a panel");
    assert_eq!(
        log.borrow().painted.last(),
        Some(&(3, Digest(9))),
        "its slice shows the photo renewed at its new size"
    );
}

#[test]
fn a_renewal_that_arrives_after_a_grown_window_crossed_paints_its_waiting_slice() {
    let (mut harness, log) = revealed_and_grown();
    swipe_back(&mut harness, 1);
    let renewal = last_ask(&log, 3);

    swipe_back(&mut harness, 30);
    harness.advance(SETTLE);
    arrive(&mut harness, 3, renewal, Ok(photo(9)));

    assert_eq!(
        log.borrow().painted.last(),
        Some(&(3, Digest(9))),
        "the renewal paints the slice that waits for a photo"
    );
}

#[test]
fn a_renewal_reopens_a_grown_window_slice_its_blank_photo_closed() {
    let (mut harness, log) = revealed_and_grown();
    swipe_back(&mut harness, 1);
    let renewal = last_ask(&log, 3);
    swipe_back(&mut harness, 30);
    harness.advance(SETTLE);
    let own = last_ask(&log, 3);
    assert_ne!(own, renewal, "the slice asked for its own photo");

    arrive(&mut harness, 3, own, Err(PhotoError::Blank));
    assert!(
        !placed_ids(&log).contains(&3),
        "the blank photo closed the panel"
    );
    arrive(&mut harness, 3, renewal, Ok(photo(9)));

    assert!(placed_ids(&log).contains(&3), "the renewal reopens it");
    assert_eq!(log.borrow().painted.last(), Some(&(3, Digest(9))));
}

/// Sam's windows have Miri's 4-point padding, so a slice is the size of the
/// window's shown frame, not its frame.
#[test]
fn a_padded_window_swipes_past_the_edge_under_its_renewed_photo() {
    let laid_out = laid_out_padded(animated_swipes(), Screen::default(), &[RIGHT], 4, None, 4);
    let (mut harness, log) = revealed(painted(laid_out, 3), 3, Direction::Last);

    swipe_back(&mut harness, 1);
    arrive(&mut harness, 3, last_ask(&log, 3), Ok(photo(9)));
    swipe_back(&mut harness, 30);
    harness.advance(SETTLE);

    assert!(placed_ids(&log).contains(&3), "window 3 keeps a panel");
    assert_eq!(
        log.borrow().painted.last(),
        Some(&(3, Digest(9))),
        "its slice shows the renewed photo"
    );
}

#[test]
fn a_window_in_view_with_a_kept_photo_is_photographed_every_refresh() {
    let (mut harness, log) = revealed(painted_beside_with(animated()), 3, Direction::Last);
    let asks = asks_for(&log, 3).len();

    harness.advance(REFRESH);

    assert!(
        asks_for(&log, 3).len() > asks,
        "window 3 is photographed while in view"
    );
}

/// Window 3 rests in view beside the display to the right without ever
/// having had a photo, as after the engine starts with it tucked and a
/// swipe brings it in.
fn in_view_without_a_photo(config: Config) -> (TestHarness, ScreenLog) {
    let (harness, log) = laid_out(
        config,
        Screen::default(),
        &[RIGHT],
        4,
        Some(Direction::Last),
    );
    let rest = harness.mock_state.ax_frame(3);
    assert!(in_view(rest), "window 3 rests in view at {rest:?}");
    assert!(log.borrow().painted.is_empty(), "no photo arrived");
    (harness, log)
}

/// After a restart, Sam's Helium window had no kept photo, so swipes never
/// renewed one and it crossed the edge as wallpaper (#451).
#[test]
fn a_window_in_view_with_no_photo_yet_swipes_past_the_edge_under_its_first_photo() {
    let (mut harness, log) = in_view_without_a_photo(animated_swipes());
    let asks = asks_for(&log, 3).len();

    swipe_back(&mut harness, 1);
    assert!(
        asks_for(&log, 3).len() > asks,
        "window 3 is photographed as the swipe starts"
    );
    arrive(&mut harness, 3, last_ask(&log, 3), Ok(photo(9)));

    swipe_back(&mut harness, 30);
    harness.advance(SETTLE);
    assert!(
        showing(harness.world()).iter().any(|(id, _)| *id == 3),
        "window 3 shows a slice"
    );
    assert_eq!(
        log.borrow().painted.last(),
        Some(&(3, Digest(9))),
        "its slice shows its first photo"
    );
}

#[test]
fn a_first_photo_that_arrives_after_the_window_crossed_reopens_its_slice() {
    let (mut harness, log) = in_view_without_a_photo(animated_swipes());
    swipe_back(&mut harness, 1);
    let first = last_ask(&log, 3);

    swipe_back(&mut harness, 30);
    harness.advance(SETTLE);
    let tucked = last_ask(&log, 3);
    assert_ne!(tucked, first, "the slice of window 3 asks its own photo");
    arrive(&mut harness, 3, tucked, Err(PhotoError::Blank));
    assert!(
        !placed_ids(&log).contains(&3),
        "a blank photo closes the panel of window 3"
    );

    arrive(&mut harness, 3, first, Ok(photo(9)));
    assert!(placed_ids(&log).contains(&3), "the first photo reopens it");
    assert_eq!(
        log.borrow().painted.last(),
        Some(&(3, Digest(9))),
        "its slice shows the first photo"
    );
}

/// Windows 2 and 3 stacked in the last column, in view beside the display
/// to the right, neither with a photo yet.
fn stacked_in_view_without_a_photo(config: Config) -> (TestHarness, ScreenLog) {
    let (mut harness, log) = in_view_without_a_photo(config);
    harness.run(vec![command(Operation::Stack(Side::West))]);
    harness.advance(SETTLE);
    for id in [2, 3] {
        let rest = harness.mock_state.ax_frame(id);
        assert!(in_view(rest), "window {id} rests in view at {rest:?}");
    }
    (harness, log)
}

#[test]
fn each_window_of_a_stack_beside_the_shared_edge_gets_a_first_photo() {
    let (mut harness, log) = stacked_in_view_without_a_photo(animated());
    let asks = [asks_for(&log, 2).len(), asks_for(&log, 3).len()];

    harness.advance(REFRESH);

    assert!(
        asks_for(&log, 2).len() > asks[0],
        "window 2 is photographed"
    );
    assert!(
        asks_for(&log, 3).len() > asks[1],
        "window 3 is photographed"
    );
}

#[test]
fn only_the_front_tab_beside_the_shared_edge_gets_a_first_photo() {
    let (mut harness, log) = stacked_in_view_without_a_photo(animated());
    harness.run(vec![command(Operation::ToggleTabbedDisplay)]);
    harness.advance(SETTLE);
    let asks = [asks_for(&log, 2).len(), asks_for(&log, 3).len()];

    harness.advance(REFRESH);

    assert_eq!(
        asks_for(&log, 2).len(),
        asks[0],
        "window 2, a tab behind window 3, is not photographed"
    );
    assert!(
        asks_for(&log, 3).len() > asks[1],
        "window 3, the front tab, is photographed"
    );
}

#[test]
fn a_window_in_view_with_no_photo_yet_is_photographed_every_refresh() {
    let (mut harness, log) = in_view_without_a_photo(animated());
    let asks = asks_for(&log, 3).len();

    harness.advance(REFRESH);

    assert!(
        asks_for(&log, 3).len() > asks,
        "window 3 is photographed while in view"
    );
}

#[test]
fn the_first_column_in_view_beside_a_shared_west_edge_gets_a_first_photo() {
    let (mut harness, log) = laid_out(
        animated(),
        Screen::default(),
        &[LEFT],
        4,
        Some(Direction::First),
    );
    let rest = harness.mock_state.ax_frame(0);
    assert!(in_view(rest), "window 0 rests in view at {rest:?}");
    assert!(log.borrow().painted.is_empty(), "no photo arrived");
    let asks = asks_for(&log, 0).len();

    harness.advance(REFRESH);

    assert!(
        asks_for(&log, 0).len() > asks,
        "window 0 is photographed while in view"
    );
}

#[test]
fn only_the_column_beside_the_shared_edge_gets_a_first_photo() {
    let (mut harness, log) = in_view_without_a_photo(animated_swipes());
    let others = (0..3)
        .filter(|id| in_view(harness.mock_state.ax_frame(*id)))
        .collect::<Vec<_>>();
    assert!(!others.is_empty(), "another window is in view");
    let asks = |log: &ScreenLog| {
        others
            .iter()
            .map(|id| asks_for(log, *id).len())
            .collect::<Vec<_>>()
    };
    let before = asks(&log);

    harness.advance(REFRESH);
    swipe_back(&mut harness, 1);

    assert_eq!(
        asks(&log),
        before,
        "windows {others:?} away from the edge are not photographed"
    );
    assert!(
        asks_for(&log, 3).len() >= 2,
        "window 3 is photographed at the refresh and the swipe"
    );
}

#[test]
fn a_window_on_a_display_that_shares_no_edge_is_not_photographed_in_view() {
    let (mut harness, log) = laid_out(animated(), Screen::default(), &[], 4, Some(Direction::Last));

    harness.advance(REFRESH * 2);

    assert_eq!(log.borrow().asked, vec![], "no window is photographed");
}

#[test]
fn rapid_presses_across_the_shared_edge_show_the_window_or_its_photo_every_frame() {
    let (mut harness, log) = revealed(painted_west_with(animated()), 0, Direction::First);
    let presses = [
        (0, Direction::Last),
        (8, Direction::First),
        (14, Direction::Last),
        (20, Direction::First),
        (26, Direction::Last),
    ];

    let seen = drive(&mut harness, &log, 0, &presses, 70);

    assert_shown_every_frame(0, &seen);
    assert_rests_tucked(&mut harness, 0, &seen);
}

/// What the user sees along the line across the middle of the test display
/// after one frame: each visible run of points, left to right, with the
/// window it shows and where that window's left edge looks to be. Panels
/// showing a photo sit above every window, each later one above the ones
/// before it.
fn scanline(harness: &TestHarness, log: &ScreenLog, ids: &[WinID]) -> Vec<Run> {
    let y = TEST_DISPLAY_HEIGHT / 2;
    let screen = log.borrow();
    let panels = screen
        .placed
        .iter()
        .filter(|(id, _)| screen.showing_photo.contains(id))
        .filter(|(id, _)| {
            screen
                .shown_last_frame
                .as_ref()
                .is_none_or(|shown| shown.contains(id))
        })
        .map(|(id, slice)| (*id, slice.on_screen, slice.shown(), true))
        .collect::<Vec<_>>();
    let windows = ids
        .iter()
        .map(|id| {
            let frame = harness.mock_state.ax_frame(*id);
            (*id, frame, frame, false)
        })
        .collect::<Vec<_>>();
    let inside = |rect: IRect, x: i32| {
        (rect.min.x..rect.max.x).contains(&x) && (rect.min.y..rect.max.y).contains(&y)
    };
    let mut runs: Vec<Run> = Vec::new();
    for x in 0..TEST_DISPLAY_WIDTH {
        let top = panels
            .iter()
            .rev()
            .chain(&windows)
            .find(|(_, visible, _, _)| inside(*visible, x));
        match (top, runs.last_mut()) {
            (Some((id, _, shown, _)), Some(run))
                if run.window == *id && run.to == x && run.shown == *shown =>
            {
                run.to = x + 1;
            }
            (Some((id, _, shown, photo)), _) => runs.push(Run {
                window: *id,
                from: x,
                to: x + 1,
                shown: *shown,
                photo: *photo,
            }),
            (None, _) => {}
        }
    }
    runs
}

/// Points `from` to `to` of the display line show `window`, or its photo,
/// whose whole frame looks to be at `shown`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Run {
    window: WinID,
    from: i32,
    to: i32,
    shown: IRect,
    photo: bool,
}

/// The test display beside the display with bounds `beside`, holding
/// windows of `widths`, with focus moved by each of `focus` from the first.
fn wide(beside: IRect, widths: &[i32], focus: &[Direction]) -> (TestHarness, ScreenLog) {
    let log = Rc::new(RefCell::new(Screen::default()));
    let mut harness = TestHarness::new().with_config(animated()).with_display(
        EXT_DISPLAY_ID,
        beside,
        vec![EXT_WORKSPACE_ID],
    );
    for (id, width) in (0..).zip(widths) {
        harness = harness.with_window(id, |window| {
            window.frame = IRect::new(0, 0, *width, TEST_WINDOW_HEIGHT);
        });
    }
    harness
        .world()
        .insert_non_send(SliceScreenHandle(Box::new(RecordingScreen(log.clone()))));
    let mut events = vec![
        Event::MenuOpened { window_id: 0 },
        command(Operation::Focus(Direction::First)),
    ];
    events.extend(
        focus
            .iter()
            .map(|direction| command(Operation::Focus(direction.clone()))),
    );
    harness.run(events);
    harness.advance(SETTLE);
    (harness, log)
}

/// Asserts that the row looks whole at the shared edges in each of `seen`,
/// the frames of the scanline: something shows at both edges of the
/// display, and each of `edge` shows in strip order next to its
/// neighbours, with no wallpaper between and no overlap, unless it shows
/// only its sliver.
fn assert_row_whole(edge: &[WinID], seen: &[Vec<Run>]) {
    for (frame, runs) in seen.iter().enumerate() {
        assert!(
            runs.first().is_some_and(|run| run.from == 0)
                && runs.last().is_some_and(|run| run.to == TEST_DISPLAY_WIDTH),
            "something shows at each edge after frame {frame}: {runs:?}"
        );
        for pair in runs.windows(2) {
            let [run, next] = pair else { continue };
            let sliver = match (edge.contains(&run.window), edge.contains(&next.window)) {
                (false, false) => continue,
                (true, _) => run,
                (false, true) => next,
            };
            assert!(
                run.window < next.window && run.to == next.from,
                "window {} shows next to window {} in row order after frame {frame}: {runs:?}",
                run.window,
                next.window
            );
            assert!(
                sliver.to - sliver.from <= SLIVER || run.shown.max.x <= next.shown.min.x,
                "window {} looks to sit beside window {}, not over it, after frame {frame}: {runs:?}",
                run.window,
                next.window
            );
        }
    }
}

const SLIVER: i32 = 5;

/// Where window `id` looks to be in each frame it shows.
fn places(id: WinID, seen: &[Vec<Run>]) -> Vec<IRect> {
    let mut places = seen
        .iter()
        .filter_map(|runs| {
            runs.iter()
                .find(|run| run.window == id)
                .map(|run| run.shown)
        })
        .collect::<Vec<_>>();
    places.dedup();
    places
}

/// The scanline after each of `frames` frames, while each of `presses`
/// focuses at its frame.
fn watch(
    harness: &mut TestHarness,
    log: &ScreenLog,
    ids: &[WinID],
    presses: &[(usize, Direction)],
    frames: usize,
) -> Vec<Vec<Run>> {
    (0..frames)
        .map(|frame| {
            for (_, direction) in presses.iter().filter(|(at, _)| *at == frame) {
                harness
                    .world()
                    .write_message(command(Operation::Focus(direction.clone())));
            }
            harness.advance(Duration::from_millis(20));
            let runs = scanline(harness, log, ids);
            let mut screen = log.borrow_mut();
            if screen.shown_last_frame.is_some() {
                screen.shown_last_frame = Some(screen.showing_photo.clone());
            }
            runs
        })
        .collect()
}

/// Paints the photo asked last for each of `ids` that has one on its way.
fn paint_asked(harness: &mut TestHarness, log: &ScreenLog, ids: &[WinID]) {
    for id in ids {
        if let Some(asked) = asks_for(log, *id).last().copied() {
            arrive(
                harness,
                *id,
                asked,
                Ok(photo(10 + u64::from(id.unsigned_abs()))),
            );
        }
    }
}

#[test]
fn rapid_west_presses_that_reveal_two_columns_slide_both_with_the_row() {
    let ids = [0, 1, 2, 3, 4, 5];
    let (mut harness, log) = laid_out(
        animated(),
        Screen::default(),
        &[LEFT],
        6,
        Some(Direction::Nth(4)),
    );
    paint_asked(&mut harness, &log, &[1]);
    harness
        .world()
        .write_message(command(Operation::Focus(Direction::Last)));
    harness.advance(SETTLE);
    paint_asked(&mut harness, &log, &[2]);
    harness.advance(SETTLE);
    let shown = showing(harness.world());
    assert_eq!(
        shown.iter().map(|(id, _)| *id).collect::<Vec<_>>(),
        vec![0, 1, 2],
        "window 2 shows its sliver, with windows 0 and 1 behind it"
    );

    let presses = [
        (0, Direction::West),
        (10, Direction::West),
        (20, Direction::West),
        (24, Direction::West),
    ];
    let seen = watch(&mut harness, &log, &ids, &presses, 50);

    assert_row_whole(&[1, 2], &seen);
    for (frame, runs) in seen.iter().enumerate() {
        for pair in runs.windows(2) {
            let [farther, nearer] = pair else { continue };
            assert!(
                !(farther.photo && nearer.photo) || nearer.shown.min.x >= farther.to,
                "the photo of window {} shows above the nearer one of window {} after frame {frame}: {runs:?}",
                farther.window,
                nearer.window
            );
        }
    }
    let one = places(1, &seen);
    assert!(one.len() >= 5, "window 1 slides in: {one:?}");
    let rest = harness.mock_state.ax_frame(1);
    assert_eq!(one.last(), Some(&rest), "window 1 rests where it shows");
    assert_eq!(
        placed_ids(&log),
        vec![0],
        "at rest only window 0, now nearest the edge, shows its sliver"
    );
}

/// The layout of #316 on the test display: four columns of `widths`, with
/// focus on the last, so the first three hide past the shared edge, after
/// a round of West and East presses that leaves each window a kept photo.
fn reveal_three(widths: &[i32]) -> (TestHarness, ScreenLog) {
    let ids = [0, 1, 2, 3];
    let (mut harness, log) = wide(LEFT, widths, &[Direction::Last]);
    for direction in [Direction::West, Direction::West, Direction::West]
        .into_iter()
        .chain([Direction::East, Direction::East, Direction::East])
    {
        paint_asked(&mut harness, &log, &ids);
        harness.advance(SETTLE);
        paint_asked(&mut harness, &log, &ids);
        harness
            .world()
            .write_message(command(Operation::Focus(direction)));
        harness.advance(SETTLE);
    }
    paint_asked(&mut harness, &log, &ids);
    harness.advance(SETTLE);
    assert_eq!(
        placed_ids(&log),
        vec![0, 1, 2],
        "window 2 shows its slice at rest, with windows 0 and 1 behind it"
    );
    (harness, log)
}

/// The steps of #316: three West presses bring three columns back across
/// the shared edge. The window server shows a new panel one frame late, so
/// the photo of the next column out must already show behind a nearer
/// photo before a press steps that photo away from the edge. Each round
/// presses again at a later frame of the slide before.
#[test]
fn west_presses_show_the_next_photo_out_before_a_nearer_photo_leaves_the_edge() {
    let ids = [0, 1, 2, 3];
    for again in 4..=14 {
        let (mut harness, log) = reveal_three(&[388, 408, 768, 768]);
        {
            let mut screen = log.borrow_mut();
            screen.shown_last_frame = Some(screen.showing_photo.clone());
        }
        let presses = [
            (0, Direction::West),
            (again, Direction::West),
            (2 * again, Direction::West),
        ];
        let seen = watch(&mut harness, &log, &ids, &presses, 3 * again + 30);

        for (frame, runs) in seen.iter().enumerate() {
            assert_eq!(
                wallpaper_at_edge(&[0, 1, 2], runs),
                None,
                "with presses {again} frames apart, a window or a photo covers the shared edge after frame {frame}: {runs:?}"
            );
        }
        assert!(
            in_view(harness.mock_state.ax_frame(0)),
            "window 0 rests in view"
        );
    }
}

/// Every hidden column at the shared edge has its panel at rest, so the
/// West presses of #316 make no panel while photos move. The window server
/// shows a new panel a frame late, and live runs showed other panels' moves
/// in that frame late with it, which parted a sliding photo from the window
/// ahead of it.
#[test]
fn west_presses_make_no_panel_while_photos_move() {
    for again in 4..=14 {
        let (mut harness, log) = reveal_three(&[388, 408, 768, 768]);
        let rest = placed_ids(&log);
        let presses = [
            (0, Direction::West),
            (again, Direction::West),
            (2 * again, Direction::West),
        ];
        let mut made: Vec<WinID> = Vec::new();
        let mut before = rest.clone();
        for frame in 0..3 * again + 30 {
            for (_, direction) in presses.iter().filter(|(at, _)| *at == frame) {
                harness
                    .world()
                    .write_message(command(Operation::Focus(direction.clone())));
            }
            harness.advance(Duration::from_millis(20));
            let now = placed_ids(&log);
            made.extend(now.iter().copied().filter(|id| !before.contains(id)));
            before = now;
        }
        assert_eq!(
            made,
            Vec::<WinID>::new(),
            "with presses {again} frames apart, no panel opens after rest: {rest:?}"
        );
    }
}

#[test]
fn a_tucked_slice_slides_with_the_row_when_the_row_scrolls_on() {
    let west = (
        LEFT,
        vec![Direction::Nth(5)],
        Direction::East,
        [0, 1, 2, 3, 4, 5, 6].as_slice(),
    );
    let east = (
        RIGHT,
        vec![Direction::Nth(3), Direction::West, Direction::West],
        Direction::West,
        [0, 1, 2, 3, 4].as_slice(),
    );
    for (beside, focus, press, ids) in [west, east] {
        let mut widths = vec![400; ids.len()];
        widths[3] = 500;
        let (mut harness, log) = wide(beside, &widths, &focus);
        let shown = showing(harness.world());
        let [.., (3, crossing)] = shown.as_slice() else {
            panic!("window 3 shows part of itself past the edge, in front: {shown:?}")
        };
        assert!(crossing.on_screen.width() > 200, "{crossing:?}");
        paint_asked(&mut harness, &log, &[3]);

        let seen = watch(&mut harness, &log, ids, &[(0, press)], 40);

        assert_row_whole(&[3], &seen);
        let widths = seen
            .iter()
            .filter_map(|runs| runs.iter().find(|run| run.window == 3))
            .map(|run| run.to - run.from)
            .collect::<Vec<_>>();
        assert!(
            places(3, &seen).len() >= 3,
            "the photo of window 3 slides with the row through {widths:?}"
        );
        assert!(
            widths.windows(2).all(|pair| pair[1] <= pair[0]),
            "the photo of window 3 only slides out: {widths:?}"
        );
        let shown = showing(harness.world());
        let [.., (3, slice)] = shown.as_slice() else {
            panic!("window 3 shows a slice at rest, in front: {shown:?}")
        };
        assert_eq!(slice.on_screen.width(), SLIVER, "{slice:?}");
        assert_eq!(widths.last(), Some(&SLIVER), "the photo rests as the slice");
    }
}

#[test]
fn a_column_a_closed_window_brings_out_slides_its_photo_in_from_its_slice() {
    let (mut harness, log) = painted(beside(animated(), Screen::default()), 3);
    let start = log.borrow().placed[0].1.on_screen;

    harness.mock_state.os_close_window(1);
    let mut places = Vec::new();
    for _ in 0..40 {
        harness.advance(Duration::from_millis(20));
        places.extend(panel_photo(&log, 3));
    }

    let rest = harness.mock_state.ax_frame(3);
    assert!(in_view(rest), "window 3 rests in view at {rest:?}");
    places.dedup();
    assert!(places.len() >= 5, "the photo slides through {places:?}");
    assert!(
        places.windows(2).all(|pair| pair[1].min.x <= pair[0].min.x),
        "the photo only moves in: {places:?}"
    );
    assert!(
        places[0].min.x >= start.min.x - (start.min.x - rest.min.x) / 2,
        "the photo starts out from its slice at {start:?}, not near where window 3 rests: {places:?}"
    );
}

#[test]
fn a_tucked_slice_a_new_window_pushes_out_slides_with_the_row() {
    let (mut harness, log) = wide(RIGHT, &[400, 400, 500, 400], &[]);
    let shown = showing(harness.world());
    let [(3, _), (2, crossing)] = shown.as_slice() else {
        panic!("window 2 shows part of itself past the edge, window 3 behind it: {shown:?}")
    };
    assert!(crossing.on_screen.width() > 200, "{crossing:?}");
    paint_asked(&mut harness, &log, &[2]);

    let frame = IRect::new(0, 0, 400, TEST_WINDOW_HEIGHT);
    let new = harness
        .mock_state
        .spawn_window(TEST_PROCESS_ID, TEST_WORKSPACE_ID, 9, frame);
    harness
        .world()
        .trigger(crate::ecs::SpawnWindowTrigger(vec![new]));
    let mut widths = vec![crossing.on_screen.width()];
    for _ in 0..40 {
        harness.advance(Duration::from_millis(20));
        widths.extend(panel_photo(&log, 2).map(|photo| photo.width()));
    }

    let shown = showing(harness.world());
    let [.., (2, slice)] = shown.as_slice() else {
        panic!("window 2 shows a slice at rest, in front: {shown:?}")
    };
    assert_eq!(slice.on_screen.width(), SLIVER, "{slice:?}");
    widths.dedup();
    assert!(
        widths.len() >= 4,
        "the photo of window 2 slides out through {widths:?}"
    );
    assert!(
        widths.windows(2).all(|pair| pair[1] <= pair[0]),
        "the photo of window 2 only slides out: {widths:?}"
    );
}

/// The first stretch of the display line, from the shared edge on, where
/// nothing shows before the first window not in `edge`.
fn wallpaper_at_edge(edge: &[WinID], runs: &[Run]) -> Option<(i32, i32)> {
    let mut x = 0;
    for run in runs {
        if run.from > x {
            return Some((x, run.from));
        }
        if !edge.contains(&run.window) {
            return None;
        }
        x = run.to;
    }
    None
}

/// Sam's recording: East presses push two columns past the shared edge, the
/// last press landing just as the farther column's photo covers it. The
/// nearer column's app takes its tuck two frames late, so its photo holds
/// still, and the farther photo must not slide away from the edge under it.
#[test]
fn rapid_east_presses_that_tuck_two_columns_leave_no_wallpaper_at_the_edge() {
    const OTHER_APP: crate::platform::Pid = 2;
    const LATE_TUCK: usize = 2;
    let ids = [0, 1, 2, 3, 4, 5];
    let log = Rc::new(RefCell::new(Screen::default()));
    let mut harness = TestHarness::new()
        .with_config(animated())
        .with_display(EXT_DISPLAY_ID, LEFT, vec![EXT_WORKSPACE_ID])
        .with_app(OTHER_APP, "other", "OtherApp", |_| {});
    harness.mock_state.queue_writes(TEST_PROCESS_ID);
    harness.mock_state.queue_writes(OTHER_APP);
    for (id, width) in (0..).zip([410, 670, 296, 700, 300, 300]) {
        let pid = if id == 0 { OTHER_APP } else { TEST_PROCESS_ID };
        let frame = IRect::new(0, 0, width, TEST_WINDOW_HEIGHT);
        let window = harness
            .mock_state
            .spawn_window(pid, TEST_WORKSPACE_ID, id, frame);
        harness.existed_at_launch([id]);
        harness
            .world()
            .trigger(crate::ecs::SpawnWindowTrigger(vec![window]));
    }
    harness
        .world()
        .insert_non_send(SliceScreenHandle(Box::new(RecordingScreen(log.clone()))));
    harness.run(vec![
        Event::MenuOpened { window_id: 0 },
        command(Operation::Focus(Direction::First)),
    ]);
    let settle = |harness: &mut TestHarness| {
        for _ in 0..100 {
            harness.advance(Duration::from_millis(20));
            harness.mock_state.flush_writes(Duration::from_secs(1));
        }
    };
    settle(&mut harness);
    for _ in 1..ids.len() {
        harness
            .world()
            .write_message(command(Operation::Focus(Direction::East)));
        settle(&mut harness);
        paint_asked(&mut harness, &log, &ids);
    }
    harness
        .world()
        .write_message(command(Operation::Focus(Direction::First)));
    settle(&mut harness);
    assert!(
        in_view(harness.mock_state.ax_frame(0)) && in_view(harness.mock_state.ax_frame(1)),
        "windows 0 and 1 rest in view"
    );
    assert!(
        placed_ids(&log).is_empty(),
        "no panel while they are in view"
    );

    let presses = [
        (0, Direction::East),
        (6, Direction::East),
        (8, Direction::East),
    ];
    let mut seen = Vec::new();
    let mut held = None;
    for frame in 0..60 {
        for (_, direction) in presses.iter().filter(|(at, _)| *at == frame) {
            harness
                .world()
                .write_message(command(Operation::Focus(direction.clone())));
        }
        harness.advance(Duration::from_millis(20));
        if held.is_none() && panel_photo(&log, 1).is_some() {
            harness.mock_state.hold_writes(TEST_PROCESS_ID);
            held = Some(frame);
        }
        if held.is_some_and(|from| frame == from + LATE_TUCK) {
            harness.mock_state.release_writes(TEST_PROCESS_ID);
        }
        if held.is_none_or(|from| frame >= from + LATE_TUCK) {
            harness.mock_state.flush_writes(Duration::from_secs(1));
        }
        seen.push(scanline(&harness, &log, &ids));
    }

    assert!(held.is_some(), "window 1 slides out under its photo");
    for (frame, runs) in seen.iter().enumerate() {
        assert_eq!(
            wallpaper_at_edge(&[0, 1], runs),
            None,
            "windows 0 and 1, or their photos, cover the shared edge after frame {frame}: {runs:?}"
        );
    }
    assert!(
        !in_view(harness.mock_state.ax_frame(0)) && !in_view(harness.mock_state.ax_frame(1)),
        "windows 0 and 1 tuck"
    );
    assert_eq!(
        placed_ids(&log),
        vec![0, 1],
        "at rest window 1 shows its slice, with window 0's behind it"
    );
}

/// One frame, after which the app takes every move asked of it if `lands`.
fn queued_frame(harness: &mut TestHarness, lands: bool) {
    harness.advance(Duration::from_millis(20));
    if lands {
        assert!(harness.mock_state.flush_writes(Duration::from_secs(1)));
    }
}

/// The whole frame of window 3 as its panel shows it, if the panel shows a
/// photo.
fn photo_of_three(log: &ScreenLog) -> Option<IRect> {
    let screen = log.borrow();
    screen
        .placed
        .iter()
        .find(|(id, _)| *id == 3 && screen.showing_photo.contains(id))
        .map(|(_, slice)| slice.shown())
}

/// `beside` with window 3's photo painted, from an app that takes each move
/// some time after the engine asks for it.
fn painted_late_beside() -> (TestHarness, ScreenLog) {
    let log = Rc::new(RefCell::new(Screen::default()));
    let harness = TestHarness::new().with_config(animated()).with_display(
        EXT_DISPLAY_ID,
        RIGHT,
        vec![EXT_WORKSPACE_ID],
    );
    harness.mock_state.queue_writes(TEST_PROCESS_ID);
    let mut harness = harness.with_windows(4);
    harness
        .world()
        .insert_non_send(SliceScreenHandle(Box::new(RecordingScreen(log.clone()))));
    harness.run(vec![
        Event::MenuOpened { window_id: 0 },
        command(Operation::Focus(Direction::First)),
    ]);
    for _ in 0..100 {
        queued_frame(&mut harness, true);
    }
    paint_asked(&mut harness, &log, &[3]);
    assert!(photo_of_three(&log).is_some(), "window 3 shows its sliver");
    (harness, log)
}

/// Reveals window 3, whose app stops taking moves just before its photo
/// comes to rest, and returns where the photo rests. Calls `each` after
/// each frame.
fn reveal_late(
    harness: &mut TestHarness,
    log: &ScreenLog,
    mut each: impl FnMut(&mut TestHarness),
) -> IRect {
    harness
        .world()
        .write_message(command(Operation::Focus(Direction::Last)));
    for _ in 0..60 {
        let near_rest = photo_of_three(log)
            .is_some_and(|photo| photo.max.x - TEST_DISPLAY_WIDTH <= TEST_WINDOW_WIDTH / 8);
        if near_rest {
            harness.mock_state.hold_writes(TEST_PROCESS_ID);
        }
        queued_frame(harness, !near_rest);
        each(harness);
        if let Some(photo) = photo_of_three(log).filter(|photo| photo.max.x == TEST_DISPLAY_WIDTH) {
            assert!(
                !in_view(harness.mock_state.ax_frame(3)),
                "window 3 has yet to take its move"
            );
            return photo;
        }
    }
    panic!("the photo of window 3 slides in to rest at the edge");
}

fn mid_frame(harness: &mut TestHarness) -> bool {
    harness
        .world()
        .run_system_once(|activity: crate::ecs::params::FrameActivity| activity.mid_frame())
        .expect("frame activity")
}

/// Sam presses again just as the photo of a revealed window comes to rest,
/// while its app has yet to take the move there. The press moves the window
/// on, still in view, and the app takes the moves a few frames later. The
/// photo stays over the window until it hands over, and never shows it
/// anywhere the window is not.
#[test]
fn a_press_while_a_revealed_photo_waits_for_its_window_keeps_the_photo_over_it() {
    const LATE: usize = 4;
    let (mut harness, log) = painted_late_beside();
    let rested = reveal_late(&mut harness, &log, |_| {});

    harness
        .world()
        .write_message(command(Operation::Focus(Direction::Nth(1))));
    let mut seen = Vec::new();
    for step in 0..40 {
        if step == LATE {
            harness.mock_state.release_writes(TEST_PROCESS_ID);
        }
        queued_frame(&mut harness, step >= LATE);
        seen.push(Seen {
            window: harness.mock_state.ax_frame(3),
            photo: photo_of_three(&log),
        });
    }
    let rest = harness.mock_state.ax_frame(3);
    assert!(
        in_view(rest) && rest.min.x > rested.min.x,
        "window 3 rests in view, moved on toward the edge, at {rest:?}"
    );
    assert_eq!(photo_of_three(&log), None, "the photo handed over");
    let mut apparent = Vec::new();
    for (step, frame) in seen.iter().enumerate() {
        assert!(
            in_view(frame.window) || frame.photo.is_some(),
            "window 3 or its photo shows after step {step}: window at {:?}",
            frame.window
        );
        assert!(
            frame
                .photo
                .is_none_or(|photo| !in_view(frame.window) || photo == frame.window),
            "the photo of window 3 shows it where it is after step {step}: photo at {:?}, window at {:?}",
            frame.photo,
            frame.window
        );
        apparent.push(frame.photo.unwrap_or(frame.window).min.x);
    }
    let largest_step = (rest.min.x - rested.min.x) / 3;
    assert!(
        apparent
            .windows(2)
            .all(|pair| (0..=largest_step).contains(&(pair[1] - pair[0]))),
        "window 3 moves on toward its rest with no jump: {apparent:?}"
    );
}

/// The engine keeps drawing frames while a photo slides in and waits for
/// its window, though the row stops moving first, and stops once the
/// window has taken over.
#[test]
fn frames_stay_active_until_a_revealed_photo_hands_over() {
    let (mut harness, log) = painted_late_beside();
    let mut frames = Vec::new();
    reveal_late(&mut harness, &log, |harness| {
        frames.push(mid_frame(harness));
    });
    while photo_of_three(&log).is_some() && frames.len() < 60 {
        queued_frame(&mut harness, false);
        frames.push(mid_frame(&mut harness));
    }
    assert_eq!(photo_of_three(&log), None, "the photo hands over");
    harness.mock_state.release_writes(TEST_PROCESS_ID);
    for _ in 0..20 {
        queued_frame(&mut harness, true);
    }

    assert!(
        frames.iter().all(|active| *active),
        "frames stay active while the photo of window 3 shows: {frames:?}"
    );
    assert!(!mid_frame(&mut harness), "frames go idle at rest");
}

/// Sam presses again just as the photo of a revealed window comes to rest,
/// and its app takes each move a while after the engine asks for it, so a
/// move can land while a later one still waits. Every frame the window
/// either has yet to show or shows exactly under its photo, and the photo
/// hands over where the window is.
#[test]
fn a_press_while_a_revealed_photo_waits_never_shows_its_window_beside_it() {
    const WRITE: Duration = Duration::from_millis(10);
    let (mut harness, log) = painted_late_beside();
    let rested = reveal_late(&mut harness, &log, |_| {});

    harness
        .world()
        .write_message(command(Operation::Focus(Direction::Nth(1))));
    queued_frame(&mut harness, false);
    // The app has taken no move yet, so the photo still shows. On a loaded
    // machine the app can take every queued move before the next frame, so
    // this frame is the only one that shows the photo before it hands over.
    let mut seen = vec![Seen {
        window: harness.mock_state.ax_frame(3),
        photo: photo_of_three(&log),
    }];
    assert!(
        seen[0].photo.is_some(),
        "the photo of window 3 shows while its app is held"
    );
    harness.mock_state.set_write_delay(TEST_PROCESS_ID, WRITE);
    harness.mock_state.release_writes(TEST_PROCESS_ID);
    for _ in 0..50 {
        // Real time keeps pace with engine time, so the app answers before
        // the landing times out.
        std::thread::sleep(Duration::from_millis(20));
        queued_frame(&mut harness, false);
        seen.push(Seen {
            window: harness.mock_state.ax_frame(3),
            photo: photo_of_three(&log),
        });
    }
    harness
        .mock_state
        .set_write_delay(TEST_PROCESS_ID, Duration::ZERO);
    for _ in 0..40 {
        queued_frame(&mut harness, true);
    }

    for (step, frame) in seen.iter().enumerate() {
        assert!(
            in_view(frame.window) || frame.photo.is_some(),
            "window 3 or its photo shows after step {step}: window at {:?}",
            frame.window
        );
        assert!(
            frame
                .photo
                .is_none_or(|photo| !in_view(frame.window) || photo == frame.window),
            "window 3 never shows beside its photo, after step {step}: photo at {:?}, window at {:?}",
            frame.photo,
            frame.window
        );
    }
    let handover = seen
        .windows(2)
        .position(|pair| pair[0].photo.is_some() && pair[1].photo.is_none())
        .expect("the photo of window 3 hands over while the app is slow");
    assert_eq!(
        Some(seen[handover + 1].window),
        seen[handover].photo,
        "window 3 takes over exactly where its photo was, after step {}",
        handover + 1
    );
    let rest = harness.mock_state.ax_frame(3);
    assert!(
        in_view(rest) && rest.min.x > rested.min.x,
        "window 3 rests in view, moved on toward the edge, at {rest:?}"
    );
    assert_eq!(photo_of_three(&log), None, "the photo handed over");
}

/// A window that leaves past the shared edge waits, with its photo, for a
/// slower window behind it, so no wallpaper shows between them while the
/// slower app has yet to take its move.
#[test]
fn a_window_leaving_past_the_edge_waits_for_a_slow_window_behind_it() {
    const FAST_APP: crate::platform::Pid = 2;
    let ids = [0, 1, 2];
    let log = Rc::new(RefCell::new(Screen::default()));
    let mut harness = TestHarness::new()
        .with_config(animated())
        .with_display(EXT_DISPLAY_ID, LEFT, vec![EXT_WORKSPACE_ID])
        .with_app(FAST_APP, "fast", "FastApp", |_| {});
    harness.mock_state.queue_writes(TEST_PROCESS_ID);
    harness
        .mock_state
        .set_write_delay(TEST_PROCESS_ID, Duration::from_millis(40));
    for (id, width) in (0..).zip([600, 900, 400]) {
        let pid = if id == 1 { TEST_PROCESS_ID } else { FAST_APP };
        let frame = IRect::new(0, 0, width, TEST_WINDOW_HEIGHT);
        let window = harness
            .mock_state
            .spawn_window(pid, TEST_WORKSPACE_ID, id, frame);
        harness.existed_at_launch([id]);
        harness
            .world()
            .trigger(crate::ecs::SpawnWindowTrigger(vec![window]));
    }
    harness
        .world()
        .insert_non_send(SliceScreenHandle(Box::new(RecordingScreen(log.clone()))));
    harness.run(vec![
        Event::MenuOpened { window_id: 0 },
        command(Operation::Focus(Direction::First)),
    ]);
    for _ in 0..100 {
        harness.advance(Duration::from_millis(20));
        harness.mock_state.flush_writes(Duration::from_secs(1));
    }
    assert!(
        in_view(harness.mock_state.ax_frame(0)),
        "window 0 rests in view"
    );

    // Pacing stops waiting for a window shown late for `LANDING_TIMEOUT` of
    // engine time, and the slow app takes its raise before its first move.
    // Hold its writes for little enough of that time that the raise and move
    // still fit.
    harness.mock_state.hold_writes(TEST_PROCESS_ID);
    let mut seen = watch(&mut harness, &log, &ids, &[(0, Direction::East)], 5);
    // Then the slow app shows each move one frame late, through its last
    // one: its writes land between frames, never during one. A real write
    // delay let a loaded machine run the frames past `LANDING_TIMEOUT`
    // before the app answered (miri#496).
    for _ in 0..40 {
        harness.mock_state.release_writes(TEST_PROCESS_ID);
        assert!(harness.mock_state.flush_writes(Duration::from_secs(5)));
        harness.mock_state.hold_writes(TEST_PROCESS_ID);
        harness.advance(Duration::from_millis(20));
        seen.push(scanline(&harness, &log, &ids));
    }
    harness.mock_state.release_writes(TEST_PROCESS_ID);
    assert!(harness.mock_state.flush_writes(Duration::from_secs(5)));

    for (frame, runs) in seen.iter().enumerate() {
        let left = runs.iter().find(|run| run.window == 0);
        let right = runs.iter().find(|run| run.window == 1);
        if let (Some(left), Some(right)) = (left, right) {
            assert_eq!(
                left.to, right.from,
                "window 0, or its photo, shows beside the slow window 1 after frame {frame}: {runs:?}"
            );
        }
    }
    for _ in 0..100 {
        harness.advance(Duration::from_millis(20));
        harness.mock_state.flush_writes(Duration::from_secs(1));
    }
    assert!(
        !in_view(harness.mock_state.ax_frame(0)),
        "window 0 tucks once window 1 has moved"
    );
}

/// A slow window that leaves past the shared edge paces the column ahead of
/// it, which leaves first, from where the window server shows the slow
/// window, as any moving window does. Pacing it from where the engine asks
/// for it lets the column ahead, or its photo, run off and show wallpaper
/// between them until the slow app takes its move.
#[test]
fn the_column_ahead_waits_for_a_slow_window_leaving_past_the_edge() {
    const FAST_APP: crate::platform::Pid = 2;
    let ids = [0, 1, 2];
    let log = Rc::new(RefCell::new(Screen::default()));
    let mut harness = TestHarness::new()
        .with_config(animated())
        .with_display(EXT_DISPLAY_ID, LEFT, vec![EXT_WORKSPACE_ID])
        .with_app(FAST_APP, "fast", "FastApp", |_| {});
    harness.mock_state.queue_writes(TEST_PROCESS_ID);
    harness
        .mock_state
        .set_write_delay(TEST_PROCESS_ID, Duration::from_millis(40));
    for (id, width) in (0..).zip([300, 300, 900]) {
        let pid = if id == 1 { TEST_PROCESS_ID } else { FAST_APP };
        let frame = IRect::new(0, 0, width, TEST_WINDOW_HEIGHT);
        let window = harness
            .mock_state
            .spawn_window(pid, TEST_WORKSPACE_ID, id, frame);
        harness.existed_at_launch([id]);
        harness
            .world()
            .trigger(crate::ecs::SpawnWindowTrigger(vec![window]));
    }
    harness
        .world()
        .insert_non_send(SliceScreenHandle(Box::new(RecordingScreen(log.clone()))));
    harness.run(vec![
        Event::MenuOpened { window_id: 0 },
        command(Operation::Focus(Direction::First)),
    ]);
    for _ in 0..100 {
        harness.advance(Duration::from_millis(20));
        harness.mock_state.flush_writes(Duration::from_secs(1));
    }
    assert!(
        in_view(harness.mock_state.ax_frame(0)) && in_view(harness.mock_state.ax_frame(1)),
        "windows 0 and 1 rest in view"
    );

    harness.mock_state.hold_writes(TEST_PROCESS_ID);
    let mut seen = watch(&mut harness, &log, &ids, &[(0, Direction::Last)], 10);
    harness.mock_state.release_writes(TEST_PROCESS_ID);
    for _ in 0..60 {
        harness.advance(Duration::from_millis(20));
        std::thread::sleep(Duration::from_millis(20));
        seen.push(scanline(&harness, &log, &ids));
    }
    assert!(harness.mock_state.flush_writes(Duration::from_secs(5)));

    for (frame, runs) in seen.iter().enumerate() {
        let ahead = runs.iter().find(|run| run.window == 0);
        let slow = runs.iter().find(|run| run.window == 1);
        if let (Some(ahead), Some(slow)) = (ahead, slow) {
            assert_eq!(
                ahead.to, slow.from,
                "window 0, or its photo, shows beside the slow window 1 leaving after frame {frame}: {runs:?}"
            );
        }
    }
    for _ in 0..100 {
        harness.advance(Duration::from_millis(20));
        harness.mock_state.flush_writes(Duration::from_secs(1));
    }
    assert!(
        !in_view(harness.mock_state.ax_frame(0)) && !in_view(harness.mock_state.ax_frame(1)),
        "windows 0 and 1 tuck once the row has moved"
    );
}

/// A slow window that comes back from its tuck lands under its photo, and
/// a press moves the row on before its app shows it there. The column ahead
/// of it waits beside the photo until the slow window moves on. A landing
/// window still has its way to go, so the column ahead paces from where the
/// photo shows it, not as if the landing window were at rest.
#[test]
fn the_column_ahead_waits_for_a_slow_window_landing_under_its_photo() {
    const FAST_APP: crate::platform::Pid = 2;
    const SLOW: WinID = 2;
    let ids = [0, 1, 2, 3];
    let log = Rc::new(RefCell::new(Screen::default()));
    let mut harness = TestHarness::new()
        .with_config(animated())
        .with_display(EXT_DISPLAY_ID, LEFT, vec![EXT_WORKSPACE_ID])
        .with_app(FAST_APP, "fast", "FastApp", |_| {});
    harness.mock_state.queue_writes(TEST_PROCESS_ID);
    for (id, width) in (0..).zip([300, 300, 300, 900]) {
        let pid = if id == SLOW {
            TEST_PROCESS_ID
        } else {
            FAST_APP
        };
        let frame = IRect::new(0, 0, width, TEST_WINDOW_HEIGHT);
        let window = harness
            .mock_state
            .spawn_window(pid, TEST_WORKSPACE_ID, id, frame);
        harness.existed_at_launch([id]);
        harness
            .world()
            .trigger(crate::ecs::SpawnWindowTrigger(vec![window]));
    }
    harness
        .world()
        .insert_non_send(SliceScreenHandle(Box::new(RecordingScreen(log.clone()))));
    harness.run(vec![
        Event::MenuOpened { window_id: 0 },
        command(Operation::Focus(Direction::Last)),
    ]);
    for _ in 0..100 {
        harness.advance(Duration::from_millis(20));
        paint_asked(&mut harness, &log, &ids);
        harness.mock_state.flush_writes(Duration::from_secs(1));
    }
    assert!(
        !in_view(harness.mock_state.ax_frame(SLOW)),
        "window 2 rests tucked"
    );

    harness
        .world()
        .write_message(command(Operation::Focus(Direction::West)));
    let rest = (0..60)
        .find_map(|_| {
            let photo = scanline(&harness, &log, &ids)
                .into_iter()
                .find(|run| run.window == SLOW && run.photo);
            // The curve lands the last stretch in a few frames.
            let near_rest = photo.is_some_and(|photo| photo.shown.min.x > -120);
            if near_rest {
                harness.mock_state.hold_writes(TEST_PROCESS_ID);
            }
            harness.advance(Duration::from_millis(20));
            paint_asked(&mut harness, &log, &ids);
            if !near_rest {
                harness.mock_state.flush_writes(Duration::from_secs(1));
            }
            scanline(&harness, &log, &ids)
                .into_iter()
                .find(|run| run.window == SLOW && run.photo && run.shown.min.x == 0)
        })
        .expect("the photo of window 2 slides in to rest at the edge");
    assert!(
        !in_view(harness.mock_state.ax_frame(SLOW)),
        "the slow app has yet to show window 2 where its photo rests"
    );
    harness
        .world()
        .write_message(command(Operation::Focus(Direction::West)));
    // The slow app's writes stay held through each pass and land after it,
    // so it shows each move one pass late on any machine. A real write
    // delay let a loaded machine run the frames past `LANDING_TIMEOUT`,
    // where the row stops waiting for an app that has stalled.
    let mut seen = Vec::new();
    for _ in 0..80 {
        harness.advance(Duration::from_millis(20));
        paint_asked(&mut harness, &log, &ids);
        seen.push(scanline(&harness, &log, &ids));
        harness.mock_state.release_writes(TEST_PROCESS_ID);
        assert!(harness.mock_state.flush_writes(Duration::from_secs(5)));
        harness.mock_state.hold_writes(TEST_PROCESS_ID);
    }
    harness.mock_state.release_writes(TEST_PROCESS_ID);

    for (frame, runs) in seen.iter().enumerate() {
        let slow = runs.iter().find(|run| run.window == SLOW);
        let ahead = runs.iter().find(|run| run.window == 3);
        if let (Some(slow), Some(ahead)) = (slow, ahead) {
            assert_eq!(
                slow.to, ahead.from,
                "the slow window 2, or its photo, shows beside window 3 after frame {frame}: {runs:?}"
            );
        }
    }
    assert!(
        harness.mock_state.ax_frame(SLOW).min.x > rest.shown.min.x,
        "window 2 moved on from where its photo rested, to {:?}",
        harness.mock_state.ax_frame(SLOW)
    );
}

/// The photo of window 3 slides in at the shared edge and pushes window 2,
/// whose app shows nothing for nine frames. Window 2 keeps its slide beside
/// the photo all the same, rather than only its first step: a photo shows
/// each step at once and does not wait for the window ahead of it, so it
/// would cover window 2 for the rest of the slide (miri#500).
#[test]
fn a_window_pushed_by_a_photo_sliding_in_keeps_its_slide_while_its_app_shows_nothing() {
    let log: ScreenLog = Rc::new(RefCell::new(Screen::default()));
    let harness = TestHarness::new().with_config(animated()).with_display(
        EXT_DISPLAY_ID,
        RIGHT,
        vec![EXT_WORKSPACE_ID],
    );
    harness.mock_state.queue_writes(TEST_PROCESS_ID);
    let mut harness = harness.with_windows(4);
    harness
        .world()
        .insert_non_send(SliceScreenHandle(Box::new(RecordingScreen(log.clone()))));
    harness.run(vec![
        Event::MenuOpened { window_id: 0 },
        command(Operation::Focus(Direction::First)),
    ]);
    for _ in 0..100 {
        harness.advance(Duration::from_millis(20));
        harness.mock_state.flush_writes(Duration::from_secs(1));
    }
    let (mut harness, log) = painted((harness, log), 3);
    let asked_right = |world: &mut World| {
        world
            .query::<&Window>()
            .iter(world)
            .find(|window| window.id() == 2)
            .expect("window 2 not found")
            .frame()
            .max
            .x
    };
    let start = asked_right(harness.world());
    harness.mock_state.hold_writes(TEST_PROCESS_ID);

    harness
        .world()
        .write_message(command(Operation::Focus(Direction::Last)));
    // Pacing starts with the second frame, once it has a read of the window
    // server.
    harness.advance(Duration::from_millis(20));
    let mut places = Vec::new();
    // The curve starts gently, so the photo leaves the edge after a few
    // frames.
    for _ in 0..8 {
        harness.advance(Duration::from_millis(20));
        let photo = log
            .borrow()
            .placed
            .iter()
            .find(|(id, _)| *id == 3)
            .map(|(_, slice)| slice.on_screen.min.x);
        places.push((photo, asked_right(harness.world())));
    }
    harness.mock_state.release_writes(TEST_PROCESS_ID);
    for _ in 0..100 {
        harness.advance(Duration::from_millis(20));
        harness.mock_state.flush_writes(Duration::from_secs(1));
    }

    assert!(
        in_view(harness.mock_state.ax_frame(3)),
        "window 3 rests in view"
    );
    assert!(
        places.iter().all(|&(_, asked)| asked < start),
        "window 2 moves on from {start}: {places:?}"
    );
    assert!(
        places.iter().all(|&(photo, _)| photo.is_some()),
        "the photo of window 3 shows: {places:?}"
    );
    // At the edge, the photo shows the sliver it rests as, over window 2 as
    // at rest. Once it leaves the edge, it shows beside window 2.
    let edge = TEST_DISPLAY_WIDTH - 5;
    let off_edge = places
        .iter()
        .filter_map(|&(photo, asked)| {
            photo
                .filter(|&photo| photo < edge)
                .map(|photo| (photo, asked))
        })
        .collect::<Vec<_>>();
    assert!(
        off_edge.len() >= 3,
        "the photo of window 3 slides in while window 2's app shows nothing: {places:?}"
    );
    assert!(
        off_edge.iter().all(|&(photo, asked)| photo >= asked),
        "the photo of window 3 never passes where window 2 is asked for: {places:?}"
    );
}

#[test]
fn step_slides_holds_zero_step_while_tucking_waits_with_animation_off() {
    use crate::ecs::ease::SlideEase;
    use crate::ecs::shared_edge::Slide;
    use crate::manager::Window;

    const FAST_APP: crate::platform::Pid = 2;
    let log = Rc::new(RefCell::new(Screen::default()));
    let mut harness = TestHarness::new()
        .with_config(animated())
        .with_display(EXT_DISPLAY_ID, LEFT, vec![EXT_WORKSPACE_ID])
        .with_app(FAST_APP, "fast", "FastApp", |_| {});
    harness.mock_state.queue_writes(TEST_PROCESS_ID);
    for (id, width) in (0..).zip([600, 900, 400]) {
        let pid = if id == 0 { TEST_PROCESS_ID } else { FAST_APP };
        let frame = IRect::new(0, 0, width, TEST_WINDOW_HEIGHT);
        let window = harness
            .mock_state
            .spawn_window(pid, TEST_WORKSPACE_ID, id, frame);
        harness.existed_at_launch([id]);
        harness
            .world()
            .trigger(crate::ecs::SpawnWindowTrigger(vec![window]));
    }
    harness
        .world()
        .insert_non_send(SliceScreenHandle(Box::new(RecordingScreen(log.clone()))));
    harness.run(vec![
        Event::MenuOpened { window_id: 0 },
        command(Operation::Focus(Direction::First)),
    ]);
    for _ in 0..100 {
        queued_frame(&mut harness, true);
    }
    assert!(
        in_view(harness.mock_state.ax_frame(0)),
        "window 0 rests in view"
    );

    harness.mock_state.hold_writes(TEST_PROCESS_ID);
    harness
        .world()
        .write_message(command(Operation::Focus(Direction::East)));
    for _ in 0..10 {
        queued_frame(&mut harness, false);
        if !asks_for(&log, 0).is_empty() {
            let ask = last_ask(&log, 0);
            arrive(&mut harness, 0, ask, Ok(photo(7)));
            queued_frame(&mut harness, false);
            break;
        }
    }

    let tucking_now = harness
        .world()
        .query::<(&Window, &Slide)>()
        .iter(harness.world())
        .any(|(w, s)| w.id() == 0 && matches!(s, Slide::Tucking { .. }) && w.write_pending());
    assert!(
        tucking_now,
        "window 0 enters Slide::Tucking with pending write"
    );

    // Disable animation while Slide::Tucking still waits on window 0's pending write.
    *harness.world().resource_mut::<Config>() = switch(true);
    queued_frame(&mut harness, false);

    let step = harness
        .world()
        .query::<(&Window, &Slide, &SlideEase)>()
        .iter(harness.world())
        .find(|(w, _, _)| w.id() == 0)
        .map(|(_, s, ease)| {
            assert!(
                matches!(s, Slide::Tucking { .. }),
                "stays in Slide::Tucking while waiting: {s:?}"
            );
            ease.0.t()
        })
        .expect("window 0 keeps SlideEase while waiting");
    assert_eq!(
        step, 0.0,
        "step_slides holds zero step while Slide::Tucking waits with animation off"
    );

    harness.mock_state.release_writes(TEST_PROCESS_ID);
    for _ in 0..100 {
        queued_frame(&mut harness, true);
    }
    assert!(
        !in_view(harness.mock_state.ax_frame(0)),
        "window 0 finishes tucking once writes release"
    );
}

#[test]
fn leaving_to_tucking_eases_photo_from_rest_after_edge_wait() {
    use crate::ecs::shared_edge::Slide;
    use crate::manager::Window;

    let log = Rc::new(RefCell::new(Screen::default()));
    let mut harness = TestHarness::new().with_config(animated()).with_display(
        EXT_DISPLAY_ID,
        LEFT,
        vec![EXT_WORKSPACE_ID],
    );
    for (id, width) in (0..).zip([600, 900, 400]) {
        let frame = IRect::new(0, 0, width, TEST_WINDOW_HEIGHT);
        let window = harness
            .mock_state
            .spawn_window(TEST_PROCESS_ID, TEST_WORKSPACE_ID, id, frame);
        harness.existed_at_launch([id]);
        harness
            .world()
            .trigger(crate::ecs::SpawnWindowTrigger(vec![window]));
    }
    harness
        .world()
        .insert_non_send(SliceScreenHandle(Box::new(RecordingScreen(log.clone()))));
    harness.run(vec![
        Event::MenuOpened { window_id: 0 },
        command(Operation::Focus(Direction::First)),
    ]);
    for _ in 0..100 {
        harness.advance(Duration::from_millis(20));
    }

    harness
        .world()
        .write_message(command(Operation::Focus(Direction::East)));
    // Wait longer than the ~237 ms slide ease while withholding window 0's photo
    // while window 0 stays in Slide::Leaving.
    for _ in 0..18 {
        harness.advance(Duration::from_millis(20));
    }
    let still_leaving = harness
        .world()
        .query::<(&Window, &Slide)>()
        .iter(harness.world())
        .find(|(w, _)| w.id() == 0)
        .is_some_and(|(_, s)| matches!(s, Slide::Leaving { .. }));
    assert!(
        still_leaving,
        "window 0 stays in Slide::Leaving before photo arrives"
    );

    let ask = last_ask(&log, 0);
    arrive(&mut harness, 0, ask, Ok(photo(7)));

    let mut tuck_xs = Vec::new();
    for _ in 0..20 {
        harness.advance(Duration::from_millis(20));
        if let Some(photo_rect) = panel_photo(&log, 0)
            && tuck_xs.last().copied() != Some(photo_rect.max.x)
        {
            tuck_xs.push(photo_rect.max.x);
        }
    }
    assert!(
        tuck_xs.len() >= 3,
        "Leaving -> Tucking eases the photo across multiple frames after edge wait: {tuck_xs:?}"
    );
}

#[test]
fn moving_photo_held_by_pacing_eases_after_hold_releases() {
    use crate::ecs::shared_edge::Slide;
    use crate::manager::Window;

    const FAST_APP: crate::platform::Pid = 2;
    let faster: Config = (
        MainOptions {
            shared_edge_slices: Some(true),
            // ~166 ms curve finishes well inside the 250 ms pacing LANDING_TIMEOUT.
            animation_speed: Some(20.0),
            ..MainOptions::default()
        },
        vec![],
    )
        .into();
    let log = Rc::new(RefCell::new(Screen::default()));
    let mut harness = TestHarness::new()
        .with_config(faster)
        .with_display(EXT_DISPLAY_ID, RIGHT, vec![EXT_WORKSPACE_ID])
        .with_app(FAST_APP, "fast", "FastApp", |_| {});
    harness.mock_state.queue_writes(TEST_PROCESS_ID);
    for (id, width) in (0..).zip([200, 400, 424, 200, 200]) {
        let pid = if id == 1 { TEST_PROCESS_ID } else { FAST_APP };
        let frame = IRect::new(0, 0, width, TEST_WINDOW_HEIGHT);
        let window = harness
            .mock_state
            .spawn_window(pid, TEST_WORKSPACE_ID, id, frame);
        harness.existed_at_launch([id]);
        harness
            .world()
            .trigger(crate::ecs::SpawnWindowTrigger(vec![window]));
    }
    harness
        .world()
        .insert_non_send(SliceScreenHandle(Box::new(RecordingScreen(log.clone()))));
    harness.run(vec![
        Event::MenuOpened { window_id: 0 },
        command(Operation::Focus(Direction::First)),
    ]);
    for _ in 0..100 {
        queued_frame(&mut harness, true);
    }
    paint_asked(&mut harness, &log, &[3]);

    // Slide window 3 left into view and push slow window 1 past x = 0, then hold
    // window 1 and reverse rightward toward Nth(1) for ~200 ms (> 166 ms ease
    // duration, < 250 ms LANDING_TIMEOUT) so pacing holds window 2's
    // RepositionMarker and window 3's Slide::Moving below x = 824.
    harness
        .world()
        .write_message(command(Operation::Focus(Direction::Last)));
    for _ in 0..5 {
        queued_frame(&mut harness, true);
    }
    harness.mock_state.hold_writes(TEST_PROCESS_ID);
    harness
        .world()
        .write_message(command(Operation::Focus(Direction::Nth(1))));
    for _ in 0..10 {
        queued_frame(&mut harness, false);
    }
    let held_moving = harness
        .world()
        .query::<(&Window, &Slide)>()
        .iter(harness.world())
        .find(|(w, _)| w.id() == 3)
        .is_some_and(|(_, s)| matches!(s, Slide::Moving { at, .. } if at.x < 824));
    assert!(
        held_moving,
        "window 3 remains in Slide::Moving short of x = 824 while held"
    );

    harness.mock_state.release_writes(TEST_PROCESS_ID);
    let mut move_xs = Vec::new();
    for _ in 0..20 {
        queued_frame(&mut harness, true);
        if let Some(rect) = panel_photo(&log, 3)
            && move_xs.last().copied() != Some(rect.min.x)
        {
            move_xs.push(rect.min.x);
        }
    }
    assert!(
        move_xs.len() >= 3,
        "Slide::Moving eases smoothly once pacing hold releases: {move_xs:?}"
    );
}

/// On a 1x external monitor beside a 2x Retina built-in display with
/// `shared_edge_slices = true`, a column sliding rightward across the shared
/// edge must stop and hand off to its photo before crossing the 2x
/// backing-pixel boundary (`x = -709` for a 988x1050 column at `y = -382`),
/// rather than sliding the real window to `-657` where macOS flips its
/// `NSWindow.screen`.
#[test]
fn a_1x_window_sliding_toward_a_2x_neighbor_tucks_at_the_backing_pixel_boundary() {
    let external = IRect::new(-1920, -412, 0, 668);
    let builtin = IRect::new(0, 0, 1470, 956);
    let log = ScreenLog::default();
    let mut harness = TestHarness::new()
        .with_config(animated())
        .with_display(EXT_DISPLAY_ID, external, vec![EXT_WORKSPACE_ID])
        .with_display_scale(EXT_DISPLAY_ID, 1.0)
        .with_display(TEST_DISPLAY_ID, builtin, vec![TEST_WORKSPACE_ID])
        .with_display_scale(TEST_DISPLAY_ID, 2.0)
        .with_workspace_window(10, EXT_WORKSPACE_ID, |window| {
            window.frame = IRect::new(-1920, -382, -1920 + 1263, 668);
        })
        .with_workspace_window(11, EXT_WORKSPACE_ID, |window| {
            window.frame = IRect::new(-988, -382, 0, 668);
        });
    harness
        .world()
        .insert_non_send(SliceScreenHandle(Box::new(RecordingScreen(log.clone()))));
    harness.mock_state.os_activate_display(EXT_DISPLAY_ID);
    harness.run(vec![
        Event::MenuOpened { window_id: 11 },
        command(Operation::Focus(Direction::Last)),
    ]);
    harness.advance(SETTLE);
    let os_frame = |harness: &TestHarness, id: WinID| {
        let mut frame = None;
        harness
            .mock_state
            .update_window(id, |window| frame = Some(window.frame));
        frame.expect("window exists")
    };
    assert_eq!(os_frame(&harness, 11).min.x, -988);

    // Focus column 0 (Beeper) so column 1 (Music, 988 pt wide) slides rightward
    // toward target x = -657, which crosses the 2x backing-pixel boundary.
    harness
        .world()
        .write_message(command(Operation::Focus(Direction::First)));

    let mut max_live_x = i32::MIN;
    let mut saw_tucking = false;
    for _ in 0..80 {
        harness.advance(Duration::from_millis(16));
        paint_asked(&mut harness, &log, &[11]);
        let current = os_frame(&harness, 11);
        if current.min.y < external.max.y - 50 {
            max_live_x = max_live_x.max(current.min.x);
        }
        let sliding = harness
            .world()
            .query::<(&Window, &crate::ecs::shared_edge::Slide)>()
            .iter(harness.world())
            .find(|(w, _)| w.id() == 11)
            .map(|(_, s)| *s);
        if matches!(
            sliding,
            Some(crate::ecs::shared_edge::Slide::Tucking { .. })
        ) {
            saw_tucking = true;
        }
    }

    assert!(
        max_live_x > -988 && max_live_x <= -710,
        "real 1x window must slide toward and stop at or left of x = -710 (before the x = -709 2x backing-pixel flip boundary): max_live_x={max_live_x}"
    );
    assert!(
        saw_tucking || panel_photo(&log, 11).is_some(),
        "expected column 11 to hand off to its EdgeSlice photo when crossing the 2x boundary"
    );
    let final_frame = os_frame(&harness, 11);
    assert!(
        final_frame.intersect(builtin).is_empty(),
        "final tucked frame must stay clear of 2x built-in display: {final_frame:?}"
    );
    let photo =
        panel_photo(&log, 11).expect("EdgeSlice photo panel must remain shown on display 3");
    assert_eq!(photo.max.x, external.max.x);
    assert!(photo.width() > 600);
}
