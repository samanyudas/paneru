use std::collections::HashMap;
use std::thread;
use std::time::{Duration, Instant};

use bevy::app::{App, Plugin, PostUpdate, Update};
use bevy::ecs::change_detection::{DetectChanges, Ref};
use bevy::ecs::component::Component;
use bevy::ecs::entity::{Entity, EntityHashMap, EntityHashSet};
use bevy::ecs::hierarchy::ChildOf;
use bevy::ecs::lifecycle::{Add, RemovedComponents};
use bevy::ecs::message::{Message, MessageCursor, MessageReader, MessageWriter, Messages};
use bevy::ecs::observer::On;
use bevy::ecs::query::{Added, Changed, Has, With, Without};
use bevy::ecs::resource::Resource;
use bevy::ecs::schedule::common_conditions::{on_message, resource_exists};
use bevy::ecs::schedule::{IntoScheduleConfigs as _, SystemCondition as _};
use bevy::ecs::system::{
    Commands, Local, NonSend, Populated, Query, Res, ResMut, Single, SystemParam,
};
use bevy::math::IRect;
use bevy::prelude::Event as BevyEvent;
use bevy::time::common_conditions::on_timer;
use bevy::time::{Time, Timer, TimerMode};
use std::pin::Pin;
use tracing::{Level, debug, error, info, instrument, trace, warn};

use super::{
    DragReleasedOutsideMarker, FocusedMarker, MouseHeldMarker, PointerFollowsFocus, SystemTheme,
    Timeout, Unmanaged, VerifyFocus, WindowFocusQuestion,
};
use crate::commands::visible_floating_entities;
use crate::config::Config;
use crate::ecs::drag::DragState;
use crate::ecs::ease;
use crate::ecs::layout::{
    Column, DisplayViewports, LayoutStrip, StackItem, clamp_origin_to_viewport,
};
use crate::ecs::maximize::FloatingMaximized;
use crate::ecs::params::{GlobalState, WindowCtx, Windows};
use crate::ecs::scroll::{PageGestureState, PageInFlight};
use crate::ecs::systems::AnimationStep;
use crate::ecs::workspace::RestoreFocusMarker;
use crate::ecs::{
    ActiveWorkspaceMarker, Bounds, DockPosition, LayoutPosition, Position, RaiseWindow,
    RefreshWindowSizeOnFocus, RepositionMarker, ReshuffleAroundMarker, ResizeMarker, Scrolling,
    SendMessageTrigger, SpawnCommandsExt, StrayFocusEvent,
};
use crate::events::Event;
use crate::manager::{Application, Display, Window, WindowManager};
use crate::platform::{ProcessSerialNumber, WinID, WorkspaceId};

const REFRESH_WINDOW_CHECK_FREQ_MS: u64 = 1000;
pub(crate) const VERIFY_FOCUS_TIMEOUT: Duration = Duration::from_millis(300);
/// How long a busy application gets to answer the repeated focus request.
const VERIFY_FOCUS_AGAIN_TIMEOUT: Duration = Duration::from_secs(1);
/// Gap between deactivating the previous window and activating the next window
/// of the same application without raising. Some apps misbehave if both
/// `SkyLight` focus events arrive back-to-back.
pub(crate) const SAME_APP_FOCUS_DELAY: Duration = Duration::from_millis(20);

/// Pending second half of a same-app `focus_without_raise` switch.
///
/// Kept in ECS state so the 20 ms wait runs via `pump_events`'s timeout clamp
/// instead of a background thread or main-thread sleep, keeping `CGEventTap`
/// live and allowing clicks, app switches, desktop focus, or newer focus
/// requests to cancel it.
#[derive(Resource, Debug, Clone, Copy)]
pub struct PendingSameAppFocus {
    entity: Entity,
    window_id: WinID,
    from_window_id: WinID,
    psn: ProcessSerialNumber,
    due: Duration,
}

impl PendingSameAppFocus {
    /// Milliseconds remaining until this activation is due (`0` once elapsed),
    /// rounded up to at least `1` while any sub-millisecond remainder is left
    /// so `pump_events` does not busy-spin.
    #[must_use]
    pub(crate) fn remaining_ms(&self, now: Duration) -> u32 {
        let remaining = self.due.saturating_sub(now);
        u32::try_from(remaining.as_micros().div_ceil(1000)).unwrap_or(u32::MAX)
    }
}
/// How long a focus check waits, each time, for a busy application to say
/// which window it focused, and how many times.
const VERIFY_FOCUS_ANSWER_WAIT: Duration = Duration::from_millis(500);
const VERIFY_FOCUS_ANSWER_WAITS: u8 = 4;

type MouseFocusStrips<'w, 's> = Query<
    'w,
    's,
    (
        &'static LayoutStrip,
        &'static ChildOf,
        Option<&'static Scrolling>,
        Has<ActiveWorkspaceMarker>,
        &'static Position,
        Option<&'static RepositionMarker>,
    ),
>;

pub struct TierMemory {
    pub last_managed: Option<Entity>,
    pub last_floating: Option<Entity>,
    /// Whether floating windows on this workspace sit above tiled ones in OS
    /// z-order. Defaults to `true` (floats above tiles).
    pub floating_front: bool,
}

impl Default for TierMemory {
    fn default() -> Self {
        Self {
            last_managed: None,
            last_floating: None,
            floating_front: true,
        }
    }
}

/// Keyed by `WorkspaceId` so toggling on one Space can't reach a window last
/// focused on another. Cleared on entity despawn (`forget`) so recycled
/// Entity IDs can't resolve to the wrong window, and on workspace despawn
/// (`forget_workspace`) to bound the map.
#[derive(Default, Resource)]
pub struct FocusHistory {
    by_workspace: HashMap<WorkspaceId, TierMemory>,
    /// When each managed window last had focus, as a count of focus records,
    /// so a jump into a column can return to the window that had it last.
    managed_recency: EntityHashMap<u64>,
    /// Unlike `managed_recency`, records actual focus changes and includes floating windows.
    window_recency: EntityHashMap<u64>,
    records: u64,
    visits: VisitHistory,
    /// The window macOS last said has focus. The engine marks a window
    /// focused as soon as it asks for the focus, before its app has it.
    confirmed: Option<Entity>,
}

/// How many focus visits Back and Forward can step through.
pub const VISIT_HISTORY_CAP: usize = 100;

/// The sequence of focused windows that Focus back and Focus forward step
/// through, like a browser's history. `cursor` points at the current visit.
#[derive(Default)]
pub struct VisitHistory {
    visits: Vec<Entity>,
    cursor: usize,
    /// Windows a Back or Forward step targeted whose focus has not settled
    /// yet. Their focus arriving is the step landing, not a new visit.
    stepping: EntityHashSet,
    /// Windows whose same-frame `WindowFocused` event was already accounted for
    /// in `PreUpdate` before a Back or Forward step in the same batch.
    /// Suppressed only for the remainder of the current frame and cleared in
    /// `PostUpdateSet::Bookkeeping` so a later genuine click is never swallowed.
    batch_suppressed: EntityHashSet,
}

impl VisitHistory {
    /// Records that `entity` gained focus.
    pub(crate) fn visit(&mut self, entity: Entity) {
        if self.visits.get(self.cursor) == Some(&entity) {
            self.stepping.clear();
            return;
        }
        if self.stepping.remove(&entity) {
            return;
        }
        if self.batch_suppressed.remove(&entity) {
            return;
        }
        self.stepping.clear();
        self.batch_suppressed.clear();
        self.visits.truncate(self.cursor + 1);
        self.visits.push(entity);
        if self.visits.len() > VISIT_HISTORY_CAP {
            self.visits.remove(0);
        }
        self.cursor = self.visits.len() - 1;
    }

    /// Moves the cursor to the nearest earlier (`back`) or later visit that
    /// `available` accepts and that is not `current`, and returns its window.
    /// Leaves the history unchanged when there is none.
    pub fn step(
        &mut self,
        back: bool,
        current: Option<Entity>,
        available: impl Fn(Entity) -> bool,
    ) -> Option<Entity> {
        let eligible = |index: &usize| {
            let entity = self.visits[*index];
            Some(entity) != current && available(entity)
        };
        let index = if back {
            (0..self.cursor).rev().find(eligible)
        } else {
            (self.cursor + 1..self.visits.len()).find(eligible)
        }?;
        self.cursor = index;
        Some(self.visits[index])
    }

    /// Updates pending step targets after a command batch ends on `target`.
    /// When `target` is already focused, clears pending step targets; otherwise
    /// marks `target` as in-flight. Any `batch_visited` windows whose same-frame
    /// focus notification has not yet run are recorded in `batch_suppressed`
    /// for the remainder of the frame so they do not overwrite the step.
    pub(crate) fn finish_step_batch(
        &mut self,
        target: Entity,
        focused: Option<Entity>,
        batch_visited: &[Entity],
    ) {
        if Some(target) == focused {
            self.stepping.clear();
        } else {
            self.stepping.insert(target);
        }
        self.batch_suppressed.clear();
        for &visited in batch_visited {
            if visited != target {
                self.batch_suppressed.insert(visited);
            }
        }
    }

    /// Clears single-frame same-batch suppression once the frame finishes.
    pub(crate) fn clear_batch_suppressed(&mut self) {
        self.batch_suppressed.clear();
    }

    /// Clears pending step targets when a non-step focus command supersedes
    /// an in-flight Back/Forward step or its focus verification ends without
    /// landing on the step target.
    pub(crate) fn clear_stepping(&mut self) {
        self.stepping.clear();
    }

    /// Current cursor index for rolling back a step superseded within the same
    /// command batch.
    pub(crate) fn cursor(&self) -> usize {
        self.cursor
    }

    /// Restores the cursor saved before superseded same-batch steps.
    pub(crate) fn restore_cursor(&mut self, cursor: usize) {
        if self.visits.is_empty() {
            self.cursor = 0;
        } else {
            self.cursor = cursor.min(self.visits.len() - 1);
        }
    }

    #[must_use]
    pub fn is_batch_suppressed(&self, entity: Entity) -> bool {
        self.batch_suppressed.contains(&entity)
    }

    pub(crate) fn suppress_batch(&mut self, entity: Entity) {
        self.batch_suppressed.insert(entity);
    }

    pub(crate) fn has_batch_suppressed(&self) -> bool {
        !self.batch_suppressed.is_empty()
    }

    /// Removes every visit to `entity`, merging the neighbours that become
    /// consecutive duplicates, and keeps the cursor on the same visit or the
    /// one before it.
    fn forget(&mut self, entity: Entity) {
        if self.visits.get(self.cursor) == Some(&entity) {
            // The in-flight step target itself vanished, so drop any earlier
            // intermediate multi-tap targets instead of letting them swallow
            // a later genuine click.
            self.stepping.clear();
        } else {
            self.stepping.remove(&entity);
        }
        self.batch_suppressed.remove(&entity);
        let mut kept: Vec<Entity> = Vec::with_capacity(self.visits.len());
        let mut cursor = 0;
        for (index, &visit) in self.visits.iter().enumerate() {
            if visit != entity && kept.last() != Some(&visit) {
                kept.push(visit);
            }
            if index <= self.cursor {
                cursor = kept.len().saturating_sub(1);
            }
        }
        self.visits = kept;
        self.cursor = cursor;
    }

    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub fn entries(&self) -> (&[Entity], usize) {
        (&self.visits, self.cursor)
    }
}

impl FocusHistory {
    pub fn record(
        &mut self,
        workspace: WorkspaceId,
        entity: Entity,
        unmanaged: Option<&Unmanaged>,
    ) {
        self.confirmed = Some(entity);
        let slot = self.by_workspace.entry(workspace).or_default();
        match unmanaged {
            None => {
                slot.last_managed = Some(entity);
                self.records += 1;
                self.managed_recency.insert(entity, self.records);
            }
            Some(Unmanaged::Floating) => slot.last_floating = Some(entity),
            Some(_) => {}
        }
    }

    pub fn last_managed(&self, workspace: WorkspaceId) -> Option<Entity> {
        self.by_workspace
            .get(&workspace)
            .and_then(|t| t.last_managed)
    }

    pub fn last_floating(&self, workspace: WorkspaceId) -> Option<Entity> {
        self.by_workspace
            .get(&workspace)
            .and_then(|t| t.last_floating)
    }

    pub fn floating_front(&self, workspace: WorkspaceId) -> bool {
        self.by_workspace
            .get(&workspace)
            .is_none_or(|t| t.floating_front)
    }

    pub fn set_floating_front(&mut self, workspace: WorkspaceId, front: bool) {
        self.by_workspace
            .entry(workspace)
            .or_default()
            .floating_front = front;
    }

    pub fn toggle_floating_front(&mut self, workspace: WorkspaceId, desired: Option<bool>) -> bool {
        let slot = self.by_workspace.entry(workspace).or_default();
        slot.floating_front = desired.unwrap_or(!slot.floating_front);
        slot.floating_front
    }

    /// The window macOS last said has focus, if any.
    pub fn confirmed(&self) -> Option<Entity> {
        self.confirmed
    }

    /// When `entity` last had managed focus, if ever.
    pub fn recency(&self, entity: Entity) -> Option<u64> {
        self.managed_recency.get(&entity).copied()
    }

    /// The window in `column` that had focus most recently, or its top window
    /// when none of them has had focus.
    pub fn last_focused_in(&self, column: &Column) -> Option<Entity> {
        column
            .window_iter()
            .filter_map(|entity| Some((entity, *self.managed_recency.get(&entity)?)))
            .max_by_key(|(_, recency)| *recency)
            .map(|(entity, _)| entity)
            .or_else(|| column.top())
    }

    fn record_window_focus(&mut self, entity: Entity) {
        self.records += 1;
        self.window_recency.insert(entity, self.records);
        self.visits.visit(entity);
    }

    /// The visit sequence for Focus back and Focus forward.
    pub fn visits_mut(&mut self) -> &mut VisitHistory {
        &mut self.visits
    }

    fn has_visit_batch_suppressed(&self) -> bool {
        self.visits.has_batch_suppressed()
    }

    fn clear_visit_batch_suppressed(&mut self) {
        self.visits.clear_batch_suppressed();
    }

    pub fn window_recency(&self, entity: Entity) -> Option<u64> {
        self.window_recency.get(&entity).copied()
    }

    pub fn forget_window_recency(&mut self, entity: Entity) {
        self.window_recency.remove(&entity);
    }

    pub fn forget(&mut self, entity: Entity) {
        if self.confirmed == Some(entity) {
            self.confirmed = None;
        }
        self.visits.forget(entity);
        self.window_recency.remove(&entity);
        self.managed_recency.remove(&entity);
        for slot in self.by_workspace.values_mut() {
            if slot.last_managed == Some(entity) {
                slot.last_managed = None;
            }
            if slot.last_floating == Some(entity) {
                slot.last_floating = None;
            }
        }
    }

    pub fn forget_workspace(&mut self, workspace: WorkspaceId) {
        self.by_workspace.remove(&workspace);
    }
}

pub struct FocusEventsPlugin;

#[derive(Message)]
pub struct PageHapticRequest;

/// Emitted when macOS confirms focus on a window entity (either through a
/// verified `WindowFocused` notification or through `detect_focus_rejection`).
#[derive(Message, Debug, Clone, Copy)]
pub(crate) struct PageFocusConfirmed(pub Entity);

impl Plugin for FocusEventsPlugin {
    fn build(&self, app: &mut App) {
        app.init_resource::<FocusHistory>();
        app.init_resource::<RetainedStackSelection>();
        app.init_resource::<StackOrderWait>();
        app.add_message::<PageHapticRequest>();
        app.add_message::<PageFocusConfirmed>();
        app.add_systems(
            Update,
            (
                detect_focus_rejection.in_set(super::UpdateSet::Events),
                cancel_pending_same_app_focus
                    .in_set(super::UpdateSet::Events)
                    .run_if(resource_exists::<PendingSameAppFocus>)
                    .run_if(on_message::<Event>),
                complete_pending_same_app_focus
                    .in_set(super::UpdateSet::Focus)
                    .run_if(resource_exists::<PendingSameAppFocus>),
                fix_window_size_on_focus.in_set(super::UpdateSet::Focus),
                autocenter_window_on_focus
                    .in_set(super::UpdateSet::Layout)
                    .after(super::layout::layout_strip_changed)
                    .before(super::layout::reshuffle_layout_strip),
            ),
        );
        app.add_systems(
            PostUpdate,
            (
                order_overlapping_stacks
                    .in_set(super::PostUpdateSet::Ui)
                    .run_if(overlapping_stacks_need_ordering)
                    .run_if(bevy::ecs::schedule::common_conditions::not(
                        super::conflict::conflict_tripped,
                    )),
                complete_page_focus.in_set(super::PostUpdateSet::Ui).run_if(
                    (|paging: Res<PageGestureState>| paging.in_flight.is_some()).or_else(
                        bevy::ecs::schedule::common_conditions::on_message::<PageFocusConfirmed>,
                    ),
                ),
                play_page_haptic
                    .in_set(super::PostUpdateSet::Ui)
                    .after(complete_page_focus)
                    .run_if(
                        bevy::ecs::schedule::common_conditions::on_message::<PageHapticRequest>,
                    ),
                clear_pending_focus_layout.in_set(super::PostUpdateSet::Bookkeeping),
                clear_visit_batch_suppressed
                    .in_set(super::PostUpdateSet::Bookkeeping)
                    .run_if(|history: Res<FocusHistory>| history.has_visit_batch_suppressed()),
                mouse_follows_focus.in_set(super::PostUpdateSet::Ui),
                sync_window_dimming
                    .in_set(super::PostUpdateSet::Ui)
                    .run_if(window_dimming_needs_sync),
                clear_pointer_follows_focus
                    .in_set(super::PostUpdateSet::Bookkeeping)
                    .after(mouse_follows_focus),
                recover_lost_focus
                    .in_set(super::PostUpdateSet::Bookkeeping)
                    .run_if(on_timer(Duration::from_millis(
                        REFRESH_WINDOW_CHECK_FREQ_MS,
                    ))),
            ),
        );
        app.init_resource::<ConfirmedTrackedFocus>();
        app.init_resource::<UnconfirmedFallbackFocus>();
        app.init_resource::<WindowDimState>();
        app.add_observer(maintain_focus_singleton)
            .add_observer(maintain_verify_focus_singleton)
            .add_observer(virtual_strip_activated)
            .add_observer(stray_focus_observer)
            .add_observer(focus_window_trigger)
            .add_observer(promote_floating_layer_trigger)
            .add_observer(raise_window_trigger);
    }
}

