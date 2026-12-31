use std::time::Duration;

use super::super::overview::set_overview_open;
use super::*;
use crate::ecs::overview::Input;
use crate::test_support::{SplitMix64, prop_multiplier, prop_seed};

const STRIP_3: GestureSettings = GestureSettings {
    strip: Some(3),
    vertical: false,
    overview: Some(4),
    overview_open: false,
};
const STRIP_4: GestureSettings = GestureSettings {
    strip: Some(4),
    vertical: false,
    overview: Some(3),
    overview_open: false,
};

/// A phase of a scroll that goes on.
const CHANGED: i64 = 2;
/// A phase of momentum that goes on.
const COASTS: i64 = 2;

struct Finger {
    id: u32,
    /// Where it is, in mm.
    x: f64,
    y: f64,
    rests: bool,
    reported: bool,
}

/// A trackpad of 127 by 85 mm, and what Miri makes of the fingers on it.
struct Trackpad {
    gestures: Gestures<u32>,
    tap: OverviewTap,
    settings: GestureSettings,
    now: Instant,
    fingers: Vec<Finger>,
    lifted: bool,
    events: Vec<(Instant, Event)>,
}

impl Trackpad {
    fn new(settings: GestureSettings) -> Self {
        Self {
            gestures: Gestures::default(),
            tap: OverviewTap::default(),
            settings,
            now: Instant::now(),
            fingers: Vec::new(),
            lifted: false,
            events: Vec::new(),
        }
    }

    fn wait(&mut self, ms: u64) -> &mut Self {
        self.now += Duration::from_millis(ms);
        self
    }

    fn land(&mut self, ids: impl IntoIterator<Item = u32>) -> &mut Self {
        for id in ids {
            self.fingers.push(Finger {
                id,
                x: 60.0,
                y: 40.0,
                rests: false,
                reported: false,
            });
        }
        self
    }

    /// Moves the fingers `ids` to the left by `left` mm and up by `up` mm.
    fn slide(&mut self, ids: impl IntoIterator<Item = u32>, left: f64, up: f64) -> &mut Self {
        for id in ids {
            let finger = self.fingers.iter_mut().find(|finger| finger.id == id);
            let finger = finger.expect("a finger that touches");
            finger.x -= left;
            finger.y += up;
        }
        self
    }

    fn lift(&mut self, ids: impl IntoIterator<Item = u32>) -> &mut Self {
        for id in ids {
            self.fingers.retain(|finger| finger.id != id);
            self.lifted = true;
        }
        self
    }

    fn step(&mut self, input: GestureInput<u32>) -> bool {
        let (now, events) = (self.now, &mut self.events);
        self.gestures.step(
            input,
            &self.settings,
            &mut self.tap,
            now,
            |a, b| a == b,
            &mut |event| events.push((now, event)),
        )
    }

    /// macOS reports the fingers 8 ms after the last report. Returns whether
    /// Miri keeps the report from macOS and the apps.
    fn report(&mut self) -> bool {
        self.wait(8);
        let active = || self.fingers.iter().filter(|finger| !finger.rests);
        let frame = TouchFrame {
            touches: active()
                .map(|finger| SwipeSample {
                    identity: finger.id,
                    x: finger.x / 127.0,
                    y: finger.y / 84.666,
                    device_width_points: 360.0,
                    device_height_points: 240.0,
                })
                .collect(),
            resting: self.fingers.len() - active().count(),
            any_began: active().any(|finger| !finger.reported),
            all_began: !self.fingers.is_empty() && active().all(|finger| !finger.reported),
            any_lifted: std::mem::take(&mut self.lifted),
        };
        for finger in &mut self.fingers {
            finger.reported = true;
        }
        self.step(GestureInput::Touches(frame))
    }

    /// Slides the fingers `ids` in `steps` reports. Returns whether Miri kept
    /// any of the reports.
    fn swipe(&mut self, ids: std::ops::Range<u32>, (left, up): (f64, f64), steps: u32) -> bool {
        let step = |mm| mm / f64::from(steps);
        (0..steps).fold(false, |kept, _| {
            self.slide(ids.clone(), step(left), step(up)).report() || kept
        })
    }

