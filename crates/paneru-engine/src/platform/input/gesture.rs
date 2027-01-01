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
//! [`Contacts`] alone knows which contacts are fingers and which ones rest.

use std::time::{Duration, Instant};

use tracing::warn;

use super::overview::{self, OverviewTap};
use super::swipe::{Contacts, Swipe, SwipeAxis, SwipeMovement, SwipeSample, SwipeSampleOutcome};
use super::{
    CG_MOMENTUM_PHASE_BEGIN, CG_MOMENTUM_PHASE_END, CG_SCROLL_PHASE_BEGAN,
    CG_SCROLL_PHASE_CANCELLED, CG_SCROLL_PHASE_ENDED, CG_SCROLL_PHASE_MAY_BEGIN,
    GESTURE_MINIMAL_FINGERS,
};
use crate::config::Config;
use crate::ecs::scroll::RETOUCH_WINDOW;
use crate::events::Event;

#[cfg(test)]
mod tests;

/// How soon after its fingers touched a scroll of a swipe begins.
const SCROLL_BEGINS_WITHIN: Duration = Duration::from_millis(120);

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

/// The contacts on the trackpad, as one gesture event saw them.
pub(super) struct TouchFrame<I> {
    /// Every contact, with those that rest.
    pub(super) touches: Vec<SwipeSample<I>>,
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
    /// The open overview has another desktop, and the overview's swipe goes to
    /// it when it goes to the side.
    pub(super) between_desktops: bool,
}