fn complete_page_focus(
    mut confirmed: MessageReader<PageFocusConfirmed>,
    mut paging: ResMut<PageGestureState>,
    time: Res<Time>,
    config: Res<Config>,
    mut haptics: MessageWriter<PageHapticRequest>,
) {
    let awaiting_target = match paging.in_flight {
        Some(PageInFlight::AwaitingFocus { target, .. }) => Some(target),
        _ => None,
    };
    let mut confirmed_target = false;
    for PageFocusConfirmed(entity) in confirmed.read() {
        if awaiting_target == Some(*entity) {
            confirmed_target = true;
        }
    }
    match paging.in_flight {
        Some(PageInFlight::AwaitingFocus { target, deadline }) => {
            if confirmed_target {
                paging.in_flight = None;
                if config.swipe_gesture_haptics() {
                    haptics.write(PageHapticRequest);
                }
            } else if let Some(deadline) = deadline {
                if time.elapsed() >= deadline {
                    paging.reset();
                }
            } else {
                paging.in_flight = Some(PageInFlight::AwaitingFocus {
                    target,
                    deadline: Some(time.elapsed() + VERIFY_FOCUS_TIMEOUT),
                });
            }
        }
        Some(PageInFlight::Dispatched { deadline }) => {
            if let Some(deadline) = deadline {
                if time.elapsed() >= deadline {
                    paging.reset();
                }
            } else {
                paging.in_flight = Some(PageInFlight::Dispatched {
                    deadline: Some(time.elapsed() + VERIFY_FOCUS_TIMEOUT),
                });
            }
        }
        None => {}
    }
}

fn play_page_haptic(
    mut requests: MessageReader<PageHapticRequest>,
    platform: Option<NonSend<Pin<Box<crate::platform::PlatformCallbacks>>>>,
) {
    for _ in requests.read() {
        if let Some(platform) = &platform {
            crate::platform::haptics::page_changed(platform.main_thread_marker);
        }
    }
}

#[cfg(test)]
mod paging_tests {
    use super::*;
    use bevy::MinimalPlugins;
    use bevy::ecs::message::{MessageCursor, Messages};

    #[test]
    fn delayed_page_confirmation_requests_one_haptic() {
        let mut app = App::new();
        app.add_plugins(MinimalPlugins);
        app.init_resource::<PageGestureState>();
        app.insert_resource(Config::default());
        app.add_message::<PageHapticRequest>();
        app.add_message::<PageFocusConfirmed>();
        app.add_systems(PostUpdate, complete_page_focus);

        let target = app.world_mut().spawn_empty().id();
        app.world_mut().resource_mut::<PageGestureState>().in_flight =
            Some(PageInFlight::AwaitingFocus {
                target,
                deadline: Some(Duration::from_secs(1)),
            });
        // Optimistic FocusedMarker insertion must NOT complete AwaitingFocus.
        app.world_mut().entity_mut(target).insert(FocusedMarker);
        app.update();
        assert!(
            app.world()
                .resource::<PageGestureState>()
                .in_flight
                .is_some()
        );
        let mut cursor = MessageCursor::<PageHapticRequest>::default();
        assert_eq!(
            cursor
                .read(app.world().resource::<Messages<PageHapticRequest>>())
                .count(),
            0
        );

        app.world_mut().write_message(PageFocusConfirmed(target));
        app.update();
        assert!(
            app.world()
                .resource::<PageGestureState>()
                .in_flight
                .is_none()
        );
        assert_eq!(
            cursor
                .read(app.world().resource::<Messages<PageHapticRequest>>())
                .count(),
            1
        );
        app.update();
        assert_eq!(
            cursor
                .read(app.world().resource::<Messages<PageHapticRequest>>())
                .count(),
            0
        );
    }

    #[test]
    fn timed_out_page_confirmation_requests_no_haptic() {
        let mut app = App::new();
        app.add_plugins(MinimalPlugins);
        app.init_resource::<PageGestureState>();
        app.insert_resource(Config::default());
        app.add_message::<PageHapticRequest>();
        app.add_message::<PageFocusConfirmed>();
        app.add_systems(PostUpdate, complete_page_focus);

        let target = app.world_mut().spawn_empty().id();
        app.world_mut().resource_mut::<PageGestureState>().in_flight =
            Some(PageInFlight::AwaitingFocus {
                target,
                deadline: Some(Duration::ZERO),
            });
        app.update();
        assert!(
            app.world()
                .resource::<PageGestureState>()
                .in_flight
                .is_none()
        );
        let mut cursor = MessageCursor::<PageHapticRequest>::default();
        assert_eq!(
            cursor
                .read(app.world().resource::<Messages<PageHapticRequest>>())
                .count(),
            0
        );
    }
}

#[derive(BevyEvent)]
pub(super) struct FocusWindow {
    pub entity: Entity,
    pub raise: bool,
}

/// Marks a workspace's floating layer as in front after a floating window is
/// deliberately raised (click, Cmd-Tab, `focus unmanaged`, `raise floating`).
#[derive(BevyEvent)]
pub(crate) struct PromoteFloatingLayer(pub(crate) Option<WorkspaceId>);

/// Protects command focus until its pending layout has queued movement targets.
#[derive(Component)]
pub(super) struct PendingFocusLayout;

fn clear_pending_focus_layout(
    pending: Populated<Entity, (With<PendingFocusLayout>, Without<ReshuffleAroundMarker>)>,
    mut commands: Commands,
) {
    for entity in pending {
        commands.entity(entity).try_remove::<PendingFocusLayout>();
    }
}

fn clear_visit_batch_suppressed(mut history: ResMut<FocusHistory>) {
    history.clear_visit_batch_suppressed();
}

#[derive(SystemParam)]
struct FocusSingletonEnv<'w> {
    app_config: Option<Res<'w, Config>>,
    initializing: Option<Res<'w, super::Initializing>>,
    retained: Option<ResMut<'w, RetainedStackSelection>>,
    global_state: GlobalState<'w>,
    history: ResMut<'w, FocusHistory>,
}

#[instrument(level = Level::DEBUG, skip_all, fields(entity = ?trigger.event().entity))]
fn maintain_focus_singleton(
    trigger: On<Add<FocusedMarker>>,
    windows: Query<(Entity, &Window, Option<&ChildOf>, Has<FocusedMarker>)>,
    applications: Query<&Application>,
    strips: Query<&LayoutStrip>,
    mut env: FocusSingletonEnv,
    mut commands: Commands,
) {
    let focused_entity = trigger.event().entity;
    if env.initializing.is_none()
        && let Some(retained) = env.retained.as_deref_mut()
        && let Some(Column::Stack(items)) = strips.iter().flat_map(LayoutStrip::columns).find(
            |column| matches!(column, Column::Stack(items) if items.iter().any(|item| item.contains(focused_entity))),
        )
    {
        retained.select(focused_entity, items);
    }
    if let Ok((_, window, child_of, _)) = windows.get(focused_entity) {
        env.history.record_window_focus(focused_entity);
        if let Some(app_config) = env.app_config.as_deref()
            && let Some(child_of) = child_of
            && let Ok(app) = applications.get(child_of.parent())
            && app.is_frontmost()
        {
            super::triggers::update_passthrough(window, app, app_config);
        }
    }

    for (entity, _, _, focused) in windows {
        if focused
            && entity != focused_entity
            && let Ok(mut entity_commands) = commands.get_entity(entity)
        {
            debug!("window {entity} lost focus.");
            entity_commands.try_remove::<FocusedMarker>();
        }
    }

    // Check if the reshuffle was caused by a keyboard switch or mouse move.
    // Skip reshuffle if caused by mouse - because then it won't center.
    if env.global_state.ffm_flag().is_none() {
        env.global_state.set_skip_reshuffle(false);
        commands
            .entity(focused_entity)
            .try_insert(PendingFocusLayout);
    }
    env.global_state.set_ffm_flag(None);
}

/// Whether two windows are members of one native tab group: the app shows one
/// of them at a time, and focusing any of them can leave the focus on the one
/// the app decided to show.
///
/// The strip knows the ones it has already grouped. The rest are recognised the
/// same way [`super::systems::detect_tabbed_windows`] recognises them in the
/// first place: same app, same frame.
pub(super) fn shares_a_tab_group_in_strips<'a>(
    strips: impl IntoIterator<Item = &'a LayoutStrip>,
    windows: &Windows,
    target: Entity,
    actual: Entity,
) -> bool {
    if strips.into_iter().any(|strip| {
        strip
            .tab_group(target)
            .is_some_and(|group| group.contains(&actual))
    }) {
        return true;
    }

    let (Some(target_app), Some(actual_app)) =
        (windows.parent_of(target), windows.parent_of(actual))
    else {
        return false;
    };
    if target_app != actual_app {
        return false;
    }

    windows
        .frame(target)
        .zip(windows.frame(actual))
        .is_some_and(|(target_frame, actual_frame)| {
            target_frame.min.chebyshev_distance(actual_frame.min) <= 1
                && target_frame.size().chebyshev_distance(actual_frame.size()) <= 1
        })
}

fn shares_a_tab_group(
    workspaces: &Query<(Entity, &mut LayoutStrip)>,
    windows: &Windows,
    target: Entity,
    actual: Entity,
) -> bool {
    shares_a_tab_group_in_strips(
        workspaces.iter().map(|(_, strip)| strip),
        windows,
        target,
        actual,
    )
}

#[instrument(level = Level::DEBUG, skip_all, fields(entity = ?focused.0))]
pub(super) fn fix_window_size_on_focus(
    focused: Single<(Entity, Has<RefreshWindowSizeOnFocus>), Added<FocusedMarker>>,
    mut windows: Query<(&mut Window, &mut Bounds, Has<ResizeMarker>), Without<FloatingMaximized>>,
    mut commands: Commands,
) {
    let (entity, verify_size) = *focused;
    if !verify_size {
        return;
    }
    let window = windows.get_mut(entity).ok();
    // The engine's own write is still on its way, so the frame cannot be
    // read without waiting on the app. A later focus checks it instead.
    if window
        .as_ref()
        .is_some_and(|(window, ..)| window.write_pending())
    {
        return;
    }
    if let Ok(mut entity_commands) = commands.get_entity(entity) {
        entity_commands.try_remove::<RefreshWindowSizeOnFocus>();
    }
    if let Some((mut window, mut bounds, resizing)) = window
        && !resizing
        && window.fill().is_none()
        && let Ok(frame) = window.update_frame()
        && frame.size() != bounds.0
    {
        debug!("fixing window {} size!", window.id());
        bounds.0 = frame.size();
    }
}

fn cancel_other_verify_focus(
    target: Entity,
    verifying: &Query<Entity, With<VerifyFocus>>,
    commands: &mut Commands,
) {
    for entity in verifying {
        if entity != target
            && let Ok(mut entity_commands) = commands.get_entity(entity)
        {
            entity_commands.try_remove::<(Timeout, VerifyFocus)>();
        }
    }
}

/// Ensures at most one window entity carries [`VerifyFocus`] at any time, so
/// rapid focus switching cancels verification on intermediate windows.
#[instrument(level = Level::DEBUG, skip_all, fields(entity = ?trigger.event().entity))]
fn maintain_verify_focus_singleton(
    trigger: On<Add<VerifyFocus>>,
    verifying: Query<Entity, With<VerifyFocus>>,
    mut commands: Commands,
) {
    cancel_other_verify_focus(trigger.event().entity, &verifying, &mut commands);
}