    /// macOS says that every finger is gone, whether or not that is true.
    fn report_gone(&mut self) -> &mut Self {
        self.step(GestureInput::Ended { cancelled: false });
        for finger in &mut self.fingers {
            finger.reported = false;
        }
        self
    }

    /// Every finger leaves, and macOS says so.
    fn leave(&mut self) -> &mut Self {
        self.fingers.clear();
        self.wait(8).report_gone()
    }

    /// A trackpad scroll that macOS sends now.
    fn scroll(&mut self, phase: i64, momentum: i64) -> Option<ScrollClaim> {
        let scroll = ScrollSample {
            continuous: true,
            phase,
            momentum,
        };
        self.gestures.scroll(scroll, self.now)
    }

    /// How far the swipes have moved the strip, and whether one still holds it.
    fn strip(&self) -> (f64, bool) {
        let (mut kept, mut last, mut held) = (0.0, 0.0, false);
        let mut lifted_at = None;
        for (at, event) in &self.events {
            match event {
                Event::TouchpadDown => {
                    assert!(!held, "a swipe began inside a swipe: {:?}", self.events);
                    held = true;
                    if lifted_at.is_none_or(|lifted| *at - lifted > SWIPE_RETOUCH_WINDOW) {
                        kept += last;
                        last = 0.0;
                    }
                }
                Event::Swipe { delta, .. } | Event::VerticalSwipe { delta, .. } => {
                    assert!(held, "a swipe without a start: {:?}", self.events);
                    last += delta;
                }
                Event::TouchpadUp => {
                    assert!(held, "a lift without a start: {:?}", self.events);
                    held = false;
                    lifted_at = Some(*at);
                }
                Event::SwipeCancel => {
                    held = false;
                    last = 0.0;
                }
                Event::Overview(_) => {}
                other => panic!("a gesture made {other:?}"),
            }
        }
        (kept + last, held)
    }

    #[track_caller]
    fn assert_strip_did_not_move(&self, what: &str) {
        assert_eq!(self.strip(), (0.0, false), "{what}: {:?}", self.events);
    }

    #[track_caller]
    fn assert_strip_moved_left(&self, what: &str) {
        let (moved, held) = self.strip();
        assert!(moved > 0.0 && !held, "{what}: {:?}", self.events);
    }

    /// How often a swipe asked to open or close the overview. It asks again
    /// as it goes on, until the overview has done it.
    fn overview_inputs(&self) -> usize {
        self.events
            .iter()
            .filter(|(_, event)| matches!(event, Event::Overview(_)))
            .count()
    }
}

/// `tail_becomes_a_strip_swipe`: the last fingers to lift still glide.
#[test]
fn the_last_three_of_four_fingers_do_not_move_the_strip() {
    // How far the four go together before one lifts, and how far the slowest.
    for (four, slowest) in [(0.0, 0.0), (1.5, 1.5), (3.0, 3.0), (12.0, 12.0), (8.5, 1.5)] {
        for overview in [Some(4), None] {
            let mut pad = Trackpad::new(GestureSettings {
                overview,
                ..STRIP_3
            });
            pad.land(0..4).report();
            pad.slide(0..3, four, 0.0).slide([3], slowest, 0.0).report();
            pad.lift([3]);
            pad.swipe(0..3, (20.0, 0.0), 6);
            pad.leave();
            pad.assert_strip_did_not_move(&format!("{four} mm, {slowest} mm, {overview:?}"));
        }
    }
}

/// The same after a four-finger swipe that opened the overview and closed it.
#[test]
fn the_last_fingers_of_an_overview_swipe_do_not_move_the_strip() {
    let mut pad = Trackpad::new(STRIP_3);
    pad.land(0..4).report();
    pad.swipe(0..4, (0.0, 12.0), 4);
    assert!(pad.overview_inputs() > 0);
    pad.lift([0]);
    pad.swipe(1..4, (20.0, 0.0), 6);
    pad.leave();
    pad.assert_strip_did_not_move("after an overview swipe");
}

