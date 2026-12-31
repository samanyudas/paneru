//! What the fingers on the trackpad do: move the strip, open or close the
//! window overview, or nothing that Miri handles.
//!
//! [`Gestures`] is a pure function of the touches, the settings, and the time,
//! so tests drive the same code as the event tap without macOS.
//!
//! Fingers never land or lift at the same instant, so macOS reports three
//! fingers for a while before and after it reports four. A [`Hand`] therefore
//! has one [`Owner`] from the first touch to the last lift. Once it had too
//! many fingers for the strip, nothing that is left of it moves the strip.

use std::time::Instant;

use tracing::warn;

use super::overview::{self, OverviewTap};
use super::swipe::{
    SWIPE_RETOUCH_WINDOW, SwipeAccumulator, SwipeAxis, SwipeEnd, SwipeMovement, SwipeSample,
    SwipeSampleOutcome,
};
use super::{
    CG_MOMENTUM_PHASE_END, CG_SCROLL_PHASE_BEGAN, CG_SCROLL_PHASE_MAY_BEGIN,
    GESTURE_MINIMAL_FINGERS, GESTURE_MOMENTUM_MAX_SUPPRESS, POST_SWIPE_SCROLL_GRACE,
    VERTICAL_GESTURE_SCROLL_SUPPRESS,
};
use crate::config::Config;
use crate::events::Event;

#[cfg(test)]
mod tests;

/// One trackpad gesture event from macOS.
pub(super) enum GestureInput<I> {
    /// macOS says that every finger is gone.
    Ended {
        cancelled: bool,
    },
    /// A phase event without touches between two samples. It is not a lift.
    Empty,
    Touches(TouchFrame<I>),
}

/// The fingers on the trackpad, as one gesture event saw them.
pub(super) struct TouchFrame<I> {
    /// The fingers that touch and do not rest.
    pub(super) touches: Vec<SwipeSample<I>>,
    /// How many more touch, but only rest, as macOS says of a thumb or a palm.
    pub(super) resting: usize,
    pub(super) any_began: bool,
    pub(super) all_began: bool,
    pub(super) any_lifted: bool,
}

/// The settings that decide what a gesture does.
#[derive(Clone, Copy, Debug)]
pub(super) struct GestureSettings {
    /// How many fingers move the strip.
    pub(super) strip: Option<usize>,
    /// Whether the strip swipe also goes up and down.
    pub(super) vertical: bool,
    /// How many fingers open and close the overview.
    pub(super) overview: Option<usize>,
    /// The overview covers the strip, so no swipe moves it.
    pub(super) overview_open: bool,
}

impl GestureSettings {
    pub(super) fn read(config: &Config) -> Self {
        let enough = |fingers: &usize| *fingers >= GESTURE_MINIMAL_FINGERS;
        Self {
            strip: config.swipe_gesture_fingers().filter(enough),
            vertical: config.swipe_vertical(),
            overview: config.overview_swipe_fingers().filter(enough),
            overview_open: overview::is_open(),
        }
    }

    /// How many fingers move the strip now.
    pub(super) fn strip_now(&self) -> Option<usize> {
        self.strip.filter(|_| !self.overview_open)
    }
}

/// The phases of one `ScrollWheel` event.
#[derive(Clone, Copy, Debug)]
pub(super) struct ScrollSample {
    /// Whether it comes from a trackpad and not from a wheel with notches.
    pub(super) continuous: bool,
    pub(super) phase: i64,
    pub(super) momentum: i64,
}

/// What becomes of a scroll that macOS made out of a swipe with three or more
/// fingers.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum ScrollClaim {
    /// Miri does nothing with it. macOS and the apps get it.
    NotMiri,
    /// Miri used the swipe, so nobody gets the scroll.
    Nobody,
}

/// What a hand does until it leaves the trackpad.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Owner {
    #[default]
    Undecided,
    /// It moves the strip, or did.
    Strip,
    Overview,
    /// It had more fingers than the strip swipe takes.
    TooMany,
}

