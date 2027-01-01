use bevy::app::AppExit;
use bevy::ecs::change_detection::{DetectChanges, Ref};
use bevy::ecs::entity::{Entity, EntityHashSet};
use bevy::ecs::hierarchy::{ChildOf, Children};
use bevy::ecs::message::{MessageReader, MessageWriter};
use bevy::ecs::query::{Changed, Has, Or, With, Without};
use bevy::ecs::resource::Resource;
use bevy::ecs::system::{
    Commands, Local, NonSend, NonSendMut, Populated, Query, Res, ResMut, Single, SystemParam,
};
use bevy::math::{IRect, IVec2};
use bevy::tasks::AsyncComputeTaskPool;
use bevy::tasks::futures_lite::future;
use bevy::time::{Time, Timer, TimerMode};
use std::collections::HashSet;
use std::pin::Pin;
use std::sync::mpsc::{Receiver, TryRecvError};
use std::time::{Duration, Instant};
use tracing::{Level, debug, error, info, instrument, trace, warn};

mod animation;
mod exit;
mod frame_update;
mod native_tabs;
#[cfg(test)]
mod tests;

pub use animation::{ACTIVE_ANIMATION_INTERVAL_MS, AnimationStep, ease_step, step_animation_clock};
pub(super) use animation::{
    animate_entities, animate_resize_entities, finish_repositions, finish_resize_motions,
    finish_resizes,
};
#[cfg(any(test, feature = "test-support"))]
pub use exit::padded;
pub use exit::{cleanup_on_exit, exit_frame};
pub use frame_update::{DeferredFrameRead, ForeignMoveAnswers, window_frame_update};
pub(crate) use native_tabs::auto_discover_unmanaged_focused_windows;
pub use native_tabs::{ColumnTopCandidate, detect_tabbed_windows, regroup_stray_native_tabs};

use super::{
    AccessibilityProbe, ActiveDisplayMarker, AwaitingAccessibility, BProcess, ExistingMarker,
    FreshMarker, PlacedUnderCover, SpawnWindowTrigger, Timeout, VerifyWindowPosition,
};

use crate::commands::Command;
use crate::config::{Config, decorations::BorderRadiusOption};
use crate::ecs::drag::DragState;
use crate::ecs::layout::{DisplayViewports, LayoutStrip};
use crate::ecs::maximize::FloatingMaximized;
use crate::ecs::params::{FrameActivity, WindowCtx, Windows};
use crate::ecs::state::{PaneruState, StateFile};
use crate::ecs::workspace::desktops::is_desktop_operation;
use crate::ecs::workspace::parking::Parked;
use crate::ecs::workspace::parking::is_near;
use crate::ecs::{
    ActiveWorkspaceMarker, Bounds, BruteforceWindows, FlashMessage, FocusedMarker, Initializing,
    LowPowerMode, MissionControlActive, Position, ReadDisplayProperties, RepositionMarker,
    RestoreWindowState, Scrolling, SelectedVirtualMarker, SpawnCommandsExt, SystemTheme, Unmanaged,
    ViewportMoved, WindowProperties,
};
use crate::events::{Event, InputEvent};
use crate::manager::{
    Application, Display, Origin, Process, Window, WindowManager, WindowOS, bruteforce_windows,
};
use crate::overlay::{FlashMessageManager, OverlayManager};
use crate::platform::input::TapHealth;
use crate::platform::{PlatformCallbacks, WinID};

// Keep partially registered observers alive during slow AX startup.
// A separate, low-frequency retry must not gate discovery of usable windows.
#[derive(bevy::ecs::component::Component)]
pub(super) struct PendingApplicationObservation;

// Bounded post-launch recovery budget (in 1s ticks) for newly launched
// processes and applications whose initial `FreshMarker` grace period expired
// before readiness, observer registration, or their first window settled.
#[derive(bevy::ecs::component::Component)]
pub struct PendingWindowRecovery(u32);

const WINDOW_RECOVERY_ATTEMPTS: u32 = 60;

impl Default for PendingWindowRecovery {
    fn default() -> Self {
        Self(WINDOW_RECOVERY_ATTEMPTS)
    }
}

type RecoverableApplications<'w, 's> = Populated<
    'w,
    's,
    (
        Entity,
        Option<&'static Application>,
        Option<&'static ChildOf>,
        Option<&'static mut PendingWindowRecovery>,
        Has<PendingApplicationObservation>,
    ),
    (
        Without<Children>,
        Without<FreshMarker>,
        Or<(
            With<PendingWindowRecovery>,
            With<PendingApplicationObservation>,
        )>,
    ),
>;