/// `flicker_starts_a_new_swipe`: near its edge, the trackpad loses fingers for
/// 1 to 14 ms (miri#494).
#[test]
fn four_fingers_that_the_trackpad_loses_for_a_moment_stay_four() {
    for back in [3, 4] {
        for gone in [1, 14, 30] {
            let mut pad = Trackpad::new(STRIP_3);
            pad.land(0..4).report();
            pad.swipe(0..4, (6.0, 0.0), 3);
            pad.report_gone().wait(gone);
            pad.lift(back..4);
            pad.swipe(0..3, (20.0, 0.0), 6);
            pad.leave();
            pad.assert_strip_did_not_move(&format!("{back} back after {gone} ms"));
        }
    }
}

/// `late_finger_keeps_the_strip_pulled`: three fingers land first and already
/// pull the strip when the fourth arrives, however long that takes.
#[test]
fn a_late_fourth_finger_gives_the_strip_back() {
    for pulled_for in [1, 60] {
        // How far the fourth finger still goes with the others.
        for together in [1.2, 3.0, 20.0] {
            for all_lift_at_once in [true, false] {
                let mut pad = Trackpad::new(STRIP_3);
                pad.land(0..3).report();
                pad.swipe(0..3, (3.0, 0.0), 2);
                pad.swipe(0..3, (0.1 * f64::from(pulled_for), 0.0), pulled_for);
                assert!(pad.strip().1, "three fingers pull the strip");
                pad.land([3]).report();
                pad.swipe(0..4, (together, 0.0), 3);
                if !all_lift_at_once {
                    pad.lift([3]);
                    pad.swipe(0..3, (10.0, 0.0), 3);
                }
                pad.leave();
                pad.assert_strip_did_not_move(&format!("{pulled_for} frames, {together} mm"));
            }
        }
    }
}

/// The trackpad loses three fingers and finds four, so the swipe had already
/// ended when the fourth finger showed.
#[test]
fn a_fourth_finger_after_a_flicker_gives_the_strip_back() {
    for more in [0.0, 1.0, 10.0] {
        let mut pad = Trackpad::new(STRIP_3);
        pad.land(0..3).report();
        pad.swipe(0..3, (6.0, 0.0), 3);
        pad.report_gone();
        pad.land([3]);
        pad.swipe(0..4, (more, 0.0), 2);
        pad.leave();
        pad.assert_strip_did_not_move(&format!("{more} mm with four"));
    }
}

/// A finger that lags behind the other three holds the strip still, instead of
/// moving it and giving it back.
#[test]
fn a_lagging_fourth_finger_does_not_pull_the_strip_first() {
    let mut pad = Trackpad::new(STRIP_3);
    pad.land(0..4).report();
    pad.slide(0..3, 2.5, 0.0).slide([3], 0.45, 0.0).report();
    pad.slide(0..3, 2.5, 0.0).slide([3], 2.0, 0.0).report();
    pad.leave();
    assert!(pad.events.is_empty(), "{:?}", pad.events);
}

