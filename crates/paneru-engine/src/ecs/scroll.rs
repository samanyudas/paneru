use bevy::app::{App, Plugin, PreUpdate, Update};
use bevy::ecs::change_detection::{DetectChanges as _, DetectChangesMut as _};
use bevy::ecs::entity::Entity;
use bevy::ecs::hierarchy::ChildOf;
use bevy::ecs::lifecycle::{Add, Remove};
use bevy::ecs::message::{Message, MessageReader, MessageWriter};
use bevy::ecs::observer::On;
use bevy::ecs::query::{Changed, Has, Or, With, Without};
use bevy::ecs::resource::Resource;
use bevy::ecs::schedule::IntoScheduleConfigs as _;
use bevy::ecs::schedule::SystemCondition as _;
use bevy::ecs::system::{Commands, Local, Populated, Query, Res, ResMut, Single, SystemParam};
use bevy::ecs::world::Ref;
use bevy::math::IRect;
use bevy::time::Time;
use std::collections::VecDeque;
use std::time::Duration;

use crate::commands::{Direction, FocusSource, focus_with_verification};
use crate::config::swipe::{SwipeGestureDirection, SwipeTarget, focus_direction};
use crate::config::{Config, SwipePagingConfig};
use crate::ecs::display::shown_strip;
use crate::ecs::ease;
use crate::ecs::focus::{FocusHistory, PageHapticRequest};
use crate::ecs::layout::{Column, LayoutStrip, strip_content_range};
use crate::ecs::params::Windows;
use crate::ecs::strip_cover::CoverSlide;
use crate::ecs::systems::AnimationStep;
use crate::ecs::{
    ActiveWorkspaceMarker, DockPosition, FocusedMarker, ManualStripOffset, MissionControlActive,
    NativeFullscreenMarker, Position, PreUpdateSet, RepositionMarker, ScrollInput, Scrolling,
    SelectedVirtualMarker, SendMessageTrigger, SettleEase, Timeout, UpdateSet, VerifyFocus,
};
use bevy::ecs::schedule::common_conditions::{on_message, resource_changed};

use crate::events::{Event, InputEvent};
use crate::manager::{Display, Window, WindowManager, origin_from};
use crate::platform::Modifiers;
use crate::util::round_px;

pub struct ScrollEventsPlugin;

const PAGE_GESTURE_TIMEOUT: Duration = Duration::from_millis(150);
/// Upper bound on queued gesture-earned paging steps so alternating bursts or
/// extreme synthetic distances cannot grow `PageGestureState::pending` without
/// bound.
const MAX_PENDING_PAGE_STEPS: u64 = 64;

/// One gesture-earned focus step, routed to [`crate::commands::command_move_focus`].
#[derive(Message, Debug, Clone)]
pub struct PageFocusRequest {
    pub direction: Direction,
    pub generation: u64,
}

#[derive(Debug, Clone, Copy)]
pub(crate) enum PageInFlight {
    Dispatched {
        deadline: Option<Duration>,
    },
    AwaitingFocus {
        target: Entity,
        deadline: Option<Duration>,
    },
}

/// Test-only snapshot of [`PageGestureState`] for integration and property tests.
#[cfg(any(test, feature = "test-support"))]
#[derive(Debug, Clone, PartialEq)]
pub struct PageGestureSnapshot {
    pub generation: u64,
    pub active: bool,
    pub accumulated_cm: f64,
    pub pending_runs: usize,
    pub pending_steps: u64,
    pub pending_direction: Option<Direction>,
    pub in_flight_dispatched: bool,
    pub in_flight_awaiting: bool,
}

#[cfg(any(test, feature = "test-support"))]
#[must_use]
pub fn page_gesture_snapshot(world: &bevy::ecs::world::World) -> PageGestureSnapshot {
    let state = world.resource::<PageGestureState>();
    let pending_steps = state
        .pending
        .iter()
        .fold(0_u64, |acc, (_, count)| acc.saturating_add(*count));
    let pending_direction = state.pending.front().map(|(dir, _)| dir.clone());
    PageGestureSnapshot {
        generation: state.generation,
        active: state.active,
        accumulated_cm: state.accumulated_cm,
        pending_runs: state.pending.len(),
        pending_steps,
        pending_direction,
        in_flight_dispatched: matches!(state.in_flight, Some(PageInFlight::Dispatched { .. })),
        in_flight_awaiting: matches!(state.in_flight, Some(PageInFlight::AwaitingFocus { .. })),
    }
}

#[derive(Default, Resource)]
pub(crate) struct PageGestureState {
    accumulated_cm: f64,
    pending: VecDeque<(Direction, u64)>,
    pub(crate) in_flight: Option<PageInFlight>,
    last_event: Option<Duration>,
    active: bool,
    boundary_this_frame: bool,
    config: Option<SwipePagingConfig>,
    workspace: Option<Entity>,
    pub(crate) generation: u64,
}

impl PageGestureState {
    pub(crate) fn reset(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        self.accumulated_cm = 0.0;
        self.pending.clear();
        self.in_flight = None;
        self.last_event = None;
        self.active = false;
    }

    fn has_work(&self) -> bool {
        self.active || !self.pending.is_empty() || self.in_flight.is_some()
    }

    pub(crate) fn await_focus(&mut self, target: Entity) {
        self.in_flight = Some(PageInFlight::AwaitingFocus {
            target,
            deadline: None,
        });
    }

    fn earn_steps(&mut self, threshold_cm: f64, gesture_direction: SwipeGestureDirection) {
        if !threshold_cm.is_finite() || threshold_cm <= 0.0 {
            return;
        }
        let travel = self.accumulated_cm.abs();
        if travel < threshold_cm {
            return;
        }
        let direction = focus_direction(gesture_direction, self.accumulated_cm);
        // Saturating float-to-integer conversion bounds an implausibly large
        // gesture while cancelling against the full earned count before capping
        // any net remainder.
        #[expect(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "non-negative finite step count saturates at u64::MAX"
        )]
        let steps = (travel / threshold_cm).floor() as u64;
        let remainder = travel % threshold_cm;
        self.accumulated_cm = if remainder.is_finite() {
            self.accumulated_cm.signum() * remainder
        } else {
            0.0
        };
        if steps == 0 {
            return;
        }
        if let Some((last_direction, count)) = self.pending.back_mut() {
            if *last_direction == direction {
                *count = count.saturating_add(steps).min(MAX_PENDING_PAGE_STEPS);
                return;
            }
            // An opposing swipe cancels queued unexecuted steps in the old
            // direction against the full earned count before capping the
            // remaining net steps.
            if steps < *count {
                *count -= steps;
                return;
            }
            let remaining = (steps - *count).min(MAX_PENDING_PAGE_STEPS);
            self.pending.pop_back();
            if remaining > 0 {
                self.pending.push_back((direction, remaining));
            }
            return;
        }
        self.pending
            .push_back((direction, steps.min(MAX_PENDING_PAGE_STEPS)));
    }

    fn next_step(&mut self) -> Option<Direction> {
        let (direction, count) = self.pending.front_mut()?;
        let direction = direction.clone();
        *count -= 1;
        if *count == 0 {
            self.pending.pop_front();
        }
        Some(direction)
    }
}

fn paging_enabled(config: Res<Config>, state: Res<PageGestureState>) -> bool {
    config.swipe_gesture_paging()
        || state.has_work()
        || state.config.as_ref().is_some_and(|c| c.enabled)
}

fn paging_active(config: Res<Config>, state: Res<PageGestureState>) -> bool {
    state.has_work()
        || (!config.swipe_gesture_paging() && state.config.as_ref().is_some_and(|c| c.enabled))
}

/// Upper bound on the timestep used to *advance* the strip.
///
/// `Time::<Virtual>` is deliberately given a 10s `max_delta` (see [`crate::ecs`])
/// so `elapsed()` keeps tracking wall-clock across a stalled frame — the
/// finger-lift timeout below depends on that. It is the wrong bound for
/// integration: a frame delayed by a blocking AX round trip would otherwise
/// advance the strip by `velocity * dt * viewport_width` in one step and slam
/// it into the far clamp bound. Integrate at most one 30fps frame per update,
/// however long the frame actually took.
const MAX_STEP_SECS: f64 = 1.0 / 30.0;

/// Lower bound on the timestep used to *derive* a velocity from a gesture delta.
///
/// Here the true delta is what we want — a backlog drained after a stall really
/// does represent that much finger travel over that much time. The hazard is
/// the opposite one: on a catch-up frame `dt` approaches zero, and
/// `gesture_delta / dt` diverges.
const MIN_STEP_SECS: f64 = 1.0 / 1000.0;

/// Each display a strip can sit on, with the Dock that narrows its viewport.
type StripDisplays<'w, 's> = Query<'w, 's, (&'static Display, Option<&'static DockPosition>)>;

/// The display that holds a strip: its full bounds, and the viewport the strip
/// scrolls in, which leaves out the Dock and the edge padding. `None` for a
/// strip whose display is gone.
fn viewports(
    child: Option<&ChildOf>,
    displays: &StripDisplays,
    config: &Config,
) -> Option<(IRect, IRect)> {
    let (display, dock) = displays.get(child?.parent()).ok()?;
    Some((
        display.bounds(),
        display.actual_display_bounds(dock, config),
    ))
}

/// A strip a swipe can drive: the strip, whether it is the selected strip of
/// its Space and the active strip, the display that holds it, its origin, any
/// animation still in flight, and the scroll state if a swipe is already
/// under way.
type SwipedStrip = (
    Entity,
    &'static LayoutStrip,
    Has<SelectedVirtualMarker>,
    Has<ActiveWorkspaceMarker>,
    Option<&'static ChildOf>,
    &'static Position,
    Option<&'static RepositionMarker>,
    Option<&'static ManualStripOffset>,
    Option<&'static mut Scrolling>,
);

type SwipedStrips<'w, 's> = Query<'w, 's, SwipedStrip, (With<LayoutStrip>, Without<Window>)>;

/// A strip a swipe has moved: its display, whether it is a native fullscreen
/// Space, its origin, and its scroll state.
type ScrollingStrips<'w, 's> = Populated<
    'w,
    's,
    (
        Entity,
        &'static LayoutStrip,
        Option<&'static ChildOf>,
        Has<NativeFullscreenMarker>,
        &'static mut Position,
        &'static mut Scrolling,
    ),
    (With<LayoutStrip>, Without<Window>),
>;

/// A strip once a swipe has ended, and whether a deliberate move has taken it
/// over.
type SettlingStrip = (
    Entity,
    &'static LayoutStrip,
    Option<&'static ChildOf>,
    Has<NativeFullscreenMarker>,
    &'static mut Position,
    &'static mut Scrolling,
    Has<RepositionMarker>,
);

/// The strips under a covered swipe that a strip move has just reached.
type CoverMoves<'w, 's> = Query<
    'w,
    's,
    (),
    (
        With<crate::ecs::strip_cover::CoverSwipe>,
        Changed<RepositionMarker>,
    ),
>;

/// Whether strip `entity`, its fingers lifted, waits for its covered swipe
/// to take a strip move that has just reached it. The cover first tells a
/// move from one to where the strip already is, and carries a move on from
/// where the strip shows at the speed it has, so no scroll system moves the
/// strip, holds it, or slows it in the meantime. The fingers keep a strip
/// they drive.
fn awaits_cover(entity: Entity, scroll: &Scrolling, moves: &CoverMoves) -> bool {
    !scroll.is_user_swiping && moves.contains(entity)
}

impl Plugin for ScrollEventsPlugin {
    fn build(&self, app: &mut App) {
        app.init_resource::<PageGestureState>();
        app.init_resource::<LatestSwipe>();
        app.add_message::<PageFocusRequest>();
        let mission_control_inactive = |mission_control: Option<Res<MissionControlActive>>| {
            mission_control.is_none_or(|active| !active.0)
        };

        app.add_systems(
            PreUpdate,
            (
                reset_paging_on_boundary_events
                    .before(paging_gesture)
                    .run_if(on_message::<Event>.or_eager(paging_boundary_active)),
                paging_gesture
                    .after(super::systems::demux_input_events)
                    .run_if(mission_control_inactive)
                    .run_if(paging_enabled)
                    .run_if(on_message::<InputEvent>.or_else(paging_active)),
            )
                .in_set(PreUpdateSet::Demux),
        );

        app.add_observer(reset_paging_on_workspace_switch);
        app.add_observer(drop_note_on_focus);
        app.add_observer(drop_note_of_parked_strip);

        app.add_systems(
            Update,
            reset_paging_on_mission_control
                .in_set(UpdateSet::Events)
                .after(super::triggers::mission_control_trigger)
                .run_if(resource_changed::<MissionControlActive>),
        );

        app.add_systems(
            Update,
            reconcile_scroll_and_reposition
                .in_set(UpdateSet::Layout)
                .after(crate::ecs::layout::ensure_visible_in_strip)
                .after(crate::ecs::strip_cover::cover_swipes)
                .before(crate::ecs::layout::position_layout_strips)
                .run_if(strip_scrolling_or_repositioning),
        );

        app.add_systems(
            Update,
            clear_fresh_manual_offsets.in_set(UpdateSet::Housekeeping),
        );

        // Only the gesture system is gated on an input event. The rest of the
        // chain (inertia, snap force, integrator) must keep running after the
        // fingers stop sending events, since that's when they take over.
        app.add_systems(
            Update,
            (
                swipe_gesture
                    .run_if(mission_control_inactive)
                    .run_if(on_message::<InputEvent>),
                // Before the settle, so a settle never focuses a window in a
                // Space its display has just left.
                land_unshown_strips.run_if(on_message::<Event>),
                drop_note_of_unshown_strip.run_if(on_message::<Event>),
                apply_inertia,
                apply_snap_force,
                settle_strip,
                scrolling_integrator,
                apply_scrolling_constraints,
                landing_detents,
                swiping_timeout,
            )
                .chain()
                .in_set(UpdateSet::Input),
        );
    }
}

