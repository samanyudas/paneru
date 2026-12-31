//! Follows every contact on the trackpad by its identity, and tells the
//! fingers of a swipe from one finger too many and from a palm or a thumb
//! that rests.
//!
//! [`Contacts`] holds what is known about each contact. [`Swipe`] decides from
//! that alone. Both the strip and the overview follow a [`Swipe`] of their own
//! over the same contacts.

use std::time::{Duration, Instant};

use objc2::rc::Retained;
use objc2::runtime::AnyObject;
use objc2_app_kit::{NSTouch, NSTouchPhase};
use objc2_foundation::NSSet;

use super::SWIPE_THRESHOLD;
use super::gesture::{GestureInput, TouchFrame};
use crate::ecs::scroll::RETOUCH_WINDOW;

/// How far the fingers move together before they are a swipe. Requiring
/// coordinated movement across all of them prevents a resting or lightly
/// drifting thumb plus two scrolling fingers from triggering a three-finger
/// strip swipe.
pub(super) const ARM_DISTANCE_MM: f64 = 2.2;
pub(super) const MIN_FINGER_ARM_MM: f64 = 0.8;
pub(super) const MIN_COMMIT_FRAME_MM: f64 = 0.15;
pub(super) const RECENT_MOTION_WINDOW: Duration = Duration::from_millis(60);
pub(super) const COHERENCE_RATIO: f64 = 0.25;
pub(super) const AXIS_DOMINANCE: f64 = 1.5;
pub(super) const REJECT_DISAGREE_MM: f64 = 8.0;

/// The share of the fingers' way that another contact goes along with them
/// when it is a finger too. The slowest fourth finger seen goes 1.5 mm while
/// the others go 8.5 mm (18%), and a palm drifts 2.2 mm along 38 mm (6%).
pub(super) const ALONG_RATIO: f64 = 0.15;
/// The share of the whole swipe that a contact must go along to undo it, so a
/// thumb that touches near the end of a long swipe does not. A contact that
/// goes along less than this while the swipe passes it rests.
pub(super) const UNDO_RATIO: f64 = 0.1;
/// Less than this is no creep but noise.
const CREEP_MM: f64 = 0.25;
/// How long a contact that lifts before any swipe was down, if it was a palm.
/// The fingers of one hand land and lift closer together.
pub(super) const REST_TIME: Duration = Duration::from_millis(200);

/// Fallback normalized travel per millimetre when `deviceSize` is unavailable
/// (roughly a 135 mm x 85 mm laptop trackpad).
const FALLBACK_MM_PER_NORM: (f64, f64) = (135.0, 85.0);

/// Reads the contacts of a gesture event. An event without any touch comes
/// between two samples and says nothing about them.
pub(super) fn read_touches(touches: &NSSet<NSTouch>) -> GestureInput<Retained<AnyObject>> {
    let count = touches.count();
    if count == 0 {
        return GestureInput::Empty;
    }
    let mut frame = TouchFrame {
        touches: Vec::with_capacity(count),
        any_lifted: false,
    };
    for touch in touches {
        let phase = touch.phase();
        let resting = touch.isResting();
        if phase.intersects(NSTouchPhase::Ended | NSTouchPhase::Cancelled) {
            frame.any_lifted |= !resting;
        } else if phase.intersects(NSTouchPhase::Touching) {
            let position = touch.normalizedPosition();
            let size = touch.deviceSize();
            frame.touches.push(SwipeSample {
                identity: touch.identity(),
                x: position.x,
                y: position.y,
                device_width_points: size.width,
                device_height_points: size.height,
                resting,
            });
        }
    }
    GestureInput::Touches(frame)
}