/// Processes and applications still inside their spawn grace period, with the
/// `FreshMarker` that says whether the spawn actually completed in time.
type TimedOutSpawns<'w, 's> = Populated<
    'w,
    's,
    (Entity, Has<FreshMarker>, &'static Timeout),
    Or<(With<BProcess>, With<Application>)>,
>;

type ChangedWindowFrames<'w, 's> = Populated<
    'w,
    's,
    (
        Entity,
        &'static mut Window,
        Option<Ref<'static, Position>>,
        Option<Ref<'static, Bounds>>,
        (Has<PlacedUnderCover>, Has<Parked>),
        Has<Unmanaged>,
    ),
    (
        Or<(Changed<Position>, Changed<Bounds>)>,
        Without<FloatingMaximized>,
    ),
>;

pub(super) const LOOP_MAX_TIMEOUT_FRAME_ACTIVE_MS: u32 = 16;
const LOOP_MAX_TIMEOUT_LOWPOWER_MS: u32 = 2000;
// Real events (input, IPC, workspace changes, ...) wake the pump immediately
// via `EventLoopWaker`, so this only bounds how late the free-running 1s
// `on_timer` systems (`recover_lost_focus`, workspace refresh) can land, and
// how long a dead event tap can go unnoticed between the 30s health sweeps.
// Kept well under both: with no genuine work to do, this used to run the
// whole schedule 20 times a second.
const LOOP_MAX_TIMEOUT_MS: u32 = 500;
const AX_TRUST_CHECK_INTERVAL: Duration = Duration::from_millis(500);
const TAP_HEALTH_CHECK_INTERVAL: Duration = Duration::from_secs(30);
const LOOP_TIMEOUT_STEP: u32 = 1;

/// Backs the pump's poll timeout off after a quiet pass.
///
/// Grows by half of the current value (at least [`LOOP_TIMEOUT_STEP`]) up to
/// `limit`. A fixed +1 ms step took ~500 passes, about two minutes, to climb
/// from a reset to [`LOOP_MAX_TIMEOUT_MS`], and any event resets it, so on a
/// normal desktop the cap was never reached: a window title changing once a
/// second was enough to keep the whole schedule running ~30 times a second.
/// Growing by half reaches the cap in 16 passes (~1.4 s) while keeping each
/// wait to at most about half the time already spent idle, so the short
/// free-running timers that fire shortly after an event are not pushed back by
/// much.
fn next_pump_timeout(timeout: u32, limit: u32) -> u32 {
    let timeout = timeout.min(limit);
    timeout
        .saturating_add((timeout / 2).max(LOOP_TIMEOUT_STEP))
        .min(limit)
}

/// Bounds the Cocoa event-loop wait so Accessibility trust is still rechecked
/// within [`AX_TRUST_CHECK_INTERVAL`] even when Low Power Mode stretches the
/// idle backoff to 2 seconds.
fn cocoa_wait_timeout_secs(
    timeout_ms: u32,
    last_trust_check: Option<Instant>,
    now: Instant,
) -> f64 {
    let requested = Duration::from_millis(u64::from(timeout_ms));
    let until_trust_check = last_trust_check.map_or(Duration::ZERO, |last| {
        AX_TRUST_CHECK_INTERVAL.saturating_sub(now.saturating_duration_since(last))
    });
    requested.min(until_trust_check).as_secs_f64()
}

/// How long [`pump_events`] may spend draining the incoming channel before it
/// has to hand the frame back, and how many events it may take in one go.
///
/// The drain previously ran until a full millisecond passed with nothing
/// arriving, a condition a sustained burst (drag, resize animation, a churning
/// app) never satisfies — the loop never exited and the window manager stopped
/// responding until the burst let up. Nothing is dropped when a cap is hit:
/// leftover events stay in the channel for the next frame to pick up.
const PUMP_BUDGET: Duration = Duration::from_millis(4);
const PUMP_MAX_EVENTS: usize = 256;

/// Gathers all present displays and spawns them as entities in the Bevy world.
/// The currently active display (identified by `window_manager.active_display_id()`) is marked with `ActiveDisplayMarker`.
///
/// # Arguments
///
/// * `window_manager` - The `WindowManager` resource for querying display information.
/// * `commands` - Bevy commands to spawn entities.
pub fn gather_displays(window_manager: Res<WindowManager>, mut commands: Commands) {
    let Ok(active_display_id) = window_manager.active_display_id() else {
        error!("Unable to get active display id!");
        return;
    };
    let active_space = window_manager.active_display_space(active_display_id).ok();
    for (display, workspaces) in window_manager.present_displays() {
        let origin = Position(display.bounds().min);
        let entity = if display.id() == active_display_id {
            commands.spawn((display, ActiveDisplayMarker))
        } else {
            commands.spawn(display)
        }
        .id();

        commands.trigger(ReadDisplayProperties(entity, false));

        for id in workspaces {
            let active = active_space == Some(id);
            commands.spawn_layout_strip(LayoutStrip::new(id, 0), origin.0, entity, active);
        }
    }
}

/// Syncs each initial `virtual_index == 0` strip's origin onto its display's
/// padded, dock-inset viewport once [`gather_displays`],
/// `ReadDisplayProperties`, and [`gather_initial_processes`] have populated
/// `DockPosition`, notch/menubar overrides, and `Config`.
///
/// Clears any startup [`ViewportMoved`] so `relayout_on_viewport_move` does not
/// apply the initial Dock offset a second time on the first frame.
pub fn sync_initial_strip_origins(
    mut strips: Query<(&LayoutStrip, &ChildOf, &mut Position)>,
    displays: DisplayViewports,
    moved_displays: Query<Entity, With<ViewportMoved>>,
    config: Res<Config>,
    mut commands: Commands,
) {
    for (strip, child_of, mut origin) in &mut strips {
        if strip.virtual_index != 0 || strip.is_fullscreen() {
            continue;
        }
        if let Ok((display, dock)) = displays.get(child_of.parent()) {
            let viewport_min = display.actual_display_bounds(dock, &config).min;
            if origin.0 != viewport_min {
                origin.0 = viewport_min;
            }
        }
    }
    for display in &moved_displays {
        if let Ok(mut entity_commands) = commands.get_entity(display) {
            entity_commands.try_remove::<ViewportMoved>();
        }
    }
}

/// Adds an existing process to the window manager. This is used during initial setup for already running applications.
/// It attempts to create a new `Application` instance from the `BProcess` and attaches it as a child entity.
/// The `ExistingMarker` is then removed from the process entity.
///
/// # Arguments
///
/// * `window_manager` - The `WindowManager` resource for creating new application instances.
/// * `process_query` - A query for existing `BProcess` entities marked with `ExistingMarker`.
/// * `commands` - Bevy commands to spawn entities and manage components.
#[instrument(level = Level::DEBUG, skip_all)]
pub fn add_existing_process(
    window_manager: Res<WindowManager>,
    processes: Populated<(Entity, &BProcess), With<ExistingMarker>>,
    mut commands: Commands,
) {
    for (entity, process) in processes {
        if let Ok(mut entity_commands) = commands.get_entity(entity) {
            entity_commands.try_remove::<ExistingMarker>();
        }
        let Ok(app) = window_manager.new_application(&*process.0) else {
            error!("creating application from process '{}'", process.name());
            continue;
        };
        commands.spawn((app, ExistingMarker, ChildOf(entity)));
    }
}

/// Adds an existing application to the window manager. This is used during initial setup.
/// It observes the application, adds its windows to the manager, and then triggers `SpawnWindowTrigger` events for newly found windows.
/// The `ExistingMarker` is removed from the application entity after processing.
///
/// # Arguments
///
/// * `window_manager` - The `WindowManager` resource for interacting with window management logic.
/// * `displays` - A query for all `Display` entities, used to gather all existing space IDs.
/// * `app_query` - A query for existing `Application` entities marked with `ExistingMarker`.
/// * `commands` - Bevy commands to spawn entities and manage components.
#[instrument(level = Level::DEBUG, skip_all)]
pub fn add_existing_application(
    window_manager: Res<WindowManager>,
    workspaces: Query<&LayoutStrip>,
    fresh_apps: Populated<(&mut Application, Entity), With<ExistingMarker>>,
    config: Res<Config>,
    mut commands: Commands,
) {
    let spaces = workspaces
        .into_iter()
        .map(LayoutStrip::id)
        .collect::<Vec<_>>();
    let thread_pool = AsyncComputeTaskPool::get();

    for (mut app, entity) in fresh_apps {
        // Every app lists no window while the screen is locked, and nothing
        // scans again on unlock. The lock can come after `wait_for_unlock` let
        // the engine start, or while other apps are listed, so each app left,
        // and with them the rest of startup, waits here too.
        if window_manager.screen_locked_fresh() {
            return;
        }
        let mut offscreen_windows = vec![];

        match app.observe() {
            Ok(true) => {
                if let Ok(found) = window_manager
                    .find_existing_application_windows(&mut app, &spaces, &config)
                    .inspect_err(|err| warn!("{err}"))
                {
                    if !found.windows.is_empty() {
                        commands.trigger(SpawnWindowTrigger(found.windows));
                    }
                    offscreen_windows.extend(found.offscreen);
                    if !found.complete
                        && let Ok(mut entity_commands) = commands.get_entity(entity)
                    {
                        entity_commands.try_insert(AwaitingAccessibility::probe_now());
                    }
                }
            }
            result => {
                if let Err(err) = result {
                    debug!("failed to register observers for '{}': {err}", app.name());
                } else {
                    debug!(
                        "'{}' is too busy to observe at startup; waiting for it",
                        app.name()
                    );
                }
                if let Ok(mut entity_commands) = commands.get_entity(entity) {
                    entity_commands.try_insert((
                        PendingApplicationObservation,
                        AwaitingAccessibility::probe_now(),
                    ));
                }
            }
        }
        if let Ok(mut entity_commands) = commands.get_entity(entity) {
            entity_commands.try_remove::<ExistingMarker>();
        }

        if !offscreen_windows.is_empty() {
            let pid = app.pid();
            let bundle_id = app.bundle_id();
            let config = config.clone();
            let bruteforce_task = thread_pool.spawn(async move {
                bruteforce_windows(pid, bundle_id.as_deref(), offscreen_windows, &config)
            });
            commands.spawn(BruteforceWindows(bruteforce_task));
        }
    }
}

/// Finishes the initialization process once all initial windows are loaded.
/// Refreshes displays and initializes focus, preserving native focus when restoring a session.
///
/// # Arguments
///
/// * `windows` - A mutable query for all `Window` components, their `Entity`, and `Has<Unmanaged>` status.
/// * `displays` - A query for all `Display` entities, including whether they have the `ActiveDisplayMarker`.
/// * `window_manager` - The `WindowManager` resource for refreshing displays and getting active space information.
/// * `commands` - Bevy commands to insert components like `FocusedMarker`.
#[instrument(level = Level::DEBUG, skip_all)]
pub fn finish_setup(
    process_query: Query<Entity, With<ExistingMarker>>,
    applications: Query<&Application>,
    mut bruteforce_tasks: Query<(Entity, &mut BruteforceWindows)>,
    mut workspaces: Query<(&mut LayoutStrip, Has<ActiveWorkspaceMarker>, &ChildOf)>,
    window_manager: Res<WindowManager>,
    restoration: Option<Res<PaneruState>>,
    ctx: WindowCtx,
) {
    let WindowCtx {
        windows,
        config,
        mut commands,
    } = ctx;
    if !process_query.is_empty() {
        // The other two add_* functions are still running..
        return;
    }

    // Reap the bruteforced windows.
    if !bruteforce_tasks.is_empty() {
        for (entity, mut job) in &mut bruteforce_tasks {
            if let Some(found_windows) = future::block_on(future::poll_once(&mut job.0)) {
                commands.trigger(SpawnWindowTrigger(found_windows));
                if let Ok(mut entity_commands) = commands.get_entity(entity) {
                    entity_commands.try_despawn();
                }
            }
        }
        // Wait for the next tick to finish initialization.
        return;
    }

    info!(
        "Initialization: found {:?} windows.",
        windows.iter().size_hint()
    );

    let restoring = restoration.is_some() && config.restore_enabled();
    let mut focused_managed_window = false;
    for (mut strip, active_strip, _) in &mut workspaces {
        if strip.virtual_index != 0 {
            continue;
        }
        debug!("space {}: before refresh {strip:?}", strip.id());
        let workspace_windows = window_manager
            .windows_in_workspace(strip.id())
            .inspect_err(|err| {
                warn!("failed to get windows on workspace {}: {err}", strip.id());
            })
            .ok()
            .map(|workspace_windows| {
                workspace_windows
                    .into_iter()
                    .filter_map(|window_id| windows.find_managed(window_id))
                    .filter(|(window, entity)| {
                        if window.is_minimized() {
                            if let Ok(mut entity_commands) = commands.get_entity(*entity) {
                                entity_commands.try_insert(Unmanaged::Minimized);
                            }
                            false
                        } else {
                            true
                        }
                    })
                    .collect::<Vec<_>>()
            });
        let Some(workspace_windows) = workspace_windows else {
            continue;
        };

        // Preserve the order - do not flush existing windows.
        for entity in strip.all_windows() {
            if !workspace_windows.iter().any(|(_, e)| *e == entity) {
                strip.remove(entity);
            }
        }
        for (_, entity) in workspace_windows {
            if !strip.contains(entity) {
                strip.append(entity);
            }
        }
        debug!("space {}: after refresh {strip:?}", strip.id());

        if !restoring
            && active_strip
            && let Some(entity) = strip.first().ok().and_then(crate::ecs::layout::Column::top)
        {
            commands.focus_entity(entity, true);
            focused_managed_window = true;
        }
    }

    // Restoring a session must not activate or raise a window. Mirror native
    // focus instead, as for an all-floating workspace on a fresh launch.
    if !focused_managed_window {
        if let Some(frontmost_app) = applications.iter().find(|app| app.is_frontmost()) {
            if let Ok(focused_window_id) = frontmost_app.focused_window_id()
                && let Some((_, entity)) = windows.find(focused_window_id)
                && let Ok(mut entity_commands) = commands.get_entity(entity)
            {
                entity_commands.try_insert(FocusedMarker);
            } else {
                super::triggers::update_app_passthrough(frontmost_app, &config);
            }
        } else if let Some(bundle_id) = crate::manager::app::native_frontmost_bundle_id() {
            super::triggers::update_bundle_passthrough(&bundle_id, &config);
        }
    }

    commands.remove_resource::<Initializing>();
    commands.trigger(RestoreWindowState);
}

/// How long `add_launched_process` polls a process that is not ready.
const PROCESS_READY_TIMEOUT: Duration = Duration::from_secs(5);

/// The components that make `add_launched_process` poll a process until it
/// can be managed. When the poll ends, the process entity stays, so its
/// observers can send a new launch event when it finishes launching or
/// becomes a regular app.
pub fn launch_watch(name: &str, commands: &mut Commands) -> (FreshMarker, Timeout) {
    let timeout = Timeout {
        on_expire: Some(|entity_commands| {
            entity_commands.try_remove::<(Timeout, FreshMarker)>();
        }),
        ..Timeout::new(
            PROCESS_READY_TIMEOUT,
            Some(format!(
                "Process '{name}' did not become ready in {}s.",
                PROCESS_READY_TIMEOUT.as_secs()
            )),
            commands,
        )
    };
    (FreshMarker, timeout)
}

/// How long `add_launched_application` lists an app's windows after the app
/// becomes observable or shows.
const APP_OBSERVABLE_TIMEOUT: Duration = Duration::from_secs(10);

/// The components that make `add_launched_application` list an app's windows
/// until it finds one the engine does not track. An app that shows gets them
/// again: while it was hidden, its window read as `AXDialog`, and it sends no
/// `AXCreated` when it becomes a standard window. (#431)
pub fn app_listing_watch() -> (FreshMarker, Timeout) {
    (
        FreshMarker,
        Timeout::for_component::<FreshMarker>(APP_OBSERVABLE_TIMEOUT),
    )
}

type FreshProcess = (
    Entity,
    &'static mut BProcess,
    Has<Children>,
    Option<&'static mut AwaitingAccessibility>,
);

fn check_force_manage(config: &Config, process: &mut dyn crate::manager::ProcessApi) -> bool {
    if config.should_force_manage_process(process) {
        debug!(
            "Forcing management of launched process '{}' despite unobservable policy.",
            process.name()
        );
        process.force_manage(true);
        true
    } else {
        false
    }
}

/// Handles the event when a new application is launched. It creates a `Process` and `Application` object,
/// observes the application for events, and adds its windows to the manager.
/// This system processes `BProcess` entities marked with `FreshMarker`.
/// If the process is not yet ready, it continues observing it. If ready, it attempts to create and observe an `Application`.
/// A `Timeout` is added to the application if it takes too long to become observable.
///
/// # Arguments
///
/// * `window_manager` - The `WindowManager` resource for creating new application instances.
/// * `process_query` - A `Populated` query for `(Entity, &mut BProcess, Has<Children>)` with `With<FreshMarker>`.
/// * `commands` - Bevy commands to spawn entities and manage components.
pub(super) fn add_launched_process(
    window_manager: Res<WindowManager>,
    fresh_processes: Populated<FreshProcess, With<FreshMarker>>,
    config: Res<Config>,
    mut commands: Commands,
) {
    let mut already_seen = HashSet::new();

    for (entity, mut process, children, awaiting) in fresh_processes {
        let process = &mut *process.0;

        if !already_seen.insert(process.psn()) {
            continue;
        }

        let forced = check_force_manage(&config, process);

        if !process.ready() {
            // `ready()` may have just resolved `NSRunningApplication` for a
            // process that lacked one at launch, making its bundle ID available
            // for `manage = true` rules. Re-check once and retry readiness so
            // force-managed accessory apps are adopted immediately without
            // leaving an activationPolicy KVO observer behind.
            if forced || !check_force_manage(&config, process) || !process.ready() {
                continue;
            }
        }

        if children {
            // Process already has an attached Application, so finish.
            if let Ok(mut entity_commands) = commands.get_entity(entity) {
                entity_commands.try_remove::<(FreshMarker, PendingWindowRecovery)>();
            }
            continue;
        }

        let Ok(mut app) = window_manager.new_application(process) else {
            error!("creating application from process '{}'", process.name());
            continue;
        };

        match app.observe() {
            Ok(true) => {
                // An app too busy to list its windows in time stays managed, so a
                // window of it that is created or focused later still enters the
                // layout.
                commands.spawn((
                    app,
                    app_listing_watch(),
                    PendingWindowRecovery::default(),
                    ChildOf(entity),
                ));
                if let Ok(mut entity_commands) = commands.get_entity(entity) {
                    entity_commands.try_remove::<(AwaitingAccessibility, PendingWindowRecovery)>();
                }
            }
            Ok(false) => {
                // Each call to a busy app blocks the main loop for the AX
                // timeout, so wait for it off the main thread instead of
                // retrying every tick until the launch watch ends.
                debug!(
                    "'{}' is too busy to observe; waiting for it",
                    process.name()
                );
                let Ok(mut entity_commands) = commands.get_entity(entity) else {
                    continue;
                };
                entity_commands.try_remove::<FreshMarker>();
                match awaiting {
                    Some(mut awaiting) => awaiting.missed(),
                    None => {
                        entity_commands.try_insert(AwaitingAccessibility::probe_now());
                    }
                }
            }
            Err(err) => debug!("failed to register observers {}: {err}", process.name()),
        }
    }
}

type WaitingForAccessibility<'w, 's> = Populated<
    'w,
    's,
    (
        Entity,
        Option<&'static BProcess>,
        Option<&'static Application>,
        &'static mut AwaitingAccessibility,
        Has<PendingApplicationObservation>,
    ),
>;

/// Probes each process or startup application that was too busy to observe or
/// list windows, off the main thread, and re-arms its watch once its app
/// answers.
pub(super) fn await_accessibility(
    waiting: WaitingForAccessibility,
    window_manager: Res<WindowManager>,
    clock: Res<Time>,
    mut commands: Commands,
) {
    const PROBE_INTERVAL: Duration = Duration::from_millis(500);

    for (entity, process, app, mut state, pending_observation) in waiting {
        let Some(pid) = process
            .map(|process| process.pid())
            .or_else(|| app.map(|app| app.pid()))
        else {
            continue;
        };
        let phase = &mut state.phase;
        match phase {
            AccessibilityProbe::Resting(timer) => {
                if timer.tick(clock.delta()).is_finished() {
                    *phase = AccessibilityProbe::Probing(window_manager.probe_accessibility(pid));
                }
            }
            AccessibilityProbe::Probing(task) => match future::block_on(future::poll_once(task)) {
                Some(true) => {
                    *phase = AccessibilityProbe::Answered;
                    if let Some(process) = process {
                        let watch = launch_watch(process.name(), &mut commands);
                        if let Ok(mut entity_commands) = commands.get_entity(entity) {
                            entity_commands.try_insert(watch);
                        }
                    } else if !pending_observation
                        && let Ok(mut entity_commands) = commands.get_entity(entity)
                    {
                        entity_commands.try_insert(app_listing_watch());
                    }
                }
                Some(false) => {
                    *phase =
                        AccessibilityProbe::Resting(Timer::new(PROBE_INTERVAL, TimerMode::Once));
                }
                None => {}
            },
            AccessibilityProbe::Answered => {}
        }
    }
}

type FreshApplications<'w, 's> = Populated<
    'w,
    's,
    (
        &'static mut Application,
        Entity,
        Has<Children>,
        Option<&'static mut AwaitingAccessibility>,
        Has<PendingApplicationObservation>,
    ),
    With<FreshMarker>,
>;

type PendingObservationApplications<'w, 's> = Populated<
    'w,
    's,
    (
        Entity,
        &'static mut Application,
        &'static mut AwaitingAccessibility,
    ),
    With<PendingApplicationObservation>,
>;

/// Adds windows for a newly launched or late-responding application.
/// This system processes `Application` entities marked with `FreshMarker`.
/// It queries the application's window list, filters out already existing windows, and triggers `SpawnWindowTrigger` events for new windows.
/// The `FreshMarker` is removed from the application entity after processing.
///
/// # Arguments
///
/// * `app_query` - A `Populated` query for fresh `Application` entities.
/// * `windows` - A query for all `Window` components, used to check for existing windows.
/// * `commands` - Bevy commands to spawn entities and manage components.
pub(super) fn add_launched_application(
    app_query: FreshApplications,
    windows: Windows,
    window_manager: Res<WindowManager>,
    config: Res<Config>,
    mut commands: Commands,
) {
    // TODO: maybe refactor this with add_existing_application_windows()
    let find_window = |window_id| windows.find(window_id);
    // Every app lists no window while the screen is locked.
    let screen_locked = window_manager.screen_locked();

    for (app, entity, has_children, awaiting, pending_observation) in app_query {
        let listed = app.window_list(&config);
        let complete = listed.complete && !screen_locked;
        let mut create_windows = listed.windows;
        // Retain the non-existing windows, so they can be created.
        create_windows.retain(|window| find_window(window.id()).is_none());

        if !complete && let Some(mut awaiting) = awaiting {
            if !create_windows.is_empty() {
                debug!(
                    "spawn! (polling path found {} new windows for {entity})",
                    create_windows.len(),
                );
                commands.trigger(SpawnWindowTrigger(create_windows));
            }
            debug!(
                "'{}' did not answer for every window; backing off until it responds",
                app.name()
            );
            if let Ok(mut entity_commands) = commands.get_entity(entity) {
                entity_commands.try_remove::<FreshMarker>();
            }
            awaiting.missed();
            continue;
        }
        if complete
            && !pending_observation
            && awaiting.is_some()
            && let Ok(mut entity_commands) = commands.get_entity(entity)
        {
            entity_commands.try_remove::<AwaitingAccessibility>();
        }

        // An app that did not answer for every window is listed again on the
        // next tick, until its launch timeout ends.
        if !complete {
            debug!(
                "{} did not answer for every window; listing it again",
                app.name()
            );
        }
        if !create_windows.is_empty() {
            if complete && let Ok(mut entity_commands) = commands.get_entity(entity) {
                entity_commands.try_remove::<FreshMarker>();
            }
            debug!(
                "spawn! (polling path found {} new windows for {entity})",
                create_windows.len(),
            );
            commands.trigger(SpawnWindowTrigger(create_windows));
        } else if has_children && complete {
            // Windows were already created via AXCreated notification path.
            // Remove FreshMarker so the Timeout gets cleaned up.
            debug!("removing FreshMarker from {entity}: windows already created via AXCreated");
            if let Ok(mut entity_commands) = commands.get_entity(entity) {
                entity_commands.try_remove::<FreshMarker>();
            }
        }
    }
}

/// Retry on the retained Application, preserving already registered callbacks.
pub(super) fn retry_application_observers(
    mut apps: PendingObservationApplications,
    mut commands: Commands,
) {
    for (entity, mut app, mut awaiting) in &mut apps {
        if !awaiting.is_answered() {
            continue;
        }
        match app.observe() {
            Ok(true) => {
                if let Ok(mut entity_commands) = commands.get_entity(entity) {
                    entity_commands
                        .try_remove::<PendingApplicationObservation>()
                        .try_insert(app_listing_watch());
                }
                debug!("application observers ready for pid {}", app.pid());
            }
            result => {
                if let Err(err) = result {
                    debug!("failed to register observers for '{}': {err}", app.name());
                }
                awaiting.missed();
            }
        }
    }
}

// Creation notifications can arrive while AX is unresponsive,
// or before update_frame can read a usable rect. Retaining an observer alone
// cannot replay that event. Retry newly launched applications with no managed
// children at one-second intervals for a bounded recovery window, and despawn
// headless or permanently unobservable processes once that window expires.
pub(super) fn recover_windowless_applications(
    mut apps: RecoverableApplications,
    config: Res<Config>,
    mut commands: Commands,
) {
    for (entity, app, child_of, recovery, pending_observation) in &mut apps {
        if !pending_observation && let Some(app) = app {
            let windows = app.window_list(&config);
            if !windows.windows.is_empty() {
                commands.trigger(SpawnWindowTrigger(windows.windows));
                continue;
            }
        }
        if let Some(mut recovery) = recovery {
            recovery.0 = recovery.0.saturating_sub(1);
            if recovery.0 > 0 {
                continue;
            }
            let despawn_target = if app.is_none() {
                Some(entity)
            } else if pending_observation {
                Some(child_of.map_or(entity, ChildOf::parent))
            } else {
                None
            };
            if let Some(target) = despawn_target {
                if let Ok(mut entity_commands) = commands.get_entity(target) {
                    entity_commands.try_despawn();
                }
            } else if let Ok(mut entity_commands) = commands.get_entity(entity) {
                entity_commands.try_remove::<PendingWindowRecovery>();
            }
        }
    }
}

/// Cleans up entities which have been initializing for too long, specifically `BProcess` or `Application` entities.
/// This system removes the `Timeout` component from entities that are no longer `Fresh`.
///
/// This can be processes which are not yet observable or applications which keep failing to
/// register some of the observers.
///
/// # Arguments
///
/// * `cleanup` - A `Populated` query for `(Entity, Has<FreshMarker>, &Timeout)` components, targeting `BProcess` or `Application` entities.
/// * `commands` - Bevy commands to remove components.
pub(super) fn fresh_marker_cleanup(cleanup: TimedOutSpawns, mut commands: Commands) {
    for (entity, fresh, _) in cleanup {
        if !fresh && let Ok(mut entity_commands) = commands.get_entity(entity) {
            // Process was ready before the timer finished.
            entity_commands.try_remove::<Timeout>();
        }
    }
}

/// A Bevy system that ticks `Timeout` timers and despawns entities when their timers finish.
/// This system is responsible for cleaning up entities that have exceeded their allotted time for an operation.
///
/// # Arguments
///
/// * `timers` - A `Populated` query for `(Entity, &mut Timeout)` components.
/// * `clock` - The Bevy `Time` resource for getting the delta time.
/// * `commands` - Bevy commands to despawn entities.
pub(super) fn timeout_ticker(
    timers: Populated<(Entity, &mut Timeout)>,
    clock: Res<Time>,
    mut commands: Commands,
) {
    for (entity, mut timeout) in timers {
        if timeout.timer.is_finished() {
            if let Some(system_id) = timeout.system_id.take() {
                commands.run_system(system_id);
                commands.unregister_system(system_id);
            }
            if let Ok(mut entity_commands) = commands.get_entity(entity) {
                if let Some(on_expire) = timeout.on_expire {
                    trace!("Expiring component timer on {entity}.");
                    on_expire(&mut entity_commands);
                } else {
                    trace!("Despawning entity {entity} due to timeout.");
                    entity_commands.try_despawn();
                }
            }
        } else {
            timeout.timer.tick(clock.delta());
        }
    }
}

/// Set by [`pump_events`] when it has already published this frame's
/// uncoalesced [`crate::events::PointerMotion`] samples, so
/// [`demux_input_events`] only mirrors `Event` motion in unit tests that bypass
/// the pump.
#[derive(Resource, Default)]
pub struct PumpedPointerMotion(pub bool);

/// Republishes the pointer and gesture events onto [`InputEvent`], so the input
/// systems do not have to sift the whole stream for them every frame.
///
/// Runs right after [`pump_events`], which is what puts this frame's events on
/// the stream in the first place.
pub fn demux_input_events(
    mut messages: MessageReader<Event>,
    mut input: MessageWriter<InputEvent>,
    mut pointer_motion: MessageWriter<crate::events::PointerMotion>,
    mut pumped: ResMut<PumpedPointerMotion>,
) {
    let mirror_motion = !std::mem::take(&mut pumped.0);
    for event in messages.read() {
        if event.is_input() {
            if mirror_motion
                && let Event::MouseMoved {
                    point,
                    delta_y,
                    timestamp,
                    ..
                }
                | Event::MouseDragged {
                    point,
                    delta_y,
                    timestamp,
                    ..
                } = *event
            {
                pointer_motion.write(crate::events::PointerMotion {
                    point,
                    delta_y,
                    timestamp,
                });
            }
            input.write(InputEvent(event.clone()));
        }
    }
}

/// Records every pointer motion sample in arrival order for horizontal mouse
/// warp, then coalesces consecutive `MouseMoved` events to the latest sample
/// while flushing on every other event (including non-input notifications like
/// `WindowResized`).
pub fn push_pumped_event(
    event: Event,
    pending_mouse: &mut Option<Event>,
    received_events: &mut Vec<Event>,
    pointer_motion: &mut Vec<crate::events::PointerMotion>,
) {
    if let Event::MouseMoved {
        point,
        delta_y,
        timestamp,
        ..
    }
    | Event::MouseDragged {
        point,
        delta_y,
        timestamp,
        ..
    } = event
    {
        pointer_motion.push(crate::events::PointerMotion {
            point,
            delta_y,
            timestamp,
        });
    }
    if matches!(event, Event::MouseMoved { .. }) {
        *pending_mouse = Some(event);
    } else {
        received_events.extend(pending_mouse.take());
        received_events.push(event);
    }
}

/// A command that changes the desktop in view gets a frame of its own. Then what
/// macOS reported before it still counts for the desktop that the user leaves,
/// and what comes after it finds the new one. Returns the event to take now, and
/// whether the batch ends. A command that has to wait goes to `held`.
fn split_batch(
    event: Event,
    batch_is_empty: bool,
    held: &mut Option<Event>,
) -> (Option<Event>, bool) {
    let alone = matches!(
        &event,
        Event::Command { command: Command::Window(operation) } if is_desktop_operation(operation)
    );
    if alone && !batch_is_empty {
        *held = Some(event);
        return (None, true);
    }
    (Some(event), alone)
}

/// Records when the active work of the current frame began (immediately after
/// `pump_cocoa_event_loop` returns), so [`report_slow_frame`] excludes idle OS sleep.
#[derive(Resource, Default)]
pub struct FrameWorkStart(pub Option<Instant>);

/// Active frame duration above which we emit a rate-limited `paneru::perf` warning.
pub const SLOW_FRAME_THRESHOLD: Duration = Duration::from_millis(50);
const SLOW_FRAME_WARN_INTERVAL: Duration = Duration::from_secs(5);

/// Emits a rate-limited `paneru::perf` warning when active frame work exceeds
/// [`SLOW_FRAME_THRESHOLD`], feeding Miri's local diagnostics summary.
pub fn report_slow_frame(
    mut frame_work_start: ResMut<FrameWorkStart>,
    mut last_warn: Local<Option<Instant>>,
) {
    let Some(started) = frame_work_start.0.take() else {
        return;
    };
    let elapsed = started.elapsed();
    if elapsed >= SLOW_FRAME_THRESHOLD
        && last_warn.is_none_or(|prev| prev.elapsed() >= SLOW_FRAME_WARN_INTERVAL)
    {
        *last_warn = Some(Instant::now());
        warn!(
            target: "paneru::perf",
            tick_ms = elapsed.as_millis(),
            "slow frame tick"
        );
    }
}

#[derive(SystemParam)]
pub struct PumpOutputs<'w> {
    exit: MessageWriter<'w, AppExit>,
    messages: MessageWriter<'w, Event>,
    pointer_motion: MessageWriter<'w, crate::events::PointerMotion>,
    pumped: ResMut<'w, PumpedPointerMotion>,
    frame_work_start: Option<ResMut<'w, FrameWorkStart>>,
    overview: Option<Res<'w, crate::ecs::overview::Overview>>,
    conflict: ResMut<'w, crate::ecs::conflict::WindowConflictGuard>,
}