fn is_paging_boundary_event(event: &Event) -> bool {
    matches!(
        event,
        Event::MissionControlShowAllWindows
            | Event::MissionControlShowFrontWindows
            | Event::MissionControlShowDesktop
            | Event::SpaceChanged
            | Event::SpaceCurrentChanged { .. }
            | Event::DisplayChanged
            | Event::DisplayRemoved { .. }
            | Event::ConfigRefresh(_)
    )
}

fn paging_boundary_active(
    mission_control: Option<Res<MissionControlActive>>,
    state: Res<PageGestureState>,
) -> bool {
    mission_control.is_some_and(|active| active.0) || state.boundary_this_frame
}

/// Resets paging state in `PreUpdateSet::Demux` before `paging_gesture` or
/// `command_move_focus` runs when a frame carries Mission Control, Space,
/// display, or config-reload boundary events (or Mission Control is active),
/// so pre-boundary steps never send focus requests to macOS on the transition frame.
/// Runs on every frame with [`Event`]s (draining its cursor so no boundary event
/// spills onto a later swipe) and while Mission Control or `boundary_this_frame`
/// is active.
fn reset_paging_on_boundary_events(
    mut events: MessageReader<Event>,
    mission_control: Option<Res<MissionControlActive>>,
    mut state: ResMut<PageGestureState>,
    mut latest: ResMut<LatestSwipe>,
    verifying: Query<(Entity, &VerifyFocus)>,
    mut commands: Commands,
) {
    // Drain the entire Event batch so a second boundary event in the same frame
    // cannot spill into the following frame and suppress a fresh swipe.
    let mut saw_boundary = false;
    let mut commanded = false;
    for event in events.read() {
        saw_boundary |= is_paging_boundary_event(event);
        commanded |= matches!(event, Event::Command { .. });
    }
    let in_mission_control = mission_control.is_some_and(|active| active.0);
    if commanded || in_mission_control {
        // These place the strip anew, so a late cancel must not undo that.
        latest.0 = None;
    }
    let boundary = saw_boundary || in_mission_control;
    if state.boundary_this_frame != boundary {
        state.boundary_this_frame = boundary;
    }
    if boundary {
        // Cancel only page-origin VerifyFocus checks (even if `state.in_flight`
        // already cleared on confirmation, TouchpadDown, or timeout) so a stale
        // page retry cannot fire after a boundary without cancelling a shortcut's
        // own cross-Space or cross-display focus retry.
        for (entity, verify) in &verifying {
            if verify.page
                && let Ok(mut entity_commands) = commands.get_entity(entity)
            {
                entity_commands.try_remove::<(Timeout, VerifyFocus)>();
            }
        }
    }
    if saw_boundary || (in_mission_control && state.has_work()) {
        state.reset();
    }
}

fn paging_gesture(
    mut messages: MessageReader<InputEvent>,
    active_workspace: Single<Entity, With<ActiveWorkspaceMarker>>,
    config: Res<Config>,
    time: Res<Time>,
    mut state: ResMut<PageGestureState>,
    mut events: MessageWriter<PageFocusRequest>,
    mut commands: Commands,
) {
    if state.boundary_this_frame {
        for _ in messages.read() {}
        return;
    }
    if state
        .workspace
        .replace(*active_workspace)
        .is_some_and(|previous| previous != *active_workspace)
    {
        state.reset();
    }
    let current_config = config.swipe_paging_config();
    if state.config.as_ref() != Some(&current_config) {
        state.reset();
        state.config = Some(current_config.clone());
    }
    if !current_config.enabled {
        return;
    }

    if state
        .last_event
        .is_some_and(|last| time.elapsed().abs_diff(last) > PAGE_GESTURE_TIMEOUT)
    {
        state.accumulated_cm = 0.0;
        state.last_event = None;
        state.active = false;
    }

    for InputEvent(event) in messages.read() {
        match event {
            Event::TouchpadDown | Event::TouchpadRetouch => {
                state.reset();
                state.last_event = Some(time.elapsed());
                state.active = true;
            }
            Event::TouchpadUp | Event::TouchpadLost => {
                state.accumulated_cm = 0.0;
                state.last_event = None;
                state.active = false;
            }
            Event::Swipe {
                distance_cm,
                fingers,
                ..
            } if Some(*fingers) == current_config.fingers => {
                state.last_event = Some(time.elapsed());
                state.active = true;
                if !distance_cm.is_finite() {
                    continue;
                }
                state.accumulated_cm += *distance_cm;
                if !state.accumulated_cm.is_finite() {
                    state.accumulated_cm = 0.0;
                    continue;
                }
                commands.entity(*active_workspace).try_remove::<Scrolling>();
                state.earn_steps(
                    current_config.page_distance_cm,
                    current_config.direction.clone(),
                );
            }
            Event::Swipe { .. } | Event::SwipeCancel => state.reset(),
            _ => {}
        }
    }

    if state.in_flight.is_none()
        && let Some(direction) = state.next_step()
    {
        state.in_flight = Some(PageInFlight::Dispatched { deadline: None });
        events.write(PageFocusRequest {
            direction,
            generation: state.generation,
        });
    }
}

/// Resets pending and in-flight paging state whenever active workspace
/// ownership switches to another strip (Space switch, display focus change,
/// or virtual workspace activation) so steps earned on the old strip never
/// dispatch onto the new one.
fn reset_paging_on_workspace_switch(
    trigger: On<Add<ActiveWorkspaceMarker>>,
    mut state: ResMut<PageGestureState>,
) {
    if state
        .workspace
        .replace(trigger.entity)
        .is_some_and(|previous| previous != trigger.entity)
    {
        state.reset();
    }
}

/// Resets pending and in-flight paging state when Mission Control activates so
/// pre-Mission-Control steps never execute after Mission Control closes.
fn reset_paging_on_mission_control(
    mission_control: Res<MissionControlActive>,
    mut state: ResMut<PageGestureState>,
) {
    if mission_control.0 {
        state.reset();
    }
}

type ActiveMotionStrips<'w, 's> = Query<
    'w,
    's,
    (),
    (
        With<LayoutStrip>,
        Without<Window>,
        Or<(With<Scrolling>, With<RepositionMarker>)>,
    ),
>;

fn strip_scrolling_or_repositioning(strips: ActiveMotionStrips) -> bool {
    !strips.is_empty()
}

/// Reconciles `Scrolling` and `RepositionMarker` on uncovered strips after
/// layout and cover handoffs have resolved:
/// - A fresh deliberate reposition (keyboard `Focus`, `Center`, `Snap`) cancels
///   active `Scrolling` (unless it is a no-op move to the strip's current
///   position without `ManualStripOffset` while fingers drive the strip).
/// - A newly started swipe catching a pre-existing uncovered reposition cancels
///   the stale `RepositionMarker` so `animate_entities` does not fight the
///   fingers or abort the swipe on lift.
#[expect(clippy::type_complexity, reason = "Bevy ECS query filter tuple")]
fn reconcile_scroll_and_reposition(
    strips: Query<
        (
            Entity,
            &Position,
            Ref<Scrolling>,
            Ref<RepositionMarker>,
            Has<ManualStripOffset>,
        ),
        (
            With<LayoutStrip>,
            Without<Window>,
            Without<crate::ecs::strip_cover::CoverSwipe>,
            Without<crate::ecs::strip_cover::CoverSlide>,
            Without<crate::ecs::strip_cover::CoverMorph>,
        ),
    >,
    mut commands: Commands,
) {
    for (entity, position, scroll, marker, has_manual) in &strips {
        let Ok(mut entity_commands) = commands.get_entity(entity) else {
            continue;
        };
        if marker.is_changed() {
            if marker.0 != position.0 || !scroll.is_user_swiping || has_manual {
                entity_commands.try_remove::<Scrolling>();
            } else {
                entity_commands.try_remove::<RepositionMarker>();
            }
        } else if scroll.is_added() {
            entity_commands.try_remove::<RepositionMarker>();
        }
    }
}

fn clear_fresh_manual_offsets(mut offsets: Populated<&mut ManualStripOffset>) {
    for mut offset in &mut offsets {
        if offset.fresh {
            offset.bypass_change_detection().fresh = false;
        }
    }
}

/// Where the strip was headed when the latest swipe began to move it, so the
/// swipe can go back or go on until the next one begins, also after it landed.
struct SwipeNote {
    strip: Entity,
    place: f64,
    focus_at_start: Option<Entity>,
    /// The window that was to have focus, in the column the swipe began on,
    /// and how far into the strip it was.
    window: Option<Entity>,
    slot: Option<i32>,
    /// The window that its landing is about to give focus.
    landed_on: Option<Entity>,
}

/// The note of the latest swipe. It goes once anything else has placed its
/// strip or moved its focus, so a late cancel never undoes that.
#[derive(Default, Resource)]
pub(crate) struct LatestSwipe(Option<SwipeNote>);

impl SwipeNote {
    /// For a swipe that begins on `strip`, which shows at `position`. It comes
    /// before the cover hands a slide it catches over to the swipe, so it
    /// asks the slide itself where the strip is headed.
    fn new(
        (entity, strip): (Entity, &LayoutStrip),
        (position, reposition): (&Position, Option<&RepositionMarker>),
        scrolling: Option<&Scrolling>,
        env: &SwipeGestureEnv,
    ) -> Self {
        let slide = || env.slides.get(entity).ok()?.heading();
        let headed = reposition.map(|target| target.0).or_else(slide);
        let focused = env.focused.as_deref().copied();
        let window = scrolling.and_then(|scroll| scroll.start).or(focused);
        Self {
            strip: entity,
            place: scrolling.map_or(f64::from(headed.unwrap_or(position.0).x), |scroll| {
                scroll.anchor
            }),
            focus_at_start: focused,
            window,
            slot: slot(window, strip, &env.windows),
            landed_on: None,
        }
    }

    /// Sends its strip back, whatever it does now.
    fn take_back(&self, strips: &mut SwipedStrips, env: &SwipeGestureEnv, commands: &mut Commands) {
        let Ok((_, strip, .., position, _, _, scrolling)) = strips.get_mut(self.strip) else {
            return;
        };
        let back = self.way_back(strip, position.0.x, env);
        if let Some(mut scrolling) = scrolling {
            *scrolling = back;
        } else if let Ok(mut entity_commands) = commands.get_entity(self.strip) {
            entity_commands.try_insert(back);
        }
    }

    /// The scroll state that sends its strip, which shows at `shown`, back
    /// along the same curve as every other settle. The place follows the
    /// window.
    fn way_back(&self, strip: &LayoutStrip, shown: i32, env: &SwipeGestureEnv) -> Scrolling {
        let moved = slot(self.window, strip, &env.windows)
            .zip(self.slot)
            .map_or(0, |(now, then)| now - then);
        let place = self.place - f64::from(moved);
        Scrolling {
            velocity: 0.0,
            position: f64::from(shown),
            is_user_swiping: false,
            last_event: env.time.elapsed(),
            moved_at: env.time.elapsed(),
            input: ScrollInput::Gesture,
            anchor: place,
            settle: Some(place),
            ease: None,
            detent: None,
            origin: place,
            landing_focus: self.window,
            focus_at_start: self.focus_at_start,
            start: self.window,
            fingers_down: false,
            lifted_at: None,
            caught: None,
            slope: 1.0,
            excess: None,
        }
    }
}

/// How wide the columns before the one of `window` are. A [`LayoutPosition`]
/// says the same a frame later, once a column has closed or changed its width.
fn slot(window: Option<Entity>, strip: &LayoutStrip, windows: &Windows) -> Option<i32> {
    let before = strip.columns().take(strip.index_of(window?).ok()?);
    let widths = before.filter_map(|column| Some(live_column_anchor(column, windows)?.2));
    Some(widths.sum())
}