/// Where one contact touches. Touch identity matters because `NSSet` does not
/// preserve iteration order between events.
#[derive(Clone)]
pub(super) struct SwipeSample<I> {
    pub(super) identity: I,
    pub(super) x: f64,
    pub(super) y: f64,
    pub(super) device_width_points: f64,
    pub(super) device_height_points: f64,
    /// macOS says that it is a thumb or a palm that rests.
    pub(super) resting: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum SwipeAxis {
    Horizontal,
    Vertical,
}

impl SwipeAxis {
    fn of(self, (horizontal, vertical): (f64, f64)) -> f64 {
        match self {
            Self::Horizontal => horizontal,
            Self::Vertical => vertical,
        }
    }

    fn across(self, way: (f64, f64)) -> f64 {
        self.of((way.1, way.0))
    }
}

#[derive(Debug, PartialEq)]
pub(super) enum SwipeMovement {
    Horizontal {
        delta: f64,
        distance_cm: Option<f64>,
    },
    Vertical(f64),
}

#[derive(Debug, PartialEq)]
pub(super) enum SwipeSampleOutcome {
    /// Still arming or sub-threshold while active; no movement emitted.
    Pending,
    /// Gesture was disqualified (vertical scroll when vertical is disabled, or
    /// non-coherent motion such as two scrolling fingers plus a resting thumb).
    Rejected,
    /// Resumed an active swipe within `RETOUCH_WINDOW` without re-arming.
    Resumed,
    /// An active swipe ended because one of its fingers lifted.
    Ended,
    /// The hand has more fingers than the swipe takes, so this is not one, and
    /// an active one never was.
    Outnumbered,
    /// Committed on this sample or continuing an already-committed swipe.
    Movement {
        movement: SwipeMovement,
        just_committed: bool,
    },
}

/// One contact, from landing to lifting.
struct Contact<I> {
    touch: SwipeSample<I>,
    /// Where it was when a contact last landed or lifted.
    start: (f64, f64),
    /// Where it was a moment ago, at most `RECENT_MOTION_WINDOW`.
    recent: (f64, f64),
    /// Where it was when the active swipe last sent its movement.
    sent: (f64, f64),
    landed_at: Instant,
    left_at: Option<Instant>,
    /// It is a finger of the active swipe.
    finger: bool,
    /// It was beside a swipe that ended, so it is none of its fingers.
    beside: bool,
    /// macOS says so, or it stayed behind while a swipe went on.
    rests: bool,
}

impl<I> Contact<I> {
    /// Whether it touches, and macOS does not say that it rests.
    fn is_active(&self) -> bool {
        self.left_at.is_none() && !self.touch.resting
    }

    fn is_in(&self, touches: &[SwipeSample<I>], same_identity: &impl Fn(&I, &I) -> bool) -> bool {
        touches
            .iter()
            .any(|touch| same_identity(&self.touch.identity, &touch.identity))
    }

    fn can_be_finger(&self) -> bool {
        !self.rests && !self.beside
    }

    /// The normalized way from `from` to where it is now.
    fn way(&self, from: (f64, f64)) -> (f64, f64) {
        (from.0 - self.touch.x, from.1 - self.touch.y)
    }

    /// The same in mm.
    fn way_mm(&self, from: (f64, f64)) -> (f64, f64) {
        let mm = |way: f64, points: f64, fallback: f64| {
            if points.is_finite() && points > 0.0 {
                way * points * 25.4 / 72.0
            } else {
                way * fallback
            }
        };
        let (horiz, vert) = self.way(from);
        (
            mm(
                horiz,
                self.touch.device_width_points,
                FALLBACK_MM_PER_NORM.0,
            ),
            mm(
                vert,
                self.touch.device_height_points,
                FALLBACK_MM_PER_NORM.1,
            ),
        )
    }