#[derive(SystemParam)]
struct FocusRejectionEnv<'w, 's> {
    apps: Query<'w, 's, &'static Application>,
    workspaces: Query<'w, 's, (Entity, &'static mut LayoutStrip)>,
    windows: Windows<'w, 's>,
    events: Option<Res<'w, Messages<Event>>>,
    event_cursor: Local<'s, MessageCursor<Event>>,
    history: Option<ResMut<'w, FocusHistory>>,
    page_confirmations: MessageWriter<'w, PageFocusConfirmed>,
}

struct FocusRejectionSignals {
    focused_apps: Vec<Entity>,
    untracked_focus: bool,
}

fn collect_focus_rejection_signals(env: &mut FocusRejectionEnv) -> FocusRejectionSignals {
    let mut focused_apps = Vec::new();
    let mut untracked_focus = false;
    if let Some(events) = &env.events {
        for event in env.event_cursor.read(events) {
            if let Event::WindowFocused { window_id } = *event {
                match env.windows.find_parent(window_id) {
                    Some((_, _, parent)) => {
                        if !focused_apps.contains(&parent) {
                            focused_apps.push(parent);
                        }
                    }
                    // A newly opened dialog can report focus before Paneru
                    // tracks its window ID, so conservatively re-ask.
                    None => untracked_focus = true,
                }
            }
        }
    }
    FocusRejectionSignals {
        focused_apps,
        untracked_focus,
    }
}

fn end_focus_check(
    target_entity: Entity,
    commands: &mut Commands,
    history: &mut Option<ResMut<FocusHistory>>,
    clear_stepping: bool,
) {
    if let Ok(mut entity_commands) = commands.get_entity(target_entity) {
        entity_commands.try_remove::<(Timeout, VerifyFocus)>();
    }
    if clear_stepping && let Some(history) = history.as_deref_mut() {
        history.visits_mut().clear_stepping();
    }
}

fn float_rejected_window(
    target_entity: Entity,
    target_id: WinID,
    actual_entity: Entity,
    actual_id: WinID,
    env: &mut FocusRejectionEnv,
    commands: &mut Commands,
) {
    info!(
        "focus rejection detected: requested window {target_id} ({target_entity}), app focused window {actual_id} ({actual_entity}) instead; floating {target_entity}.",
    );
    if let Ok(mut entity_commands) = commands.get_entity(target_entity) {
        entity_commands
            .try_remove::<(Timeout, VerifyFocus)>()
            .try_insert(Unmanaged::Floating);
    }
    for (_, mut strip) in &mut env.workspaces {
        if strip.contains(target_entity) {
            strip.remove(target_entity);
        }
    }
    if let Some(history) = &mut env.history {
        history.forget_window_recency(target_entity);
        history.visits_mut().clear_stepping();
    }
    commands.focus_entity(actual_entity, false);
}

#[instrument(level = Level::DEBUG, skip_all)]
fn detect_focus_rejection(
    mut pending: Populated<(Entity, &Window, &ChildOf, &mut Timeout, &mut VerifyFocus)>,
    mut env: FocusRejectionEnv,
    mut commands: Commands,
) {
    let signals = collect_focus_rejection_signals(&mut env);

    for (target_entity, target_window, child_of, mut timeout, mut verify) in &mut pending {
        // An answer on its way is read in the first frame it is there.
        if !timeout.timer.is_finished() && verify.answer.is_none() {
            continue;
        }
        // The answer or leaving frontmost ends the check, unless it asks again
        // below. A settle timeout that waited for the answer would otherwise
        // keep running frames until it expired.
        let Ok(app) = env.apps.get(child_of.parent()) else {
            end_focus_check(target_entity, &mut commands, &mut env.history, true);
            continue;
        };
        // Only treat as a rejection if the target window's application is
        // currently frontmost and reports a different window of the same app
        // as focused. A window that was minimized or hidden meanwhile did not
        // refuse the focus.
        let gone = env
            .windows
            .get_managed(target_entity)
            .is_some_and(|(_, _, unmanaged)| {
                matches!(unmanaged, Some(Unmanaged::Minimized | Unmanaged::Hidden))
            });
        if gone || !app.is_frontmost() {
            end_focus_check(target_entity, &mut commands, &mut env.history, true);
            continue;
        }
        // A newer focus notification from the same app (or an untracked window
        // such as a newly focused dialog) can outdate an answer captured before
        // the app finished switching, so ask again instead of floating on a
        // stale mismatch.
        if verify.answer.is_some()
            && (signals.untracked_focus || signals.focused_apps.contains(&child_of.parent()))
        {
            verify.answer = None;
        }
        // A busy app can take the whole Accessibility timeout to answer, so
        // its writer asks it, and a later frame reads the answer. The check
        // lasts until then, for up to `VERIFY_FOCUS_ANSWER_WAITS` waits. An
        // app that cannot say which window it focused ends the check.
        let answer = verify
            .answer
            .get_or_insert_with(|| app.ask_focused_window_id());
        let Some(answer) = answer.take() else {
            if timeout.timer.is_finished() && verify.answer_waits < VERIFY_FOCUS_ANSWER_WAITS {
                verify.answer_waits += 1;
                timeout.timer = Timer::new(VERIFY_FOCUS_ANSWER_WAIT, TimerMode::Once);
            }
            continue;
        };
        verify.answer = None;
        let Ok(actual_window_id) = answer else {
            end_focus_check(target_entity, &mut commands, &mut env.history, true);
            continue;
        };
        if actual_window_id == target_window.id() {
            env.page_confirmations
                .write(PageFocusConfirmed(target_entity));
            end_focus_check(target_entity, &mut commands, &mut env.history, false);
            continue;
        }
        let Some((actual_window, actual_entity, actual_parent)) =
            env.windows.find_parent(actual_window_id)
        else {
            end_focus_check(target_entity, &mut commands, &mut env.history, true);
            continue;
        };
        let actual_id = actual_window.id();
        if actual_parent != child_of.parent()
            || env
                .windows
                .focused()
                .is_some_and(|(_, focused)| focused != target_entity && focused != actual_entity)
        {
            end_focus_check(target_entity, &mut commands, &mut env.history, true);
            continue;
        }
        // Native tabs share one slot: asking for a background tab makes the app
        // select it, and the focus notification names whichever tab of the group
        // the app ended up showing. That is the app doing what was asked, not
        // refusing it — floating the window here is how a tabbed terminal ends up
        // scattered across the layout as windows nothing tiles.
        if shares_a_tab_group(&env.workspaces, &env.windows, target_entity, actual_entity) {
            debug!(
                "focus landed on tab sibling {actual_entity} of {target_entity}; not a rejection.",
            );
            env.page_confirmations
                .write(PageFocusConfirmed(target_entity));
            end_focus_check(target_entity, &mut commands, &mut env.history, false);
            continue;
        }
        // A busy application, such as a browser playing video, can take longer
        // than the first wait to act on the request, and then still reports the
        // window it had focused before. Ask once more and wait longer, so only
        // an application that keeps refusing gets its window floated.
        if !verify.asked_again {
            debug!(
                "app focused window {actual_id} instead of {}; asking again.",
                target_window.id(),
            );
            verify.asked_again = true;
            verify.answer_waits = 0;
            timeout.timer = Timer::new(VERIFY_FOCUS_AGAIN_TIMEOUT, TimerMode::Once);
            commands.trigger(FocusWindow {
                entity: target_entity,
                raise: true,
            });
            continue;
        }
        float_rejected_window(
            target_entity,
            target_window.id(),
            actual_entity,
            actual_id,
            &mut env,
            &mut commands,
        );
    }
}

#[derive(SystemParam)]
struct AutocenterGuards<'w, 's> {
    mouse_held: Query<'w, 's, &'static MouseHeldMarker>,
    released_outside: Query<'w, 's, (Entity, &'static DragReleasedOutsideMarker)>,
    drag: Option<Res<'w, DragState>>,
    restored: Query<'w, 's, &'static RestoreFocusMarker>,
}

type AutocenterStrips<'w, 's> = Query<
    'w,
    's,
    (
        &'static LayoutStrip,
        &'static ChildOf,
        Option<&'static RepositionMarker>,
        Option<&'static Scrolling>,
    ),
>;

#[instrument(level = Level::DEBUG, skip_all, fields(entity = ?focused.0))]
fn autocenter_window_on_focus(
    focused: Single<(Entity, Has<PointerFollowsFocus>), Added<FocusedMarker>>,
    guards: AutocenterGuards,
    strips: AutocenterStrips,
    displays: Query<(&Display, Option<&DockPosition>)>,
    global_state: GlobalState,
    mut ctx: WindowCtx,
) {
    let (entity, from_command) = *focused;

    // Skip auto-centering when this focus came from a workspace restore, since
    // the strip is already at its saved origin. window_focused_trigger and
    // timeout_ticker are responsible for clearing the marker.
    if guards.restored.iter().any(|marker| marker.entity == entity) {
        return;
    }

    if global_state.skip_reshuffle() || global_state.initializing() {
        return;
    }
    // A pressed window waits for the release. Another window that gains focus
    // meanwhile, as an app switch during a file drag does, shows now.
    if guards.mouse_held.iter().any(|held| held.0 == entity) {
        return;
    }
    // macOS activates an unfocused window on mouse-up after a content drag out
    // of it. Leave the strip where the user dropped instead of yanking the
    // drop target away. Keep the guard alive on match so duplicate focus
    // acknowledgments in `apply_window_focus` are also absorbed; command focus
    // or a new `MouseDown` clears it.
    let mut suppressed_post_drag = false;
    for (marker_entity, released) in &guards.released_outside {
        if released.0 == entity {
            if from_command {
                if let Ok(mut entity_commands) = ctx.commands.get_entity(marker_entity) {
                    entity_commands.try_despawn();
                }
            } else {
                suppressed_post_drag = true;
            }
        }
    }
    if suppressed_post_drag {
        return;
    }
    // Preserve the held window's position and the settling drop's chosen position.
    if guards
        .drag
        .is_some_and(|drag| drag.holds_window() || drag.settling_window() == Some(entity))
    {
        return;
    }
    // Resolve the strip and display that own `entity` rather than
    // `ActiveDisplay`: cross-display focus commands insert `FocusedMarker`
    // before `ActiveDisplayMarker` moves to the destination display.
    let Some((strip, child, moving, scrolling)) = strips
        .iter()
        .find(|(strip, _, _, _)| strip.contains(entity))
    else {
        return;
    };
    if strip.tabbed(entity) {
        return;
    }
    // A settling swipe already chose where the strip stops, measured against
    // where it is going rather than where it is mid-glide.
    if scrolling.is_some_and(|scrolling| scrolling.settle.is_some()) {
        ctx.commands.ensure_visible(entity);
        return;
    }
    let Ok((display, dock)) = displays.get(child.parent()) else {
        return;
    };
    let display_bounds = display.bounds();
    let viewport = display.actual_display_bounds(dock, &ctx.config);
    let auto_center = ctx.config.auto_center_for(display_bounds);
    if auto_center
        && let Some((_, _, None)) = ctx.windows.get_managed(entity)
        && let Some(size) = ctx.windows.size(entity)
        && let Some(mut origin) = ctx.windows.origin(entity)
    {
        let center = display_bounds.center();
        origin.x = center.x - size.x / 2;
        origin.x = clamp_origin_to_viewport(origin, size, viewport).x;
        ctx.commands.reposition_entity(entity, origin);
    }
    if !auto_center
        && ctx.config.continuous_swipe()
        && let Some(target) = moving
    {
        if let Some(slot) = ctx.windows.layout_position(entity)
            && let Some(frame) = ctx.windows.moving_frame(entity)
        {
            let projected = slot.0 + target.0;
            let frame = IRect::from_corners(projected, projected + frame.size());
            let strip_movement =
                (clamp_origin_to_viewport(projected, frame.size(), viewport).x - projected.x).abs();
            if crate::ecs::layout::is_mostly_visible(frame, viewport, strip_movement, &ctx.config) {
                return;
            }
        }
        ctx.commands.ensure_visible(entity);
    } else {
        ctx.commands.reshuffle_around(entity);
    }
}

#[instrument(level = Level::DEBUG, skip_all, fields(entity = ?focused.0))]
fn mouse_follows_focus(
    focused: Single<(Entity, Has<PointerFollowsFocus>), Added<FocusedMarker>>,
    windows: Windows,
    config: Res<Config>,
    window_manager: Res<WindowManager>,
    displays: Query<&Display>,
    workspaces: MouseFocusStrips,
    restored: Query<&RestoreFocusMarker>,
) {
    let (entity, from_command) = *focused;
    let Some(window) = windows.get(entity) else {
        return;
    };
    // Only a Miri command moves the pointer. A click, an app that brings its
    // own window forward, Cmd-Tab, and focus-follows-mouse leave it in place.
    if !from_command {
        trace!(
            "window {}: focus did not come from a command, pointer stays",
            window.id()
        );
        return;
    }
    if !config.mouse_follows_focus() {
        return;
    }
    if workspaces
        .iter()
        .find_map(|(_, _, scrolling, active, _, _)| if active { scrolling } else { None })
        .is_some_and(|scrolling| scrolling.is_user_swiping)
    {
        debug!("Suppressing center mouse due to a swipe");
        return;
    }

    if let Some(frame) = windows.moving_frame(entity)
        && let Some((_, child, _, _, position, reposition)) = workspaces
            .into_iter()
            .find(|(strip, _, _, _, _, _)| strip.contains(entity))
        && let Ok(display) = displays.get(child.parent())
    {
        // Project the window's slot onto the strip destination when the window
        // does not carry its own auto-center target (workspace restore or
        // auto-center disabled), since the strip moves before its members are
        // laid out on a following tick.
        let frame = if (restored.iter().any(|marker| marker.entity == entity)
            || !config.auto_center_for(display.bounds()))
            && let Some(layout) = windows.layout_position(entity)
        {
            let origin = layout.0 + reposition.map_or(position.0, |target| target.0);
            IRect::from_corners(origin, origin + frame.size())
        } else {
            frame
        };
        let visible = display.bounds().intersect(frame);
        if visible.size().length_squared() > 5000 {
            let origin = visible.center();
            debug!("centering on {} {origin}", window.id());
            window_manager.warp_mouse(origin);
        }
    }
}

/// Drops every [`PointerFollowsFocus`] tag once `mouse_follows_focus` has seen
/// the frame's focus change. A tag whose focus never changed, such as a
/// command that focused the window that already had focus, must not make a
/// later click move the pointer.
fn clear_pointer_follows_focus(
    tagged: Populated<Entity, With<PointerFollowsFocus>>,
    mut commands: Commands,
) {
    for entity in &tagged {
        if let Ok(mut entity_commands) = commands.get_entity(entity) {
            entity_commands.try_remove::<PointerFollowsFocus>();
        }
    }
}

const EXTRA_DIM_POLL_INTERVAL: Duration = Duration::from_millis(250);

/// Generation counter bumped by `apply_window_focused` whenever macOS confirms
/// focus on a tracked window, so dimming clears an untracked-focus override
/// only on confirmed focus rather than stale `WindowFocused` notifications.
#[derive(Resource, Default)]
pub(super) struct ConfirmedTrackedFocus(pub u64);

/// Tracks a `FocusedMarker` fallback applied when macOS's AX focus query
/// failed (`Err`), so dimming does not clear an active untracked-focus override
/// on an unconfirmed fallback.
#[derive(Resource, Default)]
pub(super) struct UnconfirmedFallbackFocus(pub Option<WinID>);

/// Brightness delta below which an active fade snaps to its target.
const DIM_SNAP_EPSILON: f32 = 1e-4;

#[derive(Clone, Copy, Debug)]
struct DimFade {
    from: f32,
    target: f32,
    elapsed: f64,
    duration: f64,
}

/// Quadratic ease-out interpolation from `from` to `target` at normalized
/// `progress` in `[0.0, 1.0]`.
fn dim_fade_value(from: f32, target: f32, progress: f64) -> f32 {
    let s = progress.clamp(0.0, 1.0);
    let eased = 1.0 - (1.0 - s) * (1.0 - s);
    #[expect(
        clippy::cast_possible_truncation,
        reason = "eased is in [0.0, 1.0]; f32 precision is sufficient for window brightness"
    )]
    let t = eased as f32;
    from + (target - from) * t
}

#[derive(Resource, Default)]
pub struct WindowDimState {
    applied: HashMap<WinID, f32>,
    extra_applied: HashMap<WinID, f32>,
    fades: HashMap<WinID, DimFade>,
    cached_extra_ids: Vec<WinID>,
    last_extra_poll: Option<Instant>,
    last_tracked_focused: Option<WinID>,
    last_confirmed_generation: u64,
    untracked_focused: Option<WinID>,
    last_effective_focused: Option<WinID>,
    did_startup_reset: bool,
}

impl WindowDimState {
    pub(crate) fn is_fading(&self) -> bool {
        !self.fades.is_empty()
    }

    /// Returns untracked floating/PiP window IDs that currently have brightness
    /// applied, so exit cleanup restores them alongside tracked ECS windows.
    pub(crate) fn extra_dimmed_ids(&self) -> impl Iterator<Item = WinID> + '_ {
        self.extra_applied.keys().copied()
    }

    pub(crate) fn clear_fades(&mut self) {
        self.fades.clear();
    }
}

#[derive(SystemParam)]
struct DimmingEnv<'w, 's> {
    events: MessageReader<'w, 's, Event>,
    focused_added: Query<'w, 's, (), Added<FocusedMarker>>,
    focused_removed: RemovedComponents<'w, 's, FocusedMarker>,
    confirmed_focus: Option<Res<'w, ConfirmedTrackedFocus>>,
    unconfirmed_fallback: Option<ResMut<'w, UnconfirmedFallbackFocus>>,
    window_manager: Res<'w, WindowManager>,
    config: Res<'w, Config>,
    theme: Option<Res<'w, SystemTheme>>,
    animation_step: Option<Res<'w, AnimationStep>>,
    state: ResMut<'w, WindowDimState>,
    live_ids: Local<'s, std::collections::HashSet<WinID>>,
}

#[derive(Clone, Copy)]
struct DimPolicy {
    active_ratio: Option<f32>,
    fade_duration: Option<f64>,
    dim_floating: bool,
    focused_id: Option<WinID>,
    force_poll: bool,
}

/// Reconciles one window's brightness toward `desired`, either in one step or
/// along a per-window ease-out fade in `fades`. Returns `Some(level)` when
/// `WindowServer` should be updated on this tick.
fn step_window_brightness(
    id: WinID,
    applied: &mut HashMap<WinID, f32>,
    fades: &mut HashMap<WinID, DimFade>,
    desired: f32,
    policy: DimPolicy,
    step: AnimationStep,
    remove_when_undimmed: bool,
) -> Option<f32> {
    let previous = applied.get(&id).copied();

    let Some(duration) = policy.fade_duration else {
        fades.remove(&id);
        if previous == Some(desired) {
            if remove_when_undimmed && desired == 0.0 {
                applied.remove(&id);
            }
            return None;
        }
        if desired == 0.0 && previous.is_none() && policy.active_ratio.is_none() {
            return None;
        }
        if remove_when_undimmed && desired == 0.0 {
            applied.remove(&id);
        } else {
            applied.insert(id, desired);
        }
        return Some(desired);
    };

    if previous == Some(desired) {
        fades.remove(&id);
        if remove_when_undimmed && desired == 0.0 {
            applied.remove(&id);
        }
        return None;
    }

    // First sighting of a window that should be at full brightness: reset once
    // without fading in case an earlier engine crashed while it was dimmed.
    if previous.is_none() && desired == 0.0 {
        fades.remove(&id);
        if !remove_when_undimmed {
            applied.insert(id, 0.0);
        }
        return Some(0.0);
    }

    let current = previous.unwrap_or(0.0);
    let newly_started = !fades
        .get(&id)
        .is_some_and(|fade| (fade.target - desired).abs() <= DIM_SNAP_EPSILON);
    if newly_started {
        fades.insert(
            id,
            DimFade {
                from: current,
                target: desired,
                elapsed: 0.0,
                duration,
            },
        );
    }

    let dt = step.step_for_motion(newly_started)?;
    if dt <= 0.0 {
        if previous.is_none() {
            applied.insert(id, current);
        }
        return None;
    }

    let fade = fades.get_mut(&id)?;
    fade.elapsed += dt;
    let (next_level, done) = if fade.elapsed >= fade.duration {
        (desired, true)
    } else {
        let candidate = dim_fade_value(fade.from, fade.target, fade.elapsed / fade.duration);
        if (candidate - desired).abs() <= DIM_SNAP_EPSILON {
            (desired, true)
        } else {
            (candidate, false)
        }
    };
    if done {
        fades.remove(&id);
    }
    if done && remove_when_undimmed && desired == 0.0 {
        applied.remove(&id);
    } else {
        applied.insert(id, next_level);
    }
    (previous != Some(next_level)).then_some(next_level)
}

fn update_dim_focus_tracking(
    windows: &Query<(&Window, Option<&Unmanaged>, Has<FocusedMarker>)>,
    env: &mut DimmingEnv,
    focus_events: &[WinID],
) -> (Option<WinID>, bool) {
    env.live_ids.clear();
    env.live_ids
        .extend(windows.iter().map(|(window, _, _)| window.id()));
    // Transfer any brightness record for a window that just transitioned from
    // untracked floating/PiP into ECS tracking before reconciling tracked windows.
    if !env.state.extra_applied.is_empty() {
        for &id in &*env.live_ids {
            if let Some(level) = env.state.extra_applied.remove(&id) {
                env.state.applied.entry(id).or_insert(level);
            }
        }
    }
    if !env.state.applied.is_empty() {
        env.state.applied.retain(|id, _| env.live_ids.contains(id));
    }
    if !env.state.fades.is_empty() {
        let state = &mut *env.state;
        let live_ids = &*env.live_ids;
        state
            .fades
            .retain(|id, _| live_ids.contains(id) || state.extra_applied.contains_key(id));
    }

    for &window_id in focus_events {
        if !env.live_ids.contains(&window_id) {
            env.state.untracked_focused = Some(window_id);
        }
    }
    let tracked_focused = windows
        .iter()
        .find_map(|(window, _, focused)| focused.then_some(window.id()));
    let confirmed_gen = env.confirmed_focus.as_deref().map_or(0, |c| c.0);
    let fallback_id = env
        .unconfirmed_fallback
        .as_deref_mut()
        .and_then(|f| f.0.take());
    let confirmed_changed = confirmed_gen != env.state.last_confirmed_generation;
    let marker_changed = tracked_focused != env.state.last_tracked_focused;
    if confirmed_changed || marker_changed {
        let is_unconfirmed_fallback =
            !confirmed_changed && fallback_id.is_some() && fallback_id == tracked_focused;
        env.state.last_tracked_focused = tracked_focused;
        env.state.last_confirmed_generation = confirmed_gen;
        if !is_unconfirmed_fallback {
            env.state.untracked_focused = None;
        }
    }
    if env
        .state
        .untracked_focused
        .is_some_and(|id| env.live_ids.contains(&id))
    {
        env.state.untracked_focused = None;
    }

    let focused_id = env.state.untracked_focused.or(tracked_focused);
    let focus_changed = env.state.last_effective_focused != focused_id;
    env.state.last_effective_focused = focused_id;
    (focused_id, focus_changed)
}