/// Focus that moves within the strip of the note can place that strip. Focus
/// anywhere else does not.
fn drop_note_on_focus(
    focused: On<Add<FocusedMarker>>,
    mut latest: ResMut<LatestSwipe>,
    strips: Query<&LayoutStrip>,
) {
    latest.0.take_if(|note| {
        // Its own landing gives focus once. After that, it is the user.
        strips
            .get(note.strip)
            .is_ok_and(|strip| strip.contains(focused.entity))
            && note.landed_on.take() != Some(focused.entity)
    });
}

/// Drops the note once macOS hides its strip, as when the display switches to
/// another Space. What it does after that is no longer what the swipe did.
fn drop_note_of_unshown_strip(
    mut messages: MessageReader<Event>,
    strips: Query<(&LayoutStrip, Option<&ChildOf>)>,
    displays: StripDisplays,
    window_manager: Res<WindowManager>,
    mut latest: ResMut<LatestSwipe>,
) {
    if !messages.read().any(is_paging_boundary_event) {
        return;
    }
    latest.0.take_if(|note| {
        let shows = |(strip, child): (&LayoutStrip, Option<&ChildOf>)| {
            let (display, _) = displays.get(child?.parent()).ok()?;
            let space = window_manager.active_display_space(display.id()).ok()?;
            Some(space == strip.id())
        };
        strips.get(note.strip).ok().and_then(shows) != Some(true)
    });
}

/// Drops the note once another desktop replaces its strip.
fn drop_note_of_parked_strip(
    parked: On<Remove<SelectedVirtualMarker>>,
    mut latest: ResMut<LatestSwipe>,
) {
    latest.0.take_if(|note| note.strip == parked.entity);
}

#[derive(SystemParam)]
pub(crate) struct SwipeGestureEnv<'w, 's> {
    displays: StripDisplays<'w, 's>,
    window_manager: Res<'w, WindowManager>,
    time: Res<'w, Time>,
    config: Res<'w, Config>,
    focused: Option<Single<'w, 's, Entity, With<FocusedMarker>>>,
    windows: Windows<'w, 's>,
    slides: Query<'w, 's, &'static CoverSlide>,
    focus_history: Res<'w, FocusHistory>,
    fingers_down: Local<'s, bool>,
}

/// Fingers that touch down on the trackpad.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Touch {
    /// For a new swipe.
    New,
    /// For the swipe that was already there. The trackpad lost them for a
    /// moment.
    Again,
}

struct SwipeBatch {
    total_delta: f64,
    gesture_delta: f64,
    touch: Option<Touch>,
    /// The fingers lifted now, or when they last moved if that was later.
    lifted_at: Option<Duration>,
    /// The swipe that is taken back.
    taken_back: Option<SwipeNote>,
    scroll_input: Option<ScrollInput>,
}

fn collect_swipe_batch(
    messages: &mut MessageReader<InputEvent>,
    config: &Config,
    fingers_down: &mut bool,
    note: &mut Option<SwipeNote>,
    now: Duration,
) -> SwipeBatch {
    // Normalization: Touchpad deltas are typically small fractions.
    // Scroll wheel deltas can be larger. We scale it down slightly
    // to match the "feel" of a finger swipe.
    const SCROLL_SCALE_UPPER: f64 = 0.15;
    const SCROLL_SCALE_LOWER: f64 = 0.005;
    const SCROLL_FULL_RANGE: f64 = 2.0;
    let swipe_sensitivity = config.swipe_sensitivity();
    let scroll_scale = SCROLL_SCALE_LOWER
        + ((SCROLL_SCALE_UPPER - SCROLL_SCALE_LOWER) / SCROLL_FULL_RANGE) * swipe_sensitivity;

    let mut total_delta = 0.0;
    let mut gesture_delta = 0.0;
    let mut touch = None;
    let mut lifted_at = None;
    let mut taken_back = None;
    let mut scroll_input = None;

    for InputEvent(event) in messages.read() {
        match event {
            Event::TouchpadDown => {
                touch = Some(Touch::New);
                *note = None;
                *fingers_down = true;
                total_delta = 0.0;
            }
            Event::TouchpadRetouch => {
                touch = touch.or(Some(Touch::Again));
                *fingers_down = true;
            }
            Event::TouchpadUp => {
                *fingers_down = false;
                lifted_at = Some(now);
            }
            Event::TouchpadLost => {
                *fingers_down = false;
                lifted_at = Some(Duration::ZERO);
            }
            Event::SwipeCancel => {
                *fingers_down = false;
                lifted_at = Some(now);
                taken_back = note.take().or(taken_back);
                touch = None;
                total_delta = 0.0;
                gesture_delta = 0.0;
                scroll_input = None;
            }
            Event::Scroll { delta } if delta.is_finite() => {
                *note = None;
                total_delta += *delta * scroll_scale;
                if scroll_input.is_none() {
                    scroll_input = Some(ScrollInput::Wheel);
                }
            }
            Event::Swipe { delta, fingers, .. }
                if delta.is_finite()
                    && config
                        .swipe_gesture_fingers()
                        .is_some_and(|fingers_configured| fingers_configured == *fingers)
                    && !config.swipe_gesture_paging() =>
            {
                total_delta += delta;
                gesture_delta += delta;
                scroll_input = Some(ScrollInput::Gesture);
            }
            _ => (),
        }
    }
    SwipeBatch {
        total_delta,
        gesture_delta,
        touch,
        lifted_at,
        taken_back,
        scroll_input,
    }
}

fn apply_scroll_event(
    entity: Entity,
    (position, reposition, mut scrolling): (
        &Position,
        Option<&RepositionMarker>,
        Option<&mut Scrolling>,
    ),
    batch: &SwipeBatch,
    viewport_width: f64,
    env: &SwipeGestureEnv,
    commands: &mut Commands,
) {
    let Some(input) = batch.scroll_input else {
        return;
    };
    let focused = env.focused.as_deref().copied();
    let swipe_sensitivity = env.config.swipe_sensitivity();
    let direction = direction_modifier(&env.config);
    // Floored, not capped: dividing by the real elapsed time is correct
    // here, but a catch-up frame can drive `dt` arbitrarily close to zero.
    let dt = env.time.delta_secs_f64().max(MIN_STEP_SECS);
    let has_gesture = input == ScrollInput::Gesture;
    let new_velocity = if has_gesture {
        batch.gesture_delta * swipe_sensitivity / dt
    } else {
        0.0
    };

    if let Some(scrolling) = scrolling.as_mut() {
        // A wheel tick, or a swipe that arrived without a touch-down,
        // catches a settle too: it holds where the strip shows.
        if scrolling.settle.is_some() && scrolling.caught.is_none() {
            scrolling.caught = Some(scrolling.position);
            scrolling.lifted_at = None;
        }
        // Native modifier-scroll events already include macOS momentum.
        // Add synthetic inertia only for raw multi-finger gestures.
        scrolling.velocity = if has_gesture {
            // Smoothen gesture velocity changes using EMA.
            0.3 * new_velocity + 0.7 * scrolling.velocity
        } else {
            0.0
        };
        scrolling.is_user_swiping = true;
        scrolling.last_event = env.time.elapsed();
        scrolling.moved_at = env.time.elapsed();
        scrolling.input = input;
        scrolling.settle = None;
        scrolling.ease = None;
        scrolling.position += batch.total_delta * viewport_width * direction * swipe_sensitivity;
    } else if let Ok(mut entity_commands) = commands.get_entity(entity) {
        entity_commands.try_insert(Scrolling {
            velocity: new_velocity,
            position: f64::from(position.0.x)
                + batch.total_delta * viewport_width * direction * swipe_sensitivity,
            is_user_swiping: true,
            last_event: env.time.elapsed(),
            moved_at: env.time.elapsed(),
            input,
            // A strip still animating is headed for its target, so that is
            // where it rests.
            anchor: f64::from(reposition.map_or(position.0.x, |target| target.0.x)),
            settle: None,
            ease: None,
            detent: None,
            origin: f64::from(position.0.x),
            landing_focus: None,
            focus_at_start: focused,
            start: None,
            fingers_down: *env.fingers_down,
            lifted_at: None,
            caught: None,
            slope: 1.0,
            excess: None,
        });
    }
}

/// Puts the fingers on a strip that already scrolls and shows at `shown`.
fn touch_down(
    touch: Touch,
    scrolling: &mut Scrolling,
    strip: &LayoutStrip,
    shown: i32,
    (bounds, viewport): (IRect, IRect),
    env: &SwipeGestureEnv,
) {
    let (windows, config) = (&env.windows, &env.config);
    scrolling.is_user_swiping = true;
    scrolling.last_event = env.time.elapsed();
    scrolling.lifted_at = None;
    if touch == Touch::Again {
        // The trackpad lost a finger for a moment, so this is the same
        // swipe: it keeps where it began, its column and its speed.
        if scrolling.settle.take().is_some() {
            scrolling.caught = Some(scrolling.position);
            scrolling.ease = None;
            scrolling.landing_focus = None;
        }
        return;
    }
    if scrolling.settle.is_none() && !strip.is_fullscreen() {
        // It did not begin to settle yet, so find out where it was headed.
        let px_per_velocity = f64::from(bounds.width()) * direction_modifier(config);
        let views = (bounds, viewport);
        let place = settle_place(scrolling, strip, views, px_per_velocity, windows, config);
        scrolling.position = f64::from(shown);
        scrolling.settle = place.map(|(_, target)| target);
        // A strip that only glides to a centered column changes no focus.
        let focuses = !config.auto_center_for(bounds) || lands_on_window(config, scrolling.input);
        scrolling.landing_focus = place
            .and_then(|(column, _)| column.filter(|_| focuses))
            .and_then(|column| live_landing_focus(column, windows, &env.focus_history));
    }
    // Fingers that catch a strip start a new swipe from where it was headed,
    // so a second quick swipe steps on from there.
    if let Some(target) = scrolling.settle {
        scrolling.anchor = target;
    }
    scrolling.caught = scrolling.settle.map(|_| scrolling.position);
    scrolling.origin = scrolling.position;
    scrolling.detent = None;
    scrolling.start = scrolling.landing_focus.take();
    scrolling.focus_at_start = env.focused.as_deref().copied();
    scrolling.velocity = 0.0;
    scrolling.settle = None;
    scrolling.ease = None;
}

/// `lifted_at` is as in [`SwipeBatch`].
fn lift_fingers(lifted_at: Duration, strips: &mut SwipedStrips, config: &Config) {
    // Every lift counts, even one whose fingers came back in the same frame.
    for (.., scrolling) in &mut *strips {
        if let Some(mut scrolling) =
            scrolling.filter(|scrolling| scrolling.fingers_down || scrolling.is_user_swiping)
        {
            scrolling.lifted_at = Some(lifted_at.max(scrolling.last_event));
        }
    }
    for (.., scrolling) in &mut *strips {
        let Some(mut scrolling) = scrolling.filter(|scrolling| scrolling.fingers_down) else {
            continue;
        };
        scrolling.fingers_down = false;
        // Fingers that held still before they lifted made no flick,
        // whatever speed they moved at before the hold.
        if lands_on_window(config, scrolling.input)
            && lifted_at.saturating_sub(scrolling.last_event) > scrolling.input.idle_threshold()
        {
            scrolling.velocity = 0.0;
        }
    }
}