impl PumpOutputs<'_> {
    fn write_exit(&mut self, permission_revoked: bool) {
        self.exit.write(if permission_revoked {
            AppExit::from_code(crate::manager::PERMISSION_REVOKED_EXIT_CODE)
        } else {
            AppExit::Success
        });
    }

    /// Hands the engine a batch of events, with window commands going to the
    /// overview while it is open.
    fn write_events(&mut self, events: Vec<Event>) {
        let open = self
            .overview
            .as_ref()
            .is_some_and(|overview| overview.is_open());
        self.messages
            .write_batch(crate::ecs::overview::redirect(open, events));
    }
}

#[derive(SystemParam)]
pub struct PumpTimers<'s> {
    timeout: Local<'s, u32>,
    backlog: Local<'s, bool>,
    /// A command that waits for the next frame. See [`split_batch`].
    held: Local<'s, Option<Event>>,
    last_trust_check: Local<'s, Option<Instant>>,
    last_tap_check: Local<'s, Option<Instant>>,
}

impl PumpTimers<'_> {
    /// The command that waited for this frame, or else the next event.
    fn next_event(&mut self, events: &Receiver<Event>) -> Result<Event, TryRecvError> {
        self.held.take().map_or_else(|| events.try_recv(), Ok)
    }
}

fn active_wait_timeout_ms(
    frame_active: bool,
    animation_step: Option<&AnimationStep>,
    fallback_ms: u32,
    backlog: bool,
) -> u32 {
    if frame_active
        && let Some(rem_ms) = animation_step.and_then(|step| step.remaining_until_next_ms())
    {
        if backlog {
            fallback_ms.min(rem_ms)
        } else {
            rem_ms
        }
    } else {
        fallback_ms
    }
}