    fn travel_mm(&self) -> (f64, f64) {
        self.way_mm(self.start)
    }
}

/// What the last frame changed about which contacts are active.
#[derive(Clone, Copy, Default)]
struct Change {
    any: bool,
    /// A finger of the active swipe is gone.
    finger_left: bool,
    /// One that can be a finger lifted soon after it landed, and others stay.
    newcomer_left: bool,
    /// How many could be fingers before the frame.
    before: usize,
}

/// Every contact on the trackpad.
pub(super) struct Contacts<I> {
    list: Vec<Contact<I>>,
    change: Change,
    seen_at: Option<Instant>,
    recent_at: Option<Instant>,
}

impl<I> Default for Contacts<I> {
    fn default() -> Self {
        Self {
            list: Vec::new(),
            change: Change::default(),
            seen_at: None,
            recent_at: None,
        }
    }
}

fn since(now: Instant, at: Option<Instant>) -> Duration {
    at.map_or(Duration::MAX, |at| now.saturating_duration_since(at))
}

impl<I> Contacts<I> {
    fn active(&self) -> impl Iterator<Item = &Contact<I>> {
        self.list.iter().filter(|contact| contact.is_active())
    }

    pub(super) fn count(&self) -> usize {
        self.active().count()
    }

    /// The active contacts that can be the fingers of a swipe.
    fn fingers(&self) -> impl Iterator<Item = &Contact<I>> {
        self.active().filter(|contact| contact.can_be_finger())
    }

    /// Whether one of `touches` is a finger that was already there.
    pub(super) fn knows_any(
        &self,
        touches: &[SwipeSample<I>],
        same_identity: &impl Fn(&I, &I) -> bool,
    ) -> bool {
        self.fingers()
            .any(|contact| contact.is_in(touches, same_identity))
    }

    /// Whether a finger that was there at `at` still touches.
    pub(super) fn any_since(&self, at: Option<Instant>) -> bool {
        self.fingers().any(|contact| Some(contact.landed_at) <= at)
    }

    /// Forgets what the contacts did, for a new hand with `touches`.
    pub(super) fn forget(
        &mut self,
        touches: &[SwipeSample<I>],
        same_identity: &impl Fn(&I, &I) -> bool,
    ) {
        self.list
            .retain(|contact| contact.is_in(touches, same_identity));
        for contact in &mut self.list {
            contact.finger = false;
            contact.beside = false;
            contact.rests = false;
        }
    }

    /// Follows every contact to `touches`.
    pub(super) fn follow(
        &mut self,
        mut touches: Vec<SwipeSample<I>>,
        now: Instant,
        same_identity: &impl Fn(&I, &I) -> bool,
    ) {
        touches.retain(|touch| touch.x.is_finite() && touch.y.is_finite());
        self.list.retain(|contact| {
            contact.left_at.is_none() || since(now, contact.left_at) <= RETOUCH_WINDOW
        });
        let stirred = self.active().any(|contact| {
            let (horiz, vert) = contact.way_mm(contact.recent);
            horiz.abs().max(vert.abs()) >= MIN_COMMIT_FRAME_MM
        });
        if let Some(seen_at) = self.seen_at
            && (stirred || since(seen_at, self.recent_at) >= RECENT_MOTION_WINDOW)
        {
            self.recent_at = Some(seen_at);
            for contact in &mut self.list {
                contact.recent = (contact.touch.x, contact.touch.y);
            }
        }
        self.seen_at = Some(now);

        let mut change = Change {
            before: self.fingers().count(),
            ..Change::default()
        };
        // Whether the way of every contact counts from here.
        let mut afresh = false;
        for contact in self.list.iter_mut().filter(|c| c.left_at.is_none()) {
            let was_active = contact.is_active();
            let rested = contact.rests;
            let touch = touches
                .iter()
                .position(|touch| same_identity(&contact.touch.identity, &touch.identity));
            if let Some(touch) = touch {
                contact.touch = touches.swap_remove(touch);
                contact.rests |= contact.touch.resting;
            } else {
                contact.left_at = Some(now);
                change.newcomer_left |=
                    contact.can_be_finger() && since(now, Some(contact.landed_at)) < REST_TIME;
            }
            if was_active != contact.is_active() {
                // One that rested before is still no finger of the hand.
                change.any |= !rested;
                afresh |= !rested && (contact.left_at.is_some() || contact.finger);
                change.finger_left |= was_active && contact.finger;
            }
        }
        for touch in touches {
            change.any |= !touch.resting;
            afresh |= !touch.resting;
            self.land(touch, now);
        }
        change.newcomer_left &= self.count() > 0;
        if afresh {
            self.recent_at = Some(now);
            for contact in &mut self.list {
                contact.start = (contact.touch.x, contact.touch.y);
                contact.recent = contact.start;
            }
        }
        self.change = change;
    }