/// Moves a strip with the fingers or the wheel. A swipe drives the strip it
/// started on until that strip lands, whatever happens to focus or the active
/// display meanwhile; [`swiped_strip`] picks it.
pub(crate) fn swipe_gesture(
    mut messages: MessageReader<InputEvent>,
    mut strips: SwipedStrips,
    mut latest: ResMut<LatestSwipe>,
    mut env: SwipeGestureEnv,
    mut commands: Commands,
) {
    let batch = collect_swipe_batch(
        &mut messages,
        &env.config,
        &mut env.fingers_down,
        &mut latest.0,
        env.time.elapsed(),
    );

    if let Some(lifted_at) = batch.lifted_at {
        lift_fingers(lifted_at, &mut strips, &env.config);
    }
    if let Some(note) = &batch.taken_back {
        note.take_back(&mut strips, &env, &mut commands);
    }
    if batch.touch.is_none() && batch.scroll_input.is_none() {
        return;
    }
    let touches_new = batch.touch == Some(Touch::New);
    // Fingers that are back go on with their own strip, also when it landed.
    let again = latest
        .0
        .as_ref()
        .filter(|_| batch.touch == Some(Touch::Again));
    let Some(target) = again.map(|note| note.strip).or_else(|| {
        swiped_strip(
            touches_new,
            &strips,
            &env.displays,
            &env.window_manager,
            &env.config,
        )
    }) else {
        return;
    };
    if touches_new {
        // Fingers that touch down for a new swipe on another strip leave the
        // strip the last swipe drove to `settle_strip`.
        for (entity, .., scrolling) in &mut strips {
            if entity != target
                && let Some(mut scrolling) = scrolling.filter(|scrolling| scrolling.is_user_swiping)
            {
                scrolling.is_user_swiping = false;
            }
        }
    }
    let Ok((entity, strip, _, _, child, position, reposition, manual_offset, scrolling)) =
        strips.get_mut(target)
    else {
        return;
    };
    let Some((bounds, viewport)) = viewports(child, &env.displays, &env.config) else {
        return;
    };
    if manual_offset.is_some_and(|offset| offset.fresh) {
        // A deliberate Center or Snap command ran in PreUpdate of this frame;
        // preserve its placement through UpdateSet::Layout arbitration instead
        // of stripping ManualStripOffset or fighting it with a same-frame delta.
        return;
    }
    // No scroll state is left of a swipe that landed, but its note has it.
    let mut landed = again
        .or(batch
            .taken_back
            .as_ref()
            .filter(|note| note.strip == entity))
        .filter(|_| scrolling.is_none())
        .map(|note| note.way_back(strip, position.0.x, &env));
    let mut scrolling = scrolling
        .map(bevy::ecs::world::Mut::into_inner)
        .or(landed.as_mut());
    if *env.fingers_down
        && let Some(scrolling) = scrolling.as_mut()
        && !scrolling.fingers_down
    {
        scrolling.fingers_down = true;
    }

    // The user is driving the strip by hand now, so an earlier deliberate
    // placement (center, snap) no longer describes where they want it.
    if let Ok(mut entity_commands) = commands.get_entity(entity) {
        entity_commands.try_remove::<ManualStripOffset>();
    }

    if let Some(touch) = batch.touch
        && let Some(scrolling) = scrolling.as_mut()
    {
        let views = (bounds, viewport);
        touch_down(touch, scrolling, strip, position.0.x, views, &env);
    }
    // Fingers that rest while the strip lands and then go on are still the hand
    // of the same swipe.
    let noted = latest.0.as_ref().is_some_and(|note| note.strip == entity);
    let begins = || scrolling.is_none() && batch.scroll_input == Some(ScrollInput::Gesture);
    if touches_new || !noted && begins() {
        let places = (position, reposition);
        let note = SwipeNote::new((entity, strip), places, scrolling.as_deref(), &env);
        latest.0 = Some(note);
    }

    apply_scroll_event(
        entity,
        (position, reposition, scrolling),
        &batch,
        f64::from(bounds.width()),
        &env,
        &mut commands,
    );
    if let Some(landed) = landed
        && let Ok(mut entity_commands) = commands.get_entity(entity)
    {
        entity_commands.try_insert(landed);
    }
}

/// How soon after a lift the same fingers can be back for the same swipe. Near
/// its edge, the trackpad can report a finger lifted and touching down again
/// 1 to 14 ms apart while the fingers keep moving (miri#494). A new swipe
/// needs the fingers back on the trackpad, which takes far longer.
pub(crate) const RETOUCH_WINDOW: Duration = Duration::from_millis(40);

/// The strip this frame's swipe input drives. The strip under the fingers
/// keeps them until they lift, and the strip a wheel scroll or a swipe that
/// just lifted moved keeps the input until it pauses. A new swipe drives the
/// strip [`new_swipe_target`] picks.
fn swiped_strip(
    touchpad_down: bool,
    strips: &SwipedStrips,
    displays: &StripDisplays,
    window_manager: &WindowManager,
    config: &Config,
) -> Option<Entity> {
    let holding = |holds: fn(&Scrolling) -> bool| {
        strips
            .iter()
            .find_map(|(entity, .., scrolling)| scrolling.is_some_and(holds).then_some(entity))
    };
    holding(|scrolling| scrolling.fingers_down)
        .or_else(|| {
            (!touchpad_down)
                .then(|| holding(|scrolling| scrolling.is_user_swiping))
                .flatten()
        })
        .or_else(|| new_swipe_target(strips, displays, window_manager, config))
}

/// The strip a new swipe drives. With [`SwipeTarget::Pointer`] that is the
/// strip shown on the display under the pointer, menu bar included, unless
/// that display shows no strip or a native fullscreen Space. Otherwise it is
/// the active strip.
fn new_swipe_target(
    strips: &SwipedStrips,
    displays: &StripDisplays,
    window_manager: &WindowManager,
    config: &Config,
) -> Option<Entity> {
    let active = strips
        .iter()
        .find_map(|(entity, _, _, active, ..)| active.then_some(entity));
    if config.swipe_gesture_target() == SwipeTarget::Focused {
        return active;
    }
    window_manager
        .cursor_position()
        .map(origin_from)
        .and_then(|pointer| {
            displays
                .iter()
                .find(|(display, _)| display.physical_bounds().contains(pointer))
        })
        .and_then(|(display, _)| {
            shown_strip(
                window_manager,
                display.id(),
                strips
                    .iter()
                    .map(|(entity, strip, selected, ..)| (entity, strip, selected)),
            )
        })
        .filter(|entity| {
            strips
                .get(*entity)
                .is_ok_and(|(_, strip, ..)| !strip.is_fullscreen())
        })
        .or(active)
}

pub(super) fn swiping_timeout(
    strips: ScrollingStrips,
    moves: CoverMoves,
    displays: StripDisplays,
    time: Res<Time>,
    window_manager: Res<WindowManager>,
    config: Res<Config>,
    mut commands: Commands,
) {
    const MIN_VELOCITY_PX: f64 = 5.0;
    // Predicts the distance the integrator is about to move, so it has to use
    // the same bounded step the integrator does.
    let dt = time.delta_secs_f64().min(MAX_STEP_SECS);

    for (entity, _, child, fullscreen, _, mut scroll) in strips {
        // Fingers held still on a window-landing swipe keep the strip where
        // they hold it. The longer limit only covers a lift the trackpad never
        // reported.
        let held = scroll.fingers_down && lands_on_window(&config, scroll.input);
        let idle_threshold = if held {
            HELD_FINGERS_TIMEOUT
        } else {
            scroll.input.idle_threshold()
        };
        if time.elapsed().abs_diff(scroll.last_event) > idle_threshold {
            scroll.is_user_swiping = false;
            if held {
                // Fingers held this long made no flick; also clear `fingers_down`
                // so a dropped `TouchpadUp` cannot hijack a later swipe on
                // another display while this strip settles.
                scroll.velocity = 0.0;
                scroll.fingers_down = false;
            }
            // `settle_strip` owns the strip from here, active or not, and
            // focus goes to the column it lands on, not to whatever slid
            // under the pointer.
            let view = viewports(child, &displays, &config);
            if view.is_some_and(|(bounds, _)| settles(&config, &scroll, fullscreen, bounds))
                || awaits_cover(entity, &scroll, &moves)
            {
                continue;
            }

            // A strip whose display is gone has nowhere to glide.
            let viewport_width = view.map_or(0.0, |(bounds, _)| f64::from(bounds.width()));
            if scroll.velocity.abs() * dt * viewport_width < MIN_VELOCITY_PX
                && let Ok(mut entity_commands) = commands.get_entity(entity)
            {
                entity_commands.try_remove::<Scrolling>();
            }
            if let Some(point) = window_manager.cursor_position() {
                commands.trigger(SendMessageTrigger(Event::MouseMoved {
                    point,
                    delta_y: 0,
                    timestamp: std::time::Instant::now(),
                    modifiers: Modifiers::empty(),
                }));
            }
        }
    }
}

/// Lands a swiped strip at once when its display stops showing it, as when
/// the display switches to another Space mid-swipe: the strip is where it was
/// headed when its Space shows again. A strip whose display is gone stops
/// where it is.
fn land_unshown_strips(
    mut messages: MessageReader<Event>,
    strips: ScrollingStrips,
    displays: StripDisplays,
    windows: Windows,
    window_manager: Res<WindowManager>,
    config: Res<Config>,
    mut commands: Commands,
) {
    if !messages.read().any(|event| {
        matches!(
            event,
            Event::SpaceChanged
                | Event::SpaceCurrentChanged { .. }
                | Event::DisplayChanged
                | Event::DisplayRemoved { .. }
        )
    }) {
        return;
    }
    for (entity, strip, child, _, mut position, scroll) in strips {
        let display = child.and_then(|child| displays.get(child.parent()).ok());
        if let Some((display, dock)) = display {
            if window_manager
                .active_display_space(display.id())
                .is_ok_and(|space| space == strip.id())
            {
                continue;
            }
            let bounds = display.bounds();
            let viewport = display.actual_display_bounds(dock, &config);
            let views = (bounds, viewport);
            if let Some(target) = headed_for(&scroll, strip, &windows, views, &config) {
                position.x = target;
            }
        }
        if let Ok(mut entity_commands) = commands.get_entity(entity) {
            entity_commands.try_remove::<Scrolling>();
        }
    }
}

pub(crate) fn apply_inertia(
    mut strips: Populated<(Entity, &mut Scrolling), With<LayoutStrip>>,
    moves: CoverMoves,
    time: Res<Time>,
    config: Res<Config>,
) {
    let dt = time.delta_secs_f64();
    for (entity, mut scroll) in &mut strips {
        if scroll.is_user_swiping
            || scroll.settle.is_some()
            || awaits_cover(entity, &scroll, &moves)
        {
            continue;
        }

        if scroll.velocity.abs() > 0.001 {
            // Unbounded on purpose: decay is monotonic toward zero, so a long
            // frame can only shed more momentum, never overshoot. After a stall
            // that is what we want.
            let decay_rate = config.swipe_deceleration();
            scroll.velocity *= (-decay_rate * dt).exp();
        } else {
            scroll.velocity = 0.0;
        }
    }
}

fn apply_snap_force(
    strips: ScrollingStrips,
    moves: CoverMoves,
    displays: StripDisplays,
    windows: Windows,
    config: Res<Config>,
    time: Res<Time>,
) {
    const CENTER_MAGNETIC_FORCE: f64 = 10.0;
    const SNAP_DISPLAY_RATIO: f64 = 0.45;

    if config.auto_center_mode() == crate::config::AutoCenter::Off {
        return;
    }

    for (entity, strip, child, fullscreen, position, mut scroll) in strips {
        if awaits_cover(entity, &scroll, &moves) {
            continue;
        }
        let Some((bounds, viewport)) = viewports(child, &displays, &config) else {
            continue;
        };
        if !config.auto_center_for(bounds) || settles(&config, &scroll, fullscreen, bounds) {
            continue;
        }
        let viewport_center = viewport.center().x;
        let snap_threshold = SNAP_DISPLAY_RATIO * f64::from(viewport.width());

        if scroll.is_user_swiping || scroll.velocity.abs() > 0.5 {
            continue;
        }

        let target_offset = strip
            .all_columns()
            .into_iter()
            .filter_map(|entity| {
                windows
                    .layout_position(entity)
                    .map(|p| p.0.x)
                    .zip(Some(entity))
            })
            .map(|(position, entity)| {
                let col_width = windows.moving_frame(entity).map_or(0, |f| f.width());
                viewport_center - (position + col_width / 2)
            })
            .min_by_key(|target| (position.x - target).abs())
            .unwrap_or(position.x);

        let dist_to_snap = f64::from(position.x - target_offset);
        if dist_to_snap.abs() < snap_threshold {
            // This is an exponential approach, and it only pulls *toward* the
            // target while the factor stays under 1. Past that it overshoots to
            // the far side; at a 10s delta it would fling the strip 100x the
            // distance the wrong way. Clamping the factor rather than `dt`
            // keeps that true for any timestep and any `CENTER_MAGNETIC_FORCE`.
            let approach = (time.delta_secs_f64() * CENTER_MAGNETIC_FORCE).min(1.0);
            scroll.position -= dist_to_snap * approach;
        }
    }
}

/// Whether `scroll` ends by settling on a column on `display_bounds`. With
/// `auto_center` off for that display, every non-fullscreen swipe or wheel
/// scroll settles. With `auto_center` active on that display, continuous swipes
/// keep upstream's centering snap, while window-landing swipes still step and
/// settle one column at a time. A strip that already has a place to go to, as
/// after a swipe that was taken back, always settles there.
fn settles(config: &Config, scroll: &Scrolling, fullscreen: bool, display_bounds: IRect) -> bool {
    scroll.settle.is_some()
        || !fullscreen
            && (!config.auto_center_for(display_bounds) || lands_on_window(config, scroll.input))
}

/// Where a swiped strip would come to rest if it stopped being shown now: the
/// place it settles on, or else where it rests without momentum.
pub(super) fn headed_for(
    scroll: &Scrolling,
    strip: &LayoutStrip,
    windows: &Windows,
    views: (IRect, IRect),
    config: &Config,
) -> Option<i32> {
    scroll
        .settle
        .map(|place| round_px(held_to_ends(place, strip, windows, views, config)))
        .or_else(|| resting_offset(scroll, strip, windows, views, config))
}

