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

use super::gesture::{GestureInput, TouchFrame};
use super::{GESTURE_MINIMAL_FINGERS, SWIPE_THRESHOLD};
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
    /// The fingers of the swipe that just ended were back within
    /// `RETOUCH_WINDOW`, so it goes on. With another contact beside them, this
    /// comes once they move.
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

/// What a contact is to the hand on the trackpad. Every question about the
/// hand is a question about roles.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Role {
    /// It touches, and it can still become a finger.
    New,
    /// It seems to rest: macOS says so, or it lies where the trackpad just
    /// lost a palm. It is not in the hand until that is no longer so.
    Resting,
    /// It moved with the hand, so it is a finger until it lifts.
    Finger,
    /// It stayed behind while the hand swiped. It is never a finger of a
    /// swipe, so the hand has one too many if it goes along later.
    Beside,
}

/// What a contact did, or what became of the hand around it.
#[derive(Clone, Copy)]
enum Sign {
    NewHand,
    Touches,
    Rests,
    WentAlong,
    StayedBehind,
}

impl Role {
    /// The only place where a role changes.
    fn after(self, sign: Sign) -> Self {
        match (self, sign) {
            (_, Sign::WentAlong) => Self::Finger,
            (_, Sign::StayedBehind) => Self::Beside,
            (_, Sign::NewHand) => Self::New,
            (Self::Finger | Self::Beside, _) => self,
            (_, Sign::Touches) => Self::New,
            (_, Sign::Rests) => Self::Resting,
        }
    }
}

/// One contact, from landing to lifting.
struct Contact<I> {
    touch: SwipeSample<I>,
    role: Role,
    /// Where it was when a contact last joined or left the hand.
    start: (f64, f64),
    /// How far it went from there, in mm. In a frame where a contact joins or
    /// leaves, this is how far it went until the frame before.
    travel: (f64, f64),
    /// Where it was a moment ago, at most `RECENT_MOTION_WINDOW`.
    recent: (f64, f64),
    /// Where it was when the active swipe last sent its movement.
    sent: (f64, f64),
    landed_at: Instant,
    left_at: Option<Instant>,
}

impl<I> Contact<I> {
    fn land(touch: SwipeSample<I>, sign: Sign, now: Instant) -> Self {
        let at = (touch.x, touch.y);
        Self {
            touch,
            role: Role::New.after(sign),
            start: at,
            travel: (0.0, 0.0),
            recent: at,
            sent: at,
            landed_at: now,
            left_at: None,
        }
    }

    fn touches(&self) -> bool {
        self.left_at.is_none()
    }

    fn can_be_finger(&self) -> bool {
        matches!(self.role, Role::New | Role::Finger)
    }

    fn in_hand(&self) -> bool {
        self.touches() && self.can_be_finger()
    }

    fn is_finger(&self) -> bool {
        self.touches() && self.role == Role::Finger
    }

    /// The normalized way from `from` to where it is now.
    fn way(&self, from: (f64, f64)) -> (f64, f64) {
        (from.0 - self.touch.x, from.1 - self.touch.y)
    }

    /// The same in mm.
    fn way_mm(&self, from: (f64, f64)) -> (f64, f64) {
        let (horiz, vert) = self.way(from);
        let mm = |points: f64, fallback: f64| {
            if points.is_finite() && points > 0.0 {
                points * 25.4 / 72.0
            } else {
                fallback
            }
        };
        (
            horiz * mm(self.touch.device_width_points, FALLBACK_MM_PER_NORM.0),
            vert * mm(self.touch.device_height_points, FALLBACK_MM_PER_NORM.1),
        )
    }

    /// Whether it is one more finger of a hand that went `swipe` mm while it
    /// went `along` mm the same way. One that stayed behind once must go as
    /// far as a swipe.
    fn goes_along(&self, along: f64, swipe: f64, whole: f64, least: f64) -> bool {
        let least = if self.role == Role::Beside {
            ARM_DISTANCE_MM
        } else {
            least
        };
        along.min(swipe) >= least && along >= ALONG_RATIO * swipe && along >= UNDO_RATIO * whole
    }
}

/// How the last frame changed the hand.
#[derive(Clone, Copy, Default)]
struct Change {
    /// A contact joined or left the hand.
    any: bool,
    finger_left: bool,
}

/// Every contact on the trackpad, and those that left it a moment ago.
pub(super) struct Contacts<I> {
    list: Vec<Contact<I>>,
    change: Change,
    seen_at: Option<Instant>,
    recent_at: Option<Instant>,
    /// How far its fingers went before a contact last joined or left, in mm.
    travel: f64,
}