    /// Adds a contact. The trackpad can lose one for a moment and then gives
    /// it a new identity. A palm is still where it was then.
    fn land(&mut self, touch: SwipeSample<I>, now: Instant) {
        let palm = self.list.iter_mut().find(|contact| {
            let (horiz, vert) = contact.way_mm((touch.x, touch.y));
            contact.left_at.is_some()
                && !contact.can_be_finger()
                && horiz.hypot(vert) < ARM_DISTANCE_MM
        });
        if let Some(palm) = palm {
            palm.touch = touch;
            palm.left_at = None;
            return;
        }
        let at = (touch.x, touch.y);
        self.list.push(Contact {
            rests: touch.resting,
            touch,
            start: at,
            recent: at,
            sent: at,
            landed_at: now,
            left_at: None,
            finger: false,
            beside: false,
        });
    }
}

fn mean(values: impl Iterator<Item = f64>) -> f64 {
    let (total, count) = values.fold((0.0, 0_u32), |(total, count), value| {
        (total + value, count + 1)
    });
    total / f64::from(count.max(1))
}

/// Whether a contact that moved `along` mm the same way is a finger of the hand
/// that swiped `swipe` mm at the same time and `whole` mm in all.
fn goes_along(along: f64, swipe: f64, whole: f64, least: f64) -> bool {
    along.min(swipe) >= least && along >= ALONG_RATIO * swipe && along >= UNDO_RATIO * whole
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CommitCheck {
    /// All cumulative, excluded-contact, and recent-motion checks passed.
    Ready,
    /// The fingers have gone far enough, but one of them, or an excluded
    /// contact that creeps along, may still change the count, so arming should
    /// remain pending rather than rejecting.
    NeedsRecentMotion,
    /// An excluded (non-selected) contact moved past `MIN_FINGER_ARM_MM`.
    ExcludedMoved,
    /// Cumulative threshold, axis dominance, or finger count did not pass yet.
    NotReady,
}

/// The active contacts of a hand that move together along one axis, while no
/// swipe is active yet.
///
/// A contact belongs to them when it has moved at least `MIN_FINGER_ARM_MM` in
/// the dominant direction and at least `COHERENCE_RATIO` of the farthest one.
/// Stationary or passively drifting palms and thumbs do not.
struct Group<'a, I> {
    hand: &'a Contacts<I>,
    axis: SwipeAxis,
    /// How far the farthest contact went, in mm.
    lead: f64,
    /// No contact moved lately.
    still: bool,
}

impl<'a, I> Group<'a, I> {
    fn new(hand: &'a Contacts<I>, axis: SwipeAxis, now: Instant) -> Self {
        let lead = hand
            .active()
            .map(|contact| axis.of(contact.travel_mm()))
            .fold(
                0.0,
                |lead: f64, way| {
                    if way.abs() > lead.abs() { way } else { lead }
                },
            );
        let still = since(now, hand.recent_at) >= RECENT_MOTION_WINDOW;
        Self {
            hand,
            axis,
            lead,
            still,
        }
    }

    fn holds(&self, contact: &Contact<I>) -> bool {
        let along = self.axis.of(contact.travel_mm()) * self.lead.signum();
        contact.is_active() && along >= MIN_FINGER_ARM_MM.max(COHERENCE_RATIO * self.lead.abs())
    }

    fn members(&self) -> impl Iterator<Item = &'a Contact<I>> {
        self.hand.active().filter(|contact| self.holds(contact))
    }

    fn mean(&self, of: impl Fn((f64, f64)) -> f64) -> f64 {
        mean(self.members().map(|contact| of(contact.travel_mm())))
    }

