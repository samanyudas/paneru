use std::time::{Duration, Instant};

use objc2::rc::Retained;
use objc2::runtime::AnyObject;
use objc2_app_kit::{NSTouch, NSTouchPhase};
use objc2_foundation::NSSet;

use super::SWIPE_THRESHOLD;
use super::gesture::{GestureInput, TouchFrame};

/// How soon after an active swipe ends a retouch still continues that swipe
/// without re-arming (matches `RETOUCH_WINDOW` in `ecs::scroll` for miri#494).
pub(super) const SWIPE_RETOUCH_WINDOW: Duration = Duration::from_millis(40);

/// Physical arming thresholds for multi-finger swipe recognition.
///
/// Requiring coordinated movement across all active fingers before committing
/// prevents a resting or lightly drifting thumb plus two scrolling fingers from
/// triggering a three-finger strip swipe.
pub(super) const ARM_DISTANCE_MM: f64 = 2.2;
pub(super) const MIN_FINGER_ARM_MM: f64 = 0.8;
pub(super) const MIN_COMMIT_FRAME_MM: f64 = 0.15;
/// How far another finger creeps along with a swipe, in all and as a share of
/// the swipe, before it may be a slow finger of a larger hand. A resting palm
/// stays below one or the other.
pub(super) const CREEP_MM: f64 = 0.25;
pub(super) const CREEP_RATIO: f64 = 0.1;
pub(super) const RECENT_MOTION_WINDOW: Duration = Duration::from_millis(60);
pub(super) const COHERENCE_RATIO: f64 = 0.25;
pub(super) const AXIS_DOMINANCE: f64 = 1.5;
pub(super) const REJECT_DISAGREE_MM: f64 = 8.0;

/// Fallback normalized travel per millimetre when `deviceSize` is unavailable
/// (roughly a 135 mm x 85 mm laptop trackpad).
pub(super) const FALLBACK_MM_PER_NORM_X: f64 = 135.0;
pub(super) const FALLBACK_MM_PER_NORM_Y: f64 = 85.0;

/// Reads the fingers of a gesture event. An event without any touch comes
/// between two samples and says nothing about the fingers.
pub(super) fn read_touches(touches: &NSSet<NSTouch>) -> GestureInput<Retained<AnyObject>> {
    let count = touches.count();
    if count == 0 {
        return GestureInput::Empty;
    }
    let mut frame = TouchFrame {
        touches: Vec::with_capacity(count),
        resting: 0,
        any_began: false,
        all_began: true,
        any_lifted: false,
    };
    for touch in touches {
        let phase = touch.phase();
        if touch.isResting() {
            frame.resting += usize::from(phase.intersects(NSTouchPhase::Touching));
            continue;
        }
        if phase.intersects(NSTouchPhase::Ended | NSTouchPhase::Cancelled) {
            frame.any_lifted = true;
            continue;
        }
        if !phase.intersects(NSTouchPhase::Touching) {
            continue;
        }
        let began = phase.contains(NSTouchPhase::Began);
        frame.any_began |= began;
        frame.all_began &= began;
        let position = touch.normalizedPosition();
        let size = touch.deviceSize();
        frame.touches.push(SwipeSample {
            identity: touch.identity(),
            x: position.x,
            y: position.y,
            device_width_points: size.width,
            device_height_points: size.height,
        });
    }
    frame.all_began &= !frame.touches.is_empty();
    GestureInput::Touches(frame)
}

/// An anchor for a finger's unconsumed travel. Touch identity matters because
/// `NSSet` does not preserve iteration order between events.
#[derive(Clone)]
pub(super) struct SwipeSample<I> {
    pub(super) identity: I,
    pub(super) x: f64,
    pub(super) y: f64,
    pub(super) device_width_points: f64,
    pub(super) device_height_points: f64,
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
    /// Resumed an active swipe within `SWIPE_RETOUCH_WINDOW` without re-arming.
    Resumed,
    /// An active swipe ended because a committed finger lifted.
    Ended,
    /// More fingers move together than the swipe takes, so it is not one, and
    /// an active one never was.
    Outnumbered,
    /// Committed on this sample or continuing an already-committed swipe.
    Movement {
        movement: SwipeMovement,
        just_committed: bool,
    },
}

/// What the end of a gesture ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum SwipeEnd {
    /// No swipe was active.
    Nothing,
    Lifted,
    /// See [`SwipeSampleOutcome::Outnumbered`].
    Outnumbered,
}