/// Where a strip comes to rest without momentum: back to where the swipe
/// began when the strip fits its viewport (with `auto_center` off), else on
/// the column [`landing`] gives for its offset held to the strip ends.
fn resting_offset(
    scroll: &Scrolling,
    strip: &LayoutStrip,
    windows: &Windows,
    (bounds, viewport): (IRect, IRect),
    config: &Config,
) -> Option<i32> {
    let center = config.auto_center_for(bounds) && lands_on_window(config, scroll.input);
    if !center && let Some(fitted) = fitted_offsets(strip, windows, viewport) {
        return Some(round_px(scroll.anchor.clamp(fitted.0, fitted.1)));
    }
    let resting =
        clamp_viewport_offset(round_px(scroll.position), strip, windows, &viewport, config)?;
    Some(
        landing(resting, None, strip, windows, (bounds, viewport), center)
            .map_or(resting, |(_, offset)| offset),
    )
}

/// The range of strip offsets that show the whole strip, when it fits the
/// viewport.
fn fitted_offsets(strip: &LayoutStrip, windows: &Windows, viewport: IRect) -> Option<(f64, f64)> {
    let content = strip_content_range(strip, windows)?;
    (content.end - content.start <= viewport.width()).then(|| {
        (
            f64::from(viewport.min.x - content.start),
            f64::from(viewport.max.x - content.end),
        )
    })
}

/// How much of the fingers' first movement past an end a resisting strip
/// follows: Apple's rubber-band constant.
const RUBBER_BAND: f64 = 0.55;

/// The furthest a resisting strip ever travels, as a share of the viewport.
fn stretch_limit(viewport_width: f64) -> f64 {
    viewport_width / 4.0
}

/// Rubber-band resistance, Apple's `x d c / (d + c |x|)`: the strip follows
/// [`RUBBER_BAND`] of a stretch at first, then less and less, and never
/// travels a quarter of the viewport.
fn resist(stretch: f64, viewport_width: f64) -> f64 {
    let limit = stretch_limit(viewport_width);
    stretch * limit * RUBBER_BAND / (limit + RUBBER_BAND * stretch.abs())
}

/// The stretch that [`resist`] shows at `shown`: its inverse.
fn unresist(shown: f64, viewport_width: f64) -> f64 {
    let limit = stretch_limit(viewport_width);
    let shown = shown.clamp(-0.999 * limit, 0.999 * limit);
    shown * limit / (RUBBER_BAND * (limit - shown.abs()))
}

/// Whether the fingers push a strip at `position` on outward while it is
/// held at either bound of `(low, high)`, so it does not move with them.
fn pushed_against(
    scroll: &Scrolling,
    position: f64,
    (low, high): (f64, f64),
    config: &Config,
) -> bool {
    let outward = scroll.velocity * direction_modifier(config);
    (position <= low + 1e-6 && outward < 0.0) || (position >= high - 1e-6 && outward > 0.0)
}

/// Where the strip shows for `scroll.position`, and how far it moves for
/// each point of finger travel: freely between the `edges`, and with
/// rubber-band resistance past them, or around them when they meet. The
/// part of a caught place that resistance cannot show, `scroll.excess`,
/// fades as the stretch eases back toward the edge, and goes once it is
/// gone or the fingers cross the edge.
fn resisted(scroll: &mut Scrolling, edges: (f64, f64), width: f64) -> (f64, f64) {
    let (low, high) = (edges.0.min(edges.1), edges.0.max(edges.1));
    let edge = scroll.position.clamp(low, high);
    let stretch = scroll.position - edge;
    let (mut shown, mut slope) = if low < high && stretch == 0.0 {
        (scroll.position, 1.0)
    } else {
        (edge + resist(stretch, width), resist_slope(stretch, width))
    };
    if let Some((excess, caught)) = scroll.excess {
        let share = if caught == 0.0 {
            0.0
        } else {
            (stretch / caught).clamp(0.0, 1.0)
        };
        shown += excess * share;
        if share > 0.0 && share < 1.0 {
            slope += excess / caught;
        }
        if share <= 0.0 {
            scroll.excess = None;
        }
    }
    (shown, slope)
}

/// Turns `scroll.position` and `scroll.origin`, which hold where the strip
/// shows, `caught`, plus the fingers' travel since, into the finger travel
/// that shows the strip there when it resists past either edge of `edges`,
/// so the resistance is not laid on twice and the travel since the catch
/// stays the fingers' own. The stretch is held to a viewport `width`, as an
/// overflowing strip's is, and what resistance cannot show of a place
/// further out is kept as `scroll.excess`. Does nothing without `caught`.
fn catch_at(scroll: &mut Scrolling, caught: Option<f64>, edges: (f64, f64), width: f64) {
    let Some(shown) = caught else {
        return;
    };
    let edge = shown.clamp(edges.0.min(edges.1), edges.0.max(edges.1));
    let past = shown - edge;
    let stretch = unresist(past, width).clamp(-width, width);
    let excess = past - resist(stretch, width);
    let correction = edge + stretch - shown;
    scroll.position += correction;
    scroll.origin += correction;
    scroll.excess = (excess.abs() >= 0.5).then_some((excess, stretch));
}

/// How fast a resisting strip moves for each point the fingers move, at
/// `stretch`: the slope of [`resist`].
fn resist_slope(stretch: f64, viewport_width: f64) -> f64 {
    let limit = stretch_limit(viewport_width);
    RUBBER_BAND * (limit / (limit + RUBBER_BAND * stretch.abs())).powi(2)
}

/// The offsets a settle can leave an overflowing strip at, from its end on
/// the viewport's right edge to its start on the left edge, so no empty
/// space shows beside it.
fn settle_range(
    strip: &LayoutStrip,
    windows: &Windows,
    viewport: IRect,
) -> Option<std::ops::RangeInclusive<i32>> {
    let content = strip_content_range(strip, windows)?;
    let start = viewport.min.x - content.start;
    Some((viewport.max.x - content.end).min(start)..=start)
}

/// The strip offset that centers a column at `slot` of width `width` on
/// `bounds`, clamped into `viewport`, matching `compute_reshuffled_origin`
/// when `auto_center` is on.
fn centered_offset(slot: i32, width: i32, bounds: IRect, viewport: IRect) -> i32 {
    let far_edge = viewport.max.x - width;
    let desired = bounds.center().x - width / 2;
    let shown = desired.clamp(viewport.min.x.min(far_edge), viewport.min.x.max(far_edge));
    shown - slot
}

/// The offsets a centered settle can leave a strip at, from its last column
/// centered to its first column centered.
fn centered_settle_range(
    strip: &LayoutStrip,
    windows: &Windows,
    bounds: IRect,
    viewport: IRect,
) -> Option<std::ops::RangeInclusive<i32>> {
    let mut columns = strip.columns().filter_map(|column| {
        live_column_anchor(column, windows).map(|(_, slot, width)| (slot, width))
    });
    let first_col = columns.next()?;
    let (last_slot, last_width) = columns.next_back().unwrap_or(first_col);
    let (first_slot, first_width) = first_col;
    let first = centered_offset(first_slot, first_width, bounds, viewport);
    let last = centered_offset(last_slot, last_width, bounds, viewport);
    Some(last.min(first)..=last.max(first))
}

fn live_column_anchor(column: &Column, windows: &Windows) -> Option<(Entity, i32, i32)> {
    column.window_iter().find_map(|entity| {
        let slot = windows.layout_position(entity)?.x;
        let width = windows.moving_frame(entity)?.width();
        Some((entity, slot, width))
    })
}

fn live_landing_focus(
    column: &Column,
    windows: &Windows,
    focus_history: &FocusHistory,
) -> Option<Entity> {
    column
        .window_iter()
        .filter(|&entity| windows.get(entity).is_some())
        .filter_map(|entity| Some((entity, focus_history.recency(entity)?)))
        .max_by_key(|&(_, recency)| recency)
        .map(|(entity, _)| entity)
        .or_else(|| {
            column
                .window_iter()
                .find(|&entity| windows.get(entity).is_some())
        })
}

enum LandingRest {
    Edges(std::ops::RangeInclusive<i32>),
    Centered,
}

/// The column a strip resting at offset `resting` lands on, and the offset
/// that shows it. With `auto_center` off, the column nearest the viewport
/// center wins; a partly hidden one ends with its edge on the viewport edge,
/// and a fully visible one leaves the strip where it rests (clamped so no
/// empty space shows beside an overflowing strip). With `auto_center` on, the
/// landed column is centered on `bounds` and clamped into `viewport`.
///
/// A window-landing `step` instead lands one column on from the column the
/// swipe began on, whatever the column widths, or springs back to where the
/// swipe began.
fn landing<'a>(
    resting: i32,
    step: Option<Step>,
    strip: &'a LayoutStrip,
    windows: &Windows,
    (bounds, viewport): (IRect, IRect),
    auto_center: bool,
) -> Option<(&'a Column, i32)> {
    let rest = if auto_center {
        LandingRest::Centered
    } else {
        LandingRest::Edges(settle_range(strip, windows, viewport)?)
    };
    let center = if auto_center {
        bounds.center().x
    } else {
        viewport.center().x
    };
    let columns: Vec<_> = strip
        .columns()
        .filter_map(|column| {
            let (_, slot, width) = live_column_anchor(column, windows)?;
            Some((column, slot, width))
        })
        .collect();
    let nearest = |resting: i32| {
        (0..columns.len()).min_by_key(|&index| {
            let (_, slot, width) = &columns[index];
            let min = resting + slot;
            let max = min + width;
            let outside = (min - center).max(center - max).max(0);
            (outside, (min + width / 2 - center).abs())
        })
    };
    let index = match step {
        None => nearest(resting)?,
        Some(step) => {
            // The column nearest the center can be a wide neighbor of a
            // narrow column that landed flush with an edge.
            let start = step
                .start
                .and_then(|window| {
                    columns
                        .iter()
                        .position(|(column, _, _)| column.position_of(window).is_some())
                })
                .or_else(|| nearest(step.from))?;
            let index = match step.toward_end {
                Some(true) => (start + 1).min(columns.len() - 1),
                Some(false) => start.saturating_sub(1),
                None => start,
            };
            if index == start {
                let (column, slot, width) = &columns[start];
                let offset = match &rest {
                    LandingRest::Edges(edges) => step.from.clamp(*edges.start(), *edges.end()),
                    LandingRest::Centered => centered_offset(*slot, *width, bounds, viewport),
                };
                return Some((*column, offset));
            }
            index
        }
    };
    let (column, slot, width) = &columns[index];
    let offset = match &rest {
        LandingRest::Edges(edges) => {
            // A step lands where showing the next column from the start leaves it,
            // wherever the fingers let go.
            let resting = step.map_or(resting, |step| step.from);
            let far_edge = viewport.max.x - width;
            let shown =
                (resting + slot).clamp(viewport.min.x.min(far_edge), viewport.min.x.max(far_edge));
            (shown - slot).clamp(*edges.start(), *edges.end())
        }
        LandingRest::Centered => centered_offset(*slot, *width, bounds, viewport),
    };
    Some((*column, offset))
}

/// Where a window-landing swipe goes: one column on from the column it began
/// on, or back to it.
#[derive(Clone, Copy, Debug)]
struct Step {
    /// The strip offset the swipe began at.
    from: i32,
    /// A window in the column the swipe began on. Without one, that is the
    /// column nearest the viewport center at `from`.
    start: Option<Entity>,
    /// Toward the last column, toward the first, or neither.
    toward_end: Option<bool>,
}

impl Step {
    /// The step a window-landing swipe takes from the column it began on: in
    /// the direction the fingers moved the strip once they have moved it
    /// `STEP_FRACTION` of the viewport, or in the direction of a `flick`,
    /// which wins since it is the latest intent.
    fn of(scroll: &Scrolling, position: f64, flick: Option<f64>, viewport_width: f64) -> Self {
        let moved = position - scroll.origin;
        let toward_end = match flick {
            Some(velocity) => Some(velocity < 0.0),
            None => (moved.abs() >= STEP_FRACTION * viewport_width).then_some(moved < 0.0),
        };
        Self {
            from: round_px(scroll.anchor),
            start: scroll.start,
            toward_end,
        }
    }
}

/// How far, as a fraction of the viewport width, the fingers move the strip
/// before a window-landing swipe steps to the next column. On a 2560-point
/// display at the default sensitivity this is about 2 cm of finger travel.
const STEP_FRACTION: f64 = 0.05;

/// The strip speed, in viewport widths per second, above which a lifted
/// window-landing swipe counts as a flick.
const FLICK_SPEED: f64 = 0.25;

/// How long fingers held still keep a window-landing swipe going, in case
/// the trackpad never reports them lifting.
const HELD_FINGERS_TIMEOUT: Duration = Duration::from_secs(2);