impl<I> Default for Contacts<I> {
    fn default() -> Self {
        Self {
            list: Vec::new(),
            change: Change::default(),
            seen_at: None,
            recent_at: None,
            travel: 0.0,
        }
    }
}

fn since(now: Instant, at: Option<Instant>) -> Duration {
    at.map_or(Duration::MAX, |at| now.saturating_duration_since(at))
}

impl<I> Contacts<I> {
    fn hand(&self) -> impl Iterator<Item = &Contact<I>> {
        self.list.iter().filter(|contact| contact.in_hand())
    }

    /// The contacts that touch, and those that lifted in this frame.
    fn until_now(&self) -> impl Iterator<Item = &Contact<I>> {
        self.list
            .iter()
            .filter(|contact| contact.touches() || contact.left_at == self.seen_at)
    }

    /// How many fingers are down, as far as one can tell.
    pub(super) fn count(&self) -> usize {
        self.hand().count()
    }

    /// Whether a finger that was there at `at` still touches.
    pub(super) fn any_since(&self, at: Option<Instant>) -> bool {
        self.list
            .iter()
            .any(|contact| contact.is_finger() && Some(contact.landed_at) <= at)
    }

    /// Whether `touches` can only be another hand than the one that was here:
    /// something lands, and no finger of a hand that is down still touches.
    pub(super) fn are_replaced(
        &self,
        touches: &[SwipeSample<I>],
        same_identity: &impl Fn(&I, &I) -> bool,
    ) -> bool {
        let find = |touch: &SwipeSample<I>| {
            self.list.iter().find(|contact| {
                contact.touches() && same_identity(&contact.touch.identity, &touch.identity)
            })
        };
        let down = self.count() >= GESTURE_MINIMAL_FINGERS;
        touches.iter().any(|touch| find(touch).is_none())
            && !(down && touches.iter().filter_map(find).any(Contact::is_finger))
    }

    /// Forgets what the contacts did, for a new hand.
    pub(super) fn forget(&mut self) {
        self.list.retain(Contact::touches);
        self.tell(Sign::NewHand, |_| true);
        self.change.any = true;
        self.travel = 0.0;
    }

    /// Follows every contact to `touches`.
    pub(super) fn follow(
        &mut self,
        mut touches: Vec<SwipeSample<I>>,
        now: Instant,
        same_identity: &impl Fn(&I, &I) -> bool,
    ) {
        touches.retain(|touch| touch.x.is_finite() && touch.y.is_finite());
        self.list
            .retain(|contact| contact.touches() || since(now, contact.left_at) <= RETOUCH_WINDOW);
        self.start_afresh();
        self.seen_at = Some(now);

        let mut change = Change::default();
        for contact in &mut self.list {
            let was_in_hand = contact.in_hand();
            let touch = touches
                .iter()
                .position(|touch| same_identity(&contact.touch.identity, &touch.identity));
            if let Some(touch) = touch {
                let rested = contact.touch.resting;
                contact.touch = touches.swap_remove(touch);
                contact.left_at = None;
                if contact.touch.resting {
                    contact.role = contact.role.after(Sign::Rests);
                } else if rested || since(now, Some(contact.landed_at)) > RETOUCH_WINDOW {
                    contact.role = contact.role.after(Sign::Touches);
                }
            } else if contact.touches() {
                contact.left_at = Some(now);
                change.finger_left |= contact.role == Role::Finger;
            }
            change.any |= was_in_hand != contact.in_hand();
        }
        // What did not go along while the hand was complete is not of it.
        let fingers = self.list.iter().filter(|c| c.role == Role::Finger);
        let left = fingers.filter_map(|finger| finger.left_at).max();
        self.tell(Sign::StayedBehind, |contact| {
            contact.role == Role::New && contact.touches() && Some(contact.landed_at) < left
        });
        for touch in touches {
            change.any |= self.land(touch, now);
        }
        self.change = change;
        for contact in self.list.iter_mut().filter(|_| !change.any) {
            // What rests goes nowhere with the hand.
            if contact.role != Role::Resting {
                contact.travel = contact.way_mm(contact.start);
            }
        }
    }