fn update_pump_timeout(timeout: &mut u32, drained: bool, frame_active: bool, low_power: bool) {
    if drained {
        let timeout_limit = if frame_active {
            LOOP_MAX_TIMEOUT_FRAME_ACTIVE_MS
        } else if low_power {
            LOOP_MAX_TIMEOUT_LOWPOWER_MS
        } else {
            LOOP_MAX_TIMEOUT_MS
        };
        *timeout = next_pump_timeout(*timeout, timeout_limit);
    } else {
        // Still backed up: come straight back rather than sleeping on it.
        *timeout = LOOP_TIMEOUT_STEP;
    }
}

pub fn pump_events(
    mut out: PumpOutputs,
    low_power_mode: Option<Res<LowPowerMode>>,
    animation_step: Option<Res<AnimationStep>>,
    incoming_events: Option<NonSend<Receiver<Event>>>,
    platform: Option<NonSendMut<Pin<Box<PlatformCallbacks>>>>,
    activity: FrameActivity,
    mut timers: PumpTimers,
) {
    let Some((ref mut platform, incoming_events)) = platform.zip(incoming_events) else {
        // No platform interface or incoming event pipe - probably executing in a unit test.
        return;
    };

    if platform.accessibility_api_disabled() {
        warn!("Accessibility API disabled; releasing input taps and exiting");
        platform.disable_input_tap();
        out.write_exit(true);
        return;
    }

    let wait_timeout_ms = active_wait_timeout_ms(
        activity.mid_frame(),
        animation_step.as_deref(),
        *timers.timeout,
        *timers.backlog,
    )
    .min(activity.pending_focus_timeout_ms().unwrap_or(u32::MAX));
    platform.pump_cocoa_event_loop(cocoa_wait_timeout_secs(
        wait_timeout_ms,
        *timers.last_trust_check,
        Instant::now(),
    ));
    let work_started = Instant::now();
    if let Some(ref mut start) = out.frame_work_start {
        start.0 = Some(work_started);
    }

    let deadline = work_started + PUMP_BUDGET;
    let mut received_events = Vec::new();
    let mut motion_samples = Vec::new();
    let mut pending_mouse = None;
    let mut woke = false;

    // `true` when the channel went quiet, `false` when a cap sent us home with
    // events still queued. Only the quiet case may back the poll timeout off.
    let drained = loop {
        // Checked before the receive so a burst cannot keep extending the stay:
        // whatever is left stays in the channel for the next frame.
        if received_events.len() >= PUMP_MAX_EVENTS || Instant::now() >= deadline {
            trace!(
                "pump_events: yielding the frame with {} events taken",
                received_events.len()
            );
            break false;
        }

        // Non-blocking drain: the Cocoa pump above already did this frame's
        // sleeping, so an empty channel means we can proceed immediately
        // without paying an extra millisecond of wait latency.
        match timers.next_event(&incoming_events) {
            Ok(Event::Exit) | Err(TryRecvError::Disconnected) => {
                platform.disable_input_tap();
                out.write_exit(platform.accessibility_revoked());
                return;
            }
            Ok(Event::Yield) => return out.conflict.stop_now(&mut out.exit),
            Ok(event) => {
                woke |= matches!(event, Event::SystemWoke { .. } | Event::ScreenUnlocked);
                *timers.timeout = LOOP_TIMEOUT_STEP;
                let empty = received_events.is_empty() && pending_mouse.is_none();
                let (event, ends) = split_batch(event, empty, &mut timers.held);
                if let Some(event) = event {
                    push_pumped_event(
                        event,
                        &mut pending_mouse,
                        &mut received_events,
                        &mut motion_samples,
                    );
                }
                if ends {
                    break false;
                }
            }
            Err(TryRecvError::Empty) => break true,
        }
    };

    received_events.extend(pending_mouse.take());
    out.write_events(received_events);
    out.pointer_motion.write_batch(motion_samples);
    out.pumped.0 = true;

    *timers.backlog = !drained;
    update_pump_timeout(
        &mut timers.timeout,
        drained,
        activity.mid_frame(),
        low_power_mode.is_some_and(|low_power| low_power.0),
    );

    if platform.accessibility_api_disabled()
        || woke
        || timers
            .last_trust_check
            .is_none_or(|last| last.elapsed() >= AX_TRUST_CHECK_INTERVAL)
    {
        *timers.last_trust_check = Some(Instant::now());
        if platform.accessibility_revoked() {
            warn!("Accessibility permission revoked; releasing input taps and exiting");
            platform.disable_input_tap();
            out.write_exit(true);
            return;
        }
    }

    // macOS can invalidate the event tap while the machine sleeps without ever
    // notifying the callback, which kills every keybinding, click and swipe
    // while the socket and the layout engine carry on as normal. Waking is the
    // usual trigger, so sweep on a slow timer too for the deaths without one.
    if woke
        || timers
            .last_tap_check
            .is_none_or(|last| last.elapsed() >= TAP_HEALTH_CHECK_INTERVAL)
    {
        *timers.last_tap_check = Some(Instant::now());
        verify_tap_health(platform, woke, &mut out.exit);
    }
}