    fn recent_mm(&self, contact: &Contact<I>) -> f64 {
        if self.still {
            return 0.0;
        }
        self.axis.of(contact.way_mm(contact.recent)) * self.lead.signum()
    }

    /// Whether these are more than `fingers`, or one of them stayed behind
    /// while the hand swiped before.
    fn outnumbers(&self, fingers: usize, swiped: f64) -> bool {
        let whole = swiped.abs() + self.lead.abs();
        let along = |contact: &&Contact<I>| {
            let along = self.axis.of(contact.travel_mm()) * self.lead.signum();
            goes_along(along, self.lead.abs(), whole, MIN_FINGER_ARM_MM)
        };
        self.hand.active().filter(along).count() > fingers
            || swiped != 0.0 && self.hand.active().filter(along).any(|c| !c.can_be_finger())
    }

    fn check(&self, fingers: usize) -> CommitCheck {
        if self.members().count() != fingers {
            return CommitCheck::NotReady;
        }
        let mean_primary = self.mean(|way| self.axis.of(way)).abs();
        let mean_cross = self.mean(|way| self.axis.across(way)).abs();
        let others = || self.hand.active().filter(|contact| !self.holds(contact));
        if others().any(|contact| {
            let (horiz, vert) = contact.travel_mm();
            horiz.abs().max(vert.abs()) >= MIN_FINGER_ARM_MM
        }) {
            return CommitCheck::ExcludedMoved;
        }
        if mean_primary < ARM_DISTANCE_MM || mean_primary < AXIS_DOMINANCE * mean_cross {
            return CommitCheck::NotReady;
        }
        let creep = CREEP_MM.max(UNDO_RATIO * mean_primary);
        let creeps = others().any(|contact| {
            self.axis.of(contact.travel_mm()) * self.lead.signum() >= creep
                || self.recent_mm(contact) >= MIN_COMMIT_FRAME_MM
        });
        let fastest = self
            .members()
            .map(|contact| self.recent_mm(contact).abs())
            .fold(0.0, f64::max);
        let floor = MIN_COMMIT_FRAME_MM.max(COHERENCE_RATIO * fastest);
        if creeps || self.members().any(|c| self.recent_mm(c) < floor) {
            return CommitCheck::NeedsRecentMotion;
        }
        CommitCheck::Ready
    }
}

#[derive(Clone, Copy, Default)]
enum SwipeState {
    /// Watches how far the contacts travel until enough of them move together
    /// past `ARM_DISTANCE_MM`.
    #[default]
    Arming,
    /// Committed to `axis` until one of its `fingers` leaves.
    Active { axis: SwipeAxis, fingers: usize },
    /// Disqualified until a contact lands or leaves.
    Rejected,
}

/// Decides when the contacts of a hand are a swipe.
#[derive(Default)]
pub(super) struct Swipe {
    state: SwipeState,
    /// How far the swipes of this hand went, in mm.
    travel: f64,
    /// When the last one ended, so a retouch soon after goes on with it.
    ended: Option<(Instant, SwipeAxis)>,
}

impl Swipe {
    pub(super) fn is_active(&self) -> bool {
        matches!(self.state, SwipeState::Active { .. })
    }

    /// Whether an active swipe is still one with these settings.
    pub(super) fn fits(&self, wanted: usize, vertical: bool) -> bool {
        match self.state {
            SwipeState::Active { axis, fingers } => {
                fingers == wanted && (axis == SwipeAxis::Horizontal || vertical)
            }
            _ => true,
        }
    }

    /// Whether a retouch at `now` goes on with the swipe that ended last.
    pub(super) fn can_resume(&self, now: Instant) -> bool {
        self.ended
            .is_some_and(|(at, _)| since(now, Some(at)) <= RETOUCH_WINDOW)
    }