impl GestureSettings {
    pub(super) fn read(config: &Config) -> Self {
        let enough = |fingers: &usize| *fingers >= GESTURE_MINIMAL_FINGERS;
        Self {
            strip: config.swipe_gesture_fingers().filter(enough),
            vertical: config.swipe_vertical(),
            overview: config.overview_swipe_fingers().filter(enough),
            overview_open: overview::is_open(),
            between_desktops: overview::has_desktops(),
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
/// [`RETOUCH_WINDOW`] is the trackpad losing the fingers for a moment.
#[derive(Debug, Default)]
struct Hand {
    owner: Owner,
    /// When three or more fingers were last down, or lifted.
    last_down: Option<Instant>,
    /// What becomes of the scrolls that macOS makes out of it.
    scrolls: Option<ScrollClaim>,
    invalid_device_size_warned: bool,
}

impl Hand {
    /// Whether three or more fingers touched at most `within` before `now`.
    fn touched(&self, within: Duration, now: Instant) -> bool {
        self.last_down
            .is_some_and(|at| now.saturating_duration_since(at) <= within)
    }
}

/// The latest scroll. It has one owner from its begin to the end of its
/// momentum, unless a swipe takes it over on the way.
#[derive(Debug, Default)]
struct Scroll {
    claim: Option<ScrollClaim>,
    /// An app saw it begin and not end yet.
    app_waits: bool,
}

pub(super) struct Gestures<I> {
    contacts: Contacts<I>,
    hand: Hand,
    /// At most one of the two swipes is active.
    strip: Swipe,
    overview: Swipe,
    scroll: Scroll,
}

impl<I> Default for Gestures<I> {
    fn default() -> Self {
        Self {
            contacts: Contacts::default(),
            hand: Hand::default(),
            strip: Swipe::default(),
            overview: Swipe::default(),
            scroll: Scroll::default(),
        }
    }
}

impl<I> Gestures<I> {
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
            .is_some_and(|fingers| self.strip.fits(fingers, settings.vertical))
        {
            // The swipe so far lands. What the hand does now is a new swipe.
            self.finish_strip_swipe(Event::TouchpadUp, emit);
            if self.hand.owner == Owner::Strip {
                self.hand.owner = Owner::Undecided;
            }
        }
        let (gone, cancelled, touches, any_lifted) = match input {
            // Swallowed while a swipe is active, so macOS does not see stray
            // gesture phases mid-swipe.
            GestureInput::Empty => {
                return self.overview.is_active() || self.strip.is_active();
            }
            GestureInput::Ended { cancelled } => (true, cancelled, Vec::new(), false),
            GestureInput::Touches(frame) => (false, false, frame.touches, frame.any_lifted),
        };
        if !self.hand.touched(RETOUCH_WINDOW, now)
            && self.contacts.are_replaced(&touches, &same_identity)
        {
            // Another hand, also when macOS never reported that the last one
            // lifted.
            self.finish_strip_swipe(Event::TouchpadLost, emit);
            self.overview = Swipe::default();
            self.contacts.forget();
            self.hand = Hand::default();
        }
        let was_down = self.contacts.count() >= GESTURE_MINIMAL_FINGERS;
        self.contacts.follow(touches, now, &same_identity);
        let down = self.contacts.count() >= GESTURE_MINIMAL_FINGERS;
        if down || was_down {
            self.hand.last_down = Some(now);
        }
        let strip = self.step_strip(any_lifted, settings, now, emit);
        let overview = self.step_overview(any_lifted, settings, tap, now, emit);
        if cancelled {
            self.strip = Swipe::default();
        }
        if down {
            self.claim_scrolls();
        }
        (strip || overview) && !gone
    }

    /// Whether as many fingers as move the strip are down.
    pub(super) fn can_move_strip(&self, settings: &GestureSettings) -> bool {
        settings
            .strip_now()
            .is_some_and(|fingers| self.contacts.count() >= fingers)
    }

    /// Forgets everything, because the event tap missed events or no gesture
    /// is on.
    pub(super) fn reset(&mut self, emit: &mut impl FnMut(Event)) {
        self.finish_strip_swipe(Event::TouchpadUp, emit);
        *self = Self::default();
    }

    /// Lets go of the strip where the swipe left it.
    fn finish_strip_swipe(&mut self, lifted: Event, emit: &mut impl FnMut(Event)) {
        if std::mem::take(&mut self.strip).is_active() {
            emit(lifted);
        }
    }

    /// Gives the hand to `owner`, which is not the strip. If it has moved the
    /// strip, the strip goes back.
    fn give_strip_back(&mut self, owner: Owner, emit: &mut impl FnMut(Event)) {
        self.strip = Swipe::default();
        if self.hand.owner == Owner::Strip {
            emit(Event::SwipeCancel);
        }
        self.hand.owner = owner;
    }

    /// Follows the swipe that moves the strip. Returns true once the swipe is
    /// one.
    fn step_strip(
        &mut self,
        any_lifted: bool,
        settings: &GestureSettings,
        now: Instant,
        emit: &mut impl FnMut(Event),
    ) -> bool {
        let Some(fingers) = settings.strip_now() else {
            return false;
        };
        if matches!(self.hand.owner, Owner::Overview | Owner::TooMany) {
            return false;
        }
        let was_active = self.strip.is_active();
        let axes: &[_] = if settings.vertical {
            &[SwipeAxis::Horizontal, SwipeAxis::Vertical]
        } else {
            &[SwipeAxis::Horizontal]
        };
        match self.strip.sample(&mut self.contacts, fingers, axes, now) {
            SwipeSampleOutcome::Resumed => {
                emit(Event::TouchpadRetouch);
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
                any_lifted
            }
            SwipeSampleOutcome::Outnumbered => {
                self.give_strip_back(Owner::TooMany, emit);
                was_active && any_lifted
            }
            SwipeSampleOutcome::Rejected => false,
            SwipeSampleOutcome::Pending => was_active,
        }
    }

    fn strip_event(&mut self, movement: SwipeMovement, fingers: usize) -> Event {
        match movement {
            SwipeMovement::Horizontal { delta, distance_cm } => {
                if distance_cm.is_none() && !self.hand.invalid_device_size_warned {
                    warn!("trackpad did not provide a valid device size for paging");
                    self.hand.invalid_device_size_warned = true;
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

    /// Follows the swipe that opens and closes the overview. Returns true once
    /// the swipe is one.
    fn step_overview(
        &mut self,
        any_lifted: bool,
        settings: &GestureSettings,
        tap: &mut OverviewTap,
        now: Instant,
        emit: &mut impl FnMut(Event),
    ) -> bool {
        let Some(fingers) = settings.overview.filter(|_| !self.strip.is_active()) else {
            self.overview = Swipe::default();
            return false;
        };
        let was_ours = self.overview.is_active();
        let axes: &[_] = if settings.between_desktops {
            &[SwipeAxis::Horizontal, SwipeAxis::Vertical]
        } else {
            &[SwipeAxis::Vertical]
        };
        let outcome = self.overview.sample(&mut self.contacts, fingers, axes, now);
        let ours = self.overview.is_active();
        if ours && self.hand.owner != Owner::Overview {
            self.give_strip_back(Owner::Overview, emit);
        }
        if let Some(input) = tap.swiped(&outcome, fingers) {
            emit(Event::Overview(input));
        }
        ours || was_ours && any_lifted
    }

    /// Notes that the scroll events from here on belong to this hand, once it
    /// is more than a scroll with two fingers.
    fn claim_scrolls(&mut self) {
        let claim = match self.hand.owner {
            Owner::Strip | Owner::Overview => Some(ScrollClaim::Nobody),
            Owner::TooMany => Some(ScrollClaim::NotMiri),
            Owner::Undecided => None,
        };
        self.hand.scrolls = self.hand.scrolls.max(claim);
        let claim = self.hand.scrolls.max(self.claim_of_many());
        self.scroll.claim = self.scroll.claim.max(claim);
    }

    /// A scroll with more than three contacts is not one with two fingers,
    /// also before the hand has an owner.
    fn claim_of_many(&self) -> Option<ScrollClaim> {
        (self.contacts.count() > GESTURE_MINIMAL_FINGERS).then_some(ScrollClaim::NotMiri)
    }

    /// Whether a `ScrollWheel` event belongs to a swipe, and what becomes of
    /// it then. macOS sends them during the swipe, and momentum after it.
    ///
    /// Wheels with notches always pass. So does a scroll that new fingers
    /// begin, with its momentum.
    pub(super) fn scroll(
        &mut self,
        sample: ScrollSample,
        overview_open: bool,
        now: Instant,
    ) -> Option<ScrollClaim> {
        if !sample.continuous {
            return None;
        }
        let begins = matches!(
            sample.phase,
            CG_SCROLL_PHASE_BEGAN | CG_SCROLL_PHASE_MAY_BEGIN
        );
        let ends = matches!(
            sample.phase,
            CG_SCROLL_PHASE_ENDED | CG_SCROLL_PHASE_CANCELLED
        ) || sample.momentum == CG_MOMENTUM_PHASE_END;
        if begins || sample.phase == 0 && sample.momentum == 0 {
            let swipes = self.contacts.any_since(self.hand.last_down);
            let claim = self.hand.scrolls.filter(|_| swipes);
            self.scroll.claim = claim
                .max(self.claim_of_many())
                .filter(|_| self.hand.touched(SCROLL_BEGINS_WITHIN, now));
            self.scroll.app_waits = false;
        }
        if ends && std::mem::take(&mut self.scroll.app_waits) {
            // The app that saw the scroll begin sees it end.
            return (self.scroll.claim.is_some() || overview_open).then_some(ScrollClaim::NotMiri);
        }
        let claim = match self.scroll.claim {
            // The open overview covers the apps, and only a scroll pans it.
            Some(_) if overview_open => Some(ScrollClaim::Nobody),
            claim => claim,
        };
        self.scroll.app_waits |= !overview_open
            && claim != Some(ScrollClaim::Nobody)
            && (begins || sample.momentum == CG_MOMENTUM_PHASE_BEGIN);
        claim
    }
}