    /// Lets the way of every contact count from where it is, once a contact
    /// has joined or left the hand, and the recent way every now and then.
    fn start_afresh(&mut self) {
        let stirred = self.hand().any(|contact| {
            let (horiz, vert) = contact.way_mm(contact.recent);
            horiz.abs().max(vert.abs()) >= MIN_COMMIT_FRAME_MM
        });
        let Some(seen_at) = self.seen_at.filter(|seen_at| {
            self.change.any || stirred || since(*seen_at, self.recent_at) >= RECENT_MOTION_WINDOW
        }) else {
            return;
        };
        self.recent_at = Some(seen_at);
        if self.change.any {
            let fingers = self.list.iter().filter(|c| c.role == Role::Finger);
            let way = mean_way(fingers);
            self.travel += way.0.hypot(way.1);
        }
        for contact in &mut self.list {
            contact.recent = (contact.touch.x, contact.touch.y);
            if self.change.any {
                contact.start = contact.recent;
                contact.travel = (0.0, 0.0);
            }
        }
    }

    /// Adds a contact. Returns whether it joins the hand.
    ///
    /// The trackpad can lose a palm for a moment and then gives it a new
    /// identity. So one that lands where a palm just was may be that palm.
    fn land(&mut self, touch: SwipeSample<I>, now: Instant) -> bool {
        let contacts = self.list.len();
        self.list.retain(|contact| {
            let (horiz, vert) = contact.way_mm((touch.x, touch.y));
            contact.touches()
                || contact.role != Role::Beside
                || horiz.hypot(vert) >= ARM_DISTANCE_MM
        });
        let rests = touch.resting || self.list.len() < contacts;
        let sign = if rests { Sign::Rests } else { Sign::Touches };
        self.list.push(Contact::land(touch, sign, now));
        !rests
    }

    fn fingers(&self) -> impl Iterator<Item = &Contact<I>> {
        self.list.iter().filter(|contact| contact.is_finger())
    }

    /// How the fingers moved: how far they pulled since `from`, and how far
    /// they went on the trackpad since `start`.
    fn movement(
        &self,
        axis: SwipeAxis,
        from: fn(&Contact<I>) -> (f64, f64),
        start: fn(&Contact<I>) -> (f64, f64),
    ) -> SwipeMovement {
        let delta = self.fingers().map(|c| axis.of(c.way(from(c)))).sum();
        match axis {
            SwipeAxis::Horizontal => SwipeMovement::Horizontal {
                delta,
                distance_cm: physical_swipe_distance_cm(
                    self.fingers()
                        .map(|c| (c.way(start(c)).0, c.touch.device_width_points)),
                ),
            },
            SwipeAxis::Vertical => SwipeMovement::Vertical(delta),
        }
    }

    fn note_sent(&mut self) {
        for contact in &mut self.list {
            contact.sent = (contact.touch.x, contact.touch.y);
        }
    }

    /// Whether more than `fingers` contacts are fingers, or a contact that an
    /// earlier swipe of this hand left behind goes along with a finger now.
    fn is_outnumbered(&mut self, fingers: usize) -> bool {
        // A contact that lifts or rests now has shown all that it will, so any
        // way that it went with the others makes it a finger. One that never
        // moved was none, and the hand is as if it had not touched.
        let least = if self.change.any {
            CREEP_MM
        } else {
            MIN_FINGER_ARM_MM
        };
        // Along the one axis that it goes, a palm that drifts across it is not
        // taken for its lead.
        let horiz = Lead::of(self, SwipeAxis::Horizontal);
        let vert = Lead::of(self, SwipeAxis::Vertical);
        let sideways = horiz.mm.abs() >= vert.mm.abs();
        let lead = if sideways { horiz } else { vert };
        let (swipe, whole) = (lead.mm.abs(), self.travel + lead.mm.abs());
        let is_one = |contact: &Contact<I>| {
            contact.role == Role::Finger
                || contact.goes_along(lead.along(contact), swipe, whole, least)
        };
        let late = |contact: &Contact<I>| contact.role == Role::Beside && is_one(contact);
        let too_many = self.until_now().filter(|contact| is_one(contact)).count() > fingers
            || self.fingers().next().is_some() && self.until_now().any(late);
        if too_many {
            self.tell(Sign::WentAlong, is_one);
        }
        too_many
    }

    /// Tells the contacts for which `is` holds what they did.
    fn tell(&mut self, sign: Sign, is: impl Fn(&Contact<I>) -> bool) {
        for contact in &mut self.list {
            if is(contact) {
                contact.role = contact.role.after(sign);
            }
        }
    }
}