/// A contact beside the fingers of an active swipe: a palm or a thumb that
/// rests, or a finger that landed late.
#[derive(Clone)]
pub(super) struct Extra<I> {
    landed: SwipeSample<I>,
    /// How far the swipe has gone past it, in mm along its axis.
    swipe_mm: f64,
    /// Whether it moves along with the swipe, as one more finger of the hand.
    joined: bool,
}

pub(super) enum SwipeState<I> {
    Idle,
    /// Tracking finger travel from `start_anchors` until all fingers move
    /// coherently past the physical arming threshold. `prev_frame` holds a
    /// recent reference (bounded by `RECENT_MOTION_WINDOW`) so the commit
    /// frame checks recent motion and emits smooth velocity.
    Arming {
        start_anchors: Vec<SwipeSample<I>>,
        prev_frame: Vec<SwipeSample<I>>,
        prev_frame_at: Instant,
    },
    /// Committed to `axis` for the remainder of the touch session, while
    /// watching `extras` so another finger joining mid-swipe ends it.
    Active {
        axis: SwipeAxis,
        anchors: Vec<SwipeSample<I>>,
        extras: Vec<Extra<I>>,
    },
    /// Disqualified for the remainder of this touch set.
    Rejected {
        identities: Vec<I>,
    },
}

pub(super) struct SwipeAccumulator<I> {
    pub(super) state: SwipeState<I>,
    /// When an `Active` swipe ended, so an edge-flicker retouch within
    /// `SWIPE_RETOUCH_WINDOW` can resume immediately without re-arming.
    last_active_ended: Option<(Instant, SwipeAxis)>,
}

impl<I> Default for SwipeAccumulator<I> {
    fn default() -> Self {
        Self {
            state: SwipeState::Idle,
            last_active_ended: None,
        }
    }
}

fn normalized_to_mm(delta: f64, device_points: f64, fallback_mm: f64) -> f64 {
    if device_points.is_finite() && device_points > 0.0 {
        delta * device_points * 25.4 / 72.0
    } else {
        delta * fallback_mm
    }
}

/// How far a finger went from `from` to `to`, in mm along either axis.
fn travel_mm<I>(from: &SwipeSample<I>, to: &SwipeSample<I>) -> (f64, f64) {
    (
        normalized_to_mm(
            from.x - to.x,
            to.device_width_points,
            FALLBACK_MM_PER_NORM_X,
        ),
        normalized_to_mm(
            from.y - to.y,
            to.device_height_points,
            FALLBACK_MM_PER_NORM_Y,
        ),
    )
}

fn len_as_f64(len: usize) -> f64 {
    f64::from(u32::try_from(len).unwrap_or(u32::MAX))
}

/// Selects the indices of touches moving coherently together along `primary_mm`.
///
/// A touch belongs to the moving group when it has moved at least
/// `MIN_FINGER_ARM_MM` in the dominant direction and at least
/// `COHERENCE_RATIO` of the farthest-moving touch. Stationary or passively
/// drifting palms/thumbs stay out of this group.
fn coherent_moving_indices(primary_mm: &[f64]) -> Vec<usize> {
    let Some((max_idx, &max_val)) = primary_mm.iter().enumerate().max_by(|(_, a), (_, b)| {
        a.abs()
            .partial_cmp(&b.abs())
            .unwrap_or(std::cmp::Ordering::Equal)
    }) else {
        return Vec::new();
    };
    let max_abs = max_val.abs();
    if max_abs < MIN_FINGER_ARM_MM {
        return Vec::new();
    }
    let sign = primary_mm[max_idx].signum();
    let floor = MIN_FINGER_ARM_MM.max(COHERENCE_RATIO * max_abs);
    primary_mm
        .iter()
        .enumerate()
        .filter_map(|(idx, &d)| (d * sign > 0.0 && d.abs() >= floor).then_some(idx))
        .collect()
}