/// `momentum_moves_the_strip`: macOS turns a four-finger swipe into a scroll,
/// with momentum after it. Miri never acts on one, and nobody gets it when
/// Miri used the swipe.
#[test]
fn the_scroll_of_a_four_finger_swipe_is_not_for_miri() {
    let sideways = (12.0, 0.0);
    let up = (0.0, 12.0);
    for (landed, swipe, claim) in [
        (4, sideways, ScrollClaim::NotMiri),
        (3, sideways, ScrollClaim::Nobody),
        (4, up, ScrollClaim::Nobody),
    ] {
        let mut pad = Trackpad::new(STRIP_3);
        pad.land(0..landed).report();
        if landed == 3 {
            pad.swipe(0..3, (3.0, 0.0), 2);
        }
        pad.land(landed..4).report();
        pad.swipe(0..4, swipe, 4);
        assert_eq!(pad.scroll(CHANGED, 0), Some(claim), "during the swipe");
        // Fingers that hold still for a while are still the same swipe.
        pad.wait(400);
        assert_eq!(pad.scroll(CHANGED, 0), Some(claim), "after a pause");
        pad.lift([0]).report();
        pad.lift([1, 2]).report();
        pad.leave();
        pad.wait(16);
        assert_eq!(pad.scroll(4, 0), Some(claim), "its end");
        for _ in 0..150 {
            pad.wait(16);
            assert_eq!(pad.scroll(0, COASTS), Some(claim), "its momentum");
        }
        assert_eq!(pad.scroll(0, CG_MOMENTUM_PHASE_END), Some(claim));
        pad.wait(16);
        assert_eq!(pad.scroll(CG_SCROLL_PHASE_BEGAN, 0), None, "a new scroll");
        assert_eq!(pad.scroll(0, COASTS), None, "and its momentum");
    }
}

/// The settings change on the way: the overview that the swipe opened covers
/// the strip, or the strip swipe is off. The momentum still belongs to it.
#[test]
fn an_open_overview_keeps_the_claim_on_the_momentum() {
    let mut pad = Trackpad::new(STRIP_3);
    pad.land(0..4).report();
    pad.swipe(0..4, (0.0, 12.0), 4);
    pad.settings.overview_open = true;
    pad.lift(0..3).report();
    pad.leave();
    pad.wait(6);
    assert_eq!(pad.scroll(0, 1), Some(ScrollClaim::Nobody));

    let mut pad = Trackpad::new(GestureSettings {
        strip: None,
        ..STRIP_3
    });
    pad.land(0..4).report();
    pad.swipe(0..4, (0.0, 12.0), 4);
    pad.leave();
    pad.wait(6);
    assert_eq!(pad.scroll(0, 1), Some(ScrollClaim::Nobody));
}

/// `three_fingers_wait_forever`: the strip follows from the first 2.2 mm, also
/// with a palm on the trackpad.
#[test]
fn three_fingers_move_the_strip_at_once() {
    let mut pad = Trackpad::new(STRIP_3);
    pad.land(0..3).report();
    pad.slide(0..3, 2.5, 0.0);
    assert!(pad.report(), "Miri keeps the swipe from the apps");
    assert!(pad.strip().1);
    pad.leave();
    pad.assert_strip_moved_left("three fingers");
}

#[test]
fn a_palm_does_not_block_three_fingers() {
    for (what, creep) in [("still", 0.0), ("creeps", 0.3), ("rolls", 0.7)] {
        for leaves in [true, false] {
            let mut pad = Trackpad::new(STRIP_3);
            pad.land([9]).report();
            pad.wait(500);
            pad.land(0..3).report();
            pad.slide([9], creep, 0.0);
            pad.swipe(0..3, (12.0, 0.0), 6);
            assert!(pad.strip().1, "a palm that {what}");
            if leaves {
                pad.lift([9]);
                pad.swipe(0..3, (5.0, 0.0), 2);
            }
            pad.lift(0..3).report();
            pad.leave();
            pad.assert_strip_moved_left(what);
        }
    }
}

/// macOS first counts a palm as a finger, and then says that it rests.
#[test]
fn a_contact_that_turns_out_to_rest_is_no_fourth_finger() {
    let mut pad = Trackpad::new(STRIP_3);
    pad.land(0..4).report();
    pad.fingers[3].rests = true;
    pad.report();
    pad.swipe(0..3, (12.0, 0.0), 4);
    pad.leave();
    pad.assert_strip_moved_left("a resting contact");
}

/// But one that has moved with the others was a finger.
#[test]
fn a_finger_that_rests_after_a_swipe_was_a_fourth_finger() {
    let mut pad = Trackpad::new(STRIP_3);
    pad.land(0..4).report();
    pad.swipe(0..4, (6.0, 0.0), 3);
    pad.fingers[3].rests = true;
    pad.swipe(0..3, (12.0, 0.0), 4);
    pad.leave();
    pad.assert_strip_did_not_move("a finger that rests at the end");
}