/// How far `contacts` went on average.
fn mean_way<'a, I: 'a>(contacts: impl Iterator<Item = &'a Contact<I>>) -> (f64, f64) {
    let (mut horiz, mut vert, mut count) = (0.0, 0.0, 0_u32);
    for Contact { travel, .. } in contacts {
        horiz += travel.0;
        vert += travel.1;
        count += 1;
    }
    let count = f64::from(count.max(1));
    (horiz / count, vert / count)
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

/// Where a hand goes along one axis: as far as its farthest contact.
#[derive(Clone, Copy)]
struct Lead {
    axis: SwipeAxis,
    mm: f64,
}

impl Lead {
    fn of<I>(hand: &Contacts<I>, axis: SwipeAxis) -> Self {
        let farthest = |lead: f64, way: f64| if way.abs() > lead.abs() { way } else { lead };
        let mm = hand
            .until_now()
            .filter(|contact| contact.can_be_finger())
            .map(|contact| axis.of(contact.travel))
            .fold(0.0, farthest);
        Self { axis, mm }
    }

    fn along<I>(self, contact: &Contact<I>) -> f64 {
        self.axis.of(contact.travel) * self.mm.signum()
    }

    /// Whether `contact` moves with the hand: at least `MIN_FINGER_ARM_MM` and
    /// at least `COHERENCE_RATIO` of the farthest one. A stationary or
    /// passively drifting palm or thumb does not.
    fn holds<I>(self, contact: &Contact<I>) -> bool {
        contact.in_hand()
            && self.along(contact) >= MIN_FINGER_ARM_MM.max(COHERENCE_RATIO * self.mm.abs())
    }

    fn members<I>(self, hand: &Contacts<I>) -> impl Iterator<Item = &Contact<I>> {
        hand.hand().filter(move |contact| self.holds(contact))
    }

    /// How far the members go along and across, on average.
    fn mean<I>(self, hand: &Contacts<I>) -> (f64, f64) {
        let way = mean_way(self.members(hand));
        (self.axis.of(way).abs(), self.axis.across(way).abs())
    }

    /// Whether the members are a swipe with `fingers`.
    fn check<I>(self, hand: &Contacts<I>, fingers: usize) -> CommitCheck {
        if self.members(hand).count() != fingers {
            return CommitCheck::NotReady;
        }
        let others = || hand.hand().filter(|contact| !self.holds(contact));
        if others()
            .any(|contact| contact.travel.0.abs().max(contact.travel.1.abs()) >= MIN_FINGER_ARM_MM)
        {
            return CommitCheck::ExcludedMoved;
        }
        let (along, across) = self.mean(hand);
        if along < ARM_DISTANCE_MM || along < AXIS_DOMINANCE * across {
            return CommitCheck::NotReady;
        }
        let still = |now| since(now, hand.recent_at) >= RECENT_MOTION_WINDOW;
        let still = hand.seen_at.is_none_or(still);
        let recent = |contact: &Contact<I>| {
            let way = self.axis.of(contact.way_mm(contact.recent)) * self.mm.signum();
            if still { 0.0 } else { way }
        };
        let creep = CREEP_MM.max(UNDO_RATIO * along);
        let creeps = others()
            .any(|contact| self.along(contact) >= creep || recent(contact) >= MIN_COMMIT_FRAME_MM);
        let fastest = self
            .members(hand)
            .map(|c| recent(c).abs())
            .fold(0.0, f64::max);
        let floor = MIN_COMMIT_FRAME_MM.max(COHERENCE_RATIO * fastest);
        if creeps || self.members(hand).any(|contact| recent(contact) < floor) {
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
    /// When the last one ended, so a retouch soon after goes on with it. It
    /// stays until a contact lands or leaves later than that.
    ended: Option<(Instant, SwipeAxis)>,
}

impl Swipe {
    pub(super) fn is_active(&self) -> bool {
        matches!(self.state, SwipeState::Active { .. })
    }

    /// Whether an active swipe is still one with these settings.
    pub(super) fn fits(&self, wanted: usize, vertical: bool) -> bool {
        let SwipeState::Active { axis, fingers } = self.state else {
            return true;
        };
        fingers == wanted && (axis == SwipeAxis::Horizontal || vertical)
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
                return SwipeSampleOutcome::Ended;
            }
            SwipeState::Active { axis, .. } if change.any => return Self::go_on(hand, axis),
            SwipeState::Rejected if !change.any => return SwipeSampleOutcome::Rejected,
            _ => {}
        }
        // Whether the fingers of the swipe that just ended are back.
        let back = |(at, _): &_| since(now, Some(*at)) <= RETOUCH_WINDOW;
        self.ended = self.ended.filter(|ended| !change.any || back(ended));
        if self.ended.is_some() && change.any && hand.count() > fingers {
            // Which of them they are shows once they move, however far the
            // swipe went before.
            hand.travel = 0.0;
        }
        if hand.is_outnumbered(fingers) {
            // What is left of it is no swipe until a contact lands or leaves.
            *self = Self {
                state: SwipeState::Rejected,
                ended: None,
            };
            return SwipeSampleOutcome::Outnumbered;
        }
        if let SwipeState::Active { axis, .. } = self.state {
            return Self::go_on(hand, axis);
        }
        if let Some((_, axis)) = self.ended.filter(|_| change.any && hand.count() == fingers) {
            self.activate(hand, axis);
            return SwipeSampleOutcome::Resumed;
        }
        if change.any {
            self.state = SwipeState::Arming;
        }
        if change.any || hand.count() < fingers {
            return SwipeSampleOutcome::Pending;
        }
        self.arm(hand, fingers, axes)
    }

    fn activate<I>(&mut self, hand: &mut Contacts<I>, axis: SwipeAxis) {
        hand.tell(Sign::WentAlong, Contact::in_hand);
        hand.note_sent();
        let fingers = hand.count();
        self.state = SwipeState::Active { axis, fingers };
        self.ended = None;
    }

    fn arm<I>(
        &mut self,
        hand: &mut Contacts<I>,
        fingers: usize,
        axes: &[SwipeAxis],
    ) -> SwipeSampleOutcome {
        let horiz = Lead::of(hand, SwipeAxis::Horizontal);
        let vert = Lead::of(hand, SwipeAxis::Vertical);
        let strays = |lead: Lead, check| {
            lead.mm.abs() >= REJECT_DISAGREE_MM
                && (lead.members(hand).count() != fingers || check == CommitCheck::ExcludedMoved)
        };
        let sideways = axes.contains(&SwipeAxis::Horizontal);
        let vertical = axes.contains(&SwipeAxis::Vertical);
        let check = horiz.check(hand, fingers);
        match check {
            CommitCheck::Ready if sideways => return self.commit(hand, horiz),
            CommitCheck::NeedsRecentMotion => return SwipeSampleOutcome::Pending,
            _ => {}
        }
        let mut stray = check == CommitCheck::Ready || strays(horiz, check);
        let (up_or_down, across) = vert.mean(hand);
        if vert.members(hand).count() >= 2 && up_or_down >= ARM_DISTANCE_MM && up_or_down > across {
            let check = vert.check(hand, fingers);
            match check {
                CommitCheck::Ready if vertical => return self.commit(hand, vert),
                CommitCheck::NeedsRecentMotion if vertical => return SwipeSampleOutcome::Pending,
                _ => stray |= !vertical || strays(vert, check),
            }
        }
        if stray {
            self.state = SwipeState::Rejected;
            return SwipeSampleOutcome::Rejected;
        }
        SwipeSampleOutcome::Pending
    }

    fn commit<I>(&mut self, hand: &mut Contacts<I>, lead: Lead) -> SwipeSampleOutcome {
        let goes_on = self.ended.is_some_and(|(_, axis)| axis == lead.axis);
        hand.tell(Sign::StayedBehind, |contact| {
            contact.touches() && !lead.holds(contact)
        });
        self.activate(hand, lead.axis);
        if goes_on {
            // The next frame sends the way of this one too.
            for contact in &mut hand.list {
                contact.sent = contact.recent;
            }
            return SwipeSampleOutcome::Resumed;
        }
        SwipeSampleOutcome::Movement {
            movement: hand.movement(lead.axis, |contact| contact.recent, |contact| contact.start),
            just_committed: true,
        }
    }

    /// Follows an active swipe. What stays behind it is no finger of it.
    fn go_on<I>(hand: &mut Contacts<I>, axis: SwipeAxis) -> SwipeSampleOutcome {
        let lead = Lead::of(hand, axis);
        if !hand.change.any && lead.mm.abs() >= ARM_DISTANCE_MM {
            hand.tell(Sign::StayedBehind, |contact| {
                contact.touches()
                    && !contact.is_finger()
                    && lead.along(contact) < UNDO_RATIO * lead.mm.abs()
            });
        }
        // Once committed, stay locked to the winning axis and allow any finger
        // to continue driving the strip (so a lagging finger mid-swipe stays smooth).
        if !hand
            .fingers()
            .any(|contact| axis.of(contact.way(contact.sent)).abs() > SWIPE_THRESHOLD)
        {
            return SwipeSampleOutcome::Pending;
        }
        let movement = hand.movement(axis, |contact| contact.sent, |contact| contact.sent);
        hand.note_sent();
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