/// Three or more fingers, from landing to lifting. A gap no longer than
/// [`SWIPE_RETOUCH_WINDOW`] is the trackpad losing the fingers for a moment.
#[derive(Debug, Default)]
struct Hand {
    owner: Owner,
    /// Whether three or more fingers touch now.
    down: bool,
    /// When three or more fingers last touched.
    last_down: Option<Instant>,
    /// The most fingers it had, without those that turned out to rest.
    most: usize,
    /// How many contacts rested beside its strip swipe. They come back with it
    /// when the trackpad loses it for a moment.
    palms: usize,
    /// How many fingers touched last, with those that rest.
    contacts: usize,
    scroll: Option<ScrollClaim>,
}

/// The scroll events that belong to the last swipe.
#[derive(Debug)]
struct ScrollTail {
    claim: ScrollClaim,
    /// When its fingers last touched.
    since: Instant,
    /// Its momentum has begun and not ended.
    coasting: bool,
}

pub(super) struct Gestures<I> {
    hand: Hand,
    strip: SwipeAccumulator<I>,
    overview: SwipeAccumulator<I>,
    scroll_tail: Option<ScrollTail>,
    invalid_device_size_warned: bool,
}

impl<I> Default for Gestures<I> {
    fn default() -> Self {
        Self {
            hand: Hand::default(),
            strip: SwipeAccumulator::default(),
            overview: SwipeAccumulator::default(),
            scroll_tail: None,
            invalid_device_size_warned: false,
        }
    }
}

impl<I: Clone> Gestures<I> {
    /// Follows one gesture event and sends what it does to `emit`. Returns
    /// true to keep the event from macOS and the apps.
    pub(super) fn step(
        &mut self,
        input: GestureInput<I>,
        settings: &GestureSettings,
        tap: &mut OverviewTap,
        now: Instant,
        same_identity: impl Fn(&I, &I) -> bool,
        emit: &mut impl FnMut(Event),
    ) -> bool {
        if !settings
            .strip_now()
            .is_some_and(|fingers| self.strip.is_active_compatible(fingers, settings.vertical))
        {
            self.finish_strip_swipe(now, emit);
            self.strip.clear_retouch();
        }
        let frame = match input {
            GestureInput::Ended { cancelled } => {
                self.lift_hand(now);
                self.overview.end(now);
                self.finish_strip_swipe(now, emit);
                if cancelled {
                    self.strip.clear_retouch();
                }
                self.invalid_device_size_warned = false;
                return false;
            }
            // Swallowed while a swipe is active, so macOS does not see stray
            // gesture phases mid-swipe.
            GestureInput::Empty => {
                return self.overview.is_active_along(SwipeAxis::Vertical)
                    || self.strip.is_active();
            }
            GestureInput::Touches(frame) => frame,
        };
        self.follow_hand(&frame, settings, now, emit);
        let ours = self.step_overview(&frame, settings, tap, now, &same_identity, emit)
            || self.step_strip(frame, settings, now, &same_identity, emit);
        if self.strip.is_active()
            && let Some(fingers) = settings.strip
        {
            // Any other contact beside a strip swipe rests, so far.
            self.hand.most = fingers;
            self.hand.palms = self.strip.resting();
        }
        self.claim_scroll(now);
        ours
    }

    /// Forgets the fingers, because the event tap missed events or no gesture
    /// is on.
    pub(super) fn reset(&mut self, now: Instant, emit: &mut impl FnMut(Event)) {
        self.finish_strip_swipe(now, emit);
        *self = Self {
            scroll_tail: self.scroll_tail.take(),
            ..Self::default()
        };
    }

    /// Keeps track of the hand: whether it is a new one, and how many fingers
    /// it has.
    fn follow_hand(
        &mut self,
        frame: &TouchFrame<I>,
        settings: &GestureSettings,
        now: Instant,
        emit: &mut impl FnMut(Event),
    ) {
        // Touches that all just began are a new hand, also when macOS never
        // reported that the last one lifted.
        let landed = !self.hand.down || frame.all_began;
        let away = self
            .hand
            .last_down
            .is_none_or(|at| now.saturating_duration_since(at) > SWIPE_RETOUCH_WINDOW);
        if landed && away {
            self.finish_strip_swipe(now, emit);
            self.strip.clear_retouch();
            self.hand = Hand::default();
        }
        let fingers = frame.touches.len();
        let contacts = fingers + frame.resting;
        let lifted = frame.any_lifted || contacts < self.hand.contacts;
        self.count_fingers(settings, fingers, lifted, now, emit);
        if fingers < GESTURE_MINIMAL_FINGERS {
            self.lift_hand(now);
            return;
        }
        self.hand.down = true;
        self.hand.last_down = Some(now);
        self.hand.contacts = contacts;
    }