/// `waits_for_the_lift_report`: macOS never reports that a hand lifted. The
/// next one starts from nothing.
#[test]
fn a_hand_whose_lift_was_never_reported_does_not_count_for_the_next() {
    for before in [3, 4] {
        let mut pad = Trackpad::new(STRIP_3);
        pad.land(0..before).report();
        pad.swipe(0..before, (12.0, 0.0), 4);
        pad.fingers.clear();
        pad.wait(700);
        let (moved, _) = pad.strip();
        pad.land(10..13).report();
        assert!(!pad.strip().1, "the last swipe of {before} has ended");
        pad.swipe(10..13, (12.0, 0.0), 4);
        pad.leave();
        let (now, held) = pad.strip();
        assert!(now > moved && !held, "after {before}: {:?}", pad.events);
    }
}

/// Four fingers do nothing in Miri while no setting gives them something to
/// do, and macOS gets every event of theirs.
#[test]
fn macos_gets_four_fingers_that_miri_does_not_use() {
    for (overview, swipe) in [
        (None, (12.0, 0.0)),
        (None, (0.0, 12.0)),
        (Some(4), (12.0, 0.0)),
    ] {
        let mut pad = Trackpad::new(GestureSettings {
            overview,
            ..STRIP_3
        });
        assert!(!pad.land(0..4).report());
        assert!(!pad.swipe(0..4, swipe, 4));
        assert!(!pad.lift([0]).report());
        assert!(!pad.lift([1]).report());
        pad.leave();
        assert!(pad.events.is_empty(), "{:?}", pad.events);
    }
}

/// With the strip swipe set to four fingers, four move the strip and three do
/// not, before or after.
#[test]
fn four_fingers_move_the_strip_when_the_user_chose_four() {
    let mut pad = Trackpad::new(STRIP_4);
    pad.land(0..3).report();
    pad.swipe(0..3, (12.0, 0.0), 4);
    pad.assert_strip_did_not_move("three fingers");
    pad.leave().wait(300);

    pad.land(0..4).report();
    pad.swipe(0..4, (12.0, 0.0), 4);
    assert!(pad.strip().1);
    pad.lift([3]).report();
    let (moved, held) = pad.strip();
    assert!(moved > 0.0 && !held);
    pad.swipe(0..3, (12.0, 0.0), 4);
    pad.leave();
    assert_eq!(pad.strip(), (moved, false), "the last three do nothing");
}

/// The overview keeps its swipe with three fingers and with four.
#[test]
fn the_overview_swipe_still_opens_and_picks() {
    for (settings, fingers) in [(STRIP_3, 4), (STRIP_4, 3)] {
        let mut pad = Trackpad::new(settings);
        pad.land(0..fingers).report();
        assert!(pad.swipe(0..fingers, (0.0, 12.0), 4));
        assert!(matches!(
            pad.events.as_slice(),
            [(_, Event::Overview(Input::Open)), ..]
        ));
        pad.leave().wait(300);

        set_overview_open(true);
        pad.settings.overview_open = true;
        pad.events.clear();
        pad.land(0..fingers).report();
        pad.swipe(0..fingers, (0.0, -12.0), 4);
        set_overview_open(false);
        assert!(matches!(
            pad.events.as_slice(),
            [(_, Event::Overview(Input::Pick)), ..]
        ));
    }
}

/// The overview swipe takes the strip back that three of its fingers pulled.
#[test]
fn an_overview_swipe_gives_the_strip_back() {
    let mut pad = Trackpad::new(STRIP_3);
    pad.land(0..3).report();
    pad.swipe(0..3, (3.0, 0.0), 2);
    assert!(pad.strip().1);
    pad.land([3]).report();
    pad.swipe(0..4, (0.0, 14.0), 5);
    pad.leave();
    assert!(pad.overview_inputs() > 0);
    pad.assert_strip_did_not_move("an overview swipe");
}