fn verify_tap_health(
    platform: &mut Pin<Box<PlatformCallbacks>>,
    woke: bool,
    exit: &mut MessageWriter<AppExit>,
) {
    match platform.ensure_input_tap_alive() {
        TapHealth::Healthy => {}
        TapHealth::PermissionRevoked => {
            platform.disable_input_tap();
            exit.write(AppExit::from_code(
                crate::manager::PERMISSION_REVOKED_EXIT_CODE,
            ));
        }
        health => warn!("input tap not healthy (woke={woke}), recovery: {health:?}"),
    }
}

/// Spawns a process that was already running at startup. One that isn't
/// Regular yet, such as an app keeping its Dock icon hidden while it sits in
/// the menu bar, is kept with its activation policy watched (`ready` arms
/// that), so it is adopted when it turns Regular, as a launched one is.
pub fn spawn_initial_process(mut process: BProcess, forced: bool, commands: &mut Commands) {
    if process.is_observable() || forced {
        if forced {
            debug!(
                "Forcing management of existing process '{}' despite unobservable policy.",
                process.name()
            );
            process.force_manage(true);
        } else {
            debug!("Adding existing process {}", process.name());
        }
        commands.spawn((ExistingMarker, process));
    } else if process.ready() {
        // Turned Regular since `is_observable` asked.
        commands.spawn((ExistingMarker, process));
    } else {
        debug!(
            "Existing application '{}' is not observable yet, watching its activation policy.",
            process.name(),
        );
        commands.spawn(process);
    }
}