    /// Notes how many fingers touch now. A hand that had too many for the
    /// strip never moves it with those that are left.
    fn count_fingers(
        &mut self,
        settings: &GestureSettings,
        fingers: usize,
        lifted: bool,
        now: Instant,
        emit: &mut impl FnMut(Event),
    ) {
        let fingers = fingers.saturating_sub(self.hand.palms);
        // Beside an active swipe, `SwipeAccumulator` tells a finger from a palm.
        if let Some(strip) = settings.strip
            && !self.strip.is_active()
        {
            let fewer = (1..=strip).contains(&fingers) && self.hand.most > strip;
            if fewer && !lifted {
                // The contact is still there. macOS now says that it rests.
                self.hand.most = fingers;
            } else if fewer || (self.hand.owner == Owner::Strip && fingers > strip) {
                self.give_strip_back(Owner::TooMany, now, emit);
            }
        }
        self.hand.most = self.hand.most.max(fingers);
    }

    fn lift_hand(&mut self, now: Instant) {
        if self.hand.down {
            self.claim_scroll(now);
            self.hand.down = false;
            self.hand.last_down = Some(now);
        }
    }

    /// Gives the hand to `owner`, which is not the strip. If it has moved the
    /// strip, the strip goes back.
    fn give_strip_back(&mut self, owner: Owner, now: Instant, emit: &mut impl FnMut(Event)) {
        self.strip.end(now);
        self.strip.clear_retouch();
        if self.hand.owner == Owner::Strip {
            emit(Event::SwipeCancel);
        }
        self.hand.owner = owner;
    }

    /// Follows the swipe that opens and closes the overview. Returns true once
    /// the swipe is one.
    fn step_overview(
        &mut self,
        frame: &TouchFrame<I>,
        settings: &GestureSettings,
        tap: &mut OverviewTap,
        now: Instant,
        same_identity: &impl Fn(&I, &I) -> bool,
        emit: &mut impl FnMut(Event),
    ) -> bool {
        let Some(fingers) = settings.overview else {
            self.overview = SwipeAccumulator::default();
            return false;
        };
        if frame.touches.len() < fingers {
            let ours = self.overview.is_active_along(SwipeAxis::Vertical);
            self.overview.end(now);
            return ours && frame.any_lifted;
        }
        let outcome =
            self.overview
                .sample(frame.touches.clone(), fingers, true, now, same_identity);
        let ours = self.overview.is_active_along(SwipeAxis::Vertical);
        if ours && self.hand.owner != Owner::Overview {
            self.give_strip_back(Owner::Overview, now, emit);
        }
        if let Some(input) = tap.swiped(&outcome, fingers) {
            emit(Event::Overview(input));
        }
        ours
    }

    /// Follows the swipe that moves the strip. Returns true once the swipe is
    /// one.
    fn step_strip(
        &mut self,
        frame: TouchFrame<I>,
        settings: &GestureSettings,
        now: Instant,
        same_identity: &impl Fn(&I, &I) -> bool,
        emit: &mut impl FnMut(Event),
    ) -> bool {
        let Some(fingers) = settings.strip_now() else {
            return false;
        };
        if matches!(self.hand.owner, Owner::Overview | Owner::TooMany) {
            return false;
        }
        if frame.touches.len() < fingers {
            return self.finish_strip_swipe(now, emit) && frame.any_lifted;
        }
        let outcome = if !self.strip.is_active() && frame.any_began {
            self.invalid_device_size_warned = false;
            if self.strip.begin_or_retouch(frame.touches, fingers, now) {
                SwipeSampleOutcome::Resumed
            } else {
                SwipeSampleOutcome::Pending
            }
        } else {
            self.strip.sample(
                frame.touches,
                fingers,
                settings.vertical,
                now,
                same_identity,
            )
        };
        match outcome {
            SwipeSampleOutcome::Resumed => {
                self.hand.owner = Owner::Strip;
                emit(Event::TouchpadDown);
                true
            }
            SwipeSampleOutcome::Movement {
                movement,
                just_committed,
            } => {
                if just_committed {
                    self.hand.owner = Owner::Strip;
                    emit(Event::TouchpadDown);
                }
                emit(self.strip_event(movement, fingers));
                true
            }
            SwipeSampleOutcome::Ended => {
                emit(Event::TouchpadUp);
                frame.any_lifted
            }
            SwipeSampleOutcome::Outnumbered => {
                self.give_strip_back(Owner::TooMany, now, emit);
                frame.any_lifted
            }
            SwipeSampleOutcome::Rejected => false,
            SwipeSampleOutcome::Pending => self.strip.is_active(),
        }
    }