fn reconcile_tracked_dimming(
    windows: &Query<(&Window, Option<&Unmanaged>, Has<FocusedMarker>)>,
    policy: DimPolicy,
    step: AnimationStep,
    state: &mut WindowDimState,
    updates: &mut Vec<(WinID, f32)>,
) {
    let has_focused = policy.focused_id.is_some();
    let remove_when_undimmed = policy.active_ratio.is_none();
    for (window, unmanaged, _) in windows {
        let id = window.id();
        let is_focused = policy.focused_id == Some(id);
        // Keep hidden/minimized windows in `state.applied` while dimmed so
        // disabling dimming still resets their brightness before they return,
        // but cancel any in-flight fade so it cannot keep the engine awake.
        if matches!(unmanaged, Some(Unmanaged::Minimized | Unmanaged::Hidden))
            && policy.active_ratio.is_some()
        {
            state.fades.remove(&id);
            continue;
        }
        let eligible = match unmanaged {
            None => true,
            Some(Unmanaged::Floating) => policy.dim_floating,
            Some(Unmanaged::Minimized | Unmanaged::Hidden) => false,
        };
        let desired = match policy.active_ratio {
            Some(ratio) if has_focused && !is_focused && eligible => ratio,
            _ => 0.0,
        };
        if let Some(level) = step_window_brightness(
            id,
            &mut state.applied,
            &mut state.fades,
            desired,
            policy,
            step,
            remove_when_undimmed,
        ) {
            updates.push((id, level));
        }
    }
}

#[derive(SystemParam)]
struct DimmingSyncCheck<'w, 's> {
    config: Res<'w, Config>,
    theme: Option<Res<'w, SystemTheme>>,
    state: Res<'w, WindowDimState>,
    focused_added: Query<'w, 's, (), Added<FocusedMarker>>,
    focused_removed: RemovedComponents<'w, 's, FocusedMarker>,
    confirmed_focus: Option<Res<'w, ConfirmedTrackedFocus>>,
    unconfirmed_fallback: Option<Res<'w, UnconfirmedFallbackFocus>>,
    events: MessageReader<'w, 's, Event>,
}

fn window_dimming_needs_sync(mut check: DimmingSyncCheck) -> bool {
    let focus_removed = check.focused_removed.read().count() > 0;
    let has_events = check.events.read().count() > 0;
    let dark = check.theme.as_deref().is_some_and(|theme| theme.is_dark);
    let active = check
        .config
        .window_dim_ratio(dark)
        .is_some_and(|ratio| ratio.is_finite() && ratio != 0.0);
    if active
        || !check.state.did_startup_reset
        || !check.state.applied.is_empty()
        || !check.state.extra_applied.is_empty()
        || !check.state.fades.is_empty()
    {
        return true;
    }
    has_events
        || !check.focused_added.is_empty()
        || focus_removed
        || check
            .confirmed_focus
            .is_some_and(|c| c.0 != check.state.last_confirmed_generation)
        || check.unconfirmed_fallback.is_some_and(|f| f.0.is_some())
}

/// Reconciles per-window `WindowServer` brightness (`SLSSetWindowListBrightness`)
/// across all displays whenever focus, floating state, theme, or dimming
/// settings change, smoothly fading transitions when animations are enabled.
fn sync_window_dimming(
    windows: Query<(&Window, Option<&Unmanaged>, Has<FocusedMarker>)>,
    mut env: DimmingEnv,
) {
    let dark = env.theme.as_deref().is_some_and(|theme| theme.is_dark);
    let active_ratio = env
        .config
        .window_dim_ratio(dark)
        .filter(|ratio| ratio.is_finite() && *ratio != 0.0)
        .map(|ratio| ratio.clamp(-1.0, 1.0));
    let dim_floating = env.config.dim_floating_windows();
    let fade_duration = active_ratio.and_then(|_| {
        let duration = ease::dim_fade_duration(&env.config);
        ease::animates(duration).then_some(duration)
    });
    let step = env.animation_step.as_deref().copied().unwrap_or_default();

    let mut focus_events = Vec::new();
    for event in env.events.read() {
        if let Event::WindowFocused { window_id } = *event {
            focus_events.push(window_id);
        }
    }
    let focus_marker_changed =
        !env.focused_added.is_empty() || env.focused_removed.read().next().is_some();

    let dimming_clean_and_off = active_ratio.is_none()
        && env.state.did_startup_reset
        && env.state.applied.is_empty()
        && env.state.extra_applied.is_empty()
        && env.state.fades.is_empty();

    if dimming_clean_and_off {
        let confirmed_gen = env.confirmed_focus.as_deref().map_or(0, |c| c.0);
        let has_fallback = env
            .unconfirmed_fallback
            .as_deref()
            .is_some_and(|f| f.0.is_some());
        if focus_events.is_empty()
            && !focus_marker_changed
            && confirmed_gen == env.state.last_confirmed_generation
            && !has_fallback
        {
            return;
        }
    }

    let (focused_id, focus_changed) = update_dim_focus_tracking(&windows, &mut env, &focus_events);

    if !env.state.did_startup_reset {
        env.state.did_startup_reset = true;
        if active_ratio.is_none() {
            let ids = env.window_manager.all_window_ids();
            if !ids.is_empty() {
                let reset: Vec<(WinID, f32)> = ids.into_iter().map(|id| (id, 0.0)).collect();
                env.window_manager.dim_windows(&reset);
            }
            return;
        }
    }

    // Fast path: dimming is off and all tracked/extra brightness state is already clean,
    // while focus state above stays up to date if dimming turns on later (e.g. theme change).
    if active_ratio.is_none()
        && env.state.applied.is_empty()
        && env.state.extra_applied.is_empty()
        && env.state.fades.is_empty()
    {
        return;
    }

    let policy = DimPolicy {
        active_ratio,
        fade_duration,
        dim_floating,
        focused_id,
        force_poll: env.config.is_changed() || focus_changed,
    };
    let mut updates = Vec::new();

    reconcile_tracked_dimming(&windows, policy, step, &mut env.state, &mut updates);
    reconcile_extra_floating_dimming(
        &env.window_manager,
        policy,
        step,
        &env.live_ids,
        &mut env.state,
        &mut updates,
    );

    if policy.fade_duration.is_none() {
        env.state.fades.clear();
    }

    if !updates.is_empty() {
        env.window_manager.dim_windows(&updates);
    }
}

/// Reconciles untracked floating/PiP overlay windows (such as Chromium or
/// `PIPAgent` Picture-in-Picture windows) that are not ECS entities.
fn reconcile_extra_floating_dimming(
    window_manager: &WindowManager,
    policy: DimPolicy,
    step: AnimationStep,
    live_ids: &std::collections::HashSet<WinID>,
    state: &mut WindowDimState,
    updates: &mut Vec<(WinID, f32)>,
) {
    if let Some(ratio) = policy.active_ratio
        && policy.dim_floating
        && policy.focused_id.is_some()
    {
        let should_poll = policy.force_poll
            || state
                .last_extra_poll
                .is_none_or(|t| t.elapsed() >= EXTRA_DIM_POLL_INTERVAL);
        if should_poll {
            state.cached_extra_ids = window_manager.floating_overlay_window_ids();
            state.last_extra_poll = Some(Instant::now());
            if !state.extra_applied.is_empty() {
                let existing: std::collections::HashSet<WinID> =
                    window_manager.all_window_ids().into_iter().collect();
                let onscreen: std::collections::HashSet<WinID> = window_manager
                    .windows_on_screen()
                    .unwrap_or_default()
                    .into_iter()
                    .collect();
                let eligible: std::collections::HashSet<WinID> =
                    state.cached_extra_ids.iter().copied().collect();
                state.extra_applied.retain(|id, _| {
                    if live_ids.contains(id) {
                        return false;
                    }
                    if !existing.is_empty() && !existing.contains(id) {
                        state.fades.remove(id);
                        return false;
                    }
                    // Still onscreen but no longer elevated: undim it now.
                    if onscreen.contains(id) && !eligible.contains(id) {
                        state.fades.remove(id);
                        updates.push((*id, 0.0));
                        return false;
                    }
                    true
                });
            }
        }
        // If an untracked floating window is focused, return it to full brightness.
        if let Some(fid) = policy.focused_id
            && state.extra_applied.contains_key(&fid)
            && let Some(level) = step_window_brightness(
                fid,
                &mut state.extra_applied,
                &mut state.fades,
                0.0,
                policy,
                step,
                true,
            )
        {
            updates.push((fid, level));
        }
        for &id in &state.cached_extra_ids {
            if live_ids.contains(&id) || Some(id) == policy.focused_id {
                continue;
            }
            if let Some(level) = step_window_brightness(
                id,
                &mut state.extra_applied,
                &mut state.fades,
                ratio,
                policy,
                step,
                false,
            ) {
                updates.push((id, level));
            }
        }
        if !state.fades.is_empty() {
            state.fades.retain(|id, _| {
                live_ids.contains(id)
                    || Some(*id) == policy.focused_id
                    || state.cached_extra_ids.contains(id)
            });
        }
    } else if !state.extra_applied.is_empty() {
        for (id, _) in state.extra_applied.drain() {
            state.fades.remove(&id);
            if !live_ids.contains(&id) {
                updates.push((id, 0.0));
            }
        }
        state.cached_extra_ids.clear();
        state.last_extra_poll = None;
    }
}

#[instrument(level = Level::DEBUG, skip_all, fields(entity = ?trigger.entity))]
fn virtual_strip_activated(
    trigger: On<Add<FocusedMarker>>,
    workspaces: Query<(Entity, &LayoutStrip, Has<ActiveWorkspaceMarker>)>,
    mut commands: Commands,
) {
    let owner_strip = workspaces.into_iter().find_map(|(entity, strip, active)| {
        (strip.contains(trigger.entity) && !active).then_some(entity)
    });
    if let Some(entity) = owner_strip
        && let Ok(mut entity_commands) = commands.get_entity(entity)
    {
        entity_commands.try_insert(ActiveWorkspaceMarker);
    }
}

#[derive(SystemParam)]
struct PendingFocusChecks<'w, 's> {
    verifying: Query<'w, 's, Entity, With<VerifyFocus>>,
    focus_questions: Query<'w, 's, Entity, With<WindowFocusQuestion>>,
}

fn focus_window_trigger(
    trigger: On<FocusWindow>,
    windows: Windows,
    apps: Query<&Application>,
    checks: PendingFocusChecks,
    pending: Option<ResMut<PendingSameAppFocus>>,
    time: Res<Time>,
    mut commands: Commands,
) {
    let FocusWindow { entity, raise } = *trigger.event();
    cancel_other_verify_focus(entity, &checks.verifying, &mut commands);
    // A newer focus request supersedes any deferred OS focus confirmation so
    // an older answer cannot pull FocusedMarker back before macOS reports it.
    for question in checks.focus_questions {
        if let Ok(mut entity_commands) = commands.get_entity(question) {
            entity_commands.try_despawn();
        }
    }
    let Some(window) = windows.get(entity) else {
        return;
    };
    let Some(psn) = windows.psn_of(entity, &apps) else {
        return;
    };
    if raise {
        if pending.is_some() {
            commands.remove_resource::<PendingSameAppFocus>();
        }
        window.focus_with_raise(psn);
    } else {
        if let Some((focused_window, focused_entity)) = windows.focused()
            && let Some(focused_psn) = windows.psn_of(focused_entity, &apps)
            && focused_psn == psn
            && focused_window.id() != window.id()
        {
            // If we already deactivated a window of this app and are still
            // waiting out the delay, redirect the pending activation instead
            // of posting a bogus deactivate for an unactivated intermediate
            // window.
            if let Some(mut pending) = pending.filter(|p| p.psn == psn) {
                pending.entity = entity;
                pending.window_id = window.id();
            } else {
                focused_window.deactivate_window(focused_psn);
                commands.insert_resource(PendingSameAppFocus {
                    entity,
                    window_id: window.id(),
                    from_window_id: focused_window.id(),
                    psn,
                    due: time.elapsed() + SAME_APP_FOCUS_DELAY,
                });
            }
            return;
        }
        // Re-focusing the same target while its delayed activation is still
        // pending keeps the remaining gap after deactivate.
        if pending.as_ref().is_some_and(|p| p.entity == entity) {
            return;
        }
        if pending.is_some() {
            commands.remove_resource::<PendingSameAppFocus>();
        }
        window.focus_without_raise(psn, false);
    }
}

fn cancel_pending_same_app_focus(
    mut messages: MessageReader<Event>,
    pending: Res<PendingSameAppFocus>,
    windows: Windows,
    apps: Query<&Application>,
    mut commands: Commands,
) {
    let should_cancel = messages.read().any(|event| match event {
        Event::MouseDown { .. } => true,
        Event::ApplicationFrontSwitched { psn } => *psn != pending.psn,
        Event::WindowDestroyed {
            window_id,
            source: crate::events::DestroySource::Accessibility { .. },
        } => *window_id == pending.window_id,
        Event::WindowFocused { window_id }
            if *window_id != pending.from_window_id && *window_id != pending.window_id =>
        {
            windows
                .find(*window_id)
                .and_then(|(_, entity)| windows.psn_of(entity, &apps))
                .is_some_and(|psn| psn == pending.psn)
        }
        _ => false,
    });
    if should_cancel {
        debug!(
            "cancelling pending same-app focus for window {}",
            pending.window_id
        );
        commands.remove_resource::<PendingSameAppFocus>();
    }
}

fn complete_pending_same_app_focus(
    pending: Res<PendingSameAppFocus>,
    time: Res<Time>,
    windows: Windows,
    mut commands: Commands,
) {
    if time.elapsed() < pending.due {
        return;
    }
    commands.remove_resource::<PendingSameAppFocus>();
    if let Some((window, _, unmanaged)) = windows.get_managed(pending.entity)
        && !matches!(unmanaged, Some(Unmanaged::Minimized | Unmanaged::Hidden))
    {
        window.focus_without_raise(pending.psn, true);
    }
}

fn promote_floating_layer_trigger(
    trigger: On<PromoteFloatingLayer>,
    active_strip: Query<&LayoutStrip, With<ActiveWorkspaceMarker>>,
    mut focus_history: ResMut<FocusHistory>,
) {
    let Some(workspace_id) = trigger
        .event()
        .0
        .or_else(|| active_strip.single().ok().map(LayoutStrip::id))
    else {
        return;
    };
    if !focus_history.floating_front(workspace_id) {
        focus_history.set_floating_front(workspace_id, true);
    }
}

type ActiveStripPlacement<'w, 's> = Query<
    'w,
    's,
    (
        &'static LayoutStrip,
        &'static Position,
        Option<&'static RepositionMarker>,
        &'static ChildOf,
    ),
    With<ActiveWorkspaceMarker>,
>;

fn raise_window_trigger(
    trigger: On<RaiseWindow>,
    windows: Windows,
    active_strip: ActiveStripPlacement,
    displays: DisplayViewports,
    focus_history: Res<FocusHistory>,
    window_manager: Res<WindowManager>,
    config: Res<Config>,
) {
    let RaiseWindow { entity, with_strip } = *trigger.event();

    let Some(window) = windows.get(entity) else {
        return;
    };

    if with_strip
        && let Ok((strip, strip_position, strip_reposition, child)) = active_strip.single()
    {
        let strip_target = strip_reposition.map_or(strip_position.0, |target| target.0);
        if let Ok((display, dock)) = displays.get(child.parent()) {
            let display_bounds = display.bounds();
            let viewport = display.actual_display_bounds(dock, &config);

            // Project each visible strip window's frame from `strip_target + LayoutPosition`
            // so sibling raises stay accurate during animations, and skip parked members of
            // full-height/tabbed stacks so only each column's active tab is raised.
            for column in strip.columns() {
                let members: Vec<Entity> = if strip.column_is_full_height_stack(column, &config) {
                    focus_history.last_focused_in(column).into_iter().collect()
                } else {
                    column.window_iter().collect()
                };
                for member in members {
                    if member == entity {
                        continue;
                    }
                    let Some(win) = windows.get(member) else {
                        continue;
                    };
                    let Some(layout_pos) = windows.layout_position(member) else {
                        continue;
                    };
                    let Some(size) = windows.moving_frame(member).map(|frame| frame.size()) else {
                        continue;
                    };
                    let origin = strip_target + layout_pos.0;
                    let frame = IRect::from_corners(origin, origin + size);
                    if viewport.intersect(frame).width() > 50 {
                        win.raise_without_focus();
                    }
                }
            }

            // Raising the strip buried the floats, which a workspace switch would
            // otherwise leave behind every tile. They go back over the other
            // tiles, still under the focused window, unless the workspace has
            // sent them behind on purpose.
            let workspace_id = strip.id();
            if focus_history.floating_front(workspace_id) {
                visible_floating_entities(&windows, &window_manager, workspace_id, display_bounds)
                    .into_iter()
                    .filter(|&float| float != entity && !strip.contains(float))
                    .filter_map(|float| windows.get(float))
                    .for_each(|float| float.raise_without_focus());
            }
        }
    }

    // Raise the focused window last, because raised windows get OS focus events.
    window.raise_without_focus();
}

/// The windows that gained or lost focus.
#[derive(SystemParam)]
struct FocusChanges<'w, 's> {
    gained: Query<'w, 's, Entity, Added<FocusedMarker>>,
    lost: RemovedComponents<'w, 's, FocusedMarker>,
}

impl FocusChanges<'_, '_> {
    fn read(&mut self) -> Vec<Entity> {
        self.gained.iter().chain(self.lost.read()).collect()
    }
}

fn overlapping_stacks_need_ordering(
    mut changes: FocusChanges,
    strips: Query<(), (Changed<LayoutStrip>, With<ActiveWorkspaceMarker>)>,
    wait: Res<StackOrderWait>,
) -> bool {
    let lost = changes.lost.read().count() > 0;
    !changes.gained.is_empty() || lost || !strips.is_empty() || wait.0.is_some()
}

/// How long an overlapping stack waits for the window server to show the
/// focused window in front before it is ordered anyway.
const STACK_ORDER_WAIT: Duration = Duration::from_millis(500);

/// Until when overlapping stacks wait for the focused window to show in front,
/// if any stack waits.
#[derive(Default, Resource)]
struct StackOrderWait(Option<Duration>);