/// Whether a swipe ends on one window instead of gliding on with momentum.
pub(super) fn lands_on_window(config: &Config, input: ScrollInput) -> bool {
    input == ScrollInput::Gesture && config.swipe_gesture_window_landing()
}

/// Ends a swipe on a column once the fingers lift, with `auto_center` off or
/// `window_landing` on.
///
/// On lift it projects the momentum to where the strip would come to rest,
/// picks the column [`landing`] gives for that offset, and focuses the window
/// in it that had focus last. A strip that fits the viewport springs back to
/// where the swipe began instead, and focus stays. The strip then slides
/// there along the curve in [`ease`] that every window motion follows: it
/// enters the curve where the curve's speed matches the speed it had when
/// the fingers lifted, or starts from rest, then slows into the column.
///
/// A window-landing swipe ignores the momentum: it lands one column on from
/// where it began, or back there, as [`Step`] decides, and pulses if that is
/// not the column the last detent pulse named.
#[derive(SystemParam)]
struct SettleStripEnv<'w, 's> {
    moves: CoverMoves<'w, 's>,
    displays: StripDisplays<'w, 's>,
    windows: Windows<'w, 's>,
    focus_history: Res<'w, FocusHistory>,
    config: Res<'w, Config>,
    step: Res<'w, AnimationStep>,
    haptics: MessageWriter<'w, PageHapticRequest>,
    latest: ResMut<'w, LatestSwipe>,
}

/// Where a strip comes to rest if the fingers lift as `scroll` is now: the
/// column it lands on, and the offset that shows it. A strip that fits its
/// viewport goes back to where the swipe began, on no column.
fn settle_place<'a>(
    scroll: &Scrolling,
    strip: &'a LayoutStrip,
    (bounds, viewport): (IRect, IRect),
    px_per_velocity: f64,
    windows: &Windows,
    config: &Config,
) -> Option<(Option<&'a Column>, f64)> {
    let auto_center = config.auto_center_for(bounds);
    if !auto_center && let Some(fitted) = fitted_offsets(strip, windows, viewport) {
        return Some((None, scroll.anchor.clamp(fitted.0, fitted.1)));
    }
    let viewport_width = f64::from(viewport.width());
    let deceleration = config.swipe_deceleration();
    let (natural, step) = if lands_on_window(config, scroll.input) {
        let flick =
            (scroll.velocity.abs() > FLICK_SPEED).then_some(scroll.velocity * px_per_velocity);
        (
            scroll.position,
            Some(Step::of(scroll, scroll.position, flick, viewport_width)),
        )
    } else {
        (
            scroll.position + scroll.velocity * px_per_velocity / deceleration,
            None,
        )
    };
    let resting = clamp_viewport_offset(round_px(natural), strip, windows, &viewport, config)?;
    let views = (bounds, viewport);
    let (column, target) = landing(resting, step, strip, windows, views, auto_center)?;
    Some((Some(column), f64::from(target)))
}

/// The place nearest to `offset` where the strip, as it is now, can rest. It
/// can have changed since `offset` was one, as when a window closed.
fn held_to_ends(
    offset: f64,
    strip: &LayoutStrip,
    windows: &Windows,
    (bounds, viewport): (IRect, IRect),
    config: &Config,
) -> f64 {
    if strip.is_fullscreen() {
        return offset;
    }
    let ends = if config.auto_center_for(bounds) {
        centered_settle_range(strip, windows, bounds, viewport)
    } else if let Some(fitted) = fitted_offsets(strip, windows, viewport) {
        return offset.clamp(fitted.0, fitted.1);
    } else {
        settle_range(strip, windows, viewport)
    };
    ends.map_or(offset, |ends| {
        offset.clamp(f64::from(*ends.start()), f64::from(*ends.end()))
    })
}

fn resolve_settle_target(
    (entity, strip): (Entity, &LayoutStrip),
    position_x: i32,
    scroll: &mut Scrolling,
    (bounds, viewport): (IRect, IRect),
    px_per_velocity: f64,
    env: &mut SettleStripEnv,
    commands: &mut Commands,
) -> Option<f64> {
    let views = (bounds, viewport);
    let (windows, config) = (&env.windows, &env.config);
    if let Some(target) = scroll.settle {
        return Some(held_to_ends(target, strip, windows, views, config));
    }
    let window_landing = lands_on_window(config, scroll.input);
    let (column, target) = settle_place(scroll, strip, views, px_per_velocity, windows, config)?;
    scroll.settle = Some(target);
    let Some(column) = column else {
        // Start from where the resisting strip shows, not the raw fingers.
        scroll.position = f64::from(position_x);
        scroll.velocity = 0.0;
        return Some(target);
    };
    // The fingers' own speed chose the landing. A strip stretched
    // past an end or a column, or caught further out than a stretch
    // shows, starts its ease where it shows, at the speed it moves
    // there, so a resisting release flicks only as fast as it shows.
    scroll.position = f64::from(position_x);
    scroll.velocity *= scroll.slope;
    let column_anchor = live_column_anchor(column, &env.windows).map(|(entity, _, _)| entity);
    if window_landing && env.config.swipe_gesture_haptics() && column_anchor != scroll.detent {
        env.haptics.write(PageHapticRequest);
    }
    if let Some(window) = live_landing_focus(column, &env.windows, &env.focus_history) {
        if window_landing {
            // An app can take a moment to answer a focus request,
            // which would stall the landing partway, so it waits for
            // the end.
            scroll.landing_focus = Some(window);
        } else {
            focus(window, (entity, strip), scroll, env, commands);
        }
    }
    Some(target)
}

fn settle_strip(
    strips: Populated<SettlingStrip, (With<LayoutStrip>, Without<Window>)>,
    mut env: SettleStripEnv,
    mut commands: Commands,
) {
    for (entity, strip, child, fullscreen, mut position, mut scroll, repositioning) in strips {
        if scroll.is_user_swiping {
            continue;
        }
        let finish = |commands: &mut Commands| {
            if let Ok(mut entity_commands) = commands.get_entity(entity) {
                entity_commands.try_remove::<Scrolling>();
            }
        };
        // A deliberate move (keyboard focus, Center) has taken the strip over,
        // once a covered swipe has had it first.
        if awaits_cover(entity, &scroll, &env.moves) {
            continue;
        }
        // A strip whose display is gone has nowhere to settle.
        let Some((bounds, viewport)) = viewports(child, &env.displays, &env.config) else {
            if !fullscreen {
                finish(&mut commands);
            }
            continue;
        };
        if !settles(&env.config, &scroll, fullscreen, bounds) {
            continue;
        }
        if repositioning {
            finish(&mut commands);
            continue;
        }

        let travel_width = f64::from(bounds.width());
        let viewport_width = f64::from(viewport.width());
        let px_per_velocity = travel_width * direction_modifier(&env.config);

        if scroll.settle.is_none() {
            // The settle starts where the strip shows, which holds any part
            // of a caught place that a stretch could not show.
            scroll.excess = None;
        }
        let Some(target) = resolve_settle_target(
            (entity, strip),
            position.x,
            &mut scroll,
            (bounds, viewport),
            px_per_velocity,
            &mut env,
            &mut commands,
        ) else {
            finish(&mut commands);
            continue;
        };

        // An unset animation speed means instant movement, which is how Miri
        // applies Reduce Motion and its disable-animation setting.
        if !env.config.has_animation_speed() {
            position.x = round_px(target);
            if let Some(window) = scroll.landing_focus.take() {
                focus(window, (entity, strip), &scroll, &mut env, &mut commands);
            }
            finish(&mut commands);
            continue;
        }

        let duration = ease::duration(&env.config);
        let from = scroll.position;
        let speed = scroll.velocity * px_per_velocity;
        // Only fingers that threw the strip toward its landing and lifted
        // while still moving make it swing past; a slow lift, fingers that
        // hold still, a spring-back, or the wheel does not.
        let moving_at_lift = !scroll.fingers_down
            && scroll.lifted_at.is_none_or(|lifted| {
                lifted.abs_diff(scroll.moved_at) <= scroll.input.idle_threshold()
            });
        let flicked = scroll.input == ScrollInput::Gesture
            && moving_at_lift
            && (target - from).abs() >= 1.0
            && speed * (target - from).signum() > FLICK_SPEED * viewport_width;
        let ease = scroll.ease.get_or_insert_with(|| SettleEase {
            from,
            start: ease::entry_for_speed(speed, target - from, duration),
            elapsed: 0.0,
            animation_speed: env.config.animation_speed(),
            flick: flicked.then_some(speed),
        });
        ease.elapsed += env.step.secs();
        let ease = *ease;
        // The ease carries the strip's speed from here.
        scroll.velocity = 0.0;
        let Some(shown) = settled_at(&ease, ease.elapsed, target, &env.config) else {
            position.x = round_px(target);
            if let Some(window) = scroll.landing_focus.take() {
                focus(window, (entity, strip), &scroll, &mut env, &mut commands);
            }
            finish(&mut commands);
            continue;
        };
        scroll.position = shown;
    }
}

/// Where a settle along `ease` toward `target` shows the strip `elapsed`
/// seconds in. `None` once it has landed.
fn settled_at(ease: &SettleEase, elapsed: f64, target: f64, config: &Config) -> Option<f64> {
    if let Some(speed) = ease.flick {
        ease::flick_offset(ease.from - target, speed, elapsed, ease.animation_speed)
            .map(|offset| target + offset)
    } else {
        let duration = ease::duration(config);
        if !ease::animates(duration) {
            return None;
        }
        let progress = ease::share(ease.start, ease.start + elapsed / duration);
        (progress < 1.0).then_some(ease.from + (target - ease.from) * progress)
    }
}

/// Current instantaneous velocity of a running settle ease in points per second.
pub(crate) fn ease_speed(ease: &SettleEase, target: f64, config: &Config) -> f64 {
    let dt = 1e-3;
    let at = |elapsed: f64| settled_at(ease, elapsed.max(0.0), target, config);
    match (at(ease.elapsed), at(ease.elapsed - dt)) {
        (Some(now), Some(before)) => (now - before) / dt,
        _ => 0.0,
    }
}

#[derive(Clone, Copy)]
pub(crate) struct ColumnDelta {
    pub(crate) column_index: usize,
    pub(crate) delta_width: i32,
    pub(crate) shift_current: bool,
    pub(crate) clamp_rightward: Option<i32>,
}

/// Parameters for shifting a strip origin, pending reposition, and active
/// scroll/settle state together when a column changes width or disappears.
#[derive(Clone, Copy)]
pub(crate) struct StripShift {
    pub delta_width: i32,
    pub shift_current: bool,
    pub shift_settle: bool,
    pub clamp_rightward: Option<i32>,
    pub clear_ease_without_settle: bool,
}

/// Shifts a strip origin (and any in-flight reposition/scroll state) by
/// `-shift.delta_width` points, retargeting an active settle ease when the
/// current position or destination target moves.
pub(crate) fn shift_strip_and_scroll(
    shift: StripShift,
    position: &mut Position,
    reposition: Option<&mut RepositionMarker>,
    scrolling: Option<&mut Scrolling>,
    config: &Config,
) {
    let delta = -f64::from(shift.delta_width);
    let shift_px = |x: i32| {
        if shift.delta_width < 0
            && let Some(viewport_min_x) = shift.clamp_rightward
        {
            crate::ecs::layout::shift_origin_after_left_removal(
                x,
                -shift.delta_width,
                viewport_min_x,
                true,
            )
        } else {
            x - shift.delta_width
        }
    };
    let shift_scroll = |x: f64| {
        let shifted = x + delta;
        if shift.delta_width < 0
            && let Some(viewport_min_x) = shift.clamp_rightward
        {
            shifted.min(f64::from(viewport_min_x).max(x))
        } else {
            shifted
        }
    };
    if shift.shift_current {
        position.0.x = shift_px(position.0.x);
        if let Some(target) = reposition {
            target.0.x = shift_px(target.0.x);
        }
    }
    let Some(scrolling) = scrolling else {
        return;
    };
    let old_pos = scrolling.position;
    let old_settle = scrolling.settle;
    if shift.shift_current {
        scrolling.position = shift_scroll(old_pos);
        scrolling.anchor = shift_scroll(scrolling.anchor);
        scrolling.origin = shift_scroll(scrolling.origin);
    }
    if shift.shift_settle
        && let Some(settle) = &mut scrolling.settle
    {
        *settle = shift_scroll(*settle);
    }
    let new_pos = scrolling.position;
    let new_settle = scrolling.settle;
    if !shift.shift_current && !shift.shift_settle {
        return;
    }
    if let (Some(old_target), Some(new_target)) = (old_settle, new_settle) {
        if let Some(ease) = &mut scrolling.ease {
            retarget_settle_ease(ease, old_pos, old_target, new_pos, new_target, config);
        } else if (new_target - new_pos).abs() < 0.5
            && ((new_pos - old_pos) - (new_target - old_target)).abs() >= 1e-6
        {
            scrolling.ease = Some(SettleEase {
                from: new_target,
                start: 1.0,
                elapsed: 0.0,
                animation_speed: config.animation_speed(),
                flick: None,
            });
        }
    } else if shift.clear_ease_without_settle {
        scrolling.ease = None;
    }
}