    fn strip_event(&mut self, movement: SwipeMovement, fingers: usize) -> Event {
        match movement {
            SwipeMovement::Horizontal { delta, distance_cm } => {
                if distance_cm.is_none() && !self.invalid_device_size_warned {
                    warn!("trackpad did not provide a valid device size for paging");
                    self.invalid_device_size_warned = true;
                }
                Event::Swipe {
                    delta,
                    fingers,
                    distance_cm: distance_cm.unwrap_or(0.0),
                }
            }
            SwipeMovement::Vertical(delta) => Event::VerticalSwipe { delta, fingers },
        }
    }

    fn finish_strip_swipe(&mut self, now: Instant, emit: &mut impl FnMut(Event)) -> bool {
        match self.strip.end(now) {
            SwipeEnd::Nothing => return false,
            SwipeEnd::Lifted => emit(Event::TouchpadUp),
            SwipeEnd::Outnumbered => self.give_strip_back(Owner::TooMany, now, emit),
        }
        true
    }

    /// Notes that the scroll events from here on belong to this hand, once it
    /// is more than a scroll with two fingers.
    fn claim_scroll(&mut self, now: Instant) {
        if !self.hand.down {
            return;
        }
        let claim = match self.hand.owner {
            Owner::Strip | Owner::Overview => Some(ScrollClaim::Nobody),
            Owner::Undecided | Owner::TooMany => {
                (self.hand.most > GESTURE_MINIMAL_FINGERS).then_some(ScrollClaim::NotMiri)
            }
        };
        self.hand.scroll = self.hand.scroll.max(claim);
        if let Some(claim) = self.hand.scroll {
            self.scroll_tail = Some(ScrollTail {
                claim,
                since: now,
                coasting: false,
            });
        }
    }

    /// Whether a `ScrollWheel` event belongs to a swipe, and what becomes of
    /// it then. macOS sends them during the swipe, and momentum after it.
    ///
    /// Wheels with notches always pass. So does a scroll that begins
    /// `POST_SWIPE_SCROLL_GRACE` after the fingers left, with its momentum.
    pub(super) fn scroll(&mut self, scroll: ScrollSample, now: Instant) -> Option<ScrollClaim> {
        if !scroll.continuous {
            return None;
        }
        let tail = self.scroll_tail.as_mut()?;
        let claim = Some(tail.claim);
        let elapsed = now.saturating_duration_since(tail.since);
        if self.hand.down && self.hand.scroll.is_some() && elapsed < GESTURE_MOMENTUM_MAX_SUPPRESS {
            return claim;
        }
        if scroll.momentum != 0 {
            let limit = if tail.coasting {
                GESTURE_MOMENTUM_MAX_SUPPRESS
            } else {
                VERTICAL_GESTURE_SCROLL_SUPPRESS
            };
            if elapsed < limit {
                tail.coasting = scroll.momentum != CG_MOMENTUM_PHASE_END;
                return claim;
            }
        } else if elapsed < POST_SWIPE_SCROLL_GRACE {
            return claim;
        }
        let fresh = matches!(
            scroll.phase,
            CG_SCROLL_PHASE_BEGAN | CG_SCROLL_PHASE_MAY_BEGIN
        );
        if fresh || elapsed >= VERTICAL_GESTURE_SCROLL_SUPPRESS {
            self.scroll_tail = None;
        }
        None
    }
}