pub fn gather_initial_processes(
    receiver: Option<NonSendMut<Receiver<Event>>>,
    config: Res<Config>,
    mut displays: Query<&mut Display>,
    mut commands: Commands,
    mut exit: MessageWriter<AppExit>,
) {
    let Some(receiver) = receiver else {
        // Probably running in a mock environment, ignore.
        return;
    };
    let mut initial_processes: Vec<BProcess> = Vec::new();
    let mut exiting = false;
    loop {
        match receiver.recv() {
            Ok(Event::ProcessesLoaded) => break,
            Ok(
                Event::Exit
                | Event::Yield
                | Event::Command {
                    command: Command::Quit,
                },
            )
            | Err(_) => {
                exiting = true;
                break;
            }
            Ok(Event::ApplicationLaunched { psn, observer }) => {
                let process: BProcess = Process::new(&psn, observer.clone()).into();
                if process.pid() != 0 {
                    initial_processes.push(process);
                } else {
                    debug!("Skipping process with PID 0 (likely kernel_task).");
                }
            }
            Ok(event) => warn!("Stray event during initial process gathering: {event:?}"),
        }
    }

    if exiting {
        // This run never saw the whole layout, so it must not write
        // the session that the next start restores.
        commands.remove_resource::<StateFile>();
        exit.write(AppExit::Success);
        return;
    }

    let height = config.menubar_height();
    for mut display in &mut displays {
        display.set_menubar_height_override(height);
    }

    while let Some(process) = initial_processes.pop() {
        let forced = config.should_force_manage_process(&**process);
        spawn_initial_process(process, forced, &mut commands);
    }
}

#[derive(Default)]
pub(super) struct OverlayWindowConfigCache {
    window_id: Option<WinID>,
    focused_border_radius: Option<f64>,
    detected_border_radius: Option<f64>,
    fullscreen_window_id: Option<WinID>,
    is_full_screen: bool,
}

impl OverlayWindowConfigCache {
    /// Clears cached fullscreen state so the next active overlay pass re-probes
    /// AX instead of trusting a value cached before an early-return frame
    /// consumed `Changed<Bounds>` or `Added<ActiveWorkspaceMarker>`.
    fn invalidate_fullscreen(&mut self) {
        self.fullscreen_window_id = None;
    }

    /// Returns the focused window's fullscreen state, re-probing AX only when
    /// focus, window bounds, or active workspace changed rather than on every
    /// horizontal position step during an animation.
    fn resolve_fullscreen(
        &mut self,
        window_id: WinID,
        bounds_changed: bool,
        workspace_activated: bool,
        probe: impl FnOnce() -> bool,
    ) -> bool {
        if self.fullscreen_window_id != Some(window_id) || bounds_changed || workspace_activated {
            self.fullscreen_window_id = Some(window_id);
            self.is_full_screen = probe();
        }
        self.is_full_screen
    }
}

/// The active strip, and whether a swipe or a picture cover moves it.
type ActiveStripMotion<'w, 's> = Populated<
    'w,
    's,
    (
        Has<Scrolling>,
        Has<crate::ecs::strip_cover::CoverSlide>,
        Has<crate::ecs::strip_cover::CoverMorph>,
        &'static LayoutStrip,
        bevy::ecs::change_detection::Ref<'static, ActiveWorkspaceMarker>,
    ),