/// Whether more than `configured_fingers` have moved together as far as a swipe.
fn moves_with_more(configured_fingers: usize, moving: &[usize], primary_mm: &[f64]) -> bool {
    moving.len() > configured_fingers && max_abs(primary_mm) >= ARM_DISTANCE_MM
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

/// Evaluates whether the selected `indices` of per-finger physical
/// displacements (in mm) qualify to commit a swipe for `configured_fingers`.
fn subset_commits(
    indices: &[usize],
    configured_fingers: usize,
    primary_mm: &[f64],
    cross_mm: &[f64],
    frame_primary_mm: &[f64],
) -> CommitCheck {
    if indices.len() != configured_fingers || indices.is_empty() {
        return CommitCheck::NotReady;
    }
    let mean_primary = mean_selected(primary_mm, indices);
    let mean_cross = mean_selected(cross_mm, indices);
    let sign = mean_primary.signum();
    let creep = CREEP_MM.max(CREEP_RATIO * mean_primary.abs());
    let mut creeps = false;
    for (idx, (&p, &c)) in primary_mm.iter().zip(cross_mm).enumerate() {
        if indices.contains(&idx) {
            continue;
        }
        if p.abs() >= MIN_FINGER_ARM_MM || c.abs() >= MIN_FINGER_ARM_MM {
            return CommitCheck::ExcludedMoved;
        }
        creeps |= p * sign >= creep || frame_primary_mm[idx] * sign >= MIN_COMMIT_FRAME_MM;
    }
    if mean_primary.abs() < ARM_DISTANCE_MM
        || mean_primary.abs() < AXIS_DOMINANCE * mean_cross.abs()
    {
        return CommitCheck::NotReady;
    }
    if creeps {
        return CommitCheck::NeedsRecentMotion;
    }
    let max_frame = indices
        .iter()
        .map(|&i| frame_primary_mm[i].abs())
        .fold(0.0_f64, f64::max);
    let frame_floor = MIN_COMMIT_FRAME_MM.max(COHERENCE_RATIO * max_frame);
    if indices
        .iter()
        .any(|&i| frame_primary_mm[i] * sign <= 0.0 || frame_primary_mm[i].abs() < frame_floor)
    {
        return CommitCheck::NeedsRecentMotion;
    }
    CommitCheck::Ready
}

struct ArmingMetrics {
    horiz_mm: Vec<f64>,
    vert_mm: Vec<f64>,
    horiz_norm: Vec<(f64, f64)>,
    frame_horiz: Vec<f64>,
    frame_vert: Vec<f64>,
    frame_horiz_mm: Vec<f64>,
    frame_vert_mm: Vec<f64>,
}

impl ArmingMetrics {
    fn measure<I>(
        start_anchors: &[SwipeSample<I>],
        reference: &[SwipeSample<I>],
        touches: &[SwipeSample<I>],
        same_identity: impl Fn(&I, &I) -> bool,
    ) -> Option<Self> {
        let mut horiz_mm = Vec::with_capacity(touches.len());
        let mut vert_mm = Vec::with_capacity(touches.len());
        let mut horiz_norm = Vec::with_capacity(touches.len());
        let mut frame_horiz = Vec::with_capacity(touches.len());
        let mut frame_vert = Vec::with_capacity(touches.len());
        let mut frame_horiz_mm = Vec::with_capacity(touches.len());
        let mut frame_vert_mm = Vec::with_capacity(touches.len());

        for current in touches {
            let start = start_anchors
                .iter()
                .find(|p| same_identity(&p.identity, &current.identity))?;
            let prev = reference
                .iter()
                .find(|p| same_identity(&p.identity, &current.identity))
                .unwrap_or(start);

            let horiz = start.x - current.x;
            let vert = start.y - current.y;
            let step_horiz = prev.x - current.x;
            let step_vert = prev.y - current.y;
            horiz_norm.push((horiz, current.device_width_points));
            horiz_mm.push(normalized_to_mm(
                horiz,
                current.device_width_points,
                FALLBACK_MM_PER_NORM_X,
            ));
            vert_mm.push(normalized_to_mm(
                vert,
                current.device_height_points,
                FALLBACK_MM_PER_NORM_Y,
            ));
            frame_horiz.push(step_horiz);
            frame_vert.push(step_vert);
            frame_horiz_mm.push(normalized_to_mm(
                step_horiz,
                current.device_width_points,
                FALLBACK_MM_PER_NORM_X,
            ));
            frame_vert_mm.push(normalized_to_mm(
                step_vert,
                current.device_height_points,
                FALLBACK_MM_PER_NORM_Y,
            ));
        }

        Some(Self {
            horiz_mm,
            vert_mm,
            horiz_norm,
            frame_horiz,
            frame_vert,
            frame_horiz_mm,
            frame_vert_mm,
        })
    }
}

fn partition_touches<I>(
    touches: Vec<SwipeSample<I>>,
    indices: &[usize],
    swipe_mm: f64,
) -> (Vec<SwipeSample<I>>, Vec<Extra<I>>) {
    let mut selected = Vec::with_capacity(indices.len());
    let mut extras = Vec::with_capacity(touches.len().saturating_sub(indices.len()));
    for (idx, touch) in touches.into_iter().enumerate() {
        if indices.contains(&idx) {
            selected.push(touch);
        } else {
            extras.push(Extra::new(touch, swipe_mm));
        }
    }
    (selected, extras)
}

impl<I> Extra<I> {
    fn new(landed: SwipeSample<I>, swipe_mm: f64) -> Self {
        Self {
            landed,
            swipe_mm,
            joined: false,
        }
    }

    /// Whether the swipe went far enough past it to know that it rests.
    fn rests(&self) -> bool {
        !self.joined && self.swipe_mm.abs() >= ARM_DISTANCE_MM
    }

    /// Follows the contact to `touch` while the swipe has gone `step_mm`
    /// further. Returns whether it has moved too far to rest.
    fn follow(&mut self, touch: &SwipeSample<I>, axis: SwipeAxis, step_mm: f64) -> bool {
        let (horiz, vert) = travel_mm(&self.landed, touch);
        let (along, swipe) = (axis.of((horiz, vert)), self.swipe_mm + step_mm);
        self.joined =
            along * swipe.signum() >= MIN_FINGER_ARM_MM.max(COHERENCE_RATIO * swipe.abs());
        horiz.abs() >= ARM_DISTANCE_MM || vert.abs() >= ARM_DISTANCE_MM
    }
}

/// Follows the contacts beside an active swipe. Returns whether one of them is
/// a finger of the hand after all: it has moved too far to rest, or it moved
/// along with the swipe until it lifted.
fn extra_joined<I: Clone>(
    extras: &mut Vec<Extra<I>>,
    touches: &[SwipeSample<I>],
    anchors: &[SwipeSample<I>],
    (axis, step_mm): (SwipeAxis, f64),
    same_identity: &impl Fn(&I, &I) -> bool,
) -> bool {
    let find = |identity: &I| {
        touches
            .iter()
            .find(|t| same_identity(identity, &t.identity))
    };
    let joined = extras
        .iter_mut()
        .any(|extra| match find(&extra.landed.identity) {
            Some(touch) => extra.follow(touch, axis, step_mm),
            None => extra.joined,
        });
    if joined {
        return true;
    }
    extras.retain(|extra| find(&extra.landed.identity).is_some());
    for touch in touches {
        let known = |sample: &SwipeSample<I>| same_identity(&sample.identity, &touch.identity);
        if !anchors.iter().any(known) && !extras.iter().any(|extra| known(&extra.landed)) {
            extras.push(Extra::new(touch.clone(), 0.0));
        }
    }
    false
}

fn max_abs(values: &[f64]) -> f64 {
    values.iter().map(|d| d.abs()).fold(0.0_f64, f64::max)
}

fn mean_selected(values: &[f64], indices: &[usize]) -> f64 {
    if indices.is_empty() {
        return 0.0;
    }
    indices.iter().map(|&i| values[i]).sum::<f64>() / len_as_f64(indices.len())
}

impl From<SwipeEnd> for SwipeSampleOutcome {
    fn from(end: SwipeEnd) -> Self {
        match end {
            SwipeEnd::Nothing => Self::Pending,
            SwipeEnd::Lifted => Self::Ended,
            SwipeEnd::Outnumbered => Self::Outnumbered,
        }
    }
}

impl<I: Clone> SwipeAccumulator<I> {
    pub(super) fn is_active(&self) -> bool {
        matches!(self.state, SwipeState::Active { .. })
    }

    pub(super) fn is_active_along(&self, wanted: SwipeAxis) -> bool {
        matches!(self.state, SwipeState::Active { axis, .. } if axis == wanted)
    }

    pub(super) fn is_active_compatible(
        &self,
        configured_fingers: usize,
        vertical_enabled: bool,
    ) -> bool {
        match &self.state {
            SwipeState::Active { axis, anchors, .. } => {
                anchors.len() == configured_fingers
                    && (*axis == SwipeAxis::Horizontal || vertical_enabled)
            }
            _ => true,
        }
    }

    /// How many contacts rest beside the active swipe.
    pub(super) fn resting(&self) -> usize {
        match &self.state {
            SwipeState::Active { extras, .. } => {
                extras.iter().filter(|extra| extra.rests()).count()
            }
            _ => 0,
        }
    }

    #[cfg(test)]
    pub(super) fn reset(&mut self) {
        self.state = SwipeState::Idle;
        self.last_active_ended = None;
    }

    pub(super) fn clear_retouch(&mut self) {
        self.last_active_ended = None;
    }

    /// Ends the current gesture. If it was `Active`, remembers when it ended
    /// so an edge-flicker retouch within `SWIPE_RETOUCH_WINDOW` can resume
    /// immediately.
    pub(super) fn end(&mut self, now: Instant) -> SwipeEnd {
        let ended = match &self.state {
            SwipeState::Active { extras, .. } if extras.iter().any(|extra| extra.joined) => {
                SwipeEnd::Outnumbered
            }
            SwipeState::Active { axis, .. } => {
                self.last_active_ended = Some((now, *axis));
                SwipeEnd::Lifted
            }
            _ => SwipeEnd::Nothing,
        };
        self.state = SwipeState::Idle;
        ended
    }

    /// Starts a fresh touch set. If an `Active` swipe ended within
    /// `SWIPE_RETOUCH_WINDOW` and the touch count matches `configured_fingers`,
    /// resumes `Active` immediately and returns `true` so the caller can emit
    /// `TouchpadDown` for `scroll::continues_swipe`.
    pub(super) fn begin_or_retouch(
        &mut self,
        touches: Vec<SwipeSample<I>>,
        configured_fingers: usize,
        now: Instant,
    ) -> bool {
        if touches.len() == configured_fingers
            && let Some((ended_at, axis)) = self.last_active_ended
            && now.saturating_duration_since(ended_at) <= SWIPE_RETOUCH_WINDOW
        {
            self.last_active_ended = None;
            self.state = SwipeState::Active {
                axis,
                anchors: touches,
                extras: Vec::new(),
            };
            return true;
        }
        self.state = SwipeState::Arming {
            start_anchors: touches,
            prev_frame: Vec::new(),
            prev_frame_at: now,
        };
        false
    }

    pub(super) fn sample(
        &mut self,
        touches: Vec<SwipeSample<I>>,
        configured_fingers: usize,
        vertical_enabled: bool,
        now: Instant,
        same_identity: impl Fn(&I, &I) -> bool,
    ) -> SwipeSampleOutcome {
        let touches: Vec<SwipeSample<I>> = touches
            .into_iter()
            .filter(|t| t.x.is_finite() && t.y.is_finite())
            .collect();
        if touches.is_empty() {
            return self.end(now).into();
        }

        match &mut self.state {
            SwipeState::Idle => {
                if self.begin_or_retouch(touches, configured_fingers, now) {
                    SwipeSampleOutcome::Resumed
                } else {
                    SwipeSampleOutcome::Pending
                }
            }
            SwipeState::Rejected { identities } => {
                let same_set = identities.len() == touches.len()
                    && touches.iter().all(|t| {
                        identities
                            .iter()
                            .any(|prev| same_identity(prev, &t.identity))
                    });
                if same_set {
                    SwipeSampleOutcome::Rejected
                } else {
                    self.state = SwipeState::Arming {
                        start_anchors: touches,
                        prev_frame: Vec::new(),
                        prev_frame_at: now,
                    };
                    SwipeSampleOutcome::Pending
                }
            }
            SwipeState::Arming { .. } => self.sample_arming(
                touches,
                configured_fingers,
                vertical_enabled,
                now,
                same_identity,
            ),
            SwipeState::Active { .. } => self.sample_active(touches, now, same_identity),
        }
    }

    /// Ignores these touches until one of them changes, because of `outcome`.
    fn reject_touches(
        &mut self,
        touches: Vec<SwipeSample<I>>,
        outcome: SwipeSampleOutcome,
    ) -> SwipeSampleOutcome {
        self.state = SwipeState::Rejected {
            identities: touches.into_iter().map(|t| t.identity).collect(),
        };
        outcome
    }

    fn advance_arming_reference(
        prev_frame: &mut Vec<SwipeSample<I>>,
        prev_frame_at: &mut Instant,
        touches: Vec<SwipeSample<I>>,
        metrics: &ArmingMetrics,
        now: Instant,
    ) {
        if max_abs(&metrics.frame_horiz_mm) >= MIN_COMMIT_FRAME_MM
            || max_abs(&metrics.frame_vert_mm) >= MIN_COMMIT_FRAME_MM
            || now.saturating_duration_since(*prev_frame_at) >= RECENT_MOTION_WINDOW
        {
            *prev_frame = touches;
            *prev_frame_at = now;
        }
    }

    fn commit_axis(
        &mut self,
        axis: SwipeAxis,
        touches: Vec<SwipeSample<I>>,
        indices: &[usize],
        metrics: &ArmingMetrics,
    ) -> SwipeSampleOutcome {
        let movement = match axis {
            SwipeAxis::Horizontal => SwipeMovement::Horizontal {
                delta: indices.iter().map(|&i| metrics.frame_horiz[i]).sum(),
                distance_cm: physical_swipe_distance_cm(
                    indices.iter().map(|&i| metrics.horiz_norm[i]),
                ),
            },
            SwipeAxis::Vertical => {
                SwipeMovement::Vertical(indices.iter().map(|&i| metrics.frame_vert[i]).sum())
            }
        };
        let along = match axis {
            SwipeAxis::Horizontal => &metrics.horiz_mm,
            SwipeAxis::Vertical => &metrics.vert_mm,
        };
        let (anchors, extras) = partition_touches(touches, indices, mean_selected(along, indices));
        self.state = SwipeState::Active {
            axis,
            anchors,
            extras,
        };
        SwipeSampleOutcome::Movement {
            movement,
            just_committed: true,
        }
    }

    fn reset_arming(&mut self, touches: Vec<SwipeSample<I>>, now: Instant) -> SwipeSampleOutcome {
        self.state = SwipeState::Arming {
            start_anchors: touches,
            prev_frame: Vec::new(),
            prev_frame_at: now,
        };
        SwipeSampleOutcome::Pending
    }

    fn sample_arming(
        &mut self,
        touches: Vec<SwipeSample<I>>,
        configured_fingers: usize,
        vertical_enabled: bool,
        now: Instant,
        same_identity: impl Fn(&I, &I) -> bool,
    ) -> SwipeSampleOutcome {
        let SwipeState::Arming {
            start_anchors,
            prev_frame,
            prev_frame_at,
        } = &mut self.state
        else {
            return SwipeSampleOutcome::Pending;
        };

        if start_anchors.len() != touches.len() {
            return self.reset_arming(touches, now);
        }

        let reference_expired =
            now.saturating_duration_since(*prev_frame_at) >= RECENT_MOTION_WINDOW;
        let reference = if reference_expired {
            &touches
        } else if prev_frame.len() == touches.len() {
            &*prev_frame
        } else {
            &*start_anchors
        };
        let Some(metrics) =
            ArmingMetrics::measure(start_anchors, reference, &touches, same_identity)
        else {
            return self.reset_arming(touches, now);
        };

        let horiz_moving = coherent_moving_indices(&metrics.horiz_mm);
        let vert_moving = coherent_moving_indices(&metrics.vert_mm);
        if moves_with_more(configured_fingers, &horiz_moving, &metrics.horiz_mm)
            || moves_with_more(configured_fingers, &vert_moving, &metrics.vert_mm)
        {
            return self.reject_touches(touches, SwipeSampleOutcome::Outnumbered);
        }
        let mut horiz_excluded_moved = false;
        match subset_commits(
            &horiz_moving,
            configured_fingers,
            &metrics.horiz_mm,
            &metrics.vert_mm,
            &metrics.frame_horiz_mm,
        ) {
            CommitCheck::Ready => {
                return self.commit_axis(SwipeAxis::Horizontal, touches, &horiz_moving, &metrics);
            }
            CommitCheck::NeedsRecentMotion => {
                Self::advance_arming_reference(prev_frame, prev_frame_at, touches, &metrics, now);
                return SwipeSampleOutcome::Pending;
            }
            CommitCheck::ExcludedMoved => horiz_excluded_moved = true,
            CommitCheck::NotReady => {}
        }

        if vert_moving.len() >= 2 {
            let mean_vert = mean_selected(&metrics.vert_mm, &vert_moving).abs();
            let mean_horiz = mean_selected(&metrics.horiz_mm, &vert_moving).abs();
            if mean_vert >= ARM_DISTANCE_MM && mean_vert > mean_horiz {
                let mut vert_excluded_moved = false;
                if vertical_enabled {
                    match subset_commits(
                        &vert_moving,
                        configured_fingers,
                        &metrics.vert_mm,
                        &metrics.horiz_mm,
                        &metrics.frame_vert_mm,
                    ) {
                        CommitCheck::Ready => {
                            return self.commit_axis(
                                SwipeAxis::Vertical,
                                touches,
                                &vert_moving,
                                &metrics,
                            );
                        }
                        CommitCheck::NeedsRecentMotion => {
                            Self::advance_arming_reference(
                                prev_frame,
                                prev_frame_at,
                                touches,
                                &metrics,
                                now,
                            );
                            return SwipeSampleOutcome::Pending;
                        }
                        CommitCheck::ExcludedMoved => vert_excluded_moved = true,
                        CommitCheck::NotReady => {}
                    }
                }
                if !vertical_enabled
                    || (max_abs(&metrics.vert_mm) >= REJECT_DISAGREE_MM
                        && (vert_moving.len() != configured_fingers || vert_excluded_moved))
                {
                    return self.reject_touches(touches, SwipeSampleOutcome::Rejected);
                }
            }
        }

        if max_abs(&metrics.horiz_mm) >= REJECT_DISAGREE_MM
            && (horiz_moving.len() != configured_fingers || horiz_excluded_moved)
        {
            return self.reject_touches(touches, SwipeSampleOutcome::Rejected);
        }

        Self::advance_arming_reference(prev_frame, prev_frame_at, touches, &metrics, now);
        SwipeSampleOutcome::Pending
    }

    fn sample_active(
        &mut self,
        touches: Vec<SwipeSample<I>>,
        now: Instant,
        same_identity: impl Fn(&I, &I) -> bool,
    ) -> SwipeSampleOutcome {
        let SwipeState::Active {
            axis,
            anchors,
            extras,
        } = &mut self.state
        else {
            return SwipeSampleOutcome::Pending;
        };

        // Track only the committed swipe identities so a stationary resting
        // palm landing or lifting beside them does not interrupt the swipe.
        let mut matched_touches = Vec::with_capacity(anchors.len());
        let mut deltas = Vec::with_capacity(anchors.len());
        let mut step_mm = 0.0;
        for previous in anchors.iter() {
            let Some(current) = touches
                .iter()
                .find(|t| same_identity(&previous.identity, &t.identity))
            else {
                continue;
            };
            step_mm += axis.of(travel_mm(previous, current)) / len_as_f64(anchors.len());
            deltas.push((
                previous.x - current.x,
                previous.y - current.y,
                current.device_width_points,
            ));
        }

        if extra_joined(extras, &touches, anchors, (*axis, step_mm), &same_identity) {
            self.last_active_ended = None;
            return self.reject_touches(touches, SwipeSampleOutcome::Outnumbered);
        }
        if deltas.len() < anchors.len() {
            return self.end(now).into();
        }

        // Once committed, stay locked to the winning axis and allow any finger
        // to continue driving the strip (so a lagging finger mid-swipe stays smooth).
        let movement = match *axis {
            SwipeAxis::Horizontal => {
                let horiz_sum: f64 = deltas.iter().map(|(x, _, _)| x).sum();
                let moved = deltas
                    .iter()
                    .filter(|(x, _, _)| x.abs() > SWIPE_THRESHOLD)
                    .count();
                (moved > 0).then(|| SwipeMovement::Horizontal {
                    delta: horiz_sum,
                    distance_cm: physical_swipe_distance_cm(
                        deltas.iter().map(|(x, _, width)| (*x, *width)),
                    ),
                })
            }
            SwipeAxis::Vertical => {
                let vert_sum: f64 = deltas.iter().map(|(_, y, _)| y).sum();
                let moved = deltas
                    .iter()
                    .filter(|(_, y, _)| y.abs() > SWIPE_THRESHOLD)
                    .count();
                (moved > 0).then_some(SwipeMovement::Vertical(vert_sum))
            }
        };
        if let Some(movement) = movement {
            for touch in touches {
                if anchors
                    .iter()
                    .any(|prev| same_identity(&prev.identity, &touch.identity))
                {
                    matched_touches.push(touch);
                }
            }
            *anchors = matched_touches;
            for extra in extras {
                extra.swipe_mm += step_mm;
            }
            SwipeSampleOutcome::Movement {
                movement,
                just_committed: false,
            }
        } else {
            SwipeSampleOutcome::Pending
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