/// From the trackpad to the windows: they follow three fingers and rest on the
/// next one, and they are back where they were after four, with the same focus.
#[test]
fn windows_follow_three_fingers_and_never_four() {
    use crate::tests::TestHarness;
    use crate::tests::window_x;

    let config = Config::try_from(
        "[options]\nauto_center = false\nanimation_speed = 14.0\n[swipe.gesture]\nfingers_count = 3\nwindow_landing = true\nhaptics = false\n[bindings]\n",
    )
    .expect("valid config");
    for fingers in [3, 4] {
        let mut pad = Trackpad::new(STRIP_3);
        pad.land(0..3).report();
        pad.swipe(0..3, (12.0, 0.0), 8);
        pad.land(3..fingers).report();
        pad.swipe(0..fingers, (30.0, 0.0), 12);
        pad.lift([0]).report();
        pad.swipe(1..fingers, (5.0, 0.0), 2);
        pad.leave();

        let mut harness = TestHarness::new()
            .with_config(config.clone())
            .with_windows(4);
        harness.settle();
        crate::assert_focused!(harness.world(), 0);
        let before = window_x(harness.world(), 0);
        let mut moved = false;
        let mut last = pad.events[0].0;
        for (at, event) in std::mem::take(&mut pad.events) {
            harness.advance(at.duration_since(last));
            last = at;
            moved |= window_x(harness.world(), 0) != before;
            harness.world().write_message(event);
        }
        assert!(moved, "the strip follows the first three fingers");
        harness.advance(Duration::from_secs(2));
        let world = harness.world();
        let scrolls = world.query::<&crate::ecs::Scrolling>().iter(world).count();
        assert_eq!(scrolls, 0, "the strip rests");
        if fingers == 4 {
            assert_eq!(window_x(harness.world(), 0), before);
            crate::assert_focused!(harness.world(), 0);
        } else {
            crate::assert_focused!(harness.world(), 1);
        }
    }
}

/// Two traces from Sam's trackpad, with the native four-finger gestures of
/// macOS off.
#[test]
fn recorded_four_finger_swipes_leave_the_strip_alone() {
    let at = |pad: &mut Trackpad, id: u32, x: f64, y: f64| {
        pad.land([id]);
        let finger = pad.fingers.last_mut().expect("just landed");
        (finger.x, finger.y) = (x * 127.0, y * 84.666);
    };
    // Sideways in the open overview, with one finger that lifts last, and 30
    // frames of momentum.
    let mut pad = Trackpad::new(GestureSettings {
        overview_open: true,
        ..STRIP_3
    });
    for (id, x, y) in [
        (0, 0.40, 0.12),
        (1, 0.37, 0.38),
        (2, 0.51, 0.55),
        (3, 0.68, 0.60),
    ] {
        at(&mut pad, id, x, y);
    }
    pad.report();
    pad.wait(8);
    assert!(pad.scroll(CG_SCROLL_PHASE_BEGAN, 0).is_some());
    pad.swipe(0..4, (-8.0, 0.0), 1);
    pad.wait(8).lift([0]).report();
    pad.lift([1, 2]).report();
    pad.leave();
    for step in 0..30 {
        pad.wait(8);
        let phase = match step {
            0 => 1,
            29 => CG_MOMENTUM_PHASE_END,
            _ => COASTS,
        };
        assert!(pad.scroll(0, phase).is_some(), "frame {step} pans");
    }
    pad.wait(200);
    assert_eq!(pad.scroll(CG_SCROLL_PHASE_BEGAN, 0), None);
    pad.assert_strip_did_not_move("in the overview");

    // Three fingers pull the strip for 32 ms before the thumb lands.
    let mut pad = Trackpad::new(STRIP_3);
    for (id, x, y) in [(1, 0.37, 0.38), (2, 0.51, 0.55), (3, 0.68, 0.60)] {
        at(&mut pad, id, x, y);
    }
    pad.report();
    pad.wait(16);
    assert!(pad.swipe(1..4, (-3.0, 0.0), 1), "the strip follows three");
    pad.slide(1..4, -1.0, 0.0);
    at(&mut pad, 0, 0.40, 0.12);
    pad.report();
    pad.wait(8);
    pad.slide(1..4, -10.0, 0.0).slide([0], -2.5, 0.0).report();
    pad.lift([0]).report();
    pad.leave();
    pad.wait(16);
    assert_eq!(pad.scroll(0, 1), Some(ScrollClaim::Nobody));
    pad.assert_strip_did_not_move("a late thumb");
}