>;

#[derive(SystemParam)]
pub(super) struct OverlayEnv<'w, 's> {
    mission_control_active: Res<'w, MissionControlActive>,
    drag: Option<Res<'w, DragState>>,
    config: Res<'w, Config>,
    theme: Option<Res<'w, SystemTheme>>,
    window_manager: Res<'w, WindowManager>,
    focused_resized: Query<'w, 's, (), (With<FocusedMarker>, Changed<Bounds>)>,
}

pub(super) fn update_overlays(
    active_workspace: ActiveStripMotion,
    windows: Windows,
    applications: Query<&Application>,
    overlay_mgr: Option<NonSendMut<OverlayManager>>,
    env: OverlayEnv,
    mut window_config_cache: Local<OverlayWindowConfigCache>,
) {
    use crate::overlay::BorderParams;

    let Some(mut overlay_mgr) = overlay_mgr else {
        return;
    };

    let dim_opacity = env.config.dim_inactive_opacity();
    let border_enabled = env.config.border_active_window();

    if env.config.is_changed() {
        window_config_cache.window_id = None;
        window_config_cache.invalidate_fullscreen();
    }

    // Hide overlays during swipe, drag, mission control, native fullscreen spaces,
    // or briefly after a space change (macOS space-switch animation).
    let Some((swiping, sliding, resizing, active_strip, active_marker)) =
        active_workspace.iter().next()
    else {
        window_config_cache.invalidate_fullscreen();
        return;
    };

    let dragging = env.drag.is_some_and(|drag| drag.is_dragging());

    // A picture cover moves pictures, not the windows the overlays follow.
    if swiping
        || sliding
        || resizing
        || dragging
        || env.mission_control_active.0
        || active_strip.is_fullscreen()
    {
        window_config_cache.invalidate_fullscreen();
        overlay_mgr.hide_all();
        return;
    }

    if dim_opacity == 0.0 && !border_enabled {
        window_config_cache.invalidate_fullscreen();
        overlay_mgr.remove_all();
        return;
    }

    let Some((window, entity)) = windows.focused() else {
        window_config_cache.invalidate_fullscreen();
        overlay_mgr.hide_all();
        return;
    };
    let focused_window_id = window.id();
    let is_full_screen = window_config_cache.resolve_fullscreen(
        focused_window_id,
        !env.focused_resized.is_empty(),
        active_marker.is_added(),
        || window.is_full_screen(),
    );
    let show_overlay = !is_full_screen
        && (active_strip.contains(entity)
            // if the window is floating, check whether it's present in the workspace.
            || env
                .window_manager
                .windows_in_workspace(active_strip.id())
                .is_ok_and(|ids| ids.contains(&focused_window_id)));

    if !show_overlay {
        // No managed window on the active workspace has focus — hide the overlay rather than
        // dimming everything or drawing a ghost border around an off-screen window.
        overlay_mgr.hide_all();
        return;
    }

    // Find the focused managed window's absolute CG frame.
    let focused_abs_cg = {
        let frame = window.frame();
        let margins = window.margins();
        let origin = frame.min + margins.min;
        let size = frame.size() - margins.min - margins.max;
        Some(IRect::from_corners(origin, origin + size))
    };

    let border_params = if border_enabled {
        if window_config_cache.window_id != Some(focused_window_id) || env.config.is_changed() {
            let Some((window, _, parent)) = windows.find_parent(focused_window_id) else {
                return;
            };
            let Ok(app) = applications.get(parent) else {
                return;
            };
            let properties = WindowProperties::new(app, window, &env.config);
            window_config_cache.window_id = Some(focused_window_id);
            window_config_cache.focused_border_radius = properties.border_radius();
            window_config_cache.detected_border_radius = window.border_radius();
        }

        let calculated_radius = match env.config.border_radius() {
            BorderRadiusOption::Auto => window_config_cache.detected_border_radius.unwrap_or(10.0),
            BorderRadiusOption::Value(value) => value.max(0.0),
        };

        Some(BorderParams {
            color: env
                .config
                .border_color(env.theme.is_some_and(|theme| theme.is_dark)),
            opacity: env.config.border_opacity(),
            width: env.config.border_width(),
            radius: window_config_cache
                .focused_border_radius
                .unwrap_or(calculated_radius),
        })
    } else {
        window_config_cache.window_id = None;
        None
    };

    let dim_color = env.config.dim_inactive_color();
    overlay_mgr.update(
        dim_opacity,
        dim_color,
        focused_abs_cg,
        border_params.as_ref(),
    );
}

#[instrument(level = Level::TRACE, skip_all)]
pub(super) fn commit_window_frame(
    strips: Query<(&LayoutStrip, &ChildOf)>,
    mut windows: ChangedWindowFrames,
    mut conflict: Option<ResMut<crate::ecs::conflict::WindowConflictGuard>>,
) {
    if conflict
        .as_deref()
        .is_some_and(crate::ecs::conflict::WindowConflictGuard::is_tripped)
    {
        return;
    }
    for (entity, mut window, position, bounds, (covered, parked), unmanaged) in &mut windows {
        let size = bounds.map(|bounds| bounds.0);
        let track_write = !unmanaged && conflict.is_some();
        let before = track_write.then(|| window.frame());
        crate::platform::with_autoreleasepool(|| match (position, size) {
            (Some(position), Some(size)) => {
                let frame = IRect::from_corners(position.0, position.0 + size);
                // The corner of a display can reach into the next one. A parked
                // window that got its size there would go to a Space of that.
                if covered || parked {
                    window.place_moved_first(frame);
                } else {
                    window.place(frame);
                }
            }
            (Some(position), None) => window.reposition(position.0),
            (None, Some(size)) => window.resize(size),
            (None, None) => {}
        });
        if let Some(before) = before
            && let Some(ref mut conflict) = conflict
        {
            let target = window.frame();
            if target != before
                && strips
                    .iter()
                    .any(|(strip, _)| crate::ecs::drag::tiled_in(strip, entity))
            {
                conflict.record_write(entity, target);
            }
        }
    }
}

/// Ends each window's [`PlacedUnderCover`] once its frame is written.
pub(super) fn finish_covered_placements(
    placed: Populated<Entity, With<PlacedUnderCover>>,
    mut commands: Commands,
) {
    for entity in &placed {
        if let Ok(mut entity_commands) = commands.get_entity(entity) {
            entity_commands.try_remove::<PlacedUnderCover>();
        }
    }
}

/// Windows awaiting post-refresh or post-move position verification.
type VerifiableWindows<'w, 's> = Populated<
    'w,
    's,
    (
        Entity,
        &'static mut Window,
        &'static Position,
        &'static mut VerifyWindowPosition,
    ),
    (
        Without<FloatingMaximized>,
        Without<RepositionMarker>,
        Without<Unmanaged>,
    ),
>;