/// The window most recently explicitly selected in each stack, kept in front of
/// its stack mates after focus leaves the stack. Cleared on restart (never
/// persisted) and whenever the retained member leaves its stack.
#[derive(Default, Resource)]
struct RetainedStackSelection {
    seq: u64,
    members: EntityHashMap<u64>,
}

impl RetainedStackSelection {
    fn select(&mut self, entity: Entity, items: &[StackItem]) {
        for item in items {
            for member in item.window_iter() {
                self.members.remove(&member);
            }
        }
        self.seq += 1;
        self.members.insert(entity, self.seq);
    }

    fn front_in(&self, items: &[StackItem]) -> Option<Entity> {
        items
            .iter()
            .flat_map(StackItem::window_iter)
            .filter_map(|entity| Some((entity, *self.members.get(&entity)?)))
            .max_by_key(|(_, seq)| *seq)
            .map(|(entity, _)| entity)
    }

    fn prune_outside_stacks(
        &mut self,
        strips: &Query<(Ref<LayoutStrip>, Has<ActiveWorkspaceMarker>)>,
    ) {
        self.members.retain(|entity, _| {
            strips.iter().any(|(strip, _)| {
                strip.columns().any(|column| {
                    matches!(
                        column,
                        Column::Stack(items) if items.iter().any(|item| item.contains(*entity))
                    )
                })
            })
        });
    }
}

fn overlapping_stack_order(
    items: &[StackItem],
    front: Option<Entity>,
    shown: impl Fn(&StackItem) -> Option<Entity>,
) -> Vec<Entity> {
    let mut order = items.iter().filter_map(shown).collect::<Vec<_>>();
    if let Some(front_entity) = front
        && let Some(front_item) = items.iter().find(|item| item.contains(front_entity))
        && let Some(index) = order.iter().position(|entity| front_item.contains(*entity))
    {
        let front_window = order.remove(index);
        order.push(front_window);
    }
    order
}

/// Orders overlapping stacks so each lower window sits in front of the window
/// above it, while keeping the focused or last-selected window of each stack in
/// front of its stack mates after focus leaves the stack. Runs when focus enters
/// or leaves a stacked window and when a strip's layout changes.
///
/// `AXRaise` puts a window of an app in the background just below the
/// frontmost app's focused window. macOS shows the focused window in front a
/// moment after the engine focuses it, so a stack waits, each frame and for at most [`STACK_ORDER_WAIT`], until the
/// window server shows the focused window in front of the stack. While an app
/// with no windows is frontmost, such as Finder, raises go below the previous
/// app's window instead, so a stack keeps its order until focus moves to a
/// window.
///
/// `applied` holds the order last given to each overlapping stack, back to
/// front. A stack already in the order it needs is not raised again. Raising
/// can move an app's focus and emit focus notifications, so raising an
/// ordered stack again on each of them would never settle.
#[derive(SystemParam)]
struct StackOrderEnv<'w, 's> {
    window_manager: Res<'w, WindowManager>,
    config: Res<'w, Config>,
    retained: ResMut<'w, RetainedStackSelection>,
    wait: ResMut<'w, StackOrderWait>,
    time: Res<'w, Time>,
    applied: Local<'s, Vec<Vec<Entity>>>,
}

type StackWindows<'w, 's> = Query<
    'w,
    's,
    (
        &'static Window,
        &'static LayoutPosition,
        &'static Bounds,
        &'static ChildOf,
    ),
>;

struct StackOrderInputs {
    touched: Vec<Entity>,
    focus: Option<Entity>,
    now: Duration,
    waited: Option<Duration>,
    until: Option<Duration>,
}

fn collect_stack_raises(
    strips: &Query<(Ref<LayoutStrip>, Has<ActiveWorkspaceMarker>)>,
    windows: &StackWindows,
    inputs: &StackOrderInputs,
    env: &mut StackOrderEnv,
) -> Vec<Entity> {
    let waited_long_enough = inputs.until.is_some_and(|until| inputs.now >= until);
    let frame = |entity| {
        windows
            .get(entity)
            .ok()
            .map(|(_, position, bounds, _)| IRect::from_corners(position.0, position.0 + bounds.0))
    };
    // A native tab group shows one tab, and raising a background tab would
    // switch to it.
    let shown = |item: &StackItem| match item {
        StackItem::Single(entity) => Some(*entity),
        StackItem::Tabs(tabs) => tabs.iter().copied().find(|entity| {
            windows.get(*entity).is_ok_and(|(window, _, _, _)| {
                matches!(env.window_manager.window_ordered_in(window.id()), Ok(true))
            })
        }),
    };
    let front_to_back = std::cell::OnceCell::new();
    let shows_in_front = |entity: Entity, others: &[Entity]| {
        let z = front_to_back
            .get_or_init(|| env.window_manager.windows_on_screen().unwrap_or_default());
        let pos = |e| {
            windows
                .get(e)
                .ok()
                .and_then(|(w, ..)| z.iter().position(|id| *id == w.id()))
        };
        pos(entity).is_none_or(|own| {
            others
                .iter()
                .filter(|o| **o != entity)
                .all(|o| pos(*o).is_none_or(|p| own < p))
        })
    };

    let mut back_to_front = vec![];
    for (strip, active) in strips {
        if !active {
            continue;
        }
        for column in strip.columns() {
            let Column::Stack(items) = column else {
                continue;
            };
            let affected = strip.is_changed()
                || inputs.waited.is_some()
                || inputs
                    .touched
                    .iter()
                    .any(|entity| items.iter().any(|item| item.contains(*entity)));
            if !affected {
                continue;
            }
            let front = inputs
                .focus
                .filter(|entity| items.iter().any(|item| item.contains(*entity)))
                .or_else(|| env.retained.front_in(items));
            let tops = items.iter().filter_map(StackItem::top).collect::<Vec<_>>();
            let full_height = strip.column_is_full_height_stack(column, &env.config);
            let order = (!full_height && stack_overlaps(&tops, &frame))
                .then(|| overlapping_stack_order(items, front, shown));
            let waiting = !waited_long_enough
                && inputs
                    .focus
                    .zip(order.as_ref())
                    .is_some_and(|(focus, order)| !shows_in_front(focus, order));
            if !waiting
                && order
                    .as_ref()
                    .is_some_and(|order| env.applied.contains(order))
            {
                continue;
            }
            env.applied.retain(|order| {
                !order
                    .iter()
                    .any(|entity| items.iter().any(|item| item.contains(*entity)))
            });
            if waiting {
                env.wait.0 = Some(inputs.until.unwrap_or(inputs.now + STACK_ORDER_WAIT));
                continue;
            }
            if let Some(order) = order {
                back_to_front.extend(order.iter().copied());
                env.applied.push(order);
            }
        }
    }
    back_to_front
}

#[instrument(level = Level::DEBUG, skip_all)]
fn order_overlapping_stacks(
    mut changes: FocusChanges,
    strips: Query<(Ref<LayoutStrip>, Has<ActiveWorkspaceMarker>)>,
    windows: StackWindows,
    apps: Query<&Application>,
    focused: Query<Entity, With<FocusedMarker>>,
    mut env: StackOrderEnv,
) {
    let touched = changes.read();
    let now = env.time.elapsed();
    let waited = env.wait.0.take();
    // A focus change waits afresh.
    let until = waited.filter(|_| touched.is_empty());
    let focus = focused.iter().next();
    // Prune retained members that are no longer in any stack (closed,
    // unstacked, dragged out, floated, or maximized).
    env.retained.prune_outside_stacks(&strips);

    let inputs = StackOrderInputs {
        touched,
        focus,
        now,
        waited,
        until,
    };
    let back_to_front = collect_stack_raises(&strips, &windows, &inputs, &mut env);
    // Forget windows that are gone.
    env.applied
        .retain(|order| order.iter().all(|entity| windows.contains(*entity)));
    if back_to_front.is_empty() {
        return;
    }

    let frontmost = |entity: Entity| {
        windows
            .get(entity)
            .is_ok_and(|(_, _, _, app)| apps.get(app.parent()).is_ok_and(|app| app.is_frontmost()))
    };
    // The focused window last, because a raised window can take its app's
    // focus.
    let raises = back_to_front
        .into_iter()
        .filter(|entity| Some(*entity) != focus)
        .chain(focus)
        .filter_map(|entity| {
            let (window, _, _, _) = windows.get(entity).ok()?;
            Some((window, frontmost(entity)))
        })
        .collect::<Vec<_>>();
    raise_in_order(&raises, &env.window_manager);
}

/// How long a raised window gets to show where it was raised to.
const RAISE_SHOWN_TIMEOUT: Duration = Duration::from_millis(50);

/// Raises `raises` back to front, each paired with whether its app is
/// frontmost. `AXRaise` returns before an app in the background reorders its
/// window, so raises sent to several apps at once reach the window server in
/// any order. Each window is raised only when the window server does not
/// already show it in front of the earlier entries, and the next waits until
/// it does, or until [`RAISE_SHOWN_TIMEOUT`] passes. A raise that would not
/// move its window could not be seen to land, and could land after a later
/// one. When the focused window is included, it must be last.
fn raise_in_order(raises: &[(&Window, bool)], window_manager: &WindowManager) {
    let in_front = |index: usize| {
        let Some(front_to_back) = window_manager.windows_on_screen() else {
            return true;
        };
        let position = |window: &Window| front_to_back.iter().position(|id| *id == window.id());
        let (window, _) = raises[index];
        let Some(own) = position(window) else {
            return true;
        };
        raises[..index]
            .iter()
            .all(|(other, _)| position(other).is_none_or(|other| own < other))
    };
    let focused = raises.len().saturating_sub(1);
    for (index, (_, frontmost)) in raises.iter().enumerate() {
        // Raising a window of the frontmost app can take that app's focus.
        // The focused window goes back in front before the next raise, because
        // a background app's window lands just below it.
        let restore_focus = (*frontmost && index < focused && raises[focused].1).then_some(focused);
        for index in std::iter::once(index).chain(restore_focus) {
            if in_front(index) {
                continue;
            }
            let (window, _) = raises[index];
            window.raise_without_focus();
            let deadline = Instant::now() + RAISE_SHOWN_TIMEOUT;
            while !in_front(index) {
                if Instant::now() >= deadline {
                    debug!("window {} did not show where it was raised to", window.id());
                    break;
                }
                #[expect(
                    clippy::disallowed_methods,
                    reason = "bounded 50ms SkyLight z-order settle poll after AXRaise"
                )]
                thread::sleep(Duration::from_millis(1));
            }
        }
    }
}

/// Whether any window of a stack, given top to bottom, starts above the
/// bottom of the window over it.
fn stack_overlaps<F>(tops: &[Entity], frame: &F) -> bool
where
    F: Fn(Entity) -> Option<IRect>,
{
    tops.windows(2).any(|pair| {
        frame(pair[0])
            .zip(frame(pair[1]))
            .is_some_and(|(upper, lower)| lower.min.y < upper.max.y)
    })
}

#[instrument(level = Level::DEBUG, skip_all)]
fn recover_lost_focus(
    windows: Windows,
    active_workspace: Query<&LayoutStrip, With<ActiveWorkspaceMarker>>,
    mut commands: Commands,
) {
    if windows.focused().is_some() {
        return;
    }
    if let Ok(strip) = active_workspace
        .single()
        .inspect_err(|err| error!("Unable to get current workspace: {err}"))
        && let Some(entity) = strip.first().ok().and_then(crate::ecs::layout::Column::top)
    {
        error!("Lost focus marker, recovering!");
        commands.focus_entity(entity, false);
    }
}