/// Shifts a strip, and/or any animation or scroll under way, by `-delta.delta_width`
/// points so columns after `delta.column_index` keep their place on screen (`delta.shift_current`)
/// and any pending swipe settle target after `delta.column_index` tracks its shifted slot.
///
/// When `delta.delta_width < 0` (rightward shift) and `delta.clamp_rightward` is `Some(viewport_min_x)`,
/// caps rightward strip movement like `compensate_left_removal` so off-screen left columns
/// slide in without opening a blank left gap.
pub(crate) fn absorb_column_delta(
    strip: &LayoutStrip,
    change: ColumnDelta,
    position: &mut Position,
    reposition: Option<&mut RepositionMarker>,
    scrolling: Option<&mut Scrolling>,
    config: &Config,
) {
    let ColumnDelta {
        column_index,
        delta_width,
        shift_current,
        clamp_rightward,
    } = change;
    if delta_width == 0 {
        return;
    }
    // A pending settle whose destination column sits before `column_index` did
    // not shift in slot coordinates. It keeps its target, while the ease
    // retargets whenever either current position or destination target shifted.
    let shift_settle = scrolling.as_deref().is_some_and(|scrolling| {
        scrolling
            .landing_focus
            .and_then(|dest| strip.index_of(dest).ok())
            .map_or(shift_current, |dest_idx| dest_idx > column_index)
    });
    shift_strip_and_scroll(
        StripShift {
            delta_width,
            shift_current,
            shift_settle,
            clamp_rightward,
            clear_ease_without_settle: false,
        },
        position,
        reposition,
        scrolling,
        config,
    );
}

/// Shifts a strip, and any animation or scroll under way, `width` points
/// left, so the columns after the column of `width` that `strip` just took at
/// `insertion` keep their place on screen.
pub(crate) fn absorb_inserted_column(
    strip: &LayoutStrip,
    insertion: usize,
    width: i32,
    position: &mut Position,
    reposition: Option<&mut RepositionMarker>,
    scrolling: Option<&mut Scrolling>,
    config: &Config,
) {
    absorb_column_delta(
        strip,
        ColumnDelta {
            column_index: insertion,
            delta_width: width,
            shift_current: true,
            clamp_rightward: None,
        },
        position,
        reposition,
        scrolling,
        config,
    );
}

/// Updates a running settle ease after the strip's position and/or target moved.
///
/// - When position and target shift by the same delta, translates `from` in
///   place so progress, timing, and flick velocity stay exact.
/// - When the strip is already within half a point of `new_target`, marks the
///   ease finished (`start = 1.0`) so `settle_strip` completes on the next tick
///   without delaying pending landing focus.
/// - Otherwise retargets from `new_pos` toward `new_target`, carrying the
///   in-flight speed into the new curve.
pub(crate) fn retarget_settle_ease(
    ease: &mut SettleEase,
    old_pos: f64,
    old_target: f64,
    new_pos: f64,
    new_target: f64,
    config: &Config,
) {
    let delta_pos = new_pos - old_pos;
    let delta_target = new_target - old_target;
    let remaining = new_target - new_pos;
    if (delta_pos - delta_target).abs() < 1e-6 {
        ease.from += delta_target;
    } else if remaining.abs() < 0.5 {
        *ease = SettleEase {
            from: new_target,
            start: 1.0,
            elapsed: 0.0,
            animation_speed: ease.animation_speed,
            flick: None,
        };
    } else {
        let speed = ease_speed(ease, old_target, config);
        let duration = ease::duration(config);
        let flick = ease.flick.and_then(|_| {
            (remaining.abs() >= 1.0 && speed * remaining.signum() > 0.0).then_some(speed)
        });
        *ease = SettleEase {
            from: new_pos,
            start: ease::entry_for_speed(speed, remaining, duration),
            elapsed: 0.0,
            animation_speed: ease.animation_speed,
            flick,
        };
    }
}

/// How fast `scroll` shows its strip moving now, in points per second
/// along the strip's x, on a display `display_width` points wide (matching
/// the width used by `swipe_gesture` to convert gesture deltas and
/// velocity). A settle moves at the speed of its ease, and fingers or the
/// wheel at their own, each slowed as the strip resists past an end or a
/// column.
#[must_use]
pub fn strip_speed(scroll: &Scrolling, display_width: f64, config: &Config) -> f64 {
    let raw = if let (Some(ease), Some(target)) = (scroll.ease, scroll.settle) {
        ease_speed(&ease, target, config)
    } else {
        scroll.velocity * display_width * direction_modifier(config)
    };
    raw * scroll.slope
}

/// Focuses `window`, the window a settle of `strip` lands on, unless it has
/// focus, or focus has moved during the swipe to a window outside `strip`.
fn focus(
    window: Entity,
    (entity, strip): (Entity, &LayoutStrip),
    scroll: &Scrolling,
    env: &mut SettleStripEnv,
    commands: &mut Commands,
) {
    let focused = env.windows.focused().map(|(_, focused)| focused);
    let switched_away =
        focused != scroll.focus_at_start && !focused.is_some_and(|focused| strip.contains(focused));
    if focused != Some(window) && !switched_away {
        if let Some(note) = env.latest.0.as_mut().filter(|note| note.strip == entity) {
            note.landed_on = Some(window);
        }
        focus_with_verification(window, focused, None, FocusSource::Other, commands);
    }
}

/// Pulses while the fingers move a window-landing swipe, each time the
/// column the strip would land on changes: once the fingers have moved it far
/// enough to step, and again if they bring it back. A strip that fits the
/// viewport springs back instead, so it has no detents.
fn landing_detents(
    strips: ScrollingStrips,
    displays: StripDisplays,
    windows: Windows,
    config: Res<Config>,
    mut haptics: MessageWriter<PageHapticRequest>,
) {
    for (_, strip, child, fullscreen, position, mut scroll) in strips {
        if !scroll.is_user_swiping || !lands_on_window(&config, scroll.input) {
            continue;
        }
        let Some((bounds, viewport)) = viewports(child, &displays, &config) else {
            continue;
        };
        if !settles(&config, &scroll, fullscreen, bounds) {
            continue;
        }
        let auto_center = config.auto_center_for(bounds);
        if !auto_center && fitted_offsets(strip, &windows, viewport).is_some() {
            continue;
        }
        // The raw finger travel, as at release, not the resisted strip.
        let step = Step::of(&scroll, scroll.position, None, f64::from(viewport.width()));
        let column_top = |step| {
            landing(
                position.x,
                Some(step),
                strip,
                &windows,
                (bounds, viewport),
                auto_center,
            )
            .and_then(|(column, _)| live_column_anchor(column, &windows))
            .map(|(entity, _, _)| entity)
        };
        // A swipe starts on the column it began on, even when its first frame
        // already moved the strip far enough to step.
        if scroll.detent.is_none() {
            scroll.detent = column_top(Step {
                toward_end: None,
                ..step
            });
        }
        let top = column_top(step);
        if top.is_none() || top == scroll.detent {
            continue;
        }
        if config.swipe_gesture_haptics() {
            haptics.write(PageHapticRequest);
        }
        scroll.detent = top;
    }
}

/// Natural direction moves the strip left (a negative offset) for a positive
/// delta, the fingers moving left.
fn direction_modifier(config: &Config) -> f64 {
    match config.swipe_gesture_direction() {
        SwipeGestureDirection::Natural => -1.0,
        SwipeGestureDirection::Reversed => 1.0,
    }
}

fn scrolling_integrator(
    strips: ScrollingStrips,
    moves: CoverMoves,
    displays: StripDisplays,
    time: Res<Time>,
    config: Res<Config>,
) {
    let dt = time.delta_secs_f64().min(MAX_STEP_SECS);
    let direction = direction_modifier(&config);

    for (entity, _, child, fullscreen, _, mut scroll) in strips {
        if awaits_cover(entity, &scroll, &moves) {
            continue;
        }
        let Some((bounds, _)) = viewports(child, &displays, &config) else {
            continue;
        };
        let travel_width = f64::from(bounds.width());
        // A window-landing swipe keeps the strip under the fingers, so its
        // velocity only decides a flick, never adds travel of its own.
        if scroll.is_user_swiping
            && lands_on_window(&config, scroll.input)
            && settles(&config, &scroll, fullscreen, bounds)
        {
            continue;
        }
        if scroll.settle.is_none() && scroll.velocity.abs() > 0.0001 {
            scroll.position += scroll.velocity * dt * travel_width * direction;
        }
    }
}

fn apply_scrolling_constraints(
    strips: ScrollingStrips,
    moves: CoverMoves,
    displays: StripDisplays,
    windows: Windows,
    config: Res<Config>,
) {
    for (entity, strip, child, fullscreen, mut position, mut scroll) in strips {
        if awaits_cover(entity, &scroll, &moves) {
            continue;
        }
        let Some((bounds, viewport)) = viewports(child, &displays, &config) else {
            continue;
        };
        let settling = settles(&config, &scroll, fullscreen, bounds);
        constrain(
            strip,
            &mut position,
            &mut scroll,
            settling,
            (bounds, viewport),
            &windows,
            &config,
        );
    }
}

/// Shows the strip where its scroll state puts it, held to what the strip
/// ends and a window-landing swipe allow.
fn constrain(
    strip: &LayoutStrip,
    position: &mut Position,
    scroll: &mut Scrolling,
    settling: bool,
    (bounds, viewport): (IRect, IRect),
    windows: &Windows,
    config: &Config,
) {
    let auto_center = config.auto_center_for(bounds);
    let caught = std::mem::take(&mut scroll.caught);
    let width = f64::from(viewport.width());
    if scroll.is_user_swiping
        && settling
        && !auto_center
        && let Some(fitted) = fitted_offsets(strip, windows, viewport)
    {
        // Keep the raw finger position in `scroll.position`, so the stretch
        // eases off along the same curve when the fingers turn back.
        let anchor = scroll.anchor.clamp(fitted.0, fitted.1);
        catch_at(scroll, caught, (anchor, anchor), width);
        let (shown, slope) = resisted(scroll, (anchor, anchor), width);
        position.x = round_px(shown);
        scroll.slope = slope;
        return;
    }

    // A window-landing swipe moves one column at most, so the strip follows
    // the fingers freely only until the next column on either side shows in
    // full, and resists past that, as it does past the strip ends.
    if scroll.is_user_swiping && lands_on_window(config, scroll.input) && settling {
        if scroll.start.is_none() {
            scroll.start = windows
                .focused()
                .map(|(_, focused)| focused)
                .filter(|focused| strip.contains(*focused));
        }
        let from = round_px(scroll.anchor);
        let start = scroll.start;
        let reach = |toward_end| {
            let step = Step {
                from,
                start,
                toward_end: Some(toward_end),
            };
            landing(
                from,
                Some(step),
                strip,
                windows,
                (bounds, viewport),
                auto_center,
            )
            .map(|(_, offset)| f64::from(offset))
        };
        if let (Some(next), Some(previous)) = (reach(true), reach(false)) {
            catch_at(scroll, caught, (next, previous), width);
            let (shown, slope) = resisted(scroll, (next, previous), width);
            position.x = round_px(shown);
            scroll.slope = slope;
            return;
        }
    }

    if settling
        && constrain_settle_bounds(
            strip,
            position,
            scroll,
            caught,
            (bounds, viewport),
            windows,
            config,
        )
    {
        return;
    }

    if let Some(clamped_offset) =
        clamp_viewport_offset(round_px(scroll.position), strip, windows, &viewport, config)
    {
        position.x = clamped_offset;
        // A strip the clamp holds at an end does not move with the fingers,
        // nor one at the end that they push on past it.
        let rounded = round_px(scroll.position);
        let outward = scroll.velocity * direction_modifier(config);
        #[expect(
            clippy::cast_possible_truncation,
            reason = "screen coordinates and pixel values are bounded within target integer range"
        )]
        let pushed = rounded + outward.signum() as i32;
        let held = outward != 0.0
            && clamp_viewport_offset(pushed, strip, windows, &viewport, config)
                == Some(clamped_offset);
        scroll.slope = if clamped_offset != rounded || held {
            0.0
        } else {
            1.0
        };
        // A settle's last pixels move less than one per frame, so it keeps
        // the fraction rounding would discard unless the clamp bit.
        if scroll.settle.is_none() || clamped_offset != round_px(scroll.position) {
            scroll.position = f64::from(clamped_offset);
        }
    } else {
        scroll.velocity = 0.0;
        scroll.slope = 0.0;
    }
}