#[instrument(level = Level::TRACE, skip_all)]
pub(super) fn verify_window_position(
    mut windows: VerifiableWindows,
    drag: Option<Res<DragState>>,
    scrolling_strips: Query<&LayoutStrip, With<Scrolling>>,
    hidden_strips: Query<&LayoutStrip, Without<SelectedVirtualMarker>>,
    window_manager: Res<WindowManager>,
    mut conflict: Option<ResMut<crate::ecs::conflict::WindowConflictGuard>>,
    mut commands: Commands,
) {
    if window_manager.screen_locked() {
        return;
    }
    let held_window = drag.as_deref().and_then(DragState::held_window);
    let scrolling_windows: EntityHashSet = scrolling_strips
        .iter()
        .flat_map(LayoutStrip::all_windows)
        .collect();
    let parked_windows: EntityHashSet = hidden_strips
        .iter()
        .flat_map(LayoutStrip::all_windows)
        .collect();
    let in_place = |entity: Entity, origin: Origin, place: Origin| {
        origin == place || (parked_windows.contains(&entity) && is_near(origin, place))
    };
    let done = std::sync::Mutex::new(Vec::new());
    let written = std::sync::Mutex::new(Vec::new());
    let mark_done = |entity: Entity| {
        if let Ok(mut list) = done.lock() {
            list.push(entity);
        }
    };

    // One window per task: each `update_frame` is a cross-process AX call, so
    // a slow app must not hold up verification for windows of other apps.
    windows
        .par_iter_mut()
        .batching_strategy(bevy::ecs::batching::BatchingStrategy::fixed(1))
        .for_each(|(entity, mut window, position, mut verification)| {
            if held_window == Some(entity) || scrolling_windows.contains(&entity) {
                mark_done(entity);
                return;
            }
            // Checked once the engine's own write has landed, without spending
            // an attempt on the frame the window is leaving.
            if window.write_pending() || verification.waiting() {
                return;
            }
            crate::platform::with_autoreleasepool(|| match window.update_frame() {
                Ok(frame) if in_place(entity, frame.min, position.0) => {
                    mark_done(entity);
                }
                // An app that cannot answer (frozen, or the window is gone)
                // costs an AX timeout per read: give up rather than write
                // blindly and read again; the next reconcile queues a check.
                Err(_) => mark_done(entity),
                Ok(frame) => {
                    if frame.min.x != position.0.x {
                        info!(
                            "verify: window {} drifted to {}, restoring to {}",
                            window.id(),
                            frame.min,
                            position.0,
                        );
                    }
                    window.reposition(position.0);
                    if let Ok(mut list) = written.lock() {
                        list.push((entity, window.frame()));
                    }
                    if verification.tick() {
                        mark_done(entity);
                    }
                }
            });
        });

    if let Some(ref mut conflict) = conflict {
        for (entity, frame) in written.into_inner().unwrap_or_default() {
            conflict.record_write(entity, frame);
        }
    }
    for entity in done.into_inner().unwrap_or_default() {
        if let Ok(mut entity_commands) = commands.get_entity(entity) {
            entity_commands.try_remove::<VerifyWindowPosition>();
        }
    }
}

/// How long a flash message takes to fade out at the end of its time.
const FLASH_FADE: Duration = Duration::from_millis(300);

/// A flash message's opacity with `remaining` time left: full until the last
/// [`FLASH_FADE`], then fading to nothing. A message that faded over its
/// whole time was hard to read for most of it.
fn flash_opacity(remaining: Duration) -> f32 {
    (remaining.as_secs_f32() / FLASH_FADE.as_secs_f32()).min(1.0)
}

pub fn update_flash_messages(
    messages: Populated<(Entity, &FlashMessage, &Timeout)>,
    active_display: Single<(&Display, Entity), With<ActiveDisplayMarker>>,
    flash_mgr: Option<NonSendMut<FlashMessageManager>>,
    mut commands: Commands,
) {
    let Some(mut flash_manager) = flash_mgr else {
        return;
    };

    if messages.is_empty() {
        flash_manager.remove();
        return;
    }

    let (display, _) = *active_display;
    let bounds = display.bounds();
    let top_right = IVec2::new(bounds.max.x, bounds.min.y);

    // When several FlashMessages coexist (rapid keypresses spawn a fresh
    // one per workspace switch before the previous timer expires), the
    // naïve loop would call `show()` for every one of them in arbitrary
    // order — the OSD ends up flickering between strings, and the moment
    // any one of them expires its `is_finished()` branch calls
    // `flash_manager.remove()` even though the newer ones are still
    // alive. Keep the newest (most time remaining), despawn the rest,
    // and render exactly once.
    let mut alive: Option<(Entity, &str, &Timeout)> = None;
    let mut stale: Vec<Entity> = Vec::new();
    for (entity, FlashMessage(flash), timeout) in messages {
        if timeout.timer.is_finished() {
            stale.push(entity);
            continue;
        }
        match alive {
            None => alive = Some((entity, flash, timeout)),
            Some((prev_entity, _, prev_timeout)) => {
                if timeout.timer.remaining() > prev_timeout.timer.remaining() {
                    stale.push(prev_entity);
                    alive = Some((entity, flash, timeout));
                } else {
                    stale.push(entity);
                }
            }
        }
    }

    for entity in stale {
        if let Ok(mut entity_commands) = commands.get_entity(entity) {
            entity_commands.try_despawn();
        }
    }

    if let Some((_, flash, timeout)) = alive {
        let opacity = flash_opacity(timeout.timer.remaining());
        flash_manager.show(flash, opacity, top_right);
    } else {
        flash_manager.remove();
    }
}

pub fn update_low_power_state(low_power_mode: Option<ResMut<LowPowerMode>>) {
    let Some(mut state) = low_power_mode else {
        return;
    };
    state.0 = crate::platform::is_low_power_mode_enabled();
}

#[instrument(level = Level::DEBUG, skip_all)]
pub fn window_creation_event(
    mut messages: MessageReader<Event>,
    mut commands: Commands,
    config: Res<Config>,
    apps: Query<&Application>,
) {
    for event in messages.read() {
        let Event::WindowCreated { element } = event else {
            continue;
        };

        if let Ok(window) = WindowOS::new_for_creation(element, &config, |pid| {
            apps.iter()
                .find(|app| app.pid() == pid)
                .and_then(|app| app.bundle_id())
        })
        .inspect_err(|err| {
            trace!("not adding window {element:?}: {err}");
        })
        .map(|window| Window::new(Box::new(window)))
        {
            commands.trigger(SpawnWindowTrigger(vec![window]));
        }
    }
}

#[cfg(test)]
mod startup_exit_tests {
    use std::sync::mpsc::channel;

    use bevy::prelude::*;

    use super::gather_initial_processes;
    use crate::commands::Command;
    use crate::config::Config;
    use crate::events::Event;

    #[test]
    fn quit_command_and_disconnect_during_startup_stop_cleanly() {
        // `paneru send-cmd quit`, or a request to yield, received ahead of
        // `ProcessesLoaded`.
        let quit = Event::Command {
            command: Command::Quit,
        };
        for asked in [quit, Event::Yield] {
            let (sender, receiver) = channel();
            sender.send(asked).expect("send quit");
            sender.send(Event::ProcessesLoaded).expect("send loaded");

            let mut app = App::new();
            app.insert_resource(Config::defaults().expect("defaults should parse"));
            app.insert_non_send(receiver);
            app.add_systems(Startup, gather_initial_processes);
            app.update();

            assert_eq!(app.should_exit(), Some(AppExit::Success));
        }

        // Channel disconnected before `ProcessesLoaded`.
        {
            let (sender, receiver) = channel::<Event>();
            drop(sender);

            let mut app = App::new();
            app.insert_resource(Config::defaults().expect("defaults should parse"));
            app.insert_non_send(receiver);
            app.add_systems(Startup, gather_initial_processes);
            app.update();

            assert_eq!(app.should_exit(), Some(AppExit::Success));
        }
    }

    #[test]
    fn overlay_fullscreen_cache_skips_ax_probe_on_position_only_updates() {
        let mut cache = super::OverlayWindowConfigCache::default();
        let mut probes = 0;

        // First call for window 1 probes AX.
        assert!(!cache.resolve_fullscreen(1, false, false, || {
            probes += 1;
            false
        }));
        assert_eq!(probes, 1);

        // Position-only animation ticks for the same window reuse the cached value.
        for _ in 0..10 {
            assert!(!cache.resolve_fullscreen(1, false, false, || {
                probes += 1;
                true
            }));
        }
        assert_eq!(probes, 1);

        // Bounds change (e.g. entering fullscreen) re-probes.
        assert!(cache.resolve_fullscreen(1, true, false, || {
            probes += 1;
            true
        }));
        assert_eq!(probes, 2);

        // Subsequent position-only tick retains `true` without probing.
        assert!(cache.resolve_fullscreen(1, false, false, || {
            probes += 1;
            false
        }));
        assert_eq!(probes, 2);

        // Workspace activation re-probes.
        assert!(!cache.resolve_fullscreen(1, false, true, || {
            probes += 1;
            false
        }));
        assert_eq!(probes, 3);

        // Focus change to another window re-probes.
        assert!(cache.resolve_fullscreen(2, false, false, || {
            probes += 1;
            true
        }));
        assert_eq!(probes, 4);

        // Invalidation (e.g. after a Mission Control / CoverSlide / disabled-overlay
        // early return consumed Changed<Bounds>) forces the next pass to re-probe.
        cache.invalidate_fullscreen();
        assert!(!cache.resolve_fullscreen(2, false, false, || {
            probes += 1;
            false
        }));
        assert_eq!(probes, 5);
    }
}