pub(super) fn stray_focus_observer(
    trigger: On<Add<Window>>,
    focus_events: Populated<(Entity, &StrayFocusEvent)>,
    windows: Windows,
    mut commands: Commands,
) {
    let entity = trigger.event().entity;
    let Some(window_id) = windows.get(entity).map(|window| window.id()) else {
        return;
    };

    focus_events
        .iter()
        .filter(|(_, stray_focus)| stray_focus.0 == window_id)
        .for_each(|(timeout_entity, _)| {
            debug!("Re-queueing lost focus event for window id {window_id}.");
            commands.trigger(SendMessageTrigger(Event::WindowFocused { window_id }));
            if let Ok(mut entity_commands) = commands.get_entity(timeout_entity) {
                entity_commands.try_despawn();
            }
        });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::manager::app::MockApplicationApi;
    use crate::manager::{Answer, MockWindowApi};
    use crate::platform::WinID;
    use crate::test_support::{prop_multiplier, prop_seed};
    use bevy::ecs::system::IntoSystem as _;
    use bevy::ecs::world::World;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicI32, Ordering};
    #[test]
    fn overlapping_order_stays_idle_without_changes() {
        let mut harness = crate::tests::TestHarness::new().with_windows(1);
        harness.run(vec![Event::MenuOpened { window_id: 0 }]);
        harness.advance(Duration::from_secs(2));
        let system_type = order_overlapping_stacks.system_type_id();
        let last_run = |world: &World| {
            world
                .resource::<bevy::ecs::schedule::Schedules>()
                .get(PostUpdate)
                .unwrap()
                .systems()
                .unwrap()
                .find(|(_, system)| system.system_type() == system_type)
                .unwrap()
                .1
                .get_last_run()
        };
        let before = last_run(harness.world());
        harness.advance(Duration::from_millis(200));
        assert_eq!(last_run(harness.world()), before);
    }

    fn spawn_app(world: &mut World, frontmost: bool, focused_id: WinID) -> Entity {
        let mut api = MockApplicationApi::new();
        api.expect_is_frontmost().returning(move || frontmost);
        api.expect_focused_window_id()
            .returning(move || Ok(focused_id));
        api.expect_ask_focused_window_id()
            .returning(move || Answer::ready(Ok(focused_id)));
        world.spawn(Application::new(Box::new(api))).id()
    }

    /// An app whose focused window the test can change between frames.
    fn spawn_app_with_focus(world: &mut World, focused_id: Arc<AtomicI32>) -> Entity {
        let mut api = MockApplicationApi::new();
        api.expect_is_frontmost().returning(|| true);
        let answered = focused_id.clone();
        api.expect_focused_window_id()
            .returning(move || Ok(focused_id.load(Ordering::SeqCst)));
        api.expect_ask_focused_window_id()
            .returning(move || Answer::ready(Ok(answered.load(Ordering::SeqCst))));
        world.spawn(Application::new(Box::new(api))).id()
    }

    /// Lets the verify timer run out again, as the next frames would.
    fn expire_verify_timer(world: &mut World, entity: Entity) {
        let mut timeout = world.get_mut::<Timeout>(entity).expect("verify timer");
        let remaining = timeout.timer.remaining();
        timeout.timer.tick(remaining);
    }

    /// Two windows of one app side by side in a strip, the target asked for focus.
    fn two_columns_verifying(world: &mut World, app: Entity) -> (Entity, Entity) {
        world.init_resource::<Messages<PageFocusConfirmed>>();
        let target = spawn_window(world, app, 1);
        let actual = spawn_window(world, app, 2);
        // Move actual so it does not share a frame with target (not a tab group).
        world
            .entity_mut(actual)
            .insert(Position(bevy::math::IVec2::new(800, 0)));
        let mut strip = LayoutStrip::default();
        strip.append(target);
        strip.append(actual);
        world.spawn(strip);
        world.entity_mut(target).insert((
            FocusedMarker,
            VerifyFocus::default(),
            expired_verify_timeout(),
        ));
        (target, actual)
    }

    fn in_strip(world: &mut World, entity: Entity) -> bool {
        let mut strips = world.query::<&LayoutStrip>();
        strips.single(world).expect("one strip").contains(entity)
    }

    fn spawn_window(world: &mut World, app: Entity, id: WinID) -> Entity {
        let mut api = MockWindowApi::new();
        api.expect_id().returning(move || id);
        world
            .spawn((
                Window::new(Box::new(api)),
                Position(bevy::math::IVec2::ZERO),
                Bounds(bevy::math::IVec2::new(800, 600)),
                ChildOf(app),
            ))
            .id()
    }

    fn expired_verify_timeout() -> Timeout {
        let mut timeout = Timeout::for_component::<VerifyFocus>(VERIFY_FOCUS_TIMEOUT);
        timeout.timer.tick(VERIFY_FOCUS_TIMEOUT);
        timeout
    }

    #[test]
    fn record_and_read_per_tier() {
        let mut world = World::new();
        let managed = world.spawn(()).id();
        let floating = world.spawn(()).id();
        let mut history = FocusHistory::default();

        history.record(1, managed, None);
        history.record(1, floating, Some(&Unmanaged::Floating));

        assert_eq!(history.last_managed(1), Some(managed));
        assert_eq!(history.last_floating(1), Some(floating));
    }

    fn visit_entities(count: usize) -> Vec<Entity> {
        let mut world = World::new();
        (0..count).map(|_| world.spawn(()).id()).collect()
    }

    fn landed(history: &mut VisitHistory, back: bool) -> Option<Entity> {
        let current = history.entries().0.get(history.entries().1).copied();
        let target = history.step(back, current, |_| true)?;
        history.visit(target);
        Some(target)
    }

    #[test]
    fn visits_step_back_and_forward() {
        let [a, b, c] = visit_entities(3)[..] else {
            unreachable!()
        };
        let mut history = VisitHistory::default();
        for entity in [a, b, b, c] {
            history.visit(entity);
        }
        assert_eq!(history.entries(), (&[a, b, c][..], 2));

        assert_eq!(landed(&mut history, true), Some(b));
        assert_eq!(landed(&mut history, true), Some(a));
        assert_eq!(landed(&mut history, true), None, "no-op at the start");
        assert_eq!(landed(&mut history, false), Some(b));
        assert_eq!(landed(&mut history, false), Some(c));
        assert_eq!(landed(&mut history, false), None, "no-op at the end");
        assert_eq!(history.entries(), (&[a, b, c][..], 2));
    }

    #[test]
    fn visits_late_focus_of_an_intermediate_step_keeps_forward() {
        let [a, b, c] = visit_entities(3)[..] else {
            unreachable!()
        };
        let mut history = VisitHistory::default();
        for entity in [a, b, c] {
            history.visit(entity);
        }
        // Two quick Back presses in separate frames, then both focus changes arrive.
        assert_eq!(history.step(true, Some(c), |_| true), Some(b));
        history.finish_step_batch(b, Some(c), &[]);
        assert_eq!(history.step(true, Some(b), |_| true), Some(a));
        history.finish_step_batch(a, Some(b), &[]);
        history.visit(b);
        history.visit(a);
        assert_eq!(history.entries(), (&[a, b, c][..], 0));
    }

    #[test]
    fn visits_back_then_forward_in_one_batch_does_not_ignore_later_click() {
        let [a, b, c] = visit_entities(3)[..] else {
            unreachable!()
        };
        let mut history = VisitHistory::default();
        for entity in [a, b, c] {
            history.visit(entity);
        }
        assert_eq!(history.step(true, Some(c), |_| true), Some(b));
        assert_eq!(history.step(false, Some(b), |_| true), Some(c));
        history.finish_step_batch(c, Some(c), &[]);
        // Clicking B later must be recorded, not swallowed as an in-flight step.
        history.visit(b);
        assert_eq!(history.entries(), (&[a, b, c, b][..], 3));
        assert_eq!(history.step(true, Some(b), |_| true), Some(c));
    }

    #[test]
    fn visits_focus_then_back_in_one_batch_returns_to_previous_and_ignores_same_frame_echo() {
        let [a, b, c, d] = visit_entities(4)[..] else {
            unreachable!()
        };
        let mut history = VisitHistory::default();
        for entity in [a, b, c] {
            history.visit(entity);
        }
        history.visit(d);
        assert_eq!(history.step(true, Some(d), |_| true), Some(c));
        history.finish_step_batch(c, Some(c), &[d]);
        // Same-frame on_focus_gained(d) must not overwrite the step back to c.
        history.visit(d);
        assert_eq!(history.entries(), (&[a, b, c, d][..], 2));
    }

    #[test]
    fn visits_dropped_same_frame_batch_suppression_clears_for_later_click() {
        let [a, b, c, d] = visit_entities(4)[..] else {
            unreachable!()
        };
        let mut history = VisitHistory::default();
        for entity in [a, b, c] {
            history.visit(entity);
        }
        history.visit(d);
        assert_eq!(history.step(true, Some(d), |_| true), Some(c));
        history.finish_step_batch(c, Some(c), &[d]);
        // Same-frame notification dropped before reaching VisitHistory::visit;
        // PostUpdateSet::Bookkeeping clears single-frame batch suppression.
        history.clear_batch_suppressed();
        // A later genuine click on D must record D and step back to C.
        history.visit(d);
        assert_eq!(history.entries(), (&[a, b, c, d][..], 3));
        assert_eq!(history.step(true, Some(d), |_| true), Some(c));
    }

    #[test]
    fn visits_new_focus_after_back_discards_forward() {
        let [a, b, c, d] = visit_entities(4)[..] else {
            unreachable!()
        };
        let mut history = VisitHistory::default();
        for entity in [a, b, c] {
            history.visit(entity);
        }
        assert_eq!(landed(&mut history, true), Some(b));
        history.visit(d);
        assert_eq!(history.entries(), (&[a, b, d][..], 2));
        assert_eq!(landed(&mut history, false), None);
    }

    #[test]
    fn visits_skip_unavailable_and_current_windows() {
        let [a, b, c] = visit_entities(3)[..] else {
            unreachable!()
        };
        let mut history = VisitHistory::default();
        for entity in [a, b, a, c] {
            history.visit(entity);
        }
        // `b` is unavailable, and the `a` behind it is skipped when `a` is current.
        assert_eq!(history.step(true, Some(c), |e| e != b), Some(a));
        assert_eq!(history.step(true, Some(a), |e| e != b), None);
        assert_eq!(history.entries().1, 2);
    }

    #[test]
    fn visits_forget_merges_neighbours_and_keeps_cursor() {
        let [a, b, c] = visit_entities(3)[..] else {
            unreachable!()
        };
        let mut history = VisitHistory::default();
        for entity in [a, b, a, c] {
            history.visit(entity);
        }
        assert_eq!(landed(&mut history, true), Some(a));
        history.forget(b);
        assert_eq!(history.entries(), (&[a, c][..], 0));
        history.forget(a);
        assert_eq!(history.entries(), (&[c][..], 0));
        history.forget(c);
        assert_eq!(history.entries(), (&[][..], 0));
        assert_eq!(landed(&mut history, true), None);
    }

    #[test]
    fn visits_are_capped() {
        let entities = visit_entities(VISIT_HISTORY_CAP + 5);
        let mut history = VisitHistory::default();
        for &entity in &entities {
            history.visit(entity);
        }
        let (visits, cursor) = history.entries();
        assert_eq!(visits, &entities[5..]);
        assert_eq!(cursor, VISIT_HISTORY_CAP - 1);
        for _ in 1..VISIT_HISTORY_CAP {
            assert!(landed(&mut history, true).is_some());
        }
        assert_eq!(landed(&mut history, true), None);
        assert_eq!(history.entries().0[0], entities[5]);
    }

    #[test]
    fn visits_forgetting_active_step_target_clears_orphaned_intermediate_stepping() {
        let [d, a, b, c] = visit_entities(4)[..] else {
            unreachable!()
        };
        let mut history = VisitHistory::default();
        for entity in [d, a, b, c] {
            history.visit(entity);
        }
        // Two quick Back steps: C -> B -> A, neither settled yet.
        assert_eq!(history.step(true, Some(c), |_| true), Some(b));
        history.finish_step_batch(b, Some(c), &[]);
        assert_eq!(history.step(true, Some(b), |_| true), Some(a));
        history.finish_step_batch(a, Some(b), &[]);
        // Active target A closes before landing: cursor moves to D, and B must
        // not remain trapped in `stepping`.
        history.forget(a);
        assert_eq!(history.entries(), (&[d, b, c][..], 0));
        // A later genuine click on B must be recorded and truncate forward C.
        history.visit(b);
        assert_eq!(history.entries(), (&[d, b][..], 1));
    }

    fn assert_visit_history_invariants(history: &VisitHistory, seed: u64, step: usize) {
        let (entries, cursor) = history.entries();
        assert!(
            entries.len() <= VISIT_HISTORY_CAP,
            "seed={seed} step={step}: history exceeded cap"
        );
        if entries.is_empty() {
            assert_eq!(
                cursor, 0,
                "seed={seed} step={step}: non-zero cursor on empty"
            );
        } else {
            assert!(
                cursor < entries.len(),
                "seed={seed} step={step}: cursor {cursor} out of bounds for len {}",
                entries.len()
            );
        }
        for pair in entries.windows(2) {
            assert_ne!(
                pair[0], pair[1],
                "seed={seed} step={step}: consecutive duplicate in VisitHistory: {entries:?}"
            );
        }
    }

    #[test]
    fn prop_visit_history_multi_step_forget_and_click_invariants() {
        let multiplier = prop_multiplier();
        let pool = visit_entities(10);
        let mut state: u64 = 0x5649_5349_5401 ^ prop_seed();
        let mut next_u64 = || {
            state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
            let mut z = state;
            z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
            z ^ (z >> 31)
        };

        for seed in 0..(120 * multiplier) {
            let mut history = VisitHistory::default();
            let mut focused: Option<Entity> = None;

            for step in 0..80 {
                let pick = pool[usize::try_from(next_u64() % 10).unwrap()];
                match next_u64() % 8 {
                    0 | 1 => {
                        history.visit(pick);
                        focused = Some(pick);
                    }
                    2 | 3 => {
                        let back = (next_u64() & 1) == 0;
                        let blocked = pool[usize::try_from(next_u64() % 10).unwrap()];
                        if let Some(target) = history.step(back, focused, |e| e != blocked) {
                            let batch_visited = if (next_u64() % 4) == 0 {
                                vec![pick]
                            } else {
                                Vec::new()
                            };
                            history.finish_step_batch(target, focused, &batch_visited);
                            if (next_u64() & 1) == 0 {
                                history.visit(target);
                                focused = Some(target);
                            }
                        }
                    }
                    4 => history.clear_batch_suppressed(),
                    5 => {
                        history.clear_stepping();
                        history.clear_batch_suppressed();
                        history.visit(pick);
                        focused = Some(pick);
                        let (entries, cursor) = history.entries();
                        assert_eq!(
                            entries.get(cursor).copied(),
                            Some(pick),
                            "seed={seed} step={step}: genuine click after clear_stepping was swallowed"
                        );
                    }
                    6 => {
                        let was_cursor_target = {
                            let (entries, cursor) = history.entries();
                            entries.get(cursor).copied() == Some(pick)
                        };
                        history.forget(pick);
                        if focused == Some(pick) {
                            focused = None;
                        }
                        if was_cursor_target {
                            assert!(
                                history.stepping.is_empty(),
                                "seed={seed} step={step}: forgetting active step target left stale stepping"
                            );
                        }
                    }
                    _ => {
                        let saved = history.cursor();
                        let _ = history.step(true, focused, |_| true);
                        history.restore_cursor(saved);
                        history.clear_stepping();
                    }
                }
                assert_visit_history_invariants(&history, seed, step);
            }
        }
    }

    #[test]
    fn record_ignores_minimized_and_hidden() {
        let mut world = World::new();
        let entity = world.spawn(()).id();
        let mut history = FocusHistory::default();

        history.record(1, entity, Some(&Unmanaged::Minimized));
        history.record(1, entity, Some(&Unmanaged::Hidden));

        assert_eq!(history.last_managed(1), None);
        assert_eq!(history.last_floating(1), None);
    }

    #[test]
    fn per_workspace_isolation() {
        let mut world = World::new();
        let a = world.spawn(()).id();
        let b = world.spawn(()).id();
        let mut history = FocusHistory::default();

        history.record(1, a, None);
        history.record(2, b, None);

        assert_eq!(history.last_managed(1), Some(a));
        assert_eq!(history.last_managed(2), Some(b));
    }

    #[test]
    fn forget_clears_entity_across_workspaces() {
        let mut world = World::new();
        let target = world.spawn(()).id();
        let other = world.spawn(()).id();
        let mut history = FocusHistory::default();

        history.record(1, target, None);
        history.record(2, target, Some(&Unmanaged::Floating));
        history.record(2, other, None);

        history.forget(target);

        assert_eq!(history.last_managed(1), None);
        assert_eq!(history.last_floating(2), None);
        assert_eq!(history.last_managed(2), Some(other));
    }

    #[test]
    fn last_focused_in_prefers_the_most_recent_window_then_the_top() {
        use crate::ecs::layout::StackItem;

        let mut world = World::new();
        let top = world.spawn(()).id();
        let bottom = world.spawn(()).id();
        let column = Column::Stack(vec![StackItem::Single(top), StackItem::Single(bottom)]);
        let mut history = FocusHistory::default();

        assert_eq!(history.last_focused_in(&column), Some(top));

        history.record(1, top, None);
        history.record(2, bottom, None);
        assert_eq!(history.last_focused_in(&column), Some(bottom));

        history.record(1, top, Some(&Unmanaged::Floating));
        assert_eq!(
            history.last_focused_in(&column),
            Some(bottom),
            "focus while floating does not count as focus in the column"
        );

        history.forget(bottom);
        assert_eq!(history.last_focused_in(&column), Some(top));
    }

    #[test]
    fn forget_workspace_drops_entry() {
        let mut world = World::new();
        let entity = world.spawn(()).id();
        let mut history = FocusHistory::default();

        history.record(1, entity, None);
        history.forget_workspace(1);

        assert_eq!(history.last_managed(1), None);
    }

    #[test]
    fn forget_clears_confirmed_entity() {
        let mut world = World::new();
        let entity = world.spawn(()).id();
        let mut history = FocusHistory::default();

        history.record(1, entity, None);
        assert_eq!(history.confirmed(), Some(entity));

        history.forget(entity);
        assert_eq!(history.confirmed(), None);
    }

    /// Native tabs share a slot: the app answering with a sibling of the tab
    /// group is it doing what was asked, so the requested window must keep its
    /// place in the layout.
    #[test]
    fn focus_landing_on_a_tab_sibling_is_not_a_rejection() {
        let mut world = World::new();
        world.init_resource::<Messages<PageFocusConfirmed>>();
        let app = spawn_app(&mut world, true, 2);
        let target = spawn_window(&mut world, app, 1);
        let sibling = spawn_window(&mut world, app, 2);

        let mut strip = LayoutStrip::default();
        strip.append(target);
        strip
            .convert_to_tabs(target, sibling)
            .expect("target is in the strip");
        world.spawn(strip);

        world.entity_mut(target).insert((
            FocusedMarker,
            VerifyFocus::default(),
            expired_verify_timeout(),
        ));

        let system_id = world.register_system(detect_focus_rejection);
        world
            .run_system(system_id)
            .expect("detect_focus_rejection runs");

        assert!(
            world.get::<Unmanaged>(target).is_none(),
            "a tab sibling taking the focus must not float the requested tab"
        );
        let confirmed: Vec<Entity> = world
            .resource::<Messages<PageFocusConfirmed>>()
            .iter_current_update_messages()
            .map(|msg| msg.0)
            .collect();
        assert_eq!(
            confirmed,
            vec![target],
            "tab sibling focus must confirm page focus for the requested tab"
        );
        let mut strips = world.query::<&LayoutStrip>();
        assert!(
            strips.single(&world).expect("one strip").contains(target),
            "and must not take it out of the layout"
        );
    }

    /// An app that is still busy when the first wait ends reports the window it
    /// had focused before. That is not a refusal yet: the request is repeated
    /// and the window keeps its place in the layout.
    #[test]
    fn a_slow_app_is_asked_again_instead_of_floating_the_window() {
        let mut world = World::new();
        let asked = Arc::new(AtomicI32::new(0));
        let counter = asked.clone();
        world.add_observer(move |trigger: On<FocusWindow>| {
            assert!(trigger.event().raise);
            counter.fetch_add(1, Ordering::SeqCst);
        });
        let app = spawn_app(&mut world, true, 2);
        let (target, _) = two_columns_verifying(&mut world, app);

        let system_id = world.register_system(detect_focus_rejection);
        _ = world.run_system(system_id);

        assert!(world.get::<Unmanaged>(target).is_none());
        assert!(in_strip(&mut world, target));
        assert_eq!(asked.load(Ordering::SeqCst), 1, "focus is requested again");
        assert!(
            world
                .get::<VerifyFocus>(target)
                .is_some_and(|v| v.asked_again)
        );
        let timeout = world.get::<Timeout>(target).expect("still verifying");
        assert_eq!(timeout.timer.remaining(), VERIFY_FOCUS_AGAIN_TIMEOUT);
    }

    /// The case from the field: a browser playing video answers late, then
    /// focuses the requested window. It must stay tiled.
    #[test]
    fn a_slow_app_that_answers_late_keeps_the_window_tiled() {
        let mut world = World::new();
        let focused = Arc::new(AtomicI32::new(2));
        let app = spawn_app_with_focus(&mut world, focused.clone());
        let (target, _) = two_columns_verifying(&mut world, app);
        let system_id = world.register_system(detect_focus_rejection);

        _ = world.run_system(system_id);
        focused.store(1, Ordering::SeqCst);
        expire_verify_timer(&mut world, target);
        _ = world.run_system(system_id);

        assert!(world.get::<Unmanaged>(target).is_none());
        assert!(in_strip(&mut world, target));
    }

    /// Runs the detector and the timer system in their production order, one
    /// frame after `ms` milliseconds.
    fn run_frame(world: &mut World, schedule: &mut bevy::ecs::schedule::Schedule, ms: u64) {
        world
            .resource_mut::<bevy::time::Time>()
            .advance_by(Duration::from_millis(ms));
        schedule.run(world);
    }

    fn verify_schedule(world: &mut World) -> bevy::ecs::schedule::Schedule {
        world.insert_resource(bevy::time::Time::<()>::default());
        world.add_observer(|_: On<FocusWindow>| {});
        let mut schedule = bevy::ecs::schedule::Schedule::default();
        schedule.add_systems(
            (
                detect_focus_rejection,
                super::super::systems::timeout_ticker,
            )
                .chain(),
        );
        schedule
    }

    fn arm_fresh_verify(world: &mut World, target: Entity) {
        world.entity_mut(target).insert((
            VerifyFocus::default(),
            Timeout::for_component::<VerifyFocus>(VERIFY_FOCUS_TIMEOUT),
        ));
    }

    /// With the real timer system, the repeated request keeps the verification
    /// alive through the retry frame, and a late answer ends it cleanly.
    #[test]
    fn a_late_answer_ends_the_verification_with_the_timer_system() {
        let mut world = World::new();
        let focused = Arc::new(AtomicI32::new(2));
        let app = spawn_app_with_focus(&mut world, focused.clone());
        let (target, _) = two_columns_verifying(&mut world, app);
        arm_fresh_verify(&mut world, target);
        let mut schedule = verify_schedule(&mut world);

        run_frame(&mut world, &mut schedule, 350);
        run_frame(&mut world, &mut schedule, 16);
        assert!(
            world
                .get::<VerifyFocus>(target)
                .is_some_and(|v| v.asked_again),
            "the retry frame must not expire the verification"
        );

        focused.store(1, Ordering::SeqCst);
        run_frame(&mut world, &mut schedule, 1100);
        run_frame(&mut world, &mut schedule, 16);

        assert!(
            world.get_entity(target).is_ok(),
            "the window entity survives"
        );
        assert!(world.get::<VerifyFocus>(target).is_none());
        assert!(world.get::<Timeout>(target).is_none());
        assert!(world.get::<Unmanaged>(target).is_none());
        assert!(in_strip(&mut world, target));
    }

    /// With the real timer system, an app that keeps refusing gets the window
    /// floated after the second wait, and the verification is cleared.
    #[test]
    fn a_repeated_refusal_floats_the_window_with_the_timer_system() {
        let mut world = World::new();
        let app = spawn_app(&mut world, true, 2);
        let (target, _) = two_columns_verifying(&mut world, app);
        arm_fresh_verify(&mut world, target);
        let mut schedule = verify_schedule(&mut world);

        run_frame(&mut world, &mut schedule, 350);
        run_frame(&mut world, &mut schedule, 16);
        run_frame(&mut world, &mut schedule, 500);
        assert!(
            world.get::<Unmanaged>(target).is_none(),
            "the second wait has not ended yet"
        );
        run_frame(&mut world, &mut schedule, 600);
        run_frame(&mut world, &mut schedule, 16);

        assert!(matches!(
            world.get::<Unmanaged>(target),
            Some(Unmanaged::Floating)
        ));
        assert!(!in_strip(&mut world, target));
        assert!(world.get::<VerifyFocus>(target).is_none());
        assert!(world.get::<Timeout>(target).is_none());
    }

    /// A new focus request on the same window replaces the old verification,
    /// so the retry flag from an earlier request does not carry over.
    #[test]
    fn a_new_request_starts_a_fresh_verification() {
        let mut world = World::new();
        let app = spawn_app(&mut world, true, 2);
        let (target, _) = two_columns_verifying(&mut world, app);
        let system_id = world.register_system(detect_focus_rejection);
        _ = world.run_system(system_id);
        assert!(
            world
                .get::<VerifyFocus>(target)
                .is_some_and(|v| v.asked_again)
        );

        let rearm = world.register_system(move |mut commands: Commands| {
            crate::commands::focus_with_verification(
                target,
                None,
                None,
                crate::commands::FocusSource::Other,
                &mut commands,
            );
        });
        world.add_observer(|_: On<FocusWindow>| {});
        _ = world.run_system(rearm);

        assert!(
            world
                .get::<VerifyFocus>(target)
                .is_some_and(|v| !v.asked_again)
        );
        let timeout = world.get::<Timeout>(target).expect("verifying");
        assert_eq!(timeout.timer.remaining(), VERIFY_FOCUS_TIMEOUT);
    }

    #[test]
    fn focus_rejection_floats_target_and_clears_verify_focus() {
        let mut world = World::new();
        let app = spawn_app(&mut world, true, 2);
        let (target, _) = two_columns_verifying(&mut world, app);
        let system_id = world.register_system(detect_focus_rejection);

        _ = world.run_system(system_id);
        expire_verify_timer(&mut world, target);
        _ = world.run_system(system_id);

        assert!(
            world
                .get::<Unmanaged>(target)
                .is_some_and(|u| matches!(u, Unmanaged::Floating))
        );
        assert!(!in_strip(&mut world, target));
        assert!(world.get::<VerifyFocus>(target).is_none());
        assert!(world.get::<Timeout>(target).is_none());
    }

    #[test]
    fn rapid_switching_cancels_verify_focus_on_previous_window() {
        let mut world = World::new();
        world.add_observer(maintain_verify_focus_singleton);

        let app = spawn_app(&mut world, true, 2);
        let first = spawn_window(&mut world, app, 1);
        let second = spawn_window(&mut world, app, 2);

        world
            .entity_mut(first)
            .insert((VerifyFocus::default(), expired_verify_timeout()));
        world
            .entity_mut(second)
            .insert((VerifyFocus::default(), expired_verify_timeout()));
        world.flush();

        assert!(
            world.get::<VerifyFocus>(first).is_none(),
            "arming VerifyFocus on a new window must cancel it on the previous window"
        );
        assert!(world.get::<Timeout>(first).is_none());
        assert!(world.get::<VerifyFocus>(second).is_some());
    }

    #[test]
    fn test_application_exit_prunes_managed_recency() {
        let mut harness = crate::tests::TestHarness::new().with_windows(1);
        harness.run(vec![crate::events::Event::MenuOpened { window_id: 0 }]);
        let window = harness
            .world()
            .query::<(Entity, &crate::manager::Window)>()
            .iter(harness.world())
            .next()
            .unwrap()
            .0;
        harness
            .world()
            .resource_mut::<FocusHistory>()
            .record(2, window, None);
        let psn = harness
            .world()
            .query::<&crate::ecs::BProcess>()
            .iter(harness.world())
            .next()
            .unwrap()
            .psn();
        harness
            .world()
            .write_message(crate::events::Event::ApplicationTerminated { psn });
        harness.advance(std::time::Duration::from_millis(100));
        assert!(harness.world().get_entity(window).is_err());
        assert!(
            harness
                .world()
                .resource::<FocusHistory>()
                .managed_recency
                .is_empty(),
            "application exit must not retain dead entities in the unbounded recency map"
        );
        assert_eq!(
            harness.world().resource::<FocusHistory>().last_managed(2),
            None
        );
    }

    #[test]
    fn detect_focus_rejection_resets_answer_waits_on_retry() {
        let mut world = World::new();
        let app = spawn_app(&mut world, true, 2);
        let (target, _) = two_columns_verifying(&mut world, app);
        world
            .get_mut::<VerifyFocus>(target)
            .expect("verify focus")
            .answer_waits = VERIFY_FOCUS_ANSWER_WAITS;
        let system_id = world.register_system(detect_focus_rejection);

        _ = world.run_system(system_id);

        let verify = world
            .get::<VerifyFocus>(target)
            .expect("retry keeps VerifyFocus");
        assert!(verify.asked_again);
        assert_eq!(
            verify.answer_waits, 0,
            "retry must reset answer_waits so a slow answer is not dropped at once"
        );
    }

    #[test]
    fn detect_focus_rejection_ends_check_when_app_leaves_front_while_waiting() {
        let mut world = World::new();
        let app = spawn_app(&mut world, false, 2);
        let (target, _) = two_columns_verifying(&mut world, app);
        // Simulate a check whose settle timer was extended while waiting on an answer.
        let mut timeout = Timeout::for_component::<VerifyFocus>(VERIFY_FOCUS_ANSWER_WAIT);
        timeout.timer.tick(Duration::from_millis(10));
        world.entity_mut(target).insert((
            timeout,
            VerifyFocus {
                asked_again: false,
                page: false,
                answer: Some(Answer::ready(Ok(2))),
                answer_waits: 1,
            },
        ));
        let system_id = world.register_system(detect_focus_rejection);

        _ = world.run_system(system_id);

        assert!(
            world.get::<VerifyFocus>(target).is_none(),
            "leaving frontmost must end the check instead of keeping VerifyFocus alive"
        );
        assert!(world.get::<Timeout>(target).is_none());
    }

    #[test]
    fn detect_focus_rejection_reasks_when_same_app_focus_event_arrives_before_delayed_answer() {
        let mut world = World::new();
        let mut events = Messages::<Event>::default();
        events.write(Event::WindowFocused { window_id: 1 });
        world.insert_resource(events);
        // The app has now focused target window 1, while a delayed answer
        // cached earlier still names window 2.
        let app = spawn_app(&mut world, true, 1);
        let (target, _) = two_columns_verifying(&mut world, app);
        world.entity_mut(target).insert((
            expired_verify_timeout(),
            VerifyFocus {
                asked_again: true,
                page: false,
                answer: Some(Answer::ready(Ok(2))),
                answer_waits: 1,
            },
        ));
        let system_id = world.register_system(detect_focus_rejection);

        _ = world.run_system(system_id);

        assert!(
            world.get::<Unmanaged>(target).is_none(),
            "a stale mismatch must not float a window that just reported focus"
        );
        assert!(in_strip(&mut world, target));
        assert!(world.get::<VerifyFocus>(target).is_none());
    }

    #[test]
    fn detect_focus_rejection_reasks_when_untracked_window_reports_focus() {
        let mut world = World::new();
        let mut events = Messages::<Event>::default();
        // Window 99 is not yet tracked (e.g. a newly focused dialog).
        events.write(Event::WindowFocused { window_id: 99 });
        world.insert_resource(events);
        let app = spawn_app(&mut world, true, 99);
        let (target, _) = two_columns_verifying(&mut world, app);
        world.entity_mut(target).insert((
            expired_verify_timeout(),
            VerifyFocus {
                asked_again: true,
                page: false,
                answer: Some(Answer::ready(Ok(2))),
                answer_waits: 1,
            },
        ));
        let system_id = world.register_system(detect_focus_rejection);

        _ = world.run_system(system_id);

        assert!(
            world.get::<Unmanaged>(target).is_none(),
            "an untracked focus notification must invalidate a stale mismatch"
        );
        assert!(in_strip(&mut world, target));
        assert!(world.get::<VerifyFocus>(target).is_none());
    }

    #[test]
    fn passthrough_syncs_on_focus_marker_and_app_switch() {
        let mut world = World::new();
        let config = Config::try_from(
            r#"
[windows."miri-shortcut-exception-com.mitchellh.ghostty"]
title = ".*"
bundle_id = "com.mitchellh.ghostty"
bindings_passthrough = ["ctrl-h"]
"#,
        )
        .expect("config parses");
        world.insert_resource(config.clone());
        world.insert_resource(FocusHistory::default());
        world.insert_resource(crate::ecs::SkipReshuffle(false));
        world.insert_resource(crate::ecs::FocusFollowsMouse(None));
        world.add_observer(maintain_focus_singleton);

        let mut mock_ghostty = MockApplicationApi::new();
        mock_ghostty
            .expect_bundle_id()
            .returning(|| Some("com.mitchellh.ghostty".to_string()));
        let ghostty_frontmost = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let ghostty_front_flag = ghostty_frontmost.clone();
        mock_ghostty
            .expect_is_frontmost()
            .returning(move || ghostty_front_flag.load(Ordering::SeqCst));
        let ghostty_app = world.spawn(Application::new(Box::new(mock_ghostty))).id();

        let mut win_api = MockWindowApi::new();
        win_api.expect_id().returning(|| 10);
        win_api.expect_title().returning(|| Ok("Ghostty".into()));
        win_api.expect_role().returning(|| Ok("AXWindow".into()));
        win_api
            .expect_subrole()
            .returning(|| Ok("AXStandardWindow".into()));
        win_api.expect_identifier().returning(|| Ok(String::new()));
        win_api.expect_is_resizable().returning(|| true);
        win_api
            .expect_is_above_ordinary_windows()
            .returning(|| false);
        let ghostty_win = world
            .spawn((
                Window::new(Box::new(win_api)),
                Position(bevy::math::IVec2::ZERO),
                Bounds(bevy::math::IVec2::new(800, 600)),
                ChildOf(ghostty_app),
            ))
            .id();

        let expected =
            config.find_window_properties("Ghostty", "com.mitchellh.ghostty", None, None, None)[0]
                .passthrough_keys()
                .to_vec();
        assert_eq!(expected.len(), 1);

        crate::platform::input::set_focused_passthrough(Vec::new());
        // Inserting FocusedMarker directly (as startup and focus_entity do) must populate passthrough.
        world.entity_mut(ghostty_win).insert(FocusedMarker);
        assert_eq!(
            crate::platform::input::focused_passthrough(),
            expected,
            "FocusedMarker insertion must populate passthrough keys for excluded app"
        );

        // Switching to Finder with no managed window leaves Ghostty's FocusedMarker in place,
        // so a config reload must respect frontmost app rather than restoring Ghostty's keys.
        ghostty_frontmost.store(false, Ordering::SeqCst);
        let mut finder_api = MockApplicationApi::new();
        finder_api
            .expect_bundle_id()
            .returning(|| Some("com.apple.finder".to_string()));
        finder_api.expect_is_frontmost().returning(|| true);
        let finder = Application::new(Box::new(finder_api));
        crate::ecs::triggers::update_app_passthrough(&finder, &config);
        assert!(
            crate::platform::input::focused_passthrough().is_empty(),
            "switching to a non-excluded app must clear passthrough keys"
        );
        world.spawn(finder);
        let reload_system = world.register_system(
            |config: Res<Config>,
             mut displays: Query<&mut Display>,
             windows: Windows,
             apps: Query<&Application>| {
                crate::ecs::triggers::apply_config_side_effects(
                    &config,
                    &mut displays,
                    &windows,
                    &apps,
                );
            },
        );
        _ = world.run_system(reload_system);
        assert!(
            crate::platform::input::focused_passthrough().is_empty(),
            "config reload while Finder is frontmost must not restore stale Ghostty passthrough"
        );
    }

    type DimCalls = std::sync::Arc<std::sync::Mutex<Vec<Vec<(WinID, f32)>>>>;

    struct DimmingTestWorld {
        world: World,
        calls: DimCalls,
        onscreen_extra: std::sync::Arc<std::sync::Mutex<Vec<WinID>>>,
        onscreen_all: std::sync::Arc<std::sync::Mutex<Vec<WinID>>>,
        front_app: Entity,
        tiled_a: Entity,
        tiled_b: Entity,
    }

    fn make_dim_win(id: WinID) -> Window {
        let mut api = MockWindowApi::new();
        api.expect_id().returning(move || id);
        Window::new(Box::new(api))
    }

    fn setup_dimming_world_with_config(config: Config) -> DimmingTestWorld {
        use std::sync::{Arc, Mutex};
        let calls = Arc::new(Mutex::new(Vec::new()));
        let recorded = calls.clone();
        let onscreen_extra = Arc::new(Mutex::new(vec![99, 100]));
        let extra_reader = onscreen_extra.clone();
        let onscreen_all = Arc::new(Mutex::new(vec![1, 2, 3, 99, 100]));
        let onscreen_reader = onscreen_all.clone();

        let mut wm = crate::manager::MockWindowManagerApi::new();
        wm.expect_floating_overlay_window_ids()
            .returning(move || extra_reader.lock().unwrap().clone());
        wm.expect_windows_on_screen()
            .returning(move || Some(onscreen_reader.lock().unwrap().clone()));
        wm.expect_all_window_ids()
            .returning(|| vec![1, 2, 3, 99, 100]);
        wm.expect_dim_windows().returning(move |entries| {
            let mut sorted = entries.to_vec();
            sorted.sort_unstable_by_key(|&(id, _)| id);
            recorded.lock().unwrap().push(sorted);
        });

        let mut world = World::new();
        world.init_resource::<Messages<Event>>();
        world.init_resource::<ConfirmedTrackedFocus>();
        world.init_resource::<UnconfirmedFallbackFocus>();
        world.init_resource::<WindowDimState>();
        world.insert_resource(WindowManager(Box::new(wm)));
        world.insert_resource(config);

        let front_app = {
            let mut app = MockApplicationApi::new();
            app.expect_is_frontmost().returning(|| true);
            world.spawn(Application::new(Box::new(app))).id()
        };
        let bg_app = {
            let mut app = MockApplicationApi::new();
            app.expect_is_frontmost().returning(|| false);
            world.spawn(Application::new(Box::new(app))).id()
        };
        let tiled_a = world
            .spawn((make_dim_win(1), FocusedMarker, ChildOf(bg_app)))
            .id();
        let tiled_b = world.spawn((make_dim_win(2), ChildOf(front_app))).id();
        world.spawn((make_dim_win(3), Unmanaged::Floating, ChildOf(front_app)));
        DimmingTestWorld {
            world,
            calls,
            onscreen_extra,
            onscreen_all,
            front_app,
            tiled_a,
            tiled_b,
        }
    }

    fn setup_dimming_world() -> DimmingTestWorld {
        setup_dimming_world_with_config(
            Config::try_from("[decorations.inactive.dim]\nopacity = -0.5\ndim_floating = false")
                .unwrap(),
        )
    }

    fn run_fade_tick(
        world: &mut World,
        clock_sys: bevy::ecs::system::SystemId,
        dim_sys: bevy::ecs::system::SystemId,
        dt_ms: u64,
    ) {
        world
            .resource_mut::<Time>()
            .advance_by(Duration::from_millis(dt_ms));
        world.run_system(clock_sys).unwrap();
        world.run_system(dim_sys).unwrap();
    }

    #[test]
    fn sync_window_dimming_reconciles_focus_floating_and_disable() {
        let DimmingTestWorld {
            mut world,
            calls,
            onscreen_extra,
            onscreen_all,
            front_app,
            tiled_a,
            tiled_b,
        } = setup_dimming_world();
        let sys = world.register_system(sync_window_dimming);

        // Initial run: tiled_b dims; tiled_a (focused) and floating_c (dim_floating=false) stay bright.
        world.run_system(sys).unwrap();
        assert_eq!(
            *calls.lock().unwrap(),
            vec![vec![(1, 0.0), (2, -0.5), (3, 0.0)]]
        );
        calls.lock().unwrap().clear();

        // Idle frame makes zero calls.
        world.run_system(sys).unwrap();
        assert!(calls.lock().unwrap().is_empty());

        // Switch focus to tiled_b: tiled_b undims, tiled_a dims; floating_c unchanged.
        world.entity_mut(tiled_a).remove::<FocusedMarker>();
        world.entity_mut(tiled_b).insert(FocusedMarker);
        world.run_system(sys).unwrap();
        assert_eq!(*calls.lock().unwrap(), vec![vec![(1, -0.5), (2, 0.0)]]);
        calls.lock().unwrap().clear();

        // Enable dim_floating: floating_c (ECS) and untracked PiP windows 99, 100 dim immediately.
        world.insert_resource(
            Config::try_from("[decorations.inactive.dim]\nopacity = -0.5\ndim_floating = true")
                .unwrap(),
        );
        world.run_system(sys).unwrap();
        assert_eq!(
            *calls.lock().unwrap(),
            vec![vec![(3, -0.5), (99, -0.5), (100, -0.5)]]
        );
        calls.lock().unwrap().clear();

        // Untracked floating window 99 takes keyboard focus: 99 undims and tiled_b dims.
        world
            .resource_mut::<Messages<Event>>()
            .write(Event::WindowFocused { window_id: 99 });
        world.run_system(sys).unwrap();
        assert_eq!(*calls.lock().unwrap(), vec![vec![(2, -0.5), (99, 0.0)]]);
        calls.lock().unwrap().clear();

        // Stale WindowFocused for a tracked window (even with an unconfirmed
        // fallback moving FocusedMarker) must NOT steal focus from 99.
        world.entity_mut(tiled_b).remove::<FocusedMarker>();
        world.entity_mut(tiled_a).insert(FocusedMarker);
        world.resource_mut::<UnconfirmedFallbackFocus>().0 = Some(1);
        world.run_system(sys).unwrap();
        assert!(calls.lock().unwrap().is_empty());

        // Move FocusedMarker back to tiled_b via confirmed focus: tiled_b undims and 99 dims again.
        world.entity_mut(tiled_a).remove::<FocusedMarker>();
        world.entity_mut(tiled_b).insert(FocusedMarker);
        world.resource_mut::<ConfirmedTrackedFocus>().0 += 1;
        world.run_system(sys).unwrap();
        assert_eq!(*calls.lock().unwrap(), vec![vec![(2, 0.0), (99, -0.5)]]);
        calls.lock().unwrap().clear();

        // Window 100 loses its elevated level while staying onscreen: undimmed on next poll.
        *onscreen_extra.lock().unwrap() = vec![99];
        world
            .resource_mut::<Messages<Event>>()
            .write(Event::WindowFocused { window_id: 2 });
        world.insert_resource(
            Config::try_from("[decorations.inactive.dim]\nopacity = -0.5\ndim_floating = true")
                .unwrap(),
        );
        world.run_system(sys).unwrap();
        assert_eq!(*calls.lock().unwrap(), vec![vec![(100, 0.0)]]);
        calls.lock().unwrap().clear();

        // Window 99 becomes tracked in the same frame dimming is disabled, and tiled_a is hidden:
        // transferred brightness and hidden record both reset to 0.0.
        *onscreen_extra.lock().unwrap() = vec![];
        *onscreen_all.lock().unwrap() = vec![1, 2, 3, 100];
        world.spawn((make_dim_win(99), ChildOf(front_app)));
        world.entity_mut(tiled_a).insert(Unmanaged::Hidden);
        world.insert_resource(Config::default());
        world.run_system(sys).unwrap();
        assert_eq!(
            *calls.lock().unwrap(),
            vec![vec![(1, 0.0), (3, 0.0), (99, 0.0)]]
        );
    }

    #[test]
    fn sync_window_dimming_resets_windows_on_startup_when_disabled() {
        use std::sync::{Arc, Mutex};

        let calls: DimCalls = Arc::new(Mutex::new(Vec::new()));
        let recorded = calls.clone();

        let mut wm = crate::manager::MockWindowManagerApi::new();
        wm.expect_all_window_ids().returning(|| vec![10, 20, 99]);
        wm.expect_dim_windows().returning(move |entries| {
            let mut sorted = entries.to_vec();
            sorted.sort_unstable_by_key(|&(id, _)| id);
            recorded.lock().unwrap().push(sorted);
        });

        let mut world = World::new();
        world.init_resource::<Messages<Event>>();
        world.init_resource::<ConfirmedTrackedFocus>();
        world.init_resource::<UnconfirmedFallbackFocus>();
        world.init_resource::<WindowDimState>();
        world.insert_resource(WindowManager(Box::new(wm)));
        world.insert_resource(Config::default());

        // Even with zero tracked ECS windows, startup resets all WindowServer windows.
        let sys = world.register_system(sync_window_dimming);
        world.run_system(sys).unwrap();
        assert_eq!(
            *calls.lock().unwrap(),
            vec![vec![(10, 0.0), (20, 0.0), (99, 0.0)]]
        );
        calls.lock().unwrap().clear();

        // Subsequent idle frame with dimming off makes zero calls.
        world.run_system(sys).unwrap();
        assert!(calls.lock().unwrap().is_empty());
    }

    #[test]
    fn sync_window_dimming_fades_smoothly_on_focus_change_and_stops_when_idle() {
        use crate::ecs::params::FrameActivity;
        use crate::ecs::systems::{ACTIVE_ANIMATION_INTERVAL_MS, step_animation_clock};

        let DimmingTestWorld {
            mut world,
            calls,
            tiled_a,
            tiled_b,
            ..
        } = setup_dimming_world_with_config(
            Config::try_from(
                "[options]\nanimation_speed = 14.0\n[decorations.inactive.dim]\nopacity = -0.25\ndim_floating = false",
            )
            .unwrap(),
        );
        world.insert_resource(Time::<()>::default());
        world.insert_resource(AnimationStep::paced(Duration::from_millis(u64::from(
            ACTIVE_ANIMATION_INTERVAL_MS,
        ))));
        let clock_sys = world.register_system(step_animation_clock);
        let dim_sys = world.register_system(sync_window_dimming);
        let mid_frame_sys = world.register_system(|activity: FrameActivity| activity.mid_frame());

        // Settle initial startup dimming (tiled_a = 0.0, tiled_b = -0.25).
        for _ in 0..25 {
            run_fade_tick(&mut world, clock_sys, dim_sys, 8);
        }
        assert!(!world.run_system(mid_frame_sys).unwrap());
        calls.lock().unwrap().clear();

        // Switch focus from tiled_a (1) to tiled_b (2) after an idle gap.
        world.entity_mut(tiled_a).remove::<FocusedMarker>();
        world.entity_mut(tiled_b).insert(FocusedMarker);

        // First waking tick after 500 ms idle is capped to one active frame.
        run_fade_tick(&mut world, clock_sys, dim_sys, 500);
        assert!(
            world.run_system(mid_frame_sys).unwrap(),
            "FrameActivity must stay active while windows are fading"
        );

        let mut elapsed_ms = 0u64;
        while world.run_system(mid_frame_sys).unwrap() && elapsed_ms < 250 {
            run_fade_tick(&mut world, clock_sys, dim_sys, 8);
            elapsed_ms += 8;
        }
        assert!(
            !world.run_system(mid_frame_sys).unwrap(),
            "fade did not finish within 250 ms"
        );
        assert!(
            elapsed_ms <= 200,
            "fade took {elapsed_ms} ms after first step, expected <= 200 ms"
        );

        let recorded = calls.lock().unwrap().clone();
        let levels_for = |win_id: WinID| -> Vec<f32> {
            recorded
                .iter()
                .filter_map(|batch| {
                    batch
                        .iter()
                        .find(|&&(id, _)| id == win_id)
                        .map(|&(_, lvl)| lvl)
                })
                .collect()
        };
        let a_levels = levels_for(1);
        let b_levels = levels_for(2);

        let a_mid: Vec<f32> = a_levels
            .iter()
            .copied()
            .filter(|&lvl| lvl < 0.0 && lvl > -0.25)
            .collect();
        let b_mid: Vec<f32> = b_levels
            .iter()
            .copied()
            .filter(|&lvl| lvl < 0.0 && lvl > -0.25)
            .collect();
        assert!(
            a_mid.len() >= 3 && b_mid.len() >= 3,
            "expected at least 3 intermediate brightness levels; a={a_levels:?} b={b_levels:?}"
        );
        assert!(
            a_levels.windows(2).all(|w| w[1] < w[0]),
            "dimming window must decrease monotonically: {a_levels:?}"
        );
        assert!(
            b_levels.windows(2).all(|w| w[1] > w[0]),
            "brightening window must increase monotonically: {b_levels:?}"
        );
        assert_eq!(a_levels.last().copied(), Some(-0.25));
        assert_eq!(b_levels.last().copied(), Some(0.0));

        // Once the fade ends, idle ticks emit zero WindowServer calls.
        calls.lock().unwrap().clear();
        for _ in 0..5 {
            run_fade_tick(&mut world, clock_sys, dim_sys, 500);
        }
        assert!(calls.lock().unwrap().is_empty());
        assert!(!world.run_system(mid_frame_sys).unwrap());
    }

    #[test]
    fn sync_window_dimming_interrupted_fade_continues_from_current_brightness() {
        use crate::ecs::systems::{ACTIVE_ANIMATION_INTERVAL_MS, step_animation_clock};

        let DimmingTestWorld {
            mut world,
            calls,
            tiled_a,
            tiled_b,
            ..
        } = setup_dimming_world_with_config(
            Config::try_from(
                "[options]\nanimation_speed = 14.0\n[decorations.inactive.dim]\nopacity = -0.25\ndim_floating = false",
            )
            .unwrap(),
        );
        world.insert_resource(Time::<()>::default());
        world.insert_resource(AnimationStep::paced(Duration::from_millis(u64::from(
            ACTIVE_ANIMATION_INTERVAL_MS,
        ))));
        let clock_sys = world.register_system(step_animation_clock);
        let dim_sys = world.register_system(sync_window_dimming);

        for _ in 0..25 {
            run_fade_tick(&mut world, clock_sys, dim_sys, 8);
        }
        calls.lock().unwrap().clear();

        // Start fading A -> dimmed, B -> bright, then reverse after ~48 ms.
        world.entity_mut(tiled_a).remove::<FocusedMarker>();
        world.entity_mut(tiled_b).insert(FocusedMarker);
        for _ in 0..6 {
            run_fade_tick(&mut world, clock_sys, dim_sys, 8);
        }
        assert!(world.resource::<WindowDimState>().is_fading());
        let a_at_turn = world.resource::<WindowDimState>().applied[&1];
        let b_at_turn = world.resource::<WindowDimState>().applied[&2];
        assert!(
            a_at_turn < 0.0 && a_at_turn > -0.25,
            "window 1 should be mid-fade before reversal: {a_at_turn}"
        );
        assert!(
            b_at_turn < 0.0 && b_at_turn > -0.25,
            "window 2 should be mid-fade before reversal: {b_at_turn}"
        );

        // Reverse focus back to A before the first fade completes.
        calls.lock().unwrap().clear();
        world.entity_mut(tiled_b).remove::<FocusedMarker>();
        world.entity_mut(tiled_a).insert(FocusedMarker);
        for _ in 0..25 {
            run_fade_tick(&mut world, clock_sys, dim_sys, 8);
        }
        assert!(!world.resource::<WindowDimState>().is_fading());

        let recorded = calls.lock().unwrap().clone();
        let a_after: Vec<f32> = recorded
            .iter()
            .filter_map(|batch| batch.iter().find(|&&(id, _)| id == 1).map(|&(_, lvl)| lvl))
            .collect();
        let b_after: Vec<f32> = recorded
            .iter()
            .filter_map(|batch| batch.iter().find(|&&(id, _)| id == 2).map(|&(_, lvl)| lvl))
            .collect();

        assert!(a_after.len() >= 3 && b_after.len() >= 3);
        // First step after reversal must continue from the mid-fade brightness
        // without jumping to full (0.0) or fully dimmed (-0.25).
        assert!(
            a_after[0] > a_at_turn && a_after[0] < 0.0,
            "window 1 jumped on reversal: from {a_at_turn} to {:?}",
            a_after[0]
        );
        assert!(
            b_after[0] < b_at_turn && b_after[0] > -0.25,
            "window 2 jumped on reversal: from {b_at_turn} to {:?}",
            b_after[0]
        );
        assert!(a_after.windows(2).all(|w| w[1] > w[0]));
        assert!(b_after.windows(2).all(|w| w[1] < w[0]));
        assert_eq!(a_after.last().copied(), Some(0.0));
        assert_eq!(b_after.last().copied(), Some(-0.25));
    }

    #[test]
    fn sync_window_dimming_changes_instantly_when_animations_disabled() {
        use crate::ecs::systems::{ACTIVE_ANIMATION_INTERVAL_MS, step_animation_clock};

        let DimmingTestWorld {
            mut world,
            calls,
            tiled_a,
            tiled_b,
            ..
        } = setup_dimming_world_with_config(
            Config::try_from(
                "[options]\nanimation_speed = 14.0\n[decorations.inactive.dim]\nopacity = -0.25\ndim_floating = false",
            )
            .unwrap(),
        );
        world.insert_resource(Time::<()>::default());
        world.insert_resource(AnimationStep::paced(Duration::from_millis(u64::from(
            ACTIVE_ANIMATION_INTERVAL_MS,
        ))));
        let clock_sys = world.register_system(step_animation_clock);
        let dim_sys = world.register_system(sync_window_dimming);

        for _ in 0..25 {
            run_fade_tick(&mut world, clock_sys, dim_sys, 8);
        }
        calls.lock().unwrap().clear();

        // Start a fade, then disable animations (Reduce Motion / Animate window movement off).
        world.entity_mut(tiled_a).remove::<FocusedMarker>();
        world.entity_mut(tiled_b).insert(FocusedMarker);
        run_fade_tick(&mut world, clock_sys, dim_sys, 16);
        assert!(world.resource::<WindowDimState>().is_fading());
        calls.lock().unwrap().clear();

        world.insert_resource(
            Config::try_from("[decorations.inactive.dim]\nopacity = -0.25\ndim_floating = false")
                .unwrap(),
        );
        run_fade_tick(&mut world, clock_sys, dim_sys, 8);
        assert!(!world.resource::<WindowDimState>().is_fading());
        assert_eq!(*calls.lock().unwrap(), vec![vec![(1, -0.25), (2, 0.0)]]);
        calls.lock().unwrap().clear();

        // Next focus change with animations disabled snaps in one step.
        world.entity_mut(tiled_b).remove::<FocusedMarker>();
        world.entity_mut(tiled_a).insert(FocusedMarker);
        run_fade_tick(&mut world, clock_sys, dim_sys, 8);
        assert!(!world.resource::<WindowDimState>().is_fading());
        assert_eq!(*calls.lock().unwrap(), vec![vec![(1, 0.0), (2, -0.25)]]);
    }

    #[test]
    fn sync_window_dimming_disable_exit_and_hide_clear_mid_fade() {
        use crate::ecs::systems::{
            ACTIVE_ANIMATION_INTERVAL_MS, cleanup_on_exit, step_animation_clock,
        };

        let DimmingTestWorld {
            mut world,
            calls,
            tiled_a,
            tiled_b,
            ..
        } = setup_dimming_world_with_config(
            Config::try_from(
                "[options]\nanimation_speed = 14.0\n[decorations.inactive.dim]\nopacity = -0.25\ndim_floating = true",
            )
            .unwrap(),
        );
        world.init_resource::<Messages<bevy::app::AppExit>>();
        world.insert_resource(Time::<()>::default());
        world.insert_resource(AnimationStep::paced(Duration::from_millis(u64::from(
            ACTIVE_ANIMATION_INTERVAL_MS,
        ))));
        let clock_sys = world.register_system(step_animation_clock);
        let dim_sys = world.register_system(sync_window_dimming);
        let exit_sys = world.register_system(cleanup_on_exit);

        // Start initial fade (tracked + extra floating 99, 100) and pause mid-fade.
        run_fade_tick(&mut world, clock_sys, dim_sys, 16);
        assert!(world.resource::<WindowDimState>().is_fading());
        calls.lock().unwrap().clear();

        // Turning dimming off mid-fade immediately returns every window to 0.0.
        world.insert_resource(Config::default());
        run_fade_tick(&mut world, clock_sys, dim_sys, 8);
        assert!(!world.resource::<WindowDimState>().is_fading());
        assert_eq!(
            *calls.lock().unwrap(),
            vec![vec![(2, 0.0), (3, 0.0), (99, 0.0), (100, 0.0)]]
        );
        calls.lock().unwrap().clear();

        // Re-enable dimming, start a fade, then hide tiled_b and despawn tiled_a mid-fade:
        // neither may strand a fade in WindowDimState.
        world.insert_resource(
            Config::try_from(
                "[options]\nanimation_speed = 14.0\n[decorations.inactive.dim]\nopacity = -0.25\ndim_floating = false",
            )
            .unwrap(),
        );
        run_fade_tick(&mut world, clock_sys, dim_sys, 16);
        assert!(world.resource::<WindowDimState>().is_fading());
        world.entity_mut(tiled_b).insert(Unmanaged::Hidden);
        world.entity_mut(tiled_a).despawn();
        run_fade_tick(&mut world, clock_sys, dim_sys, 8);
        assert!(!world.resource::<WindowDimState>().is_fading());

        // Start a fresh fade with extra floating windows and run exit cleanup mid-fade.
        world.spawn((make_dim_win(4), FocusedMarker));
        world.spawn(make_dim_win(5));
        world.insert_resource(
            Config::try_from(
                "[options]\nanimation_speed = 14.0\n[decorations.inactive.dim]\nopacity = -0.25\ndim_floating = true",
            )
            .unwrap(),
        );
        run_fade_tick(&mut world, clock_sys, dim_sys, 16);
        assert!(world.resource::<WindowDimState>().is_fading());
        calls.lock().unwrap().clear();

        // `cleanup_on_exit` checks `accessibility_trusted` after resetting brightness;
        // replace with a mock that also answers `accessibility_trusted = false`.
        let exit_calls: DimCalls = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let exit_recorded = exit_calls.clone();
        let mut exit_wm = crate::manager::MockWindowManagerApi::new();
        exit_wm.expect_accessibility_trusted().returning(|| false);
        exit_wm.expect_dim_windows().returning(move |entries| {
            let mut sorted = entries.to_vec();
            sorted.sort_unstable_by_key(|&(id, _)| id);
            exit_recorded.lock().unwrap().push(sorted);
        });
        world.insert_resource(WindowManager(Box::new(exit_wm)));
        world
            .resource_mut::<Messages<bevy::app::AppExit>>()
            .write(bevy::app::AppExit::Success);
        world.run_system(exit_sys).unwrap();
        assert!(!world.resource::<WindowDimState>().is_fading());
        assert_eq!(
            *exit_calls.lock().unwrap(),
            vec![vec![
                (2, 0.0),
                (3, 0.0),
                (4, 0.0),
                (5, 0.0),
                (99, 0.0),
                (100, 0.0),
            ]]
        );
    }
}