    /// Follows the swipe to where `hand` is now. It goes along one of `axes`.
    pub(super) fn sample<I>(
        &mut self,
        hand: &mut Contacts<I>,
        fingers: usize,
        axes: &[SwipeAxis],
        now: Instant,
    ) -> SwipeSampleOutcome {
        let change = hand.change;
        match self.state {
            SwipeState::Active { axis, .. } if change.finger_left => {
                self.state = SwipeState::Arming;
                self.ended = Some((now, axis));
                for contact in &mut hand.list {
                    contact.beside |= !contact.finger;
                    contact.finger = false;
                }
                return SwipeSampleOutcome::Ended;
            }
            SwipeState::Active { axis, .. } => return self.go_on(hand, axis),
            SwipeState::Rejected if !change.any => return SwipeSampleOutcome::Rejected,
            _ if change.any => {
                self.state = SwipeState::Arming;
                let back = hand.fingers().count();
                if change.newcomer_left && change.before > fingers
                    || self.can_resume(now) && back > fingers
                {
                    return SwipeSampleOutcome::Outnumbered;
                }
                if back == fingers
                    && self.can_resume(now)
                    && let Some((_, axis)) = self.ended.take()
                {
                    self.activate(hand, axis, Contact::can_be_finger);
                    return SwipeSampleOutcome::Resumed;
                }
                return SwipeSampleOutcome::Pending;
            }
            _ => {}
        }
        if hand.count() < fingers {
            return SwipeSampleOutcome::Pending;
        }
        self.arm(hand, fingers, axes, now)
    }

    fn activate<I>(
        &mut self,
        hand: &mut Contacts<I>,
        axis: SwipeAxis,
        is_finger: impl Fn(&Contact<I>) -> bool,
    ) {
        let mut fingers = 0;
        for contact in &mut hand.list {
            contact.finger = contact.is_active() && is_finger(contact);
            contact.sent = (contact.touch.x, contact.touch.y);
            fingers += usize::from(contact.finger);
        }
        self.state = SwipeState::Active { axis, fingers };
    }

    fn arm<I>(
        &mut self,
        hand: &mut Contacts<I>,
        fingers: usize,
        axes: &[SwipeAxis],
        now: Instant,
    ) -> SwipeSampleOutcome {
        let horiz = Group::new(hand, SwipeAxis::Horizontal, now);
        let vert = Group::new(hand, SwipeAxis::Vertical, now);
        if horiz.outnumbers(fingers, self.travel) || vert.outnumbers(fingers, self.travel) {
            self.state = SwipeState::Rejected;
            return SwipeSampleOutcome::Outnumbered;
        }
        let strays = |group: &Group<I>, check| {
            group.lead.abs() >= REJECT_DISAGREE_MM
                && (group.members().count() != fingers || check == CommitCheck::ExcludedMoved)
        };
        let sideways = axes.contains(&SwipeAxis::Horizontal);
        let vertical = axes.contains(&SwipeAxis::Vertical);
        let check = horiz.check(fingers);
        match check {
            CommitCheck::Ready if sideways => return self.commit(hand, SwipeAxis::Horizontal, now),
            CommitCheck::NeedsRecentMotion => return SwipeSampleOutcome::Pending,
            _ => {}
        }
        let mut stray = check == CommitCheck::Ready || strays(&horiz, check);
        let up_or_down = vert.mean(|way| way.1).abs();
        if vert.members().count() >= 2
            && up_or_down >= ARM_DISTANCE_MM
            && up_or_down > vert.mean(|way| way.0).abs()
        {
            let check = vert.check(fingers);
            match check {
                CommitCheck::Ready if vertical => {
                    return self.commit(hand, SwipeAxis::Vertical, now);
                }
                CommitCheck::NeedsRecentMotion if vertical => return SwipeSampleOutcome::Pending,
                _ => stray |= !vertical || strays(&vert, check),
            }
        }
        if stray {
            self.state = SwipeState::Rejected;
            return SwipeSampleOutcome::Rejected;
        }
        SwipeSampleOutcome::Pending
    }

