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
    between_desktops: false,
};
const STRIP_4: GestureSettings = GestureSettings {
    strip: Some(4),
    vertical: false,
    overview: Some(3),
    overview_open: false,
    between_desktops: false,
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
}

/// A trackpad of 127 by 85 mm, and what Miri makes of the fingers on it.
struct Trackpad {
    gestures: Gestures<u32>,
    tap: OverviewTap,
    settings: GestureSettings,
    now: Instant,
    fingers: Vec<Finger>,
    lifted: bool,
    /// When each report came, and how many contacts it had.
    reports: Vec<(Instant, usize)>,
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
            reports: Vec::new(),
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
            });
        }
        self
    }

    /// A palm or a thumb lands beside the fingers.
    fn land_palm(&mut self, id: u32) -> &mut Self {
        self.land([id]);
        let palm = self.fingers.last_mut().expect("just landed");
        (palm.x, palm.y) = (20.0, 10.0);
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
        self.reports.push((self.now, self.fingers.len()));
        let frame = TouchFrame {
            touches: self
                .fingers
                .iter()
                .map(|finger| SwipeSample {
                    identity: finger.id,
                    x: finger.x / 127.0,
                    y: finger.y / 84.666,
                    device_width_points: 360.0,
                    device_height_points: 240.0,
                    resting: finger.rests,
                })
                .collect(),
            any_lifted: std::mem::take(&mut self.lifted),
        };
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
        self.gestures
            .scroll(scroll, self.settings.overview_open, self.now)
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
                    kept += last;
                    last = 0.0;
                }
                Event::TouchpadRetouch => {
                    assert!(!held, "a retouch inside a swipe: {:?}", self.events);
                    held = true;
                    // It waits for the fingers to move if more contacts than
                    // the swipe takes were back in time.
                    let in_time = |at: Instant| {
                        lifted_at.is_some_and(|lifted| {
                            at >= lifted && at.duration_since(lifted) <= RETOUCH_WINDOW
                        })
                    };
                    let more_back = self.reports.iter().any(|(at, contacts)| {
                        in_time(*at) && Some(*contacts) > self.settings.strip
                    });
                    assert!(in_time(*at) || more_back, "{:?}", self.events);
                }
                Event::Swipe { delta, .. } | Event::VerticalSwipe { delta, .. } => {
                    assert!(held, "a swipe without a start: {:?}", self.events);
                    last += delta;
                }
                Event::TouchpadUp | Event::TouchpadLost => {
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
    for (four, slowest) in [(0.3, 0.3), (1.5, 1.5), (3.0, 3.0), (12.0, 12.0), (8.5, 1.5)] {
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

/// Over an open overview with more than one desktop, a swipe to the side goes
/// one desktop on, however far it goes. Otherwise macOS gets it.
#[test]
fn a_swipe_to_the_side_goes_one_desktop_on_in_the_overview() {
    for (between_desktops, overview_open) in [(true, true), (false, true), (false, false)] {
        for left in [30.0, -30.0] {
            let what = format!("{between_desktops}, {overview_open}, {left} mm");
            let mut pad = Trackpad::new(GestureSettings {
                overview_open,
                between_desktops,
                ..STRIP_3
            });
            for _ in 0..2 {
                pad.land(0..4).report();
                assert_eq!(pad.swipe(0..4, (left, 2.0), 8), between_desktops, "{what}");
                pad.leave().wait(500);
            }
            let swipes = pad.events.iter().map(|(_, event)| match event {
                Event::Overview(Input::Swipe(way)) => way.signum(),
                other => panic!("{what}: {other:?}"),
            });
            let wanted = if between_desktops { 2 } else { 0 };
            let wanted = vec![left.signum(); wanted];
            assert_eq!(swipes.collect::<Vec<_>>(), wanted, "{what}");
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
    for more in [1.0, 10.0] {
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

/// The trackpad loses the hand for a moment and finds one contact more than the
/// swipe takes. Movement decides whether that one is a finger, as it does for
/// every other contact.
#[test]
fn one_contact_more_after_a_flicker_counts_only_if_it_moves() {
    for (settings, fingers) in STRIPS {
        for renamed in [false, true] {
            for there_before in [false, true] {
                for pause in [0, 500] {
                    let back = || {
                        let mut pad = Trackpad::new(settings);
                        pad.land(0..fingers).report();
                        pad.swipe(0..fingers, (30.0, 0.0), 8);
                        if there_before {
                            pad.land([fingers]).report();
                        }
                        pad.lose_all(false);
                        if !there_before {
                            pad.land([fingers]);
                        }
                        let first = if renamed {
                            pad.rename();
                            100
                        } else {
                            0
                        };
                        pad.report();
                        pad.wait(pause);
                        (pad, first)
                    };
                    let what = format!(
                        "{fingers}, renamed {renamed}, there before {there_before}, {pause} ms"
                    );
                    let downs = |pad: &Trackpad| pad.count(|e| matches!(e, Event::TouchpadDown));

                    let (mut pad, _) = back();
                    let (before, events) = (pad.strip(), pad.events.len());
                    assert!(before.0 > 0.0 && !before.1, "{what}: it stays");
                    pad.report();
                    pad.leave();
                    assert_eq!(pad.strip(), before, "{what}: nobody moves");
                    assert_eq!(pad.events.len(), events, "{what}: {:?}", pad.events);

                    let (mut pad, first) = back();
                    pad.swipe(first..first + fingers, (30.0, 0.0), 8);
                    assert!(pad.strip().0 > 1.5 * before.0, "{what}: it goes on");
                    assert_eq!(downs(&pad), 1, "{what}: the same swipe");
                    let mut later = pad;
                    later.swipe(first..first + fingers + 1, (20.0, 0.0), 8);
                    later.leave();
                    later.assert_strip_did_not_move(&format!("{what}: it moves later"));

                    let (mut pad, first) = back();
                    pad.swipe(first..first + fingers + 1, (2.0, 0.0), 2);
                    pad.leave();
                    pad.assert_strip_did_not_move(&format!("{what}: all move"));
                }
            }
        }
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
            pad.land_palm(9).report();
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
    assert_eq!(
        pad.gestures.scroll(wheel, false, now),
        None,
        "a mouse wheel"
    );

    let nobody = Some(ScrollClaim::Nobody);
    let mut pad = Trackpad::new(STRIP_3);
    pad.land(0..3).report();
    pad.swipe(0..3, (3.0, 0.0), 2);
    assert!(pad.strip().1);
    assert_eq!(pad.scroll(CG_SCROLL_PHASE_BEGAN, 0), nobody, "during it");
    pad.wait(2_000);
    assert_eq!(pad.scroll(CHANGED, 0), nobody, "after a pause");
    pad.lift([0]).report();
    pad.wait(300);
    assert_eq!(pad.scroll(CHANGED, 0), nobody, "with two that are left");
    pad.leave();
    assert_eq!(pad.scroll(CG_SCROLL_PHASE_ENDED, 0), nobody);
    assert_eq!(pad.scroll(0, CG_MOMENTUM_PHASE_BEGIN), nobody);
    for _ in 0..40 {
        pad.wait(100);
        assert_eq!(pad.scroll(0, COASTS), nobody, "its momentum");
    }
    assert_eq!(pad.scroll(0, CG_MOMENTUM_PHASE_END), nobody);
}

/// A scroll with two fingers, from its begin to the end of its momentum.
const WHOLE_SCROLL: [(i64, i64); 7] = [
    (CG_SCROLL_PHASE_BEGAN, 0),
    (CHANGED, 0),
    (CHANGED, 0),
    (CG_SCROLL_PHASE_ENDED, 0),
    (0, CG_MOMENTUM_PHASE_BEGIN),
    (0, COASTS),
    (0, CG_MOMENTUM_PHASE_END),
];

/// Two fingers scroll in an app, which must see all of it.
#[track_caller]
fn assert_app_gets_a_whole_scroll(pad: &mut Trackpad, ids: [u32; 2], what: &str) {
    for (step, (phase, momentum)) in WHOLE_SCROLL.into_iter().enumerate() {
        match step {
            0 => {
                pad.land(ids).report();
            }
            1..3 => {
                pad.slide(ids, 0.0, 2.0).report();
            }
            3 => {
                pad.lift(ids).report();
                if pad.fingers.is_empty() {
                    pad.leave();
                }
            }
            _ => {}
        }
        let claim = pad.scroll(phase, momentum);
        assert_eq!(claim, None, "{what}: event {step}");
        pad.wait(48);
    }
}

/// However soon after a swipe two fingers scroll, and whatever of the swipe's
/// own scroll came before that.
#[test]
fn an_app_gets_the_whole_scroll_after_a_swipe() {
    let nobody = Some(ScrollClaim::Nobody);
    for gone in [1, 50, 90, 400, 1_300] {
        for coasts in [0, 1, 3] {
            let mut pad = after_a_strip_swipe();
            for (phase, momentum) in &WHOLE_SCROLL[4..4 + coasts] {
                assert_eq!(pad.scroll(*phase, *momentum), nobody);
            }
            pad.wait(gone);
            let what = format!("{coasts} of its momentum, {gone} ms");
            assert_app_gets_a_whole_scroll(&mut pad, [10, 11], &what);
        }
    }
}

/// macOS never reported that the swipe ended.
#[test]
fn an_app_gets_the_whole_scroll_after_a_lost_lift_report() {
    for (fingers, way) in [(3, (12.0, 0.0)), (4, (0.0, 12.0)), (4, (12.0, 0.0))] {
        for gone in [400, 1_900] {
            let mut pad = Trackpad::new(STRIP_3);
            pad.land(0..fingers).report();
            pad.swipe(0..fingers, way, 4);
            pad.fingers.clear();
            pad.wait(gone);
            let mut quiet = pad.scroll(CG_SCROLL_PHASE_BEGAN, 0);
            assert_eq!(quiet, None, "no touches first, {fingers}, {gone} ms");
            quiet = pad.scroll(CHANGED, 0);
            assert_eq!(quiet, None);
            pad.wait(100);
            assert_app_gets_a_whole_scroll(&mut pad, [10, 11], &format!("{fingers}, {gone} ms"));
        }
    }
}

/// Sleep, a tap that macOS turned off, or settings that turn the swipes off.
#[test]
fn nothing_is_left_of_a_swipe_that_was_cut_off() {
    let coasting = || {
        let mut pad = after_a_strip_swipe();
        pad.wait(10);
        let claim = pad.scroll(0, CG_MOMENTUM_PHASE_BEGIN);
        assert_eq!(claim, Some(ScrollClaim::Nobody));
        pad
    };
    let mut pad = coasting();
    let now = pad.now;
    let events = &mut pad.events;
    pad.gestures.reset(&mut |event| events.push((now, event)));
    pad.wait(10);
    assert_eq!(pad.scroll(0, COASTS), None, "after a reset");
    assert_app_gets_a_whole_scroll(&mut pad, [10, 11], "after a reset");

    // The strip swipe is off, the overview swipe is on, and the scroll comes
    // before the next gesture event.
    let mut pad = Trackpad::new(STRIP_3);
    pad.land(0..3).report();
    pad.swipe(0..3, (12.0, 0.0), 4);
    pad.settings.strip = None;
    pad.fingers.clear();
    pad.wait(300);
    assert_eq!(pad.scroll(CG_SCROLL_PHASE_BEGAN, 0), None);
    assert_eq!(pad.scroll(CHANGED, 0), None);
    pad.land([10]).report();
    assert!(!pad.strip().1, "the swipe has ended");
}

/// Two fingers scroll in an app, and then more fingers land and swipe. The app
/// sees the end of its scroll, and nothing of the swipe.
#[test]
fn an_app_that_saw_a_scroll_begin_sees_it_end() {
    for (fingers, way, opens) in [
        (3, (12.0, 0.0), false),
        (4, (0.0, 12.0), false),
        (4, (0.0, 12.0), true),
    ] {
        for ends in [CG_SCROLL_PHASE_ENDED, CG_SCROLL_PHASE_CANCELLED] {
            let mut pad = Trackpad::new(STRIP_3);
            pad.land(0..2).report();
            assert_eq!(pad.scroll(CG_SCROLL_PHASE_BEGAN, 0), None);
            assert_eq!(pad.scroll(CHANGED, 0), None);
            pad.land(2..fingers).report();
            pad.swipe(0..fingers, way, 4);
            let nobody = Some(ScrollClaim::Nobody);
            assert_eq!(pad.scroll(CHANGED, 0), nobody);
            pad.settings.overview_open = opens;
            assert_eq!(pad.scroll(ends, 0), Some(ScrollClaim::NotMiri));
            assert_eq!(pad.scroll(0, CG_MOMENTUM_PHASE_BEGIN), nobody);
            assert_eq!(pad.scroll(0, CG_MOMENTUM_PHASE_END), nobody);
        }
    }
    // The keyboard opens the overview in the middle of a scroll.
    let mut pad = Trackpad::new(STRIP_3);
    pad.land(0..2).report();
    assert_eq!(pad.scroll(CG_SCROLL_PHASE_BEGAN, 0), None);
    pad.settings.overview_open = true;
    assert_eq!(pad.scroll(CHANGED, 0), None, "pans the overview");
    let end = pad.scroll(CG_SCROLL_PHASE_ENDED, 0);
    assert_eq!(end, Some(ScrollClaim::NotMiri));
}

/// The fingers of a strip swipe, with the settings that make it one.
const STRIPS: [(GestureSettings, u32); 2] = [(STRIP_3, 3), (STRIP_4, 4)];

/// How far `fingers` fingers pull the strip when each goes `mm`.
fn pulled(fingers: u32, mm: f64) -> f64 {
    f64::from(fingers) * mm / 127.0
}

/// A palm drifts 2.2 mm in some direction during a long swipe, and the swipe
/// goes on as if the palm were not there.
#[test]
fn a_drifting_palm_does_not_touch_the_swipe() {
    for (settings, fingers) in STRIPS {
        for lands_first in [true, false] {
            for drift in [
                (0.0, 2.2),
                (0.0, -2.2),
                (-2.2, 0.0),
                (2.2, 0.0),
                (-6.0, 6.0),
            ] {
                let mut pad = Trackpad::new(settings);
                if lands_first {
                    pad.land_palm(9).report();
                    pad.wait(200);
                }
                pad.land(0..fingers).report();
                pad.swipe(0..fingers, (3.0, 0.0), 2);
                if !lands_first {
                    pad.land_palm(9).report();
                }
                for _ in 0..10 {
                    pad.slide([9], drift.0 / 10.0, drift.1 / 10.0);
                    pad.slide(0..fingers, 3.5, 0.0).report();
                }
                let what = format!("{fingers}, {drift:?}, first {lands_first}");
                assert!(pad.strip().1, "{what}: {:?}", pad.events);
                pad.lift(0..fingers).report();
                pad.leave();
                let (moved, held) = pad.strip();
                // The first movement is only that of its last report.
                let all = pulled(fingers, 36.5);
                assert!(
                    (moved - all).abs() < 1e-9 && !held,
                    "{what}: {moved}, {all}"
                );
            }
        }
    }
}

/// A thumb touches near the end of a long swipe and rolls along a little.
#[test]
fn a_thumb_near_the_end_does_not_undo_the_swipe() {
    for (settings, fingers) in STRIPS {
        for lifts_first in [true, false] {
            let mut pad = Trackpad::new(settings);
            pad.land(0..fingers).report();
            pad.swipe(0..fingers, (20.0, 0.0), 8);
            pad.land_palm(9).report();
            pad.slide([9], 0.85, 0.0);
            pad.slide(0..fingers, 2.0, 0.0).report();
            if lifts_first {
                pad.lift([0]).report();
                pad.slide(1..fingers, 2.0, 0.0).report();
            }
            pad.leave();
            let (moved, held) = pad.strip();
            let all = pulled(fingers, 22.0);
            assert!((moved - all).abs() < 1e-9 && !held, "{moved}, {all}");
        }
    }
}

/// One finger too many lands late and goes slower than a quarter of the way of
/// the others, or stops later.
#[test]
fn a_slow_late_finger_gives_the_strip_back() {
    for (settings, fingers) in STRIPS {
        for (steps, own) in [
            (vec![2.0, 6.5], vec![1.0, 0.5]),
            (vec![4.0, 4.5], vec![0.7, 0.8]),
            (vec![2.0, 30.0], vec![1.0, 0.0]),
        ] {
            let mut pad = Trackpad::new(settings);
            pad.land(0..fingers).report();
            pad.swipe(0..fingers, (3.0, 0.0), 2);
            assert!(pad.strip().1);
            pad.land([8]).report();
            for (step, own) in steps.iter().zip(&own) {
                pad.slide([8], *own, 0.0);
                pad.slide(0..fingers, *step, 0.0).report();
            }
            pad.leave();
            pad.assert_strip_did_not_move(&format!("{fingers}, {steps:?}, {own:?}"));
        }
    }
}

/// A finger too many lands late and has not moved when one of the first lifts.
/// As many as move the strip are left, but the hand had more.
#[test]
fn a_late_finger_does_not_take_the_place_of_one_that_lifts() {
    for (settings, fingers) in STRIPS {
        for pause in [0, 30, 60, 400] {
            let mut pad = Trackpad::new(settings);
            pad.land(0..fingers).report();
            pad.swipe(0..fingers, (3.0, 0.0), 2);
            pad.land([fingers]).report();
            pad.lift([0]).report();
            assert!(!pad.strip().1);
            pad.wait(pause);
            pad.swipe(1..fingers + 1, (20.0, 0.0), 8);
            pad.leave();
            pad.assert_strip_did_not_move(&format!("{fingers}, after {pause} ms"));
        }
    }
}

/// The trackpad loses three fingers and a palm for a moment and finds four
/// fingers. The palm that was there does not make one of them a palm.
#[test]
fn a_palm_before_a_flicker_does_not_hide_a_finger_after_it() {
    for (settings, fingers) in STRIPS {
        for together in [1.5, 10.0] {
            let mut pad = Trackpad::new(settings);
            pad.land_palm(9).report();
            pad.wait(200);
            pad.land(0..fingers).report();
            pad.swipe(0..fingers, (4.0, 0.0), 2);
            assert!(pad.strip().1);
            pad.report_gone();
            pad.fingers.clear();
            pad.wait(8);
            pad.land(10..11 + fingers).report();
            pad.swipe(10..11 + fingers, (together, 0.0), 2);
            pad.lift([10 + fingers]).report();
            pad.swipe(10..10 + fingers, (10.0, 0.0), 4);
            pad.leave();
            pad.assert_strip_did_not_move(&format!("{fingers}, {together} mm"));
        }
    }
}

/// The same with the palm still there: it stays a palm, and the swipe goes on.
#[test]
fn a_palm_is_still_a_palm_after_a_flicker() {
    for (settings, fingers) in STRIPS {
        let mut pad = Trackpad::new(settings);
        pad.land_palm(9).report();
        pad.wait(200);
        pad.land(0..fingers).report();
        pad.swipe(0..fingers, (4.0, 0.0), 2);
        pad.report_gone().wait(8);
        // The trackpad gives every contact a new identity.
        for finger in &mut pad.fingers {
            finger.id += 100;
        }
        pad.report();
        pad.swipe(100..100 + fingers, (10.0, 0.0), 4);
        pad.leave();
        let (moved, held) = pad.strip();
        let all = pulled(fingers, 12.0);
        assert!((moved - all).abs() < 1e-9 && !held, "{moved}, {all}");
    }
}

/// macOS says that a palm rests, or no longer does, while a late finger goes
/// along. The finger still counts from where it landed.
#[test]
fn a_palm_that_comes_to_rest_does_not_hide_a_late_finger() {
    for (settings, fingers) in STRIPS {
        let mut pad = Trackpad::new(settings);
        pad.land_palm(9).report();
        pad.wait(200);
        pad.land(0..fingers).report();
        pad.swipe(0..fingers, (2.4, 0.0), 4);
        assert!(pad.strip().1);
        pad.land([fingers]).report();
        for rests in [true, false, true] {
            let palm = pad.fingers.iter_mut().find(|finger| finger.id == 9);
            palm.expect("the palm touches").rests = rests;
            pad.slide([fingers], 0.4, 0.0);
            pad.slide(0..fingers, 1.0, 0.0).report();
        }
        pad.leave();
        pad.assert_strip_did_not_move(&format!("{fingers}"));
    }
}

/// macOS never reports that four fingers lifted, and something else touches
/// before the next three do.
#[test]
fn a_lost_lift_report_never_blocks_the_next_hand() {
    for before in [
        "nothing",
        "a contact that rests",
        "a late lift",
        "one finger",
    ] {
        for fingers in [3, 4] {
            let mut pad = Trackpad::new(STRIP_3);
            pad.land(0..fingers).report();
            pad.swipe(0..fingers, (12.0, 0.0), 4);
            pad.fingers.clear();
            pad.wait(500);
            let (moved, _) = pad.strip();
            match before {
                "a contact that rests" => {
                    pad.land_palm(9).fingers[0].rests = true;
                    pad.report();
                }
                "a late lift" => {
                    pad.lifted = true;
                    pad.report();
                    // Sooner than this, the same fingers would be back.
                    pad.now += RETOUCH_WINDOW;
                }
                "one finger" => {
                    pad.land([10]).report();
                }
                _ => {}
            }
            let first = if before == "one finger" { 11 } else { 10 };
            pad.land(first..13).report();
            assert!(!pad.strip().1, "the last swipe of {fingers} has ended");
            pad.swipe(10..13, (12.0, 0.0), 4);
            pad.leave();
            let (now, held) = pad.strip();
            let what = format!("{before}, after {fingers}: {:?}", pad.events);
            assert!(now > moved && !held, "{what}");
            let again = |(_, event): &(Instant, Event)| matches!(event, Event::TouchpadRetouch);
            assert!(!pad.events.iter().any(again), "a new swipe, {what}");
        }
    }
}

/// The settings change from four fingers to three in the middle of a swipe
/// with four. What it did so far stays.
#[test]
fn new_settings_do_not_take_a_swipe_back() {
    for settings in [
        STRIP_3,
        GestureSettings {
            strip: None,
            ..STRIP_3
        },
        GestureSettings {
            overview_open: true,
            ..STRIP_4
        },
    ] {
        let mut pad = Trackpad::new(STRIP_4);
        pad.land(0..4).report();
        pad.swipe(0..4, (12.0, 0.0), 4);
        let (moved, held) = pad.strip();
        assert!(moved > 0.0 && held);
        pad.settings = settings;
        pad.swipe(0..4, (12.0, 0.0), 4);
        pad.lift([0]).report();
        pad.swipe(1..4, (12.0, 0.0), 4);
        pad.leave();
        assert_eq!(
            pad.strip(),
            (moved, false),
            "{settings:?}: {:?}",
            pad.events
        );
    }
}

/// What the user must see of the strip after a hand.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Sees {
    /// It moved, in one swipe or in several, and none of them went back.
    Moves,
    /// It moved in one swipe that nothing cut in two.
    OneSwipe,
    /// It is where it was before the hand.
    Back,
}

impl Trackpad {
    fn count(&self, is: fn(&Event) -> bool) -> usize {
        self.events.iter().filter(|(_, event)| is(event)).count()
    }

    fn rest(&mut self, id: u32, rests: bool) -> &mut Self {
        let finger = self.fingers.iter_mut().find(|finger| finger.id == id);
        finger.expect("a finger that touches").rests = rests;
        self
    }

    /// The trackpad loses every contact for a moment. macOS says so with a
    /// frame in which nobody touches, or with an event of its own.
    fn lose_all(&mut self, with_a_frame: bool) -> &mut Self {
        if with_a_frame {
            let fingers = std::mem::take(&mut self.fingers);
            self.lifted = true;
            self.report();
            self.fingers = fingers;
        } else {
            self.report_gone();
        }
        self
    }

    /// Every contact comes back with a new identity, 100 higher.
    fn rename(&mut self) -> &mut Self {
        for finger in &mut self.fingers {
            finger.id += 100;
        }
        self
    }

    fn land_with_palm(&mut self, fingers: std::ops::Range<u32>) -> &mut Self {
        self.land_palm(9).report();
        self.wait(500).land(fingers).report();
        self
    }
}

/// What a hand does, given how many fingers move the strip.
type Script = fn(&mut Trackpad, u32);

/// Short scripts of what a hand does and what the user must see of the strip,
/// for a strip swipe with three fingers and for one with four.
const SCRIPTS: &[(&str, Sees, Script)] = &[
    (
        "1: a thumb brushes the trackpad first",
        Sees::Moves,
        |pad, n| {
            pad.land(0..n).report();
            pad.land_palm(9).report();
            pad.wait(16).lift([9]).report();
            pad.swipe(0..n, (30.0, 0.0), 8);
        },
    ),
    (
        "2: a finger bounces beside a palm",
        Sees::OneSwipe,
        |pad, n| {
            pad.land_with_palm(0..n).lift([n - 1]).report();
            pad.land([n - 1]).report();
            pad.swipe(0..n, (30.0, 0.0), 8);
        },
    ),
    (
        "2: it comes back as another one",
        Sees::OneSwipe,
        |pad, n| {
            pad.land_with_palm(0..n).lift([0]).report();
            pad.land([n]).report();
            pad.swipe(1..n + 1, (30.0, 0.0), 8);
        },
    ),
    (
        "3: a late finger replaces one, 2.4 mm",
        Sees::Moves,
        |pad, n| {
            pad.land(0..n).report();
            pad.swipe(0..n, (25.0, 0.0), 10);
            pad.land([n]).report();
            pad.lift([0]).report();
            pad.swipe(1..n + 1, (2.4, 0.0), 2);
            assert_eq!(pad.count(|e| matches!(e, Event::TouchpadDown)), 1);
        },
    ),
    ("3: and it clearly goes along", Sees::Back, |pad, n| {
        pad.land(0..n).report();
        pad.swipe(0..n, (25.0, 0.0), 10);
        pad.land([n]).report();
        pad.lift([0]).report();
        pad.swipe(1..n + 1, (2.4, 0.0), 2);
        pad.swipe(1..n + 1, (20.0, 0.0), 8);
        assert_eq!(pad.count(|e| matches!(e, Event::TouchpadDown)), 1);
    }),
    (
        "6: macOS says that a finger rests",
        Sees::OneSwipe,
        |pad, n| {
            pad.land(0..n).report();
            pad.swipe(0..n, (6.0, 0.0), 3);
            pad.rest(n - 1, true).swipe(0..n, (1.5, 0.0), 1);
            pad.rest(n - 1, false).swipe(0..n, (15.0, 0.0), 6);
        },
    ),
    ("7: a finger lands as resting", Sees::OneSwipe, |pad, n| {
        pad.land(0..n).rest(n - 1, true).report();
        pad.rest(n - 1, false).report();
        pad.swipe(0..n, (6.0, 0.0), 3);
        pad.lose_all(false).report();
        pad.swipe(0..n, (15.0, 0.0), 10);
    }),
    ("9: one more is back after a pause", Sees::Back, |pad, n| {
        pad.land(0..n).report();
        pad.swipe(0..n, (6.0, 0.0), 3);
        pad.wait(120).lose_all(true).land([n]).report();
        pad.swipe(0..n + 1, (1.0, 0.0), 1);
    }),
    (
        "9: the same with a report of its own",
        Sees::Back,
        |pad, n| {
            pad.land(0..n).report();
            pad.swipe(0..n, (6.0, 0.0), 3);
            pad.wait(120).lose_all(false).land([n]).report();
            pad.swipe(0..n + 1, (1.0, 0.0), 1);
        },
    ),
    (
        "12: the lift report beside a palm is lost",
        Sees::Moves,
        |pad, n| {
            pad.land_with_palm(20..21 + n);
            pad.swipe(20..21 + n, (12.0, 0.0), 4);
            pad.fingers.retain(|finger| finger.id == 9);
            pad.wait(5_000).land(0..n).report();
            pad.swipe(0..n, (30.0, 0.0), 8);
        },
    ),
    (
        "14: one more lands just before a flicker",
        Sees::Back,
        |pad, n| {
            pad.land(0..n).report();
            pad.swipe(0..n, (30.0, 0.0), 8);
            pad.land([n]).report();
            pad.lose_all(false).slide([n], 1.5, 0.0).report();
            pad.swipe(0..n + 1, (2.0, 0.0), 2);
        },
    ),
    ("14: they come back as others", Sees::Back, |pad, n| {
        pad.land(0..n).report();
        pad.swipe(0..n, (30.0, 0.0), 8);
        pad.land([n]).report();
        pad.lose_all(true).rename().report();
        pad.swipe(100..n + 101, (2.0, 0.0), 2);
    }),
    (
        "15: a finger lands where a palm was",
        Sees::Moves,
        |pad, n| {
            pad.land_with_palm(0..n);
            pad.swipe(0..n, (10.0, 0.0), 4);
            pad.lose_all(false).fingers.clear();
            pad.wait(8).land(20..20 + n);
            let last = pad.fingers.last_mut().expect("a finger");
            (last.x, last.y) = (21.0, 10.0);
            pad.report();
            pad.swipe(20..20 + n, (2.5, 0.0), 2);
            pad.swipe(20..20 + n, (12.0, 0.0), 4);
        },
    ),
    ("15: with a pause before it moves", Sees::Moves, |pad, n| {
        pad.land_with_palm(0..n);
        pad.swipe(0..n, (10.0, 0.0), 4);
        pad.lose_all(false).fingers.clear();
        pad.wait(8).land(20..19 + n).land_palm(19 + n).report();
        pad.wait(60);
        pad.swipe(20..20 + n, (12.0, 0.0), 4);
    }),
    // Sam: a contact that never moved with the hand is no finger.
    ("one of too many lifts unmoved", Sees::Moves, |pad, n| {
        pad.land(0..=n).report();
        pad.lift([n]).report();
        pad.swipe(0..n, (30.0, 0.0), 8);
    }),
    ("too many are lost unmoved", Sees::Moves, |pad, n| {
        pad.land(0..=n).report();
        pad.lose_all(false).lift([n]);
        pad.swipe(0..n, (30.0, 0.0), 8);
    }),
    // But one that did move with it is one, however soon it goes.
    (
        "one of too many lifts after 0.5 mm",
        Sees::Back,
        |pad, n| {
            pad.land(0..=n).report();
            pad.swipe(0..n + 1, (0.5, 0.0), 1);
            pad.lift([n]).report();
            pad.swipe(0..n, (30.0, 0.0), 8);
        },
    ),
    (
        "one of too many lifts after another seemed to rest",
        Sees::Back,
        |pad, n| {
            pad.land(0..=n).report();
            pad.swipe(0..n + 1, (0.7, 0.0), 1);
            pad.rest(0, true).report();
            pad.rest(0, false).report();
            pad.lift([n]).report();
            pad.swipe(0..n, (30.0, 0.0), 8);
        },
    ),
    ("too many are lost after 0.5 mm", Sees::Back, |pad, n| {
        pad.land(0..=n).report();
        pad.swipe(0..n + 1, (0.5, 0.0), 1);
        pad.lose_all(false).lift([n]).rename();
        pad.swipe(100..100 + n, (30.0, 0.0), 8);
    }),
    (
        "a palm lands during the swipe and stays",
        Sees::OneSwipe,
        |pad, n| {
            pad.land(0..n).report();
            pad.swipe(0..n, (6.0, 0.0), 3);
            pad.land_palm(9).report();
            pad.swipe(0..n, (10.0, 0.0), 4);
            pad.lose_all(false).rename();
            pad.swipe(100..100 + n, (10.0, 0.0), 4);
        },
    ),
];

#[test]
fn a_hand_does_what_its_fingers_do() {
    let mut wrong = Vec::new();
    for (what, sees, script) in SCRIPTS {
        for (settings, fingers) in STRIPS {
            let run = || {
                let mut pad = Trackpad::new(settings);
                script(&mut pad, fingers);
                if !pad.fingers.is_empty() {
                    pad.lose_all(true).fingers.clear();
                }
                pad.leave();
                let downs = pad.count(|event| matches!(event, Event::TouchpadDown));
                let backs = pad.count(|event| matches!(event, Event::SwipeCancel));
                let (moved, held) = pad.strip();
                assert!(!held, "it ends: {:?}", pad.events);
                let right = match sees {
                    Sees::Moves => moved > 0.0 && backs == 0,
                    Sees::OneSwipe => moved > 0.0 && backs == 0 && downs == 1,
                    Sees::Back => moved == 0.0,
                };
                assert!(right, "{moved}: {:?}", pad.events);
            };
            if std::panic::catch_unwind(run).is_err() {
                wrong.push(format!("{what}, {fingers} fingers"));
            }
        }
    }
    assert!(wrong.is_empty(), "not right: {wrong:#?}");
}

/// Outcomes 4 and 5: a palm stays when the fingers of a swipe lift, and two
/// fingers scroll 30 ms later. Then the strip swipe still works.
#[test]
fn a_palm_that_stays_after_a_swipe_takes_no_scroll() {
    for (settings, fingers) in STRIPS {
        for swiped in [fingers, fingers + 1] {
            for way in [0.5, 1.0, 12.0] {
                let what = format!("{swiped} of {fingers}, {way} mm");
                let mut pad = Trackpad::new(settings);
                pad.land_with_palm(20..20 + swiped);
                pad.swipe(20..20 + swiped, (way, 0.0), 4);
                pad.lift(20..20 + swiped).report();
                pad.wait(22);
                assert_app_gets_a_whole_scroll(&mut pad, [10, 11], &what);
                assert_eq!(pad.fingers.len(), 1, "the palm stays");
                let (before, _) = pad.strip();
                pad.wait(60).land(0..fingers).report();
                pad.swipe(0..fingers, (12.0, 0.0), 4);
                pad.leave();
                let (after, held) = pad.strip();
                assert!(after > before && !held, "{what}: {:?}", pad.events);
            }
        }
    }
}

/// Outcome 8: a quick swipe, and then the fingers hold still for 120 ms and
/// lift in one frame. That is a lift like any other, and it made no flick.
#[test]
fn fingers_that_hold_still_and_lift_at_once_do_not_flick() {
    use crate::tests::{TestHarness, window_x};

    for (settings, fingers) in STRIPS {
        let mut pad = Trackpad::new(settings);
        pad.land(0..fingers).report();
        pad.swipe(0..fingers, (3.0, 0.0), 1);
        pad.wait(112).lift(0..fingers);
        assert!(pad.report(), "Miri keeps the lift of its swipe");
        assert!(
            matches!(pad.events.last(), Some((_, Event::TouchpadUp))),
            "{:?}",
            pad.events
        );

        let config = Config::try_from(
            format!("[options]\nanimation_speed = 14.0\n[swipe]\nsensitivity = 0.35\n[swipe.gesture]\nfingers_count = {fingers}\nwindow_landing = true\nhaptics = false\n[bindings]\n")
                .as_str(),
        )
        .expect("valid config");
        let mut harness = TestHarness::new().with_config(config).with_windows(4);
        harness.settle();
        let before = window_x(harness.world(), 0);
        play(&mut harness, pad.events);
        harness.advance(Duration::from_secs(2));
        assert_eq!(window_x(harness.world(), 0), before, "no flick");
        crate::assert_focused!(harness.world(), 0);
    }
}

/// Sends what a trackpad made to the engine, at the time it made it.
fn play(harness: &mut crate::tests::TestHarness, events: Vec<(Instant, Event)>) {
    let mut last = events[0].0;
    for (at, event) in events {
        harness.advance(at.duration_since(last));
        last = at;
        harness.world().write_message(event);
    }
}

/// What an app sees of the scrolls that macOS makes, and what is owed to it.
#[derive(Default)]
struct App {
    /// macOS sends the events of a scroll that has not ended.
    scrolls: bool,
    /// The app saw it begin.
    waits: bool,
}

impl App {
    /// macOS sends one event of a scroll. Returns whether the app gets it.
    fn scroll(&mut self, pad: &mut Trackpad, phase: i64, momentum: i64) -> bool {
        let gets = pad.scroll(phase, momentum) != Some(ScrollClaim::Nobody);
        match phase {
            CG_SCROLL_PHASE_BEGAN => (self.scrolls, self.waits) = (true, gets),
            CG_SCROLL_PHASE_ENDED => {
                assert_eq!(gets, self.waits, "an end for a begin: {:?}", pad.events);
                (self.scrolls, self.waits) = (false, false);
            }
            _ => {}
        }
        gets
    }
}

/// What lies on the trackpad beside the fingers.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Beside {
    Nothing,
    /// A palm from before the fingers, which drifts by this much in each
    /// report. It can stay when they lift.
    Palm(f64, f64),
    /// A thumb that touches near the end and rolls along by up to 0.85 mm.
    Thumb,
}

/// One hand as a person moves it: it lands and lifts one finger after another,
/// stops now and then, and the trackpad loses it for a moment.
struct RandomHand<'a> {
    pad: &'a mut Trackpad,
    app: &'a mut App,
    rng: &'a mut SplitMix64,
    ids: std::ops::Range<u32>,
    left: f64,
    /// The share of the others' way that the last finger goes.
    slowest: f64,
    beside: Beside,
    /// The identity of what lies beside it.
    other: u32,
    /// Whether the trackpad still loses the hand for a moment.
    flickers: bool,
    /// How often macOS still changes its mind about whether a palm rests.
    flips: u32,
    /// Whether macOS still says for one report that a finger rests.
    blinks: bool,
    /// Whether the number of fingers just changed for macOS, so that how far
    /// each one goes counts from here.
    afresh: bool,
}

impl RandomHand<'_> {
    fn below(&mut self, n: u64) -> u64 {
        self.rng.next_u64() % n
    }

    /// One report, and sometimes a gap after it. Returns how far the last
    /// finger went, and whether the trackpad lost the hand.
    fn slide(&mut self, ids: std::ops::Range<u32>) -> (f64, bool) {
        let mut own = 0.0;
        for id in ids.clone() {
            // The fingers of one hand are not equally fast.
            let share = f64::from(u32::try_from(80 + self.below(31)).unwrap_or(100)) / 100.0;
            own = share * self.left;
            if id + 1 == self.ids.end {
                own *= self.slowest;
            }
            self.pad.slide([id], own, 0.0);
        }
        if let Beside::Palm(left, up) = self.beside {
            self.pad.slide([self.other], left, up);
            if self.flips > 0 && self.below(10) == 0 {
                self.flips -= 1;
                self.afresh = true;
                let palm = self.pad.fingers.iter_mut().find(|f| f.id == self.other);
                let palm = palm.expect("the palm touches");
                palm.rests = !palm.rests;
            }
        }
        if self.blinks && !ids.is_empty() && self.below(15) == 0 {
            (self.blinks, self.afresh) = (false, true);
            let count = u64::from(ids.end - ids.start);
            let id = ids.start + u32::try_from(self.below(count)).unwrap_or(0);
            self.pad.rest(id, true).report();
            self.pad.rest(id, false);
        }
        self.pad.report();
        if ids.len() > 1 {
            // macOS makes a scroll of it at some point.
            if self.app.scrolls {
                self.app.scroll(self.pad, CHANGED, 0);
            } else if self.below(3) == 0 {
                self.app.scroll(self.pad, CG_SCROLL_PHASE_BEGAN, 0);
            }
        }
        match self.below(12) {
            0 if std::mem::take(&mut self.flickers) => {
                let (gone, with_a_frame) = (self.below(30), self.below(2) == 0);
                let pause = self.below(2) * self.below(400);
                self.pad.wait(pause).lose_all(with_a_frame).wait(gone);
                return (own.abs(), true);
            }
            1 if ids.len() >= GESTURE_MINIMAL_FINGERS => {
                let pause = self.below(400);
                self.pad.wait(pause);
            }
            2 => {
                self.pad.step(GestureInput::Empty);
            }
            _ => {}
        }
        (own.abs(), false)
    }

    fn swipe(&mut self, too_many: bool) {
        let ids = self.ids.clone();
        let mut landed = ids.start;
        // How far the first fingers went, at most.
        let mut whole = 0.0;
        while landed < ids.end {
            let more = 1 + u32::try_from(self.below(4)).unwrap_or(0);
            let next = (landed + more).min(ids.end);
            self.pad.land(landed..next).report();
            landed = next;
            if landed < ids.end {
                for _ in 0..self.below(12) {
                    let (_, lost) = self.slide(ids.start..landed);
                    whole += 1.1 * self.left.abs();
                    if lost && too_many {
                        // A palm is gone, and the other fingers are there.
                        self.beside = Beside::Nothing;
                        self.pad.fingers.retain(|finger| finger.id != self.other);
                        self.pad.land(landed..ids.end);
                        landed = ids.end;
                        break;
                    }
                }
            }
        }
        // One finger too many goes on with the others as far as one can feel
        // since the trackpad last found it, and at least a tenth of the way.
        // Otherwise the fingers go far enough to be a swipe on one side of a
        // flicker.
        self.pad.report();
        let (mut own, mut reports) = (0.0, 0);
        while if too_many {
            own < 0.82 || own < 0.11 * whole
        } else {
            reports < 30
        } {
            let (went, lost) = self.slide(ids.clone());
            whole += 1.1 * self.left.abs();
            own += went;
            if lost {
                self.pad.report();
            }
            if std::mem::take(&mut self.afresh) || lost {
                own = 0.0;
            }
            reports += 1;
        }
        let long = if self.below(4) == 0 { 60 } else { 0 };
        for _ in 0..long + self.below(12) {
            self.slide(ids.clone());
        }
        // Now and then one of the first fingers lifts and as many as move the
        // strip are left.
        let mut left = ids;
        if self.beside == Beside::Thumb {
            // One that lands while the trackpad has lost the fingers and then
            // goes along looks like one finger too many. One that stays does
            // not.
            let still = self.below(2) == 0;
            if !still {
                self.pad.report();
            }
            self.pad.land_palm(self.other).report();
            let most = if still { 1 } else { 86 };
            let rolls = f64::from(u32::try_from(self.below(most)).unwrap_or(0)) / 100.0;
            self.pad.slide([self.other], rolls.copysign(self.left), 0.0);
            self.pad.slide(left.clone(), self.left * 2.0, 0.0).report();
        }
        if self.below(3) == 0 {
            // It holds still, and all of it lifts at once.
            let hold = self.below(400);
            self.pad.wait(hold).lift(left.clone()).report();
            left.start = left.end;
        }
        while !left.is_empty() {
            let fewer = 1 + u32::try_from(self.below(4)).unwrap_or(0);
            if self.below(2) == 0 {
                let next = (left.start + fewer).min(left.end);
                self.pad.lift(left.start..next);
                left.start = next;
            } else {
                let next = left.end.saturating_sub(fewer).max(left.start);
                self.pad.lift(next..left.end);
                left.end = next;
            }
            for _ in 0..self.below(6) {
                self.slide(left.clone());
            }
        }
    }
}

/// As many fingers as move the strip always move it, one more never does, and
/// every swipe ends, whatever the trackpad makes of the hand and whatever lies
/// beside it. Every app sees whole scrolls.
#[test]
fn prop_three_fingers_move_the_strip_and_four_never_do() {
    let mut rng = SplitMix64::new(0x4F55_525F_4649_4E47 ^ prop_seed());
    for case in 0..(2_000 * prop_multiplier()) {
        let (settings, fingers) = STRIPS[usize::from(rng.next_u64() & 1 == 0)];
        let mut pad = Trackpad::new(GestureSettings {
            overview: settings.overview.filter(|_| rng.next_u64() & 1 == 0),
            ..settings
        });
        let mut app = App::default();
        let mut next_id = 0;
        let mut palm = None;
        for hand in 0..5 {
            let too_many = rng.next_u64() & 1 == 0;
            let share = |percent: u64| f64::from(u32::try_from(percent).unwrap_or(100)) / 100.0;
            let left: f64 = if rng.next_u64() & 1 == 0 { 0.6 } else { -0.6 };
            let slowest = share(20 + rng.next_u64() % 81);
            let kinds = if palm.is_some() { 3 } else { 6 };
            let beside = match rng.next_u64() % kinds {
                0 => Beside::Palm(0.0, 0.05),
                1 => Beside::Palm(-0.05 * left.signum(), -0.03),
                2 => Beside::Palm(0.02 * left.signum(), 0.0),
                3 if !too_many => Beside::Thumb,
                _ => Beside::Nothing,
            };
            let ids = next_id..next_id + fingers + u32::from(too_many);
            let other = palm.unwrap_or(ids.end);
            next_id = ids.end + 1;
            let what = format!("case {case}, hand {hand}, {ids:?}, {beside:?}, {slowest}");

            let (before, _) = pad.strip();
            if matches!(beside, Beside::Palm(..)) && palm.is_none() {
                pad.land_palm(other).report();
                pad.wait(200);
            }
            RandomHand {
                pad: &mut pad,
                app: &mut app,
                rng: &mut rng,
                ids,
                left,
                slowest: if too_many { slowest } else { 1.0 },
                beside,
                other,
                flickers: true,
                flips: 2,
                blinks: true,
                afresh: false,
            }
            .swipe(too_many);

            // Sometimes macOS forgets to say that the last ones are gone, and
            // a palm can stay for the next hand.
            let reported = !rng.next_u64().is_multiple_of(3);
            let stays = matches!(beside, Beside::Palm(..)) && rng.next_u64() & 1 == 0;
            pad.fingers.retain(|finger| stays && finger.id == other);
            palm = pad.fingers.first().map(|palm| palm.id);
            if reported {
                pad.report();
                if palm.is_none() {
                    pad.leave();
                }
                pad.wait(rng.next_u64() % 100);
            } else {
                pad.lifted = false;
                pad.wait(41 + rng.next_u64() % 1_000);
            }
            // What the hand did, and that the one before it has ended, also
            // when macOS did not say so. A lift that it did report is one.
            let (after, held) = pad.strip();
            let moved = after - before;
            let events = &pad.events;
            assert!(!held || !reported && !too_many, "{what}: {events:?}");
            let up = matches!(events.last(), Some((_, Event::TouchpadUp)));
            assert!(up || !reported || too_many, "{what}: {events:?}");
            if too_many {
                assert!(moved.abs() < 1e-9, "{what}: {moved}: {events:?}");
            } else {
                assert!(moved * left > 0.0, "{what}: {moved}: {events:?}");
            }
            if app.scrolls {
                app.scroll(&mut pad, CG_SCROLL_PHASE_ENDED, 0);
                app.scroll(&mut pad, 0, CG_MOMENTUM_PHASE_BEGIN);
            }
            if rng.next_u64().is_multiple_of(3) {
                let touches = [next_id, next_id + 1];
                next_id += 2;
                assert_app_gets_a_whole_scroll(&mut pad, touches, "after a hand");
            }
            pad.wait(41);
        }
        pad.leave();
        assert!(!pad.strip().1, "case {case}: the last one ends");
    }
}