/// The end of a strip swipe that lifted at once. Returns the pad 0 ms later.
fn after_a_strip_swipe() -> Trackpad {
    let mut pad = Trackpad::new(STRIP_3);
    pad.land(0..3).report();
    pad.swipe(0..3, (12.0, 0.0), 4);
    pad.leave();
    pad
}

#[test]
fn a_strip_swipe_keeps_its_scroll_and_momentum() {
    let mut pad = after_a_strip_swipe();
    let wheel = ScrollSample {
        continuous: false,
        phase: 0,
        momentum: 0,
    };
    let now = pad.now;
    assert_eq!(pad.gestures.scroll(wheel, now), None, "a mouse wheel");

    let nobody = Some(ScrollClaim::Nobody);
    pad.wait(50);
    assert_eq!(pad.scroll(CG_SCROLL_PHASE_BEGAN, 0), nobody, "in the grace");
    pad.wait(100);
    assert_eq!(pad.scroll(CHANGED, 0), None, "after the grace");
    pad.wait(50);
    assert_eq!(pad.scroll(0, COASTS), nobody, "its momentum");
    pad.wait(50);
    assert_eq!(pad.scroll(CG_SCROLL_PHASE_BEGAN, 0), None, "a new scroll");
    pad.wait(150);
    assert_eq!(pad.scroll(0, COASTS), None, "momentum of the new scroll");

    let mut pad = after_a_strip_swipe();
    pad.wait(1250);
    assert_eq!(pad.scroll(0, COASTS), None, "momentum from something else");
}

#[test]
fn a_long_momentum_stays_with_its_swipe_until_it_ends() {
    let nobody = Some(ScrollClaim::Nobody);
    let mut pad = after_a_strip_swipe();
    pad.wait(200);
    assert_eq!(pad.scroll(0, COASTS), nobody);
    pad.wait(1050);
    assert_eq!(pad.scroll(0, COASTS), nobody);
    pad.wait(15);
    assert_eq!(pad.scroll(0, CG_MOMENTUM_PHASE_END), nobody);
    pad.wait(35);
    assert_eq!(pad.scroll(CG_SCROLL_PHASE_BEGAN, 0), None);

    // A new scroll cuts it short.
    let mut pad = after_a_strip_swipe();
    pad.wait(200);
    assert_eq!(pad.scroll(0, COASTS), nobody);
    pad.wait(1050);
    assert_eq!(pad.scroll(CG_SCROLL_PHASE_BEGAN, 0), None);
    assert_eq!(pad.scroll(0, COASTS), None);

    // macOS never reports its end.
    let mut pad = after_a_strip_swipe();
    pad.wait(200);
    assert_eq!(pad.scroll(0, COASTS), nobody);
    pad.now += GESTURE_MOMENTUM_MAX_SUPPRESS;
    assert_eq!(pad.scroll(0, COASTS), None);
}

/// One hand as a person moves it: it lands and lifts one finger after another,
/// stops now and then, and the trackpad loses it for a moment.
struct RandomHand<'a> {
    pad: &'a mut Trackpad,
    rng: &'a mut SplitMix64,
    ids: std::ops::Range<u32>,
    left: f64,
    /// Whether the trackpad still loses the hand for a moment.
    flickers: bool,
}