    fn commit<I>(
        &mut self,
        hand: &mut Contacts<I>,
        axis: SwipeAxis,
        now: Instant,
    ) -> SwipeSampleOutcome {
        let group = Group::new(hand, axis, now);
        let delta = group
            .members()
            .map(|contact| axis.of(contact.way(contact.recent)))
            .sum();
        let movement = match axis {
            SwipeAxis::Horizontal => SwipeMovement::Horizontal {
                delta,
                distance_cm: physical_swipe_distance_cm(group.members().map(|contact| {
                    (
                        contact.way(contact.start).0,
                        contact.touch.device_width_points,
                    )
                })),
            },
            SwipeAxis::Vertical => SwipeMovement::Vertical(delta),
        };
        self.travel += group.mean(|way| axis.of(way));
        let lead = group.lead;
        self.activate(hand, axis, |contact| {
            let along = axis.of(contact.travel_mm()) * lead.signum();
            along >= MIN_FINGER_ARM_MM.max(COHERENCE_RATIO * lead.abs())
        });
        SwipeSampleOutcome::Movement {
            movement,
            just_committed: true,
        }
    }

    /// Follows an active swipe, and every contact beside it: one that goes
    /// along is a finger too many, and any other rests and changes nothing.
    fn go_on<I>(&mut self, hand: &mut Contacts<I>, axis: SwipeAxis) -> SwipeSampleOutcome {
        let fingers = || hand.active().filter(|contact| contact.finger);
        let step = mean(fingers().map(|c| axis.of(c.way_mm(c.sent))));
        let way = (
            mean(fingers().map(|c| c.travel_mm().0)),
            mean(fingers().map(|c| c.travel_mm().1)),
        );
        let swipe = way.0.hypot(way.1);
        let whole = swipe.max((self.travel + step).abs());
        // Once committed, stay locked to the winning axis and allow any finger
        // to continue driving the strip (so a lagging finger mid-swipe stays smooth).
        let moved = fingers().any(|c| axis.of(c.way(c.sent)).abs() > SWIPE_THRESHOLD);
        let delta = fingers().map(|c| axis.of(c.way(c.sent))).sum();
        let movement = match axis {
            SwipeAxis::Horizontal => SwipeMovement::Horizontal {
                delta,
                distance_cm: physical_swipe_distance_cm(
                    fingers().map(|c| (c.way(c.sent).0, c.touch.device_width_points)),
                ),
            },
            SwipeAxis::Vertical => SwipeMovement::Vertical(delta),
        };
        for contact in &mut hand.list {
            if contact.finger || !contact.is_active() {
                continue;
            }
            let (horiz, vert) = contact.travel_mm();
            let along = (horiz * way.0 + vert * way.1) / swipe.max(f64::EPSILON);
            // One that stayed behind once must go as far as a swipe.
            let least = if contact.rests {
                ARM_DISTANCE_MM
            } else {
                MIN_FINGER_ARM_MM
            };
            if goes_along(along, swipe, whole, least) {
                *self = Self {
                    state: SwipeState::Rejected,
                    ..Self::default()
                };
                return SwipeSampleOutcome::Outnumbered;
            }
            contact.rests |= swipe >= ARM_DISTANCE_MM && along < UNDO_RATIO * swipe;
        }
        if !moved {
            return SwipeSampleOutcome::Pending;
        }
        self.travel += step;
        for contact in &mut hand.list {
            contact.sent = (contact.touch.x, contact.touch.y);
        }
        SwipeSampleOutcome::Movement {
            movement,
            just_committed: false,
        }
    }
}

pub(super) fn physical_swipe_distance_cm(
    deltas: impl IntoIterator<Item = (f64, f64)>,
) -> Option<f64> {
    let (total, count) = deltas.into_iter().try_fold(
        (0.0, 0_u32),
        |(total, count), (normalized_delta, width_points)| {
            (normalized_delta.is_finite() && width_points.is_finite() && width_points > 0.0)
                .then_some((
                    total + normalized_delta * width_points * 2.54 / 72.0,
                    count + 1,
                ))
        },
    )?;
    (count > 0).then_some(total / f64::from(count))
}