/// Constrains a settling strip past its resting ends: stretches with resistance
/// while continuous fingers pull past an end, and caps a settle's swing past
/// an end (or preserves in-range centered offsets under `auto_center`).
fn constrain_settle_bounds(
    strip: &LayoutStrip,
    position: &mut Position,
    scroll: &mut Scrolling,
    caught: Option<f64>,
    (bounds, viewport): (IRect, IRect),
    windows: &Windows,
    config: &Config,
) -> bool {
    let auto_center = config.auto_center_for(bounds);
    let settle_bounds = if auto_center {
        centered_settle_range(strip, windows, bounds, viewport)
    } else {
        fitted_offsets(strip, windows, viewport)
            .is_none()
            .then(|| settle_range(strip, windows, viewport))
            .flatten()
    };
    let Some(range) = settle_bounds else {
        return false;
    };
    let width = f64::from(viewport.width());
    let (start, end) = (f64::from(*range.start()), f64::from(*range.end()));
    let swiping = scroll.is_user_swiping && !lands_on_window(config, scroll.input);
    if swiping {
        catch_at(scroll, caught, (start, end), width);
    }
    let past_an_end = !(start..=end).contains(&scroll.position);
    if swiping && (past_an_end || scroll.excess.is_some()) {
        // Held within a viewport past either end, so fingers that turn
        // back soon move the strip again.
        let hold = (start - width, end + width);
        scroll.position = scroll.position.clamp(hold.0, hold.1);
        let (shown, slope) = resisted(scroll, (start, end), width);
        position.x = round_px(shown);
        scroll.slope = if pushed_against(scroll, scroll.position, hold, config) {
            0.0
        } else {
            slope
        };
        return true;
    }
    if !scroll.is_user_swiping && scroll.settle.is_some() {
        if past_an_end {
            // A settle swings a little past an end, and never past where it
            // began, which a strip stretched or caught further out may be.
            let swing = width / 8.0;
            let from = scroll.ease.map_or(scroll.position, |ease| ease.from);
            let (low, high) = ((start - swing).min(from), (end + swing).max(from));
            let held = !(low..=high).contains(&scroll.position);
            position.x = round_px(scroll.position.clamp(low, high));
            scroll.slope = if held { 0.0 } else { 1.0 };
            return true;
        }
        if auto_center {
            position.x = round_px(scroll.position);
            scroll.slope = 1.0;
            return true;
        }
    }
    false
}

fn clamp_viewport_offset(
    current_offset: i32,
    layout_strip: &LayoutStrip,
    windows: &Windows,
    viewport: &IRect,
    config: &Config,
) -> Option<i32> {
    let geometry = |entity| {
        windows
            .layout_position(entity)
            .zip(windows.moving_frame(entity))
            .map(|(position, frame)| (position.x, position.x + frame.width()))
    };
    let live_column = |column| LayoutStrip::resolve_column(column, geometry);
    let (left_snap, total_strip_width) = layout_strip.columns().rev().find_map(live_column)?;

    Some(
        if config.continuous_swipe()
            && let Some((right_snap, _)) = layout_strip.columns().filter_map(live_column).nth(1)
        {
            // Allow to scroll away until the last or first window snaps.
            current_offset.clamp(viewport.min.x - left_snap, viewport.max.x - right_snap)
        } else if viewport.width() < total_strip_width {
            // Snap the strip directly to the edges.
            current_offset.clamp(viewport.max.x - total_strip_width, viewport.min.x)
        } else {
            // Snap the strip directly to the edges.
            current_offset.clamp(viewport.min.x, viewport.max.x - total_strip_width)
        },
    )
}

#[cfg(test)]
mod paging_tests {
    use super::*;
    use crate::config::MainOptions;

    #[test]
    fn large_swipe_preserves_every_earned_step_without_expanding_the_queue() {
        let mut state = PageGestureState {
            accumulated_cm: 80.5,
            ..Default::default()
        };
        state.earn_steps(2.0, SwipeGestureDirection::Natural);
        assert_eq!(state.pending.len(), 1);
        assert!((state.accumulated_cm - 0.5).abs() < f64::EPSILON);

        let expected = focus_direction(SwipeGestureDirection::Natural, 1.0);
        for _ in 0..40 {
            assert_eq!(state.next_step(), Some(expected.clone()));
        }
        assert_eq!(state.next_step(), None);
    }

    #[test]
    fn in_flight_focus_keeps_paging_system_active_after_finger_lift() {
        let state = PageGestureState {
            in_flight: Some(PageInFlight::Dispatched { deadline: None }),
            ..Default::default()
        };
        assert!(state.has_work());
    }

    #[test]
    fn settled_at_handles_disabled_non_flick_and_keeps_flick_speed_across_config_reloads() {
        let ease = SettleEase {
            from: 0.0,
            start: 0.0,
            elapsed: 0.016,
            animation_speed: 14.0,
            flick: None,
        };
        let off: Config = (
            MainOptions {
                animation_speed: None,
                ..MainOptions::default()
            },
            vec![],
        )
            .into();
        assert_eq!(settled_at(&ease, 0.016, -200.0, &off), None);

        let sub_frame: Config = (
            MainOptions {
                animation_speed: Some(1000.0),
                ..MainOptions::default()
            },
            vec![],
        )
            .into();
        assert_eq!(settled_at(&ease, 0.016, -200.0, &sub_frame), None);

        let flick_ease = SettleEase {
            flick: Some(1500.0),
            ..ease
        };
        let fast: Config = (
            MainOptions {
                animation_speed: Some(40.0),
                ..MainOptions::default()
            },
            vec![],
        )
            .into();
        let slow: Config = (
            MainOptions {
                animation_speed: Some(4.0),
                ..MainOptions::default()
            },
            vec![],
        )
            .into();
        assert_eq!(
            settled_at(&flick_ease, 0.05, -200.0, &fast),
            settled_at(&flick_ease, 0.05, -200.0, &slow),
            "flick keeps the animation_speed captured when the settle began"
        );
    }

    #[test]
    fn landing_and_focus_skip_stale_top_in_stack() {
        use crate::ecs::layout::StackItem;
        use crate::ecs::{Bounds, LayoutPosition, Position, WidthRatio};
        use crate::manager::Origin;
        use crate::tests::MockState;
        use bevy::ecs::system::SystemState;
        use bevy::ecs::world::World;
        use bevy::math::IVec2;

        let mut world = World::new();
        let mock = MockState::new();
        let app = world.spawn_empty().id();
        let spawn_live = |world: &mut World, id: i32, x: i32, width: i32| {
            let win = mock.spawn_window(1, 1, id, IRect::new(x, 20, x + width, 600));
            world
                .spawn((
                    win,
                    ChildOf(app),
                    Position(Origin::new(x, 20)),
                    Bounds(IVec2::new(width, 580)),
                    LayoutPosition(Origin::new(x, 20)),
                    WidthRatio(0.6),
                ))
                .id()
        };

        let left = spawn_live(&mut world, 1, 0, 600);
        let stale_top = world.spawn_empty().id();
        let live_bottom = spawn_live(&mut world, 2, 600, 600);

        let mut strip = LayoutStrip::new(1, 0);
        strip.append(left);
        strip.append(stale_top);
        strip.append(live_bottom);
        strip
            .stack(live_bottom, crate::types::commands::Side::West)
            .unwrap();

        let mut state = SystemState::<Windows>::new(&mut world);
        let windows = state.get(&world).unwrap();
        let viewport = IRect::new(0, 20, 1000, 600);
        let step = Step {
            from: 0,
            start: Some(left),
            toward_end: Some(true),
        };
        let (column, offset) =
            landing(0, Some(step), &strip, &windows, (viewport, viewport), false)
                .expect("stack with live lower member must be selectable as a landing target");
        assert!(
            matches!(column, Column::Stack(items) if items == &[StackItem::Single(stale_top), StackItem::Single(live_bottom)]),
            "landing must select the stack column instead of dropping it: {column:?}"
        );
        assert_eq!(offset, -200);

        let history = FocusHistory::default();
        assert_eq!(
            live_landing_focus(column, &windows, &history),
            Some(live_bottom),
            "fallback focus must skip the stale top and pick the live lower member"
        );
    }

    #[test]
    fn retarget_settle_ease_preserves_flick_across_equal_shift_near_target() {
        let config = Config::default();
        let mut ease = SettleEase {
            from: -800.0,
            start: 0.35,
            elapsed: 0.08,
            animation_speed: config.animation_speed(),
            flick: Some(1200.0),
        };
        // Passing within 0.5 pt of target while carrying flick overshoot: an
        // equal shift of both position and target must translate `from` in
        // place without clearing the flick or completing early.
        retarget_settle_ease(&mut ease, -200.2, -200.0, -600.2, -600.0, &config);
        assert_eq!(ease.from, -1200.0);
        assert_eq!(ease.start, 0.35);
        assert_eq!(ease.elapsed, 0.08);
        assert_eq!(ease.flick, Some(1200.0));

        // When clamping collapses position and target onto the same edge, mark
        // the ease finished immediately.
        retarget_settle_ease(&mut ease, -600.2, -500.0, 0.0, 0.0, &config);
        assert_eq!(ease.from, 0.0);
        assert_eq!(ease.start, 1.0);
        assert_eq!(ease.flick, None);
    }

    #[test]
    fn space_current_changed_is_a_paging_boundary_event() {
        assert!(is_paging_boundary_event(&Event::SpaceCurrentChanged {
            space_id: 2,
        }));
    }

    #[test]
    fn boundary_reset_stays_idle_without_events_and_clears_on_following_tick() {
        use bevy::app::{App, PreUpdate};

        #[derive(Resource, Default)]
        struct StateChanges(usize);
        fn count_changes(state: Res<PageGestureState>, mut changes: ResMut<StateChanges>) {
            if state.is_changed() {
                changes.0 += 1;
            }
        }

        let mut app = App::new();
        app.add_message::<Event>()
            .init_resource::<PageGestureState>()
            .init_resource::<LatestSwipe>()
            .init_resource::<StateChanges>()
            .add_systems(
                PreUpdate,
                (
                    reset_paging_on_boundary_events
                        .run_if(on_message::<Event>.or_eager(paging_boundary_active)),
                    count_changes,
                )
                    .chain(),
            );

        // First tick sees initial resource insertion; subsequent idle ticks must not mark it changed.
        app.update();
        let baseline = app.world().resource::<StateChanges>().0;
        app.update();
        app.update();
        assert_eq!(app.world().resource::<StateChanges>().0, baseline);

        // A boundary event sets `boundary_this_frame`, and the next idle tick clears it.
        app.world_mut().write_message(Event::SpaceChanged);
        app.update();
        assert!(
            app.world()
                .resource::<PageGestureState>()
                .boundary_this_frame
        );
        app.update();
        assert!(
            !app.world()
                .resource::<PageGestureState>()
                .boundary_this_frame
        );

        // Once cleared, further idle ticks stay quiet.
        let after_clear = app.world().resource::<StateChanges>().0;
        app.update();
        app.update();
        assert_eq!(app.world().resource::<StateChanges>().0, after_clear);
    }

    #[test]
    fn swipe_catching_earlier_reposition_removes_reposition_and_keeps_scrolling() {
        use bevy::app::{App, Update};
        use bevy::math::IVec2;

        let mut app = App::new();
        app.add_systems(
            Update,
            reconcile_scroll_and_reposition.run_if(strip_scrolling_or_repositioning),
        );

        let strip = app
            .world_mut()
            .spawn((
                LayoutStrip::new(1, 0),
                Position(IVec2::ZERO),
                RepositionMarker(IVec2::new(-400, 0)),
            ))
            .id();
        // Tick 1: keyboard animation is already in flight without `Scrolling`.
        app.update();
        assert!(app.world().get::<RepositionMarker>(strip).is_some());

        // Tick 2: user starts swiping while the earlier reposition is still active.
        app.world_mut().entity_mut(strip).insert(Scrolling {
            velocity: 0.0,
            position: 0.0,
            is_user_swiping: true,
            last_event: Duration::ZERO,
            moved_at: Duration::ZERO,
            input: ScrollInput::Gesture,
            anchor: 0.0,
            settle: None,
            ease: None,
            detent: None,
            origin: 0.0,
            landing_focus: None,
            focus_at_start: None,
            start: None,
            fingers_down: true,
            lifted_at: None,
            caught: None,
            slope: 1.0,
            excess: None,
        });
        app.update();
        assert!(
            app.world().get::<Scrolling>(strip).is_some(),
            "a swipe catching an older reposition must not be cancelled"
        );
        assert!(
            app.world().get::<RepositionMarker>(strip).is_none(),
            "the older reposition must be removed when a fresh swipe arrives"
        );
    }
}
