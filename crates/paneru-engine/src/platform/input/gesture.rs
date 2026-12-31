//! What the fingers on the trackpad do: move the strip, open or close the
//! window overview, or nothing that Miri handles.
//!
//! [`Gestures`] is a pure function of the touches, the settings, and the time,
//! so tests drive the same code as the event tap without macOS.

use std::time::Instant;

use tracing::warn;

use super::overview::{self, OverviewTap};
use super::swipe::{SwipeAccumulator, SwipeAxis, SwipeMovement, SwipeSample, SwipeSampleOutcome};
use super::{
    CG_MOMENTUM_PHASE_END, CG_SCROLL_PHASE_BEGAN, CG_SCROLL_PHASE_MAY_BEGIN,
    GESTURE_MINIMAL_FINGERS, GESTURE_MOMENTUM_MAX_SUPPRESS, POST_SWIPE_SCROLL_GRACE,
    VERTICAL_GESTURE_SCROLL_SUPPRESS,
};
use crate::config::Config;
use crate::events::Event;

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
    pub(super) any_began: bool,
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

pub(super) struct Gestures<I> {
    strip: SwipeAccumulator<I>,
    overview: SwipeAccumulator<I>,
    /// Timestamp of the last swipe gesture event. Scroll wheel events
    /// are suppressed for a short window after this to prevent the OS from
    /// scrolling windows underneath (including momentum scroll after finger lift).
    last_swipe_time: Option<Instant>,
    /// Whether a macOS momentum coast started inside `VERTICAL_GESTURE_SCROLL_SUPPRESS`
    /// and should keep being dropped until `CG_MOMENTUM_PHASE_END`, a fresh user scroll,
    /// or `GESTURE_MOMENTUM_MAX_SUPPRESS`.
    suppressing_momentum: bool,
    invalid_device_size_warned: bool,
}

impl<I> Default for Gestures<I> {
    fn default() -> Self {
        Self {
            strip: SwipeAccumulator::default(),
            overview: SwipeAccumulator::default(),
            last_swipe_time: None,
            suppressing_momentum: false,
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
        self.drop_unusable_strip_swipe(settings, now, emit);
        let frame = match input {
            GestureInput::Ended { cancelled } => {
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
        self.step_overview(&frame, settings, tap, now, &same_identity, emit)
            || self.step_strip(frame, settings, now, &same_identity, emit)
    }

    /// Forgets the fingers, because the event tap missed events.
    pub(super) fn reset(&mut self, now: Instant, emit: &mut impl FnMut(Event)) {
        if self.strip.end(now) {
            emit(Event::TouchpadUp);
        }
        self.strip.clear_retouch();
        self.suppressing_momentum = false;
        self.overview = SwipeAccumulator::default();
    }

    /// Ends a strip swipe that the settings no longer allow.
    pub(super) fn drop_unusable_strip_swipe(
        &mut self,
        settings: &GestureSettings,
        now: Instant,
        emit: &mut impl FnMut(Event),
    ) {
        if settings
            .strip_now()
            .is_some_and(|fingers| self.strip.is_active_compatible(fingers, settings.vertical))
        {
            return;
        }
        if self.strip.end(now) {
            emit(Event::TouchpadUp);
        }
        self.strip.clear_retouch();
        self.last_swipe_time = None;
        self.suppressing_momentum = false;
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
        if let Some(input) = tap.swiped(&outcome, fingers) {
            emit(Event::Overview(input));
        }
        self.overview.is_active_along(SwipeAxis::Vertical)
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
                self.suppressing_momentum = false;
                emit(Event::TouchpadDown);
                true
            }
            SwipeSampleOutcome::Movement {
                movement,
                just_committed,
            } => {
                if just_committed {
                    self.suppressing_momentum = false;
                    emit(Event::TouchpadDown);
                }
                emit(self.strip_event(movement, fingers));
                self.last_swipe_time = Some(now);
                true
            }
            SwipeSampleOutcome::Ended => {
                emit(Event::TouchpadUp);
                self.last_swipe_time = Some(now);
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
        let was_active = self.strip.end(now);
        if was_active {
            emit(Event::TouchpadUp);
            self.last_swipe_time = Some(now);
        }
        was_active
    }

    /// Whether a `ScrollWheel` event belongs to a swipe, so that nobody gets
    /// it. Wheels with notches always pass.
    pub(super) fn takes_scroll(&mut self, scroll: ScrollSample, now: Instant) -> bool {
        should_suppress_scroll_wheel(
            self.strip.is_active(),
            &mut self.last_swipe_time,
            &mut self.suppressing_momentum,
            scroll.continuous,
            scroll.phase,
            scroll.momentum,
            now,
        )
    }
}

/// Decides whether to suppress a `ScrollWheel` event while or after a strip
/// swipe is active. Discrete mouse wheels always pass through; trackpad
/// momentum tails are suppressed for `VERTICAL_GESTURE_SCROLL_SUPPRESS` unless
/// a fresh non-momentum scroll sequence (`Began` / `MayBegin`) starts after
/// `POST_SWIPE_SCROLL_GRACE`; and non-momentum `Changed` events pass after
/// grace while preserving momentum suppression for the prior swipe.
pub(super) fn should_suppress_scroll_wheel(
    swipe_active: bool,
    last_swipe_time: &mut Option<Instant>,
    suppressing_momentum: &mut bool,
    is_continuous: bool,
    scroll_phase: i64,
    momentum_phase: i64,
    now: Instant,
) -> bool {
    if !is_continuous {
        return false;
    }
    if swipe_active {
        *suppressing_momentum = false;
        return true;
    }
    let Some(last) = *last_swipe_time else {
        *suppressing_momentum = false;
        return false;
    };
    let elapsed = now.saturating_duration_since(last);
    if elapsed >= VERTICAL_GESTURE_SCROLL_SUPPRESS {
        if *suppressing_momentum
            && elapsed < GESTURE_MOMENTUM_MAX_SUPPRESS
            && scroll_phase == 0
            && momentum_phase != 0
        {
            if momentum_phase == CG_MOMENTUM_PHASE_END {
                *suppressing_momentum = false;
                *last_swipe_time = None;
            }
            return true;
        }
        *suppressing_momentum = false;
        *last_swipe_time = None;
        return false;
    }
    if momentum_phase != 0 {
        *suppressing_momentum = momentum_phase != CG_MOMENTUM_PHASE_END;
        return true;
    }
    if elapsed < POST_SWIPE_SCROLL_GRACE {
        return true;
    }
    if scroll_phase == CG_SCROLL_PHASE_BEGAN || scroll_phase == CG_SCROLL_PHASE_MAY_BEGIN {
        *last_swipe_time = None;
        *suppressing_momentum = false;
    }
    false
}