impl RandomHand<'_> {
    fn below(&mut self, n: u64) -> u64 {
        self.rng.next_u64() % n
    }

    /// One report, or two with a gap in which macOS says that all are gone.
    fn slide(&mut self, ids: std::ops::Range<u32>) {
        let many = ids.len() >= GESTURE_MINIMAL_FINGERS;
        for id in ids {
            // The fingers of one hand are not equally fast.
            let share = f64::from(u32::try_from(70 + self.below(41)).unwrap_or(100)) / 100.0;
            self.pad.slide([id], self.left * share, 0.0);
        }
        self.pad.report();
        match self.below(12) {
            0 if std::mem::take(&mut self.flickers) => {
                let gone = self.below(14);
                self.pad.report_gone().wait(gone);
            }
            1 if many => {
                let pause = self.below(400);
                self.pad.wait(pause);
            }
            2 => {
                self.pad.step(GestureInput::Empty);
            }
            _ => {}
        }
    }

    fn swipe(&mut self) {
        let ids = self.ids.clone();
        let mut landed = ids.start;
        while landed < ids.end {
            let more = 1 + u32::try_from(self.below(4)).unwrap_or(0);
            let next = (landed + more).min(ids.end);
            self.pad.land(landed..next).report();
            landed = next;
            if landed < ids.end {
                for _ in 0..self.below(12) {
                    self.slide(ids.start..landed);
                }
            }
        }
        // All of them go on together. Three go far enough to be a swipe on one
        // side of a flicker, and four only as far as one can feel.
        let together = if ids.len() > 3 { 4 } else { 16 };
        for _ in 0..together + self.below(16) {
            self.slide(ids.clone());
        }
        let mut last = ids.end;
        while last > ids.start {
            let fewer = 1 + u32::try_from(self.below(4)).unwrap_or(0);
            let next = last.saturating_sub(fewer).max(ids.start);
            self.pad.lift(next..last);
            last = next;
            for _ in 0..self.below(6) {
                self.slide(ids.start..last);
            }
        }
    }
}

/// Four fingers never move the strip, three do, and every swipe ends, whatever
/// the trackpad makes of the fingers.
#[test]
fn prop_three_fingers_move_the_strip_and_four_never_do() {
    let mut rng = SplitMix64::new(0x4F55_525F_4649_4E47 ^ prop_seed());
    for case in 0..(2_000 * prop_multiplier()) {
        let mut pad = Trackpad::new(GestureSettings {
            overview: (rng.next_u64() & 1 == 0).then_some(4),
            ..STRIP_3
        });
        let mut next_id = 0;
        for hand in 0..4 {
            let four = rng.next_u64() & 1 == 0;
            let palm = !four && rng.next_u64().is_multiple_of(3);
            let left = if rng.next_u64() & 1 == 0 { 0.6 } else { -0.6 };
            let ids = next_id..next_id + if four { 4 } else { 3 };
            next_id = ids.end + 1;
            if palm {
                pad.land([ids.end]).report();
                pad.wait(100);
            }
            let what = format!("case {case}, hand {hand}, four {four}, palm {palm}");
            let (before, _) = pad.strip();
            RandomHand {
                pad: &mut pad,
                rng: &mut rng,
                ids: ids.clone(),
                left,
                flickers: true,
            }
            .swipe();
            // Sometimes macOS forgets to say that the last ones are gone.
            if !rng.next_u64().is_multiple_of(4) {
                pad.report();
                pad.leave();
            }
            pad.fingers.clear();
            pad.lifted = false;
            if four {
                assert!(pad.scroll(0, COASTS).is_some(), "{what}: momentum");
            }
            pad.wait(60 + rng.next_u64() % 1000);
            pad.land([next_id]).report();
            pad.lift([next_id]).report();
            pad.leave().wait(200);
            next_id += 1;

            let (after, held) = pad.strip();
            assert!(!held, "{what}: the swipe goes on: {:?}", pad.events);
            let moved = after - before;
            if four {
                assert!(moved.abs() < 1e-9, "{what}: {moved}: {:?}", pad.events);
            } else {
                assert!(moved * left > 0.0, "{what}: {moved}: {:?}", pad.events);
            }
            assert_eq!(pad.scroll(CG_SCROLL_PHASE_BEGAN, 0), None, "{what}");
        }
    }
}
