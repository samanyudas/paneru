use bevy::app::AppExit;
use bevy::ecs::change_detection::{DetectChanges, DetectChangesMut, Ref};
use bevy::ecs::component::Component;
use bevy::ecs::entity::{Entity, EntityHashMap};
use bevy::ecs::hierarchy::{ChildOf, Children};
use bevy::ecs::message::{MessageReader, MessageWriter};
use bevy::ecs::query::{Added, Changed, Has, Or, With, Without};
use bevy::ecs::resource::Resource;
use bevy::ecs::system::{
    Commands, Local, NonSend, NonSendMut, Populated, Query, Res, ResMut, Single,
};
use bevy::math::IRect;
use bevy::tasks::AsyncComputeTaskPool;
use bevy::tasks::futures_lite::future;
use bevy::time::{Time, Timer, TimerMode};
use objc2_foundation::NSPoint;
use std::collections::{HashMap, HashSet};
use std::pin::Pin;
use std::sync::mpsc::{Receiver, TryRecvError};
use std::task::Poll;
use std::time::{Duration, Instant};
use tracing::{Level, debug, error, info, instrument, trace, warn};

use super::{
    AccessibilityProbe, ActiveDisplayMarker, AwaitingAccessibility, BProcess, ExistingMarker,
    FreshMarker, PlacedUnderCover, RepositionMarker, ResizeMarker, ResizeMotion,
    SpawnWindowTrigger, Timeout, VerifyWindowPosition, VerifyWindowSize,
};

use crate::config::{Config, decorations::BorderRadiusOption};
use crate::ecs::display::FloatingLayer;
use crate::ecs::drag::{
    DragOverlayHandle, DragState, NativeFrame, NativeResizeStart, TilingRestore, tiled_in,
};
use crate::ecs::ease::{self, PositionEase, SizeEase};
use crate::ecs::layout::{Column, LayoutStrip, RestoreTo};
use crate::ecs::maximize::{FloatingMaximized, FrameHold, MaximizeRefused};
use crate::ecs::native_membership::{NativeMembership, NativeScope, stranded};
use crate::ecs::params::{ActiveDisplay, FrameActivity, WindowCtx, Windows};
use crate::ecs::shared_edge::Slide;
use crate::ecs::state::{PaneruState, SaveSession, StateFile};
use crate::ecs::triggers::{adopt_refused_size, widen_column_siblings};
use crate::ecs::{
    ActiveWorkspaceMarker, Bounds, BruteforceWindows, DockPosition, FlashMessage, FocusedMarker,
    Initializing, LowPowerMode, MaximumHeight, MinimumHeight, MissionControlActive, Position,
    PreLaunchFrame, PresentedOrigin, ReadDisplayProperties, RestoreWindowState, Scrolling,
    SpawnCommandsExt, SystemTheme, Unmanaged, WidthLimits, WidthRatio, WindowProperties,
};
use crate::events::{Event, InputEvent};
use crate::manager::{
    Application, Display, Origin, Process, Size, Window, WindowManager, WindowOS,
    bruteforce_windows,
};
use crate::overlay::{FlashMessageManager, OverlayManager};
use crate::platform::input::TapHealth;
use crate::platform::{Pid, PlatformCallbacks, WinID};

// Keep partially registered observers alive during slow AX startup.
// A separate, low-frequency retry must not gate discovery of usable windows.
#[derive(bevy::ecs::component::Component)]
pub(super) struct PendingApplicationObservation;

// Bounded post-launch recovery budget (in 1s ticks) for newly launched
// processes and applications whose initial `FreshMarker` grace period expired
// before readiness, observer registration, or their first window settled.
#[derive(bevy::ecs::component::Component)]
pub(crate) struct PendingWindowRecovery(u32);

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

type NativeFrameWindows<'w, 's> = Query<
    'w,
    's,
    (
        Entity,
        &'static mut Window,
        &'static mut Position,
        &'static mut Bounds,
        Option<&'static Unmanaged>,
        Option<&'static ResizeMarker>,
        Has<VerifyWindowSize>,
        Has<RepositionMarker>,
        (
            Option<&'static MinimumHeight>,
            Option<&'static MaximumHeight>,
            Option<&'static WidthLimits>,
            Option<&'static MaximizeRefused>,
            Has<crate::ecs::OversizedWidth>,
        ),
    ),
    (
        Without<LayoutStrip>,
        Without<FloatingMaximized>,
        Without<FrameHold>,
    ),
>;

type ChangedWindowFrames<'w, 's> = Populated<
    'w,
    's,
    (
        Entity,
        &'static mut Window,
        Option<Ref<'static, Position>>,
        Option<Ref<'static, Bounds>>,
        Option<&'static mut WidthRatio>,
        Has<PlacedUnderCover>,
    ),
    (
        Or<(Changed<Position>, Changed<Bounds>)>,
        Without<FloatingMaximized>,
    ),
>;

const ANIMATE_SNAP_THRESHOLD: f32 = 5.0;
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

        commands.trigger(ReadDisplayProperties(entity));

        for id in workspaces {
            let active = active_space == Some(id);
            commands.spawn_layout_strip(LayoutStrip::new(id, 0), origin.0, entity, active);
            commands.spawn((FloatingLayer::new(id), ChildOf(entity)));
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
pub(crate) fn add_existing_process(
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
pub(crate) fn add_existing_application(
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
        let mut offscreen_windows = vec![];

        let observed = app.observe().is_ok_and(|result| result);
        if !observed && let Ok(mut entity_commands) = commands.get_entity(entity) {
            entity_commands.try_insert(PendingApplicationObservation);
        }
        if observed
            && let Ok((found_windows, offscreen)) = window_manager
                .find_existing_application_windows(&mut app, &spaces, &config)
                .inspect_err(|err| warn!("{err}"))
        {
            offscreen_windows.extend(offscreen);
            commands.trigger(SpawnWindowTrigger(found_windows));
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
pub(crate) fn finish_setup(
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
            && let Some(entity) = strip.first().ok().and_then(|column| column.top())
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
pub(crate) fn launch_watch(name: &str, commands: &mut Commands) -> (FreshMarker, Timeout) {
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
pub(crate) fn app_listing_watch() -> (FreshMarker, Timeout) {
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

/// Probes each process that was too busy to observe, off the main thread, and
/// gives it a fresh launch watch once its app answers.
pub(super) fn await_accessibility(
    waiting: Populated<(Entity, &BProcess, &mut AwaitingAccessibility)>,
    window_manager: Res<WindowManager>,
    clock: Res<Time>,
    mut commands: Commands,
) {
    const PROBE_INTERVAL: Duration = Duration::from_millis(500);

    for (entity, process, mut state) in waiting {
        let phase = &mut state.phase;
        match phase {
            AccessibilityProbe::Resting(timer) => {
                if timer.tick(clock.delta()).is_finished() {
                    *phase = AccessibilityProbe::Probing(
                        window_manager.probe_accessibility(process.pid()),
                    );
                }
            }
            AccessibilityProbe::Probing(task) => match future::block_on(future::poll_once(task)) {
                Some(true) => {
                    *phase = AccessibilityProbe::Answered;
                    let watch = launch_watch(process.name(), &mut commands);
                    if let Ok(mut entity_commands) = commands.get_entity(entity) {
                        entity_commands.try_insert(watch);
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

/// Adds windows for a newly launched application.
/// This system processes `Application` entities marked with `FreshMarker`.
/// It queries the application's window list, filters out already existing windows, and triggers `SpawnWindowTrigger` events for new windows.
/// The `FreshMarker` is removed from the application entity after processing.
///
/// # Arguments
///
/// * `app_query` - A `Populated` query for `(&mut Application, Entity)` with `With<FreshMarker>`.
/// * `windows` - A query for all `Window` components, used to check for existing windows.
/// * `commands` - Bevy commands to spawn entities and manage components.
pub(super) fn add_launched_application(
    app_query: Populated<(&mut Application, Entity, Has<Children>), With<FreshMarker>>,
    windows: Windows,
    config: Res<Config>,
    mut commands: Commands,
) {
    // TODO: maybe refactor this with add_existing_application_windows()
    let find_window = |window_id| windows.find(window_id);

    for (app, entity, has_children) in app_query {
        let listed = app.window_list(&config);
        let mut create_windows = listed.windows;
        // Retain the non-existing windows, so they can be created.
        create_windows.retain(|window| find_window(window.id()).is_none());

        // An app that did not answer for every window is listed again on the
        // next tick, until its launch timeout ends.
        if !listed.complete {
            debug!(
                "{} did not answer for every window; listing it again",
                app.name()
            );
        }
        if !create_windows.is_empty() {
            if listed.complete
                && let Ok(mut entity_commands) = commands.get_entity(entity)
            {
                entity_commands.try_remove::<FreshMarker>();
            }
            debug!(
                "spawn! (polling path found {} new windows for {entity})",
                create_windows.len(),
            );
            commands.trigger(SpawnWindowTrigger(create_windows));
        } else if has_children && listed.complete {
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
    mut apps: Populated<(Entity, &mut Application), With<PendingApplicationObservation>>,
    mut commands: Commands,
) {
    for (entity, mut app) in &mut apps {
        if app.observe().is_ok_and(|ready| ready) {
            if let Ok(mut entity_commands) = commands.get_entity(entity) {
                entity_commands.try_remove::<PendingApplicationObservation>();
            }
            debug!("application observers ready for pid {}", app.pid());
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

/// Upper bound on a pass's animation time while motion is already running:
/// a 30fps tick, matching the scroll integrator's `MAX_STEP_SECS`, so a
/// stalled pass steps on instead of jumping.
const MAX_ANIMATION_STEP_SECS: f64 = 1.0 / 30.0;

/// The animation time of this pass, in seconds, which every ease steps by.
///
/// With nothing in motion the pump sleeps up to 500ms (2s in low power mode)
/// until an event, such as a key press, wakes it. `Time` is sampled right after
/// `pump_events` in `First`, so that sleep shows up only in the waking pass's
/// `delta`, never in the pass that follows. Capping an idle-wakeup pass to one
/// active frame keeps a slide's first step from jumping.
#[derive(Clone, Copy, Debug, Default, Resource)]
pub(crate) struct AnimationStep {
    secs: f64,
}

impl AnimationStep {
    pub(crate) fn secs(self) -> f64 {
        self.secs
    }
}

/// How much of a pass's `delta` an ease steps by. A pass that starts with
/// nothing in motion counts at most one active frame, so a slide's first
/// step is one frame's share. Once motion runs, a pass counts its whole
/// elapsed time up to a 30fps tick, so the slide keeps its pace.
fn animation_step(delta: f64, moving: bool) -> f64 {
    if moving {
        delta.clamp(0.0, MAX_ANIMATION_STEP_SECS)
    } else {
        delta.min(f64::from(LOOP_MAX_TIMEOUT_FRAME_ACTIVE_MS) / 1000.0)
    }
}

/// Sets [`AnimationStep`] after `Time` samples the pump interval, while
/// [`FrameActivity`] still describes how the previous pass ended.
pub(crate) fn step_animation_clock(
    activity: FrameActivity,
    time: Res<Time>,
    mut step: ResMut<AnimationStep>,
) {
    step.secs = animation_step(time.delta_secs_f64(), activity.mid_frame());
}

/// One step of an ease from `current` toward `target` by the fraction `t`
/// of what is left: where it lands, and whether that is `target`. Snaps
/// once within a few points of the target, so the move ends promptly.
pub(crate) fn ease_step(current: Origin, target: Origin, t: f32) -> (Origin, bool) {
    let lerped = current.as_vec2().lerp(target.as_vec2(), t);
    if (target.as_vec2() - lerped).length() <= ANIMATE_SNAP_THRESHOLD {
        (target, true)
    } else {
        (lerped.round().as_ivec2(), false)
    }
}

/// The curve and duration of a motion: a resize's short ease-out, or the
/// spring.
fn motion_curve(resizing: bool, config: &Config) -> (ease::Curve, f64) {
    if resizing {
        (ease::Curve::EaseOut, ease::resize_duration(config))
    } else {
        (ease::Curve::Spring, ease::duration(config))
    }
}

/// Each moving entity, its ease, and whether a resize moves it.
type Moves = (
    &'static mut Position,
    Entity,
    Ref<'static, RepositionMarker>,
    &'static mut PositionEase,
    Has<ResizeMotion>,
);

/// Each resizing entity, its ease, and whether a resize moves it.
type Resizes = (
    &'static mut Bounds,
    Entity,
    Ref<'static, ResizeMarker>,
    &'static mut SizeEase,
    Has<ResizeMotion>,
);

/// An entity whose resize motion has no move or resize left.
type ResizeMotionsDone = (
    With<ResizeMotion>,
    Without<RepositionMarker>,
    Without<ResizeMarker>,
);

/// This is a Bevy system that runs on `Update`. It moves windows to their
/// target positions, as indicated by the `RepositionMarker` component, along
/// the curve in [`ease`](crate::ecs::ease), which `animation_speed` in the
/// `Config` makes shorter or longer. Each new target, or a marker set afresh,
/// starts a motion that carries on the speed the window had, so a window that
/// chases a target that moves keeps up with it. The window's
/// [`PositionEase`] stays once the move ends, so a move that follows at once
/// carries its speed on.
///
/// [`finish_repositions`] ends the move once the window is at its target.
#[instrument(level = Level::TRACE, skip_all)]
pub(super) fn animate_entities(
    animate: Populated<Moves>,
    step: Res<AnimationStep>,
    time: Res<Time>,
    config: Res<Config>,
) {
    let now = time.elapsed_secs_f64();
    for (mut position, entity, marker, mut ease, resizing) in animate {
        let (curve, duration) = motion_curve(resizing, &config);
        let RepositionMarker(origin) = *marker;
        let t = ease.0.step_on(
            curve,
            position.0,
            origin,
            marker.is_added(),
            (now, step.secs()),
            duration,
        );
        let (new_pos, _) = ease_step(position.0, origin, t);
        trace!(
            "entity {entity} source {} dest {origin} t {t:.3} moving to {new_pos}",
            position.0,
        );
        position.0 = new_pos;
    }
}

/// Removes the `RepositionMarker` of each entity at its target. Runs after
/// pacing, which can hold a window short of the target its ease snapped to.
pub(super) fn finish_repositions(
    moves: Populated<(Entity, &Position, &RepositionMarker)>,
    mut commands: Commands,
) {
    for (entity, position, RepositionMarker(target)) in &moves {
        if position.0 == *target
            && let Ok(mut entity_commands) = commands.get_entity(entity)
        {
            entity_commands.try_remove::<RepositionMarker>();
        }
    }
}

/// Animates window resizing.
/// This is a Bevy system that runs on `Update`. It resizes windows to their
/// target dimensions, as indicated by the `ResizeMarker` component, along the
/// same curve and at the same pace as [`animate_entities`], so a window that
/// moves and resizes at once keeps both in step.
/// [`finish_resizes`] ends the resize once the window has its target size.
#[instrument(level = Level::TRACE, skip_all)]
pub(super) fn animate_resize_entities(
    animate: Populated<Resizes>,
    step: Res<AnimationStep>,
    time: Res<Time>,
    config: Res<Config>,
) {
    let now = time.elapsed_secs_f64();
    for (mut bounds, entity, marker, mut ease, resizing) in animate {
        let (curve, duration) = motion_curve(resizing, &config);
        let ResizeMarker(size) = *marker;
        let t = ease.0.step_on(
            curve,
            bounds.0,
            size,
            marker.is_added(),
            (now, step.secs()),
            duration,
        );
        let (new_size, _) = ease_step(bounds.0, size, t);
        trace!(
            "entity {entity} source {} dest {size} t {t:.3} resizing to {new_size}",
            bounds.0,
        );
        bounds.0 = new_size;
    }
}

/// Removes the `ResizeMarker` of each entity at its target size. Runs after
/// pacing, which can hold a window wider than the size its ease snapped to.
pub(super) fn finish_resizes(
    resizes: Populated<(Entity, &Bounds, &ResizeMarker)>,
    mut commands: Commands,
) {
    for (entity, bounds, ResizeMarker(target)) in &resizes {
        if bounds.0 == *target
            && let Ok(mut entity_commands) = commands.get_entity(entity)
        {
            entity_commands.try_remove::<ResizeMarker>();
        }
    }
}

/// Ends the [`ResizeMotion`] of each entity with no move or resize left.
pub(super) fn finish_resize_motions(
    done: Populated<Entity, ResizeMotionsDone>,
    mut commands: Commands,
) {
    for entity in &done {
        if let Ok(mut entity_commands) = commands.get_entity(entity) {
            entity_commands.try_remove::<ResizeMotion>();
        }
    }
}

/// Set by [`pump_events`] when it has already published this frame's
/// uncoalesced [`crate::events::PointerMotion`] samples, so
/// [`demux_input_events`] only mirrors `Event` motion in unit tests that bypass
/// the pump.
#[derive(Resource, Default)]
pub(crate) struct PumpedPointerMotion(pub bool);

/// Republishes the pointer and gesture events onto [`InputEvent`], so the input
/// systems do not have to sift the whole stream for them every frame.
///
/// Runs right after [`pump_events`], which is what puts this frame's events on
/// the stream in the first place.
pub(crate) fn demux_input_events(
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
pub(crate) fn push_pumped_event(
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

#[allow(clippy::too_many_arguments)]
pub(crate) fn pump_events(
    mut exit: MessageWriter<AppExit>,
    mut messages: MessageWriter<Event>,
    mut pointer_motion: MessageWriter<crate::events::PointerMotion>,
    mut pumped: ResMut<PumpedPointerMotion>,
    low_power_mode: Option<Res<LowPowerMode>>,
    incoming_events: Option<NonSend<Receiver<Event>>>,
    platform: Option<NonSendMut<Pin<Box<PlatformCallbacks>>>>,
    activity: FrameActivity,
    mut timeout: Local<u32>,
    mut last_trust_check: Local<Option<Instant>>,
    mut last_tap_check: Local<Option<Instant>>,
) {
    let Some((ref mut platform, incoming_events)) = platform.zip(incoming_events) else {
        // No platform interface or incoming event pipe - probably executing in a unit test.
        return;
    };

    if platform.accessibility_api_disabled() {
        warn!("Accessibility API disabled; releasing input taps and exiting");
        platform.disable_input_tap();
        exit.write(AppExit::from_code(
            crate::manager::PERMISSION_REVOKED_EXIT_CODE,
        ));
        return;
    }

    // Deliberately not paced to a frame period: waiting a full period put a
    // floor under how soon a pump could start, so an event landing right after
    // one returned had to wait out the rest of it. That latency is worse than
    // the redundant work skipping the wait costs.
    platform.pump_cocoa_event_loop(cocoa_wait_timeout_secs(
        *timeout,
        *last_trust_check,
        Instant::now(),
    ));

    let deadline = Instant::now() + PUMP_BUDGET;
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
        match incoming_events.try_recv() {
            Ok(Event::Exit) | Err(TryRecvError::Disconnected) => {
                platform.disable_input_tap();
                let code = if platform.accessibility_revoked() {
                    AppExit::from_code(crate::manager::PERMISSION_REVOKED_EXIT_CODE)
                } else {
                    AppExit::Success
                };
                exit.write(code);
                return;
            }
            Ok(event) => {
                woke |= matches!(event, Event::SystemWoke { .. });
                push_pumped_event(
                    event,
                    &mut pending_mouse,
                    &mut received_events,
                    &mut motion_samples,
                );
                *timeout = LOOP_TIMEOUT_STEP;
            }
            Err(TryRecvError::Empty) => break true,
        }
    };

    received_events.extend(pending_mouse.take());
    messages.write_batch(received_events);
    pointer_motion.write_batch(motion_samples);
    pumped.0 = true;

    if drained {
        let frame_active = activity.mid_frame();
        let low_power = low_power_mode.is_some_and(|low_power| low_power.0);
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

    if platform.accessibility_api_disabled()
        || woke
        || last_trust_check.is_none_or(|last| last.elapsed() >= AX_TRUST_CHECK_INTERVAL)
    {
        *last_trust_check = Some(Instant::now());
        if platform.accessibility_revoked() {
            warn!("Accessibility permission revoked; releasing input taps and exiting");
            platform.disable_input_tap();
            exit.write(AppExit::from_code(
                crate::manager::PERMISSION_REVOKED_EXIT_CODE,
            ));
            return;
        }
    }

    // macOS can invalidate the event tap while the machine sleeps without ever
    // notifying the callback, which kills every keybinding, click and swipe
    // while the socket and the layout engine carry on as normal. Waking is the
    // usual trigger, so sweep on a slow timer too for the deaths without one.
    if woke || last_tap_check.is_none_or(|last| last.elapsed() >= TAP_HEALTH_CHECK_INTERVAL) {
        *last_tap_check = Some(Instant::now());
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
}

/// A move or resize notification whose frame is not read yet. It arrived
/// while the engine's own write to the window was still on its way, and
/// reading the frame then would see the frame the window is leaving, so it
/// is read once the write has landed. Or its read is asked of the app's
/// writer, and waits for the app's answer. The app may have changed the
/// window since, and dropping the notification would lose that change.
#[derive(Clone, Copy, Component, Debug, Default)]
pub(crate) struct DeferredFrameRead {
    moved: bool,
    resized: bool,
    /// The read is asked, so the engine runs frames until the app answers.
    pub(crate) asked: bool,
}

/// Windows whose frame is read again without a fresh notification: a native
/// resize or tile restore in progress, or a notification deferred until the
/// engine's own write landed.
type FrameRechecks<'w, 's> = Query<
    'w,
    's,
    (
        Entity,
        Has<NativeResizeStart>,
        Option<&'static DeferredFrameRead>,
    ),
    Or<(With<NativeResizeStart>, With<DeferredFrameRead>)>,
>;

/// How many times the engine writes a tiled window's place back after its
/// app moved it, before it lets the app keep the place it chose. An app that
/// moves the window again after each write would otherwise fight the engine
/// without end.
const FOREIGN_MOVE_ANSWERS: u8 = 3;
/// How long after the last such move the answers start again. A person who
/// runs a window-snapping app's Move Left again a few seconds later gets an
/// answer each time.
const FOREIGN_MOVE_FIGHT: Duration = Duration::from_secs(1);

/// The engine's recent answers to an app moving a tiled window off `slot`,
/// and when the app last did.
#[derive(Component)]
pub(crate) struct ForeignMoveAnswers {
    slot: Origin,
    last: Duration,
    count: u8,
}

/// Whether the engine writes `slot` back once more after an app moved the
/// window off it at `now`, and records that answer.
fn answer_foreign_move(
    answers: &mut Query<&mut ForeignMoveAnswers>,
    commands: &mut Commands,
    entity: Entity,
    slot: Origin,
    now: Duration,
) -> bool {
    let fresh = ForeignMoveAnswers {
        slot,
        last: now,
        count: 1,
    };
    match answers.get_mut(entity) {
        Ok(mut answered)
            if answered.slot == slot && now.saturating_sub(answered.last) < FOREIGN_MOVE_FIGHT =>
        {
            answered.last = now;
            if answered.count >= FOREIGN_MOVE_ANSWERS {
                return false;
            }
            answered.count += 1;
        }
        Ok(mut answered) => *answered = fresh,
        Err(_) => {
            if let Ok(mut entity_commands) = commands.get_entity(entity) {
                entity_commands.try_insert(fresh);
            }
        }
    }
    true
}

#[allow(clippy::too_many_lines, clippy::too_many_arguments)]
#[instrument(level = Level::TRACE, skip_all)]
pub(crate) fn window_frame_update(
    mut messages: MessageReader<Event>,
    mut windows: NativeFrameWindows,
    mut workspaces: Query<(Entity, &mut LayoutStrip, &mut Position, Option<&ChildOf>)>,
    rechecks: FrameRechecks,
    swipes: Query<&Scrolling>,
    tiling: TilingRestore,
    window_manager: Res<WindowManager>,
    drag: Res<DragState>,
    displays: Query<(&Display, Option<&DockPosition>)>,
    config: Res<Config>,
    mut native: ResMut<NativeMembership>,
    mut answers: Query<&mut ForeignMoveAnswers>,
    presented: Query<(&PresentedOrigin, Has<Slide>)>,
    mut drop_undo: Option<ResMut<crate::ecs::drag::DropUndo>>,
    time: Res<Time>,
    mut commands: Commands,
) {
    let swiping = swipes.iter().any(|scrolling| scrolling.is_user_swiping);
    let mut notified = if swiping {
        Vec::new()
    } else {
        notified_windows(&mut messages, &windows)
    };
    // Windows whose app reported a change this frame: a read asked before
    // then may have been answered before the change.
    let fresh: Vec<Entity> = notified.iter().map(|(entity, ..)| *entity).collect();
    for (entity, moved, _) in &notified {
        if *moved {
            native.moved(*entity);
        }
    }
    for (entity, _, deferred) in &rechecks {
        let read = deferred.copied().unwrap_or_default();
        match notified
            .iter_mut()
            .find(|(notified, ..)| *notified == entity)
        {
            Some((_, moved, resized)) => {
                *moved |= read.moved;
                *resized |= read.resized;
            }
            None => notified.push((entity, read.moved, read.resized)),
        }
    }

    let mut updated_limits = std::collections::HashMap::new();
    let mut updated_resizes = std::collections::HashMap::new();
    for (entity, moved, resized) in notified {
        let Ok((_, mut window, position, bounds, unmanaged, resize, verifying, repositioning, _)) =
            windows.get_mut(entity)
        else {
            if rechecks
                .get(entity)
                .is_ok_and(|(_, _, deferred)| deferred.is_some())
                && let Ok(mut entity_commands) = commands.get_entity(entity)
            {
                entity_commands.try_remove::<DeferredFrameRead>();
            }
            continue;
        };
        let strip = workspaces
            .iter()
            .find(|(_, strip, _, _)| strip.contains(entity));
        let strip_space = strip.map(|(_, strip, _, _)| strip.id());
        let tiled =
            unmanaged.is_none() && strip.is_some_and(|(_, strip, _, _)| tiled_in(strip, entity));
        let (native_resize, deferred, asked) =
            rechecks
                .get(entity)
                .map_or((false, false, false), |(_, native, deferred)| {
                    (
                        native,
                        deferred.is_some(),
                        deferred.is_some_and(|read| read.asked),
                    )
                });
        if !tiled
            && native_resize
            && let Ok(mut entity_commands) = commands.get_entity(entity)
        {
            entity_commands.try_remove::<NativeResizeStart>();
        }
        let hidden = matches!(unmanaged, Some(Unmanaged::Minimized | Unmanaged::Hidden));
        let floating = matches!(unmanaged, Some(Unmanaged::Floating));
        if hidden
            && deferred
            && let Ok(mut entity_commands) = commands.get_entity(entity)
        {
            entity_commands.try_remove::<DeferredFrameRead>();
        }
        if swiping
            || hidden
            || !(moved
                || resized
                || asked
                || (tiled && tiling.due(entity, strip.map(|(_, strip, _, _)| strip))))
        {
            continue;
        }
        // The engine's own write is still on its way. A tile restore or a
        // native resize is checked again next frame anyway. A notification
        // waits for the write to land.
        if window.write_pending() {
            if (moved || resized)
                && let Ok(mut entity_commands) = commands.get_entity(entity)
            {
                entity_commands.try_insert(DeferredFrameRead {
                    moved,
                    resized,
                    asked: false,
                });
            }
            continue;
        }
        let queued_resize = updated_resizes.get(&entity).copied().flatten();
        // A busy app can leave the read unanswered for the whole
        // Accessibility timeout, so the app's writer asks it, and the frame
        // after it answers reads the answer.
        let new_frame = match window.poll_frame(fresh.contains(&entity)) {
            Poll::Pending => {
                if let Ok(mut entity_commands) = commands.get_entity(entity) {
                    entity_commands.try_insert(DeferredFrameRead {
                        moved,
                        resized,
                        asked: true,
                    });
                }
                continue;
            }
            Poll::Ready(read) => {
                if deferred && let Ok(mut entity_commands) = commands.get_entity(entity) {
                    entity_commands.try_remove::<DeferredFrameRead>();
                }
                let Ok(new_frame) = read else {
                    if tiled && queued_resize.is_none() {
                        tiling.retry(entity, &mut commands);
                    }
                    continue;
                };
                new_frame
            }
        };
        let engine = resize.is_some() || verifying || queued_resize.is_some();
        let managed = IRect::from_corners(position.0, position.0 + bounds.0);
        let outcome = if !tiled {
            NativeFrame::Ordinary
        } else if queued_resize.is_some() {
            tiling.observe_superseded_refusal(
                entity,
                new_frame,
                managed,
                window.margins(),
                &mut commands,
            )
        } else {
            tiling.observe(
                entity,
                new_frame,
                managed,
                strip.map(|(_, strip, position, _)| (strip, position.0.x)),
                window.margins(),
                &mut commands,
            )
        };

        let only_moved = matches!(outcome, NativeFrame::Moved);
        let adopts_move = match outcome {
            NativeFrame::Deferred => false,
            NativeFrame::Restored(strip_x) => {
                if let Some(x) = strip_x
                    && let Some((_, _, mut strip_position, _)) = workspaces
                        .iter_mut()
                        .find(|(_, strip, _, _)| strip.contains(entity))
                {
                    strip_position.0.x = x;
                }
                false
            }
            NativeFrame::Refused(expected_size) => {
                adopt_refused_frame(
                    entity,
                    expected_size,
                    new_frame,
                    &mut windows,
                    &workspaces,
                    &mut updated_limits,
                    &mut updated_resizes,
                    &mut commands,
                );
                false
            }
            NativeFrame::KeptRefusal => {
                keep_refused_height(entity, new_frame, &mut windows, &mut commands);
                false
            }
            NativeFrame::Settled => {
                if let Some(strip_entity) = adopt_native_size(
                    entity,
                    new_frame,
                    &mut windows,
                    &mut workspaces,
                    &displays,
                    &config,
                    &mut commands,
                ) && let Some(ref mut undo) = drop_undo
                {
                    undo.clear_for_strip(strip_entity);
                }
                !repositioning
            }
            NativeFrame::Ordinary => {
                // macOS can report a floating window's zoom as a move an
                // update before the resize. The new `Position` with the old
                // `Bounds` would write the old size back.
                if (resized || floating) && !engine {
                    // The user's edge resize of a maximized window ends
                    // maximize, and the window keeps the width it was given.
                    if tiling.user_resizes(entity) {
                        if let Some((strip_entity, _, _, _)) =
                            workspaces.iter().find(|(_, strip, _, _)| {
                                strip.contains(entity) && tiled_in(strip, entity)
                            })
                            && let Some(ref mut undo) = drop_undo
                        {
                            undo.clear_for_strip(strip_entity);
                        }
                        if let Some((_, mut strip, _, _)) = workspaces
                            .iter_mut()
                            .find(|(_, strip, _, _)| strip.maximized(entity).is_some())
                        {
                            strip.unmaximize(entity, RestoreTo::Here);
                            commands.write_message(SaveSession);
                        }
                    }
                    if let Some(strip_entity) = adopt_native_size(
                        entity,
                        new_frame,
                        &mut windows,
                        &mut workspaces,
                        &displays,
                        &config,
                        &mut commands,
                    ) && let Some(ref mut undo) = drop_undo
                    {
                        undo.clear_for_strip(strip_entity);
                    }
                }
                // Our own move, echoed back: `animate_entities` lerps from the
                // current `Position`, so overwriting it with the echoed frame
                // mid-animation restarts each step from behind, and the two
                // chase each other.
                // A left-corner resize of a floating window moves its origin,
                // and its app can report only the resize. The new `Bounds`
                // writes the frame back, so a stale `Position` would undo
                // the move.
                (moved || !tiled) && !repositioning
            }
            NativeFrame::Moved => moved && !repositioning,
        };
        if adopts_move
            && let Ok((_, _, mut position, ..)) = windows.get_mut(entity)
            && position.0 != new_frame.min
        {
            let placed = IRect::from_corners(position.0, position.0 + new_frame.size());
            // The arrangement as it is now. The engine reads a display change
            // only once it settles, and macOS carries windows with their
            // display before that.
            let stranding = || {
                let bounds: Vec<_> = window_manager
                    .present_displays()
                    .into_iter()
                    .map(|(display, _)| display.bounds())
                    .collect();
                stranded(new_frame, bounds.iter().copied()) && !stranded(placed, bounds)
            };
            let display_of = |frame: IRect| {
                displays
                    .iter()
                    .find(|(display, _)| display.bounds().contains(frame.center()))
                    .map(|(display, _)| display.id())
            };
            // Whether the engine has read the arrangement macOS has now. While
            // a display moves, macOS carries its windows before the engine
            // reads the new bounds, and a carried window can stay inside the
            // old bounds.
            let arrangement_read = || {
                let mut present: Vec<_> = window_manager
                    .present_displays()
                    .into_iter()
                    .map(|(display, _)| (display.id(), display.physical_bounds()))
                    .collect();
                let mut known: Vec<_> = displays
                    .iter()
                    .map(|(display, _)| (display.id(), display.physical_bounds()))
                    .collect();
                present.sort_by_key(|(id, _)| *id);
                known.sort_by_key(|(id, _)| *id);
                present == known
            };
            // Whether the window's strip is the Space its display shows. macOS
            // files a window that the engine moves into the Space its display
            // shows, so a window in a hidden Space gets no write.
            let shown = |display| {
                strip_space.is_some()
                    && window_manager.active_display_space(display).ok() == strip_space
            };
            // An app moved its tiled window on the same display without a
            // resize, as a window-snapping app's Move Left does. The window
            // keeps its place in the strip, so it goes back to its column. A
            // window the left button holds, even from outside its title bar,
            // goes where the pointer takes it, and a window that macOS carries
            // to another display, or off every display, is handled below.
            let slot = presented.get(entity).ok();
            // Where an answer writes the window: its slot, unless a slide
            // across a shared edge owns `Position`.
            let target = match slot {
                Some((origin, false)) => origin.0,
                _ => position.0,
            };
            let home = IRect::from_corners(target, target + new_frame.size());
            let displaced = || {
                only_moved
                    && !drag.holds_window()
                    && !window_manager.left_button_down()
                    && display_of(new_frame).is_some_and(|to| {
                        display_of(placed) == Some(to) && display_of(home) == Some(to) && shown(to)
                    })
                    && arrangement_read()
            };
            if tiled && *drag == DragState::Idle && stranding() {
                // An app moved its tiled window off every display, as System
                // Settings does after you rearrange the displays in it. A
                // window a person holds goes where the pointer takes it.
                if let Ok(mut entity_commands) = commands.get_entity(entity) {
                    entity_commands.try_insert(VerifyWindowPosition::default());
                }
            } else if tiled
                && displaced()
                && answer_foreign_move(
                    &mut answers,
                    &mut commands,
                    entity,
                    // The slot the layout placed the window in. `Position`
                    // holds the app's origin once the engine stops answering,
                    // and must not start the count again.
                    slot.map_or(position.0, |(origin, _)| origin.0),
                    time.elapsed(),
                )
            {
                // Back to the slot, even after the engine let an app keep
                // another place.
                position.0 = target;
                // A check already under way keeps its remaining writes
                // instead of starting over.
                if let Ok(mut entity_commands) = commands.get_entity(entity) {
                    entity_commands.try_insert_if_new(VerifyWindowPosition::default());
                }
            } else {
                // macOS reports a window's new Space before its new frame, as
                // a Mission Control drop onto another display does. Native
                // membership refused that report while the frame was still on
                // the old display, and no second report comes, so the frame
                // that arrives on the other display must reopen it.
                if *drag == DragState::Idle
                    && display_of(new_frame).is_some_and(|to| display_of(placed) != Some(to))
                {
                    native.request(NativeScope::EverySpace);
                }
                position.0 = new_frame.min;
            }
        }
    }
}

fn notified_windows(
    messages: &mut MessageReader<Event>,
    windows: &NativeFrameWindows,
) -> Vec<(Entity, bool, bool)> {
    let mut notified: Vec<(Entity, bool, bool)> = Vec::new();
    for event in messages.read() {
        let found = match event {
            Event::WindowMoved { window_id } | Event::WindowResized { window_id } => windows
                .iter()
                .find(|(_, window, ..)| window.id() == *window_id),
            Event::WindowChangedUnnamed { element, .. } => windows
                .iter()
                .find(|(_, window, ..)| window.element().is_some_and(|own| own == *element)),
            _ => continue,
        };
        let moved = match event {
            Event::WindowMoved { .. } => true,
            Event::WindowChangedUnnamed { resized, .. } => !resized,
            _ => false,
        };
        let Some((entity, ..)) = found else {
            if matches!(event, Event::WindowChangedUnnamed { .. }) {
                debug!("no managed window has the element of an unnamed change");
            }
            continue;
        };
        match notified
            .iter_mut()
            .find(|(notified, ..)| *notified == entity)
        {
            Some((_, was_moved, was_resized)) => {
                *was_moved |= moved;
                *was_resized |= !moved;
            }
            None => notified.push((entity, moved, !moved)),
        }
    }
    notified
}

#[allow(clippy::too_many_arguments)]
fn adopt_native_size(
    entity: Entity,
    new_frame: IRect,
    windows: &mut NativeFrameWindows,
    workspaces: &mut Query<(Entity, &mut LayoutStrip, &mut Position, Option<&ChildOf>)>,
    displays: &Query<(&Display, Option<&DockPosition>)>,
    config: &Config,
    commands: &mut Commands,
) -> Option<Entity> {
    let tabbed = workspaces
        .iter()
        .find(|(_, strip, _, _)| strip.contains(entity))
        .is_some_and(|(_, strip, _, _)| strip.tabbed(entity));

    let (old_frame, width_changed, size_changed, limits_cleared, active_entity_max) = {
        let Ok((
            _,
            _,
            position,
            mut bounds,
            ..,
            (minimum_height, maximum_height, width_limits, maximize_refused, _),
        )) = windows.get_mut(entity)
        else {
            return None;
        };

        let limits_cleared = width_limits.is_some_and(|limits| {
            limits.min.is_some_and(|min| new_frame.width() < min)
                || limits.max.is_some_and(|max| new_frame.width() > max)
        });
        let old_frame = IRect::from_corners(position.0, position.0 + bounds.0);
        let width_changed = old_frame.width() != new_frame.width();
        let size_changed = old_frame.size() != new_frame.size();
        if let Ok(mut entity_commands) = commands.get_entity(entity) {
            if minimum_height.is_some_and(|minimum| new_frame.height() < minimum.0) {
                entity_commands.try_remove::<MinimumHeight>();
            }
            if maximum_height.is_some_and(|maximum| new_frame.height() > maximum.0) {
                entity_commands.try_remove::<MaximumHeight>();
            }
            if limits_cleared {
                entity_commands.try_remove::<WidthLimits>();
            }
            if maximize_refused.is_some_and(|refused| refused.cleared_by(new_frame.width())) {
                entity_commands.try_remove::<MaximizeRefused>();
            }
            if width_changed {
                entity_commands.try_remove::<crate::ecs::OversizedWidth>();
            }
        }
        if size_changed {
            if tabbed {
                bounds.bypass_change_detection().0 = new_frame.size();
            } else {
                bounds.0 = new_frame.size();
            }
        }
        let active_entity_max = (!limits_cleared)
            .then(|| width_limits.and_then(|limits| limits.max))
            .flatten();
        (
            old_frame,
            width_changed,
            size_changed,
            limits_cleared,
            active_entity_max,
        )
    };

    // If the window was resized, shift LayoutStrip slightly to avoid moving right corner.
    let Some((strip_entity, strip, mut strip_position, strip_child)) = workspaces
        .iter_mut()
        .find(|(_, strip, _, _)| strip.contains(entity))
    else {
        // Floating window, don't nudge the strip.
        return None;
    };
    let tiled_strip = (size_changed && tiled_in(&strip, entity)).then_some(strip_entity);
    if tabbed {
        if width_changed && let Some(group) = strip.tab_group(entity) {
            for member in group {
                if let Ok(mut entity_commands) = commands.get_entity(member) {
                    entity_commands.try_remove::<crate::ecs::OversizedWidth>();
                }
            }
        }
        // Native tabs share a single layout slot. Keep the strip anchored
        // and let the tab sync/layout systems propagate the new size.
        return tiled_strip;
    }

    if old_frame.min.x != new_frame.min.x && width_changed {
        let viewport_width = strip_child
            .and_then(|child| displays.get(child.parent()).ok())
            .map_or(0, |(d, dock)| d.actual_display_bounds(dock, config).width());
        let effective_width = adopted_row_width(
            entity,
            &strip,
            windows,
            viewport_width,
            new_frame.width(),
            limits_cleared,
            active_entity_max,
        );
        // Search marke: reposition_entity - Updating position directly to reduce jitter.
        strip_position.0.x += old_frame.width() - effective_width;
    }

    // When the user drags the top edge of a stacked window, we adjust the window above to
    // accomodate.
    let diff = old_frame.min.y - new_frame.min.y;
    if diff.abs() > 0
        && let Some(above_entity) = strip.above(entity)
        && let Ok((_, _, _, mut above_bounds, ..)) = windows.get_mut(above_entity)
        && above_bounds.0.y - diff > 200
    {
        above_bounds.0.y -= diff;
    }
    tiled_strip
}

/// The width layout will render `entity` at after `adopt_native_size` adopts a
/// native width change, using the same column sizing rules as layout so a
/// left-edge resize keeps the right edge anchored.
fn adopted_row_width(
    entity: Entity,
    strip: &LayoutStrip,
    windows: &NativeFrameWindows,
    viewport_width: i32,
    new_width: i32,
    limits_cleared: bool,
    active_entity_max: Option<i32>,
) -> i32 {
    let column_width = strip
        .index_of(entity)
        .ok()
        .and_then(|index| strip.get(index).ok())
        .and_then(|column| {
            column.effective_width(
                viewport_width,
                &|member| {
                    windows
                        .get(member)
                        .ok()
                        .map(|(_, _, pos, bounds, _, resize, ..)| {
                            let size = resize.map_or(bounds.0, |r| bounds.0.with_x(r.0.x));
                            IRect::from_corners(pos.0, pos.0 + size)
                        })
                },
                &|member| {
                    if member == entity && limits_cleared {
                        WidthLimits::default()
                    } else {
                        windows
                            .get(member)
                            .ok()
                            .and_then(|(.., (_, _, limits, _, _))| limits.copied())
                            .unwrap_or_default()
                    }
                },
                &|member| {
                    member != entity
                        && windows
                            .get(member)
                            .is_ok_and(|(.., (_, _, _, _, oversized))| oversized)
                },
            )
        });
    column_width.map_or_else(
        || {
            if viewport_width > 0 {
                new_width.min(viewport_width)
            } else {
                new_width
            }
        },
        |col_w| active_entity_max.map_or(col_w, |max| col_w.min(max)),
    )
}

fn keep_refused_height(
    entity: Entity,
    new_frame: IRect,
    windows: &mut NativeFrameWindows,
    commands: &mut Commands,
) {
    let Ok((_, _, position, mut bounds, ..)) = windows.get_mut(entity) else {
        return;
    };
    if bounds.is_changed() {
        return;
    }
    if position.0 == new_frame.min && bounds.0.x == new_frame.width() {
        bounds.bypass_change_detection().0.y = new_frame.height();
    }
    if let Ok(mut entity_commands) = commands.get_entity(entity) {
        entity_commands.try_remove::<NativeResizeStart>();
    }
}

fn sibling_layout_frame(
    sibling: Entity,
    windows: &NativeFrameWindows,
    updated_resizes: &std::collections::HashMap<Entity, Option<Size>>,
) -> Option<IRect> {
    windows
        .get(sibling)
        .ok()
        .map(|(_, _, pos, bounds, _, resize, ..)| {
            let width = match updated_resizes.get(&sibling) {
                Some(Some(target)) => target.x,
                Some(None) => bounds.0.x,
                None => resize.map_or(bounds.0.x, |resize| resize.0.x),
            };
            IRect::from_corners(pos.0, pos.0 + bounds.0.with_x(width))
        })
}

fn sibling_width_limits(
    sibling: Entity,
    windows: &NativeFrameWindows,
    updated_limits: &std::collections::HashMap<Entity, WidthLimits>,
) -> WidthLimits {
    updated_limits
        .get(&sibling)
        .copied()
        .or_else(|| {
            windows
                .get(sibling)
                .ok()
                .and_then(|(.., (_, _, sibling_limits, _, _))| sibling_limits.copied())
        })
        .unwrap_or_default()
}

fn column_effective_width(
    column: Option<&Column>,
    windows: &NativeFrameWindows,
    updated_limits: &std::collections::HashMap<Entity, WidthLimits>,
    updated_resizes: &std::collections::HashMap<Entity, Option<Size>>,
) -> Option<i32> {
    column
        .filter(|col| !matches!(col, Column::Maximized(_) | Column::Fullscreen(_)))
        .and_then(|col| {
            col.effective_width(
                0,
                &|member| sibling_layout_frame(member, windows, updated_resizes),
                &|member| sibling_width_limits(member, windows, updated_limits),
                &|_| false,
            )
        })
}

#[allow(clippy::too_many_arguments)]
fn adopt_refused_frame(
    entity: Entity,
    expected_size: Size,
    new_frame: IRect,
    windows: &mut NativeFrameWindows,
    workspaces: &Query<(Entity, &mut LayoutStrip, &mut Position, Option<&ChildOf>)>,
    updated_limits: &mut std::collections::HashMap<Entity, WidthLimits>,
    updated_resizes: &mut std::collections::HashMap<Entity, Option<Size>>,
    commands: &mut Commands,
) {
    let column = workspaces.iter().find_map(|(_, strip, _, _)| {
        strip
            .index_of(entity)
            .ok()
            .and_then(|index| strip.get(index).ok())
    });
    let old_col_width =
        column_effective_width(column.as_ref(), windows, updated_limits, updated_resizes);
    let refusal = windows.get_mut(entity).ok().map(
        |(_, window, mut position, mut bounds, _, resize, .., (_, _, limits, _, _))| {
            if position.0 != new_frame.min {
                position.0 = new_frame.min;
            }
            let old_limits = updated_limits
                .get(&entity)
                .copied()
                .or_else(|| limits.copied());
            let refused = adopt_refused_size(
                entity,
                &window,
                &mut bounds,
                expected_size,
                new_frame.size(),
                old_limits,
                commands,
            );
            if resize.is_some()
                && !matches!(updated_resizes.get(&entity), Some(None))
                && bounds.0 != new_frame.size()
            {
                bounds.0 = new_frame.size();
            }
            let effective_limits = refused
                .width_change
                .map_or_else(|| old_limits.unwrap_or_default(), |(_, _, limits)| limits);
            (refused, bounds.0, effective_limits)
        },
    );
    let Some((refused, adopted_bounds, effective_limits)) = refusal else {
        updated_resizes.insert(entity, None);
        return;
    };
    if let Some((_, _, new_limits)) = refused.width_change {
        updated_limits.insert(entity, new_limits);
    }
    crate::ecs::triggers::reconcile_queued_widening(
        entity,
        adopted_bounds,
        effective_limits,
        None,
        true,
        updated_resizes,
        commands,
    );
    if refused.wider
        && let Some(column) = &column
    {
        let widened = widen_column_siblings(
            entity,
            column,
            |sibling| sibling_layout_frame(sibling, windows, updated_resizes),
            |sibling| match updated_resizes.get(&sibling) {
                Some(Some(target)) => Some(target.y),
                Some(None) => None,
                None => windows
                    .get(sibling)
                    .ok()
                    .and_then(|(.., resize, _, _, _)| resize.map(|resize| resize.0.y)),
            },
            commands,
        );
        for (sibling, target) in widened {
            updated_resizes.insert(sibling, Some(target));
        }
    }
    if let Some(old_col_width) = old_col_width
        && let Some(new_col_width) =
            column_effective_width(column.as_ref(), windows, updated_limits, updated_resizes)
    {
        crate::ecs::triggers::queue_column_width_delta(
            entity,
            old_col_width,
            new_col_width,
            commands,
        );
    }
}

/// Spawns a process that was already running at startup. One that isn't
/// Regular yet, such as an app keeping its Dock icon hidden while it sits in
/// the menu bar, is kept with its activation policy watched (`ready` arms
/// that), so it is adopted when it turns Regular, as a launched one is.
pub(crate) fn spawn_initial_process(mut process: BProcess, forced: bool, commands: &mut Commands) {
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

pub(crate) fn gather_initial_processes(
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
    loop {
        match receiver.recv().expect("error reading initial processes") {
            Event::ProcessesLoaded => break,
            Event::Exit => {
                // This run never saw the whole layout, so it must not write
                // the session that the next start restores.
                commands.remove_resource::<StateFile>();
                exit.write(AppExit::Success);
                break;
            }
            Event::ApplicationLaunched { psn, observer } => {
                let process: BProcess = Process::new(&psn, observer.clone()).into();
                if process.pid() != 0 {
                    initial_processes.push(process);
                } else {
                    debug!("Skipping process with PID 0 (likely kernel_task).");
                }
            }
            event => warn!("Stray event during initial process gathering: {event:?}"),
        }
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
    ),
    With<ActiveWorkspaceMarker>,
>;

#[allow(clippy::too_many_arguments)]
pub(super) fn update_overlays(
    active_workspace: ActiveStripMotion,
    windows: Windows,
    applications: Query<&Application>,
    overlay_mgr: Option<NonSendMut<OverlayManager>>,
    mission_control_active: Res<MissionControlActive>,
    drag: Option<Res<DragState>>,
    config: Res<Config>,
    theme: Option<Res<SystemTheme>>,
    mut window_config_cache: Local<OverlayWindowConfigCache>,
    window_manager: Res<WindowManager>,
) {
    use crate::overlay::BorderParams;
    use objc2_foundation::{NSPoint, NSRect, NSSize};

    let Some(mut overlay_mgr) = overlay_mgr else {
        return;
    };

    let dim_opacity = config.dim_inactive_opacity();
    let border_enabled = config.border_active_window();

    if config.is_changed() {
        window_config_cache.window_id = None;
    }

    // Hide overlays during swipe, drag, mission control, native fullscreen spaces,
    // or briefly after a space change (macOS space-switch animation).
    let Some((swiping, sliding, resizing, active_strip)) = active_workspace.iter().next() else {
        return;
    };

    let dragging = drag.is_some_and(|drag| drag.is_dragging());

    // A picture cover moves pictures, not the windows the overlays follow.
    if swiping
        || sliding
        || resizing
        || dragging
        || mission_control_active.0
        || active_strip.is_fullscreen()
    {
        overlay_mgr.hide_all();
        return;
    }

    if dim_opacity == 0.0 && !border_enabled {
        overlay_mgr.remove_all();
        return;
    }

    let Some((window, entity)) = windows.focused() else {
        return;
    };
    let focused_window_id = window.id();
    let show_overlay = !window.is_full_screen()
        && (active_strip.contains(entity)
            // if the window is floating, check whether it's present in the workspace.
            || window_manager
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
        Some(NSRect::new(
            NSPoint::new(f64::from(origin.x), f64::from(origin.y)),
            NSSize::new(f64::from(size.x), f64::from(size.y)),
        ))
    };

    let border_params = if border_enabled {
        if window_config_cache.window_id != Some(focused_window_id) || config.is_changed() {
            let Some((window, _, parent)) = windows.find_parent(focused_window_id) else {
                return;
            };
            let Ok(app) = applications.get(parent) else {
                return;
            };
            let properties = WindowProperties::new(app, window, &config);
            window_config_cache.window_id = Some(focused_window_id);
            window_config_cache.focused_border_radius = properties.border_radius();
            window_config_cache.detected_border_radius = window.border_radius();
        }

        let calculated_radius = match config.border_radius() {
            BorderRadiusOption::Auto => window_config_cache.detected_border_radius.unwrap_or(10.0),
            BorderRadiusOption::Value(value) => value.max(0.0),
        };

        Some(BorderParams {
            color: config.border_color(theme.is_some_and(|theme| theme.is_dark)),
            opacity: config.border_opacity(),
            width: config.border_width(),
            radius: window_config_cache
                .focused_border_radius
                .unwrap_or(calculated_radius),
        })
    } else {
        window_config_cache.window_id = None;
        None
    };

    let dim_color = config.dim_inactive_color();
    overlay_mgr.update(
        dim_opacity,
        dim_color,
        focused_abs_cg,
        border_params.as_ref(),
    );
}

#[instrument(level = Level::TRACE, skip_all)]
pub(super) fn commit_window_frame(
    active_display: Option<ActiveDisplay>,
    strips: Query<(&LayoutStrip, &ChildOf)>,
    displays: Query<&Display>,
    mut windows: ChangedWindowFrames,
) {
    let fallback_width = active_display.map(|display| display.bounds().width());
    for (entity, mut window, position, bounds, width_ratio, covered) in &mut windows {
        let size = match (bounds, width_ratio) {
            (Some(bounds), Some(mut width_ratio)) => {
                if bounds.is_changed()
                    && let Some(display_width) = strips
                        .iter()
                        .find(|(strip, _)| strip.contains(entity))
                        .and_then(|(_, parent)| displays.get(parent.parent()).ok())
                        .map(|display| display.bounds().width())
                        .or(fallback_width)
                {
                    width_ratio.0 = f64::from(bounds.0.x) / f64::from(display_width);
                }
                Some(bounds.0)
            }
            _ => None,
        };
        objc2::rc::autoreleasepool(|_| match (position, size) {
            (Some(position), Some(size)) => {
                let frame = IRect::from_corners(position.0, position.0 + size);
                if covered {
                    window.place_moved_first(frame);
                } else {
                    window.place(frame);
                }
            }
            (Some(position), None) => window.reposition(position.0),
            (None, Some(size)) => window.resize(size),
            (None, None) => {}
        });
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

#[instrument(level = Level::TRACE, skip_all)]
pub(super) fn verify_window_position(
    mut windows: Populated<
        (Entity, &mut Window, &Position, &mut VerifyWindowPosition),
        Without<FloatingMaximized>,
    >,
    mut commands: Commands,
) {
    for (entity, mut window, position, mut verification) in &mut windows {
        // Checked once the engine's own write has landed, without spending
        // an attempt on the frame the window is leaving.
        if window.write_pending() {
            continue;
        }
        if window
            .update_frame()
            .is_ok_and(|frame| frame.min == position.0)
        {
            if let Ok(mut entity_commands) = commands.get_entity(entity) {
                entity_commands.try_remove::<VerifyWindowPosition>();
            }
            continue;
        }

        window.reposition(position.0);
        if verification.tick()
            && let Ok(mut entity_commands) = commands.get_entity(entity)
        {
            entity_commands.try_remove::<VerifyWindowPosition>();
        }
    }
}

/// Restores user-visible window state before Paneru shuts down: clears any
/// brightness dim, removes the drag overlay and the dim/border overlay window,
/// and puts every tiled window where [`exit_frame`] says, so none is left
/// parked off-screen. A window in a strip stays on that strip's display.
/// Floating, minimized, and hidden windows stay where they are.
#[allow(clippy::too_many_arguments)]
pub(crate) fn cleanup_on_exit(
    mut exit_events: MessageReader<AppExit>,
    mut all_windows: Query<ExitWindow>,
    strips: Query<(&LayoutStrip, &ChildOf)>,
    displays: Query<&Display>,
    window_manager: Res<WindowManager>,
    mut overlay_mgr: Option<NonSendMut<OverlayManager>>,
    mut drag_overlay: Option<NonSendMut<DragOverlayHandle>>,
    mut covers: Option<NonSendMut<crate::ecs::strip_cover::CoverScreenHandle>>,
) {
    for _ in exit_events.read() {
        if let Some(ref mut covers) = covers {
            for display in covers.0.shown() {
                covers.0.hide(display);
            }
        }
        // First, because restoring windows below goes through slow
        // accessibility calls, and a drag line or symbol must not stay on
        // screen meanwhile.
        if let Some(ref mut drag_overlay) = drag_overlay {
            drag_overlay.0.remove();
        }
        let ids = all_windows
            .iter()
            .map(|(_, w, _, _)| w.id())
            .collect::<Vec<_>>();
        info!("exit cleanup: restoring {} window(s)", ids.len());
        window_manager.dim_windows(&ids, 0.0);

        if let Some(ref mut overlay_mgr) = overlay_mgr {
            overlay_mgr.remove_all();
        }

        if !window_manager.accessibility_trusted() {
            info!("exit cleanup: Accessibility permission revoked; skipping window placement");
            continue;
        }

        let display_bounds = displays.iter().map(Display::bounds).collect::<Vec<_>>();
        let strip_display = |entity: Entity| {
            strips
                .iter()
                .find(|(strip, _)| strip.contains(entity))
                .and_then(|(_, child)| displays.get(child.parent()).ok())
                .map(Display::bounds)
        };
        let mut targets = Vec::new();
        for (entity, mut window, unmanaged, pre_launch) in &mut all_windows {
            if unmanaged {
                continue;
            }
            let home = strip_display(entity);
            let candidates = home
                .as_ref()
                .map_or(display_bounds.as_slice(), std::slice::from_ref);
            let Some(target) =
                exit_frame(window.shown_frame(), pre_launch.map(|f| f.0), candidates)
            else {
                break;
            };
            info!(
                "exit cleanup: window {} -> origin {:?}, size {:?}",
                window.id(),
                target.min,
                target.size()
            );
            let target = window.margins().tracked(target);
            window.place(target);
            targets.push((window.id(), window.pid().ok(), target));
        }
        settle_exit_frames(&mut all_windows, &window_manager, targets);
    }
}

type ExitWindow = (
    Entity,
    &'static mut Window,
    Has<Unmanaged>,
    Option<&'static PreLaunchFrame>,
);

/// Some apps, Chromium browsers among them, apply a frame only after the
/// accessibility call returns, and can drop a size that arrives mid-change. The
/// engine is exiting, so it rechecks every window a few times and places again
/// any that has not landed. A window whose frame cannot be read is not checked
/// again, and the whole pass stops at a deadline, so an app that does not
/// respond cannot hold up Stop or Quit.
///
/// Each app's writer carries the writes off this thread, and the process ends
/// once this returns, so every check, and the return, first waits for the
/// writes asked for so far to reach their apps, within the same deadline.
fn settle_exit_frames(
    all_windows: &mut Query<ExitWindow>,
    window_manager: &WindowManager,
    mut pending: Vec<(WinID, Option<Pid>, IRect)>,
) {
    const ROUNDS: usize = 5;
    const WAIT: Duration = Duration::from_millis(60);
    const BUDGET: Duration = Duration::from_secs(1);
    // `AxApp::finish()` restores `AXEnhancedUserInterface` via one AX write
    // plus an optional verification read on error, each bounded by
    // `AX_MESSAGING_TIMEOUT` (250 ms). Reserve bounded grace after retries
    // stop for both calls plus scheduling slack so responsive apps finish
    // restoring even if a blocked app exhausted the retry budget (total
    // worst-case exit cleanup 1.6 s, well under Miri's 3 s stop timeout).
    const FINISH_GRACE: Duration = crate::manager::app::AX_MESSAGING_TIMEOUT
        .saturating_mul(2)
        .saturating_add(Duration::from_millis(100));

    let start = Instant::now();
    let retry_deadline = start + BUDGET;
    let writes_landed = || {
        window_manager
            .wait_window_writes_landed(retry_deadline.saturating_duration_since(Instant::now()))
    };
    let mut remaining_by_pid: HashMap<Pid, usize> = HashMap::new();
    let mut unknown_pid: usize = 0;
    for (_, pid, _) in &pending {
        match pid {
            Some(pid) => *remaining_by_pid.entry(*pid).or_insert(0) += 1,
            None => unknown_pid += 1,
        }
    }
    let finish_settled_sinks = |remaining: &HashMap<Pid, usize>, unknown: usize| {
        if unknown == 0 {
            let keep_open: Vec<Pid> = remaining.keys().copied().collect();
            window_manager.finish_window_sinks_except(&keep_open);
        }
    };
    if !pending.is_empty() {
        finish_settled_sinks(&remaining_by_pid, unknown_pid);
    }
    for _ in 0..ROUNDS {
        if pending.is_empty() || !writes_landed() || Instant::now() + WAIT > retry_deadline {
            break;
        }
        std::thread::sleep(WAIT);
        pending.retain(|(id, pid, target)| {
            let mut drop_target = |pid: Option<Pid>| {
                let mut settled = false;
                if let Some(pid) = pid {
                    if let Some(count) = remaining_by_pid.get_mut(&pid) {
                        *count -= 1;
                        if *count == 0 {
                            remaining_by_pid.remove(&pid);
                            settled = true;
                        }
                    }
                } else {
                    unknown_pid = unknown_pid.saturating_sub(1);
                    if unknown_pid == 0 {
                        settled = true;
                    }
                }
                if settled {
                    finish_settled_sinks(&remaining_by_pid, unknown_pid);
                }
                false
            };
            if Instant::now() > retry_deadline {
                return true;
            }
            let Some((_, mut window, _, _)) =
                all_windows.iter_mut().find(|(_, w, _, _)| w.id() == *id)
            else {
                return drop_target(*pid);
            };
            match window.update_frame() {
                Ok(actual) if actual == *target => drop_target(*pid),
                // The read itself can outlast the deadline.
                Ok(_) if Instant::now() > retry_deadline => true,
                Ok(_) => {
                    window.place(*target);
                    true
                }
                Err(err) => {
                    warn!("exit cleanup: window {id} cannot be checked: {err}");
                    drop_target(*pid)
                }
            }
        });
    }
    let flush_timeout = retry_deadline
        .saturating_duration_since(Instant::now())
        .max(FINISH_GRACE);
    if !window_manager.flush_window_writes(flush_timeout) {
        warn!("exit cleanup: window writer cleanup timed out before exit");
    }
    for (id, _, target) in pending {
        warn!("exit cleanup: window {id} did not reach {target:?}");
    }
}

/// The frame Paneru tracks for a window whose macOS frame is `frame`.
#[cfg(test)]
pub(crate) fn padded(frame: IRect, (horizontal, vertical): (i32, i32)) -> IRect {
    let padding = bevy::math::IVec2::new(horizontal, vertical);
    IRect::from_corners(frame.min - padding, frame.max + padding)
}

/// Where a tiled window goes when the engine exits, as a macOS frame. A window
/// open before the engine started goes back to that frame, and a window opened
/// later keeps its current one. Either moves only as far as it must to sit
/// fully on one display, and shrinks to 90% of that display if it is larger. A
/// recorded frame no display overlaps any more is dropped for the current one.
/// `None` when no display is connected.
pub(crate) fn exit_frame(
    current: IRect,
    pre_launch: Option<IRect>,
    displays: &[IRect],
) -> Option<IRect> {
    let overlap = |frame: IRect, bounds: &IRect| {
        let shared = frame.intersect(*bounds).size();
        i64::from(shared.x.max(0)) * i64::from(shared.y.max(0))
    };
    let frame = pre_launch
        .filter(|saved| displays.iter().any(|bounds| overlap(*saved, bounds) > 0))
        .unwrap_or(current);
    displays
        .iter()
        .map(|bounds| (overlap(frame, bounds), fit_on_display(frame, *bounds)))
        .max_by_key(|(shared, fitted)| {
            let shift = (fitted.min - frame.min).as_i64vec2().length_squared();
            (*shared, std::cmp::Reverse(shift))
        })
        .map(|(_, fitted)| fitted)
}

/// `frame` moved the least distance that puts it fully inside `bounds`, shrunk
/// to 90% of `bounds` first if it is larger.
fn fit_on_display(frame: IRect, bounds: IRect) -> IRect {
    let mut size = frame.size();
    if size.x > bounds.width() || size.y > bounds.height() {
        size = size.min(bounds.size() * 9 / 10);
    }
    let origin = frame.min.clamp(bounds.min, bounds.max - size);
    IRect::from_corners(origin, origin + size)
}

/// How long a flash message takes to fade out at the end of its time.
const FLASH_FADE: Duration = Duration::from_millis(300);

/// A flash message's opacity with `remaining` time left: full until the last
/// [`FLASH_FADE`], then fading to nothing. A message that faded over its
/// whole time was hard to read for most of it.
fn flash_opacity(remaining: Duration) -> f32 {
    (remaining.as_secs_f32() / FLASH_FADE.as_secs_f32()).min(1.0)
}

pub(crate) fn update_flash_messages(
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
    let top_right = NSPoint::new(f64::from(bounds.max.x), f64::from(bounds.min.y));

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

pub(crate) fn update_low_power_state(low_power_mode: Option<ResMut<LowPowerMode>>) {
    let Some(mut state) = low_power_mode else {
        return;
    };
    let process_info = objc2_foundation::NSProcessInfo::processInfo();
    state.0 = process_info.isLowPowerModeEnabled();
}

#[instrument(level = Level::DEBUG, skip_all)]
pub(crate) fn window_creation_event(mut messages: MessageReader<Event>, mut commands: Commands) {
    for event in messages.read() {
        let Event::WindowCreated { element } = event else {
            continue;
        };

        if let Ok(window) = WindowOS::new(element)
            .inspect_err(|err| {
                trace!("not adding window {element:?}: {err}");
            })
            .map(|window| Window::new(Box::new(window)))
        {
            commands.trigger(SpawnWindowTrigger(vec![window]));
        }
    }
}

/// Managed windows whose geometry has settled: nothing in flight, so two of them
/// sharing a frame really do share it.
type SettledWindows<'w, 's> = Query<
    'w,
    's,
    (
        Entity,
        &'static Window,
        &'static Position,
        &'static Bounds,
        &'static ChildOf,
    ),
    (
        Without<Unmanaged>,
        Without<RepositionMarker>,
        Without<ResizeMarker>,
    ),
>;

/// Whether the app is showing `window_id` right now.
///
/// Two signals, because neither alone covers a native tab: the window server
/// stops listing a window it has ordered out, and an app drops a background tab
/// from its accessibility list while the window server still calls that tab on
/// screen. Ghostty does the latter. An empty accessibility list is an app that
/// did not answer, not an app showing nothing.
fn app_shows_window(ax_window_ids: &[WinID], on_screen: &[WinID], window_id: WinID) -> bool {
    on_screen.contains(&window_id)
        && (ax_window_ids.is_empty() || ax_window_ids.contains(&window_id))
}

/// One settled column top on the active strip, collected before any OS/AX queries.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct ColumnTopCandidate {
    entity: Entity,
    window_id: WinID,
    position: Origin,
    bounds: Size,
    app: Entity,
    is_single: bool,
}

impl ColumnTopCandidate {
    fn shares_frame_with(&self, other: &Self) -> bool {
        self.entity != other.entity
            && self.app == other.app
            && self.position.chebyshev_distance(other.position) <= 1
            && self.bounds.chebyshev_distance(other.bounds) <= 1
    }
}

/// Folds a background native tab that ended up in a column of its own back into
/// the column of the tab that is actually showing.
///
/// [`detect_tabbed_windows`] catches this when the tab window is created, but
/// only when the app has already stopped showing the sibling by then. Ghostty
/// does not always oblige, and the leftover column is a slot in the strip that
/// can never show anything: focus lands in it, the strip scrolls to it, and
/// there is nothing there.
///
/// Deliberately narrow. Two managed windows of one app share a frame exactly
/// only when they share a column, which is what this is repairing, and
/// [`app_shows_window`] is what tells a background tab from a window the user
/// can see.
#[allow(clippy::needless_pass_by_value)]
pub(crate) fn regroup_stray_native_tabs(
    windows: SettledWindows,
    apps: Query<&Application>,
    mut workspaces: Query<(&mut LayoutStrip, Has<ActiveWorkspaceMarker>)>,
    window_manager: Res<WindowManager>,
    mission_control: Res<MissionControlActive>,
    mut last_snapshot: Local<Vec<ColumnTopCandidate>>,
    mut commands: Commands,
) {
    if mission_control.0 {
        return;
    }
    let Some(mut strip) = workspaces
        .iter_mut()
        .find_map(|(strip, active)| active.then_some(strip))
    else {
        return;
    };

    // Column tops only: a window sharing a column is already grouped, and
    // stacked siblings never share a frame. Only a column of its own can be a
    // stray: pulling a window out of a stack or an existing tab group would
    // break a grouping the user set up.
    let candidates = strip
        .columns()
        .filter_map(|column| {
            let is_single = matches!(column, Column::Single(_));
            let entity = column.top()?;
            let (_, window, Position(position), Bounds(bounds), child) =
                windows.get(entity).ok()?;
            Some(ColumnTopCandidate {
                entity,
                window_id: window.id(),
                position: *position,
                bounds: *bounds,
                app: child.parent(),
                is_single,
            })
        })
        .collect::<Vec<_>>();

    if *last_snapshot == candidates {
        return;
    }

    // Pre-filter in pure ECS before making any WindowServer or Accessibility IPC
    // calls: only apps that actually have a `Column::Single` sharing its frame
    // with another column top of the same app can possibly have a stray tab.
    let has_overlapping_stray = candidates.iter().any(|stray| {
        stray.is_single
            && candidates
                .iter()
                .any(|other| stray.shares_frame_with(other))
    });
    // Only a strip with no overlap is skipped until it changes. Ghostty can
    // drop a background tab from its accessibility list without any frame
    // changing, so an overlapping pair is rechecked until it folds.
    if !has_overlapping_stray {
        last_snapshot.clone_from(&candidates);
        return;
    }

    let Some(on_screen) = window_manager.windows_on_screen() else {
        return;
    };

    // One accessibility round trip per candidate app, not for every app on the
    // strip: this runs on a timer and the call crosses into the app.
    let mut ax_windows: EntityHashMap<Vec<WinID>> = EntityHashMap::default();
    let showing = candidates
        .iter()
        .map(|candidate| {
            let has_overlap = candidates
                .iter()
                .any(|other| candidate.shares_frame_with(other));
            if !has_overlap {
                return false;
            }
            let ax_window_ids = ax_windows.entry(candidate.app).or_insert_with(|| {
                apps.get(candidate.app)
                    .map(|app| app.ax_window_ids())
                    .unwrap_or_default()
            });
            app_shows_window(ax_window_ids, &on_screen, candidate.window_id)
        })
        .collect::<Vec<_>>();

    let mut regrouped = Vec::new();
    for (idx, hidden) in candidates.iter().enumerate() {
        if showing[idx] || regrouped.contains(&hidden.entity) || !hidden.is_single {
            continue;
        }
        let Some((leader_idx, _)) = candidates.iter().enumerate().find(|(cand_idx, candidate)| {
            showing[*cand_idx] && hidden.shares_frame_with(candidate)
        }) else {
            continue;
        };
        let leader = candidates[leader_idx].entity;

        debug!(
            "stray native tab {} folded into the column of {leader}",
            hidden.entity
        );
        if strip
            .convert_to_tabs(leader, hidden.entity)
            .inspect_err(|err| error!("Failed to convert to tabs: {err}"))
            .is_ok()
        {
            regrouped.push(hidden.entity);
        }
    }

    if let Some(leader) = regrouped.first() {
        last_snapshot.clear();
        commands.reshuffle_around(*leader);
    }
}

pub(crate) fn detect_tabbed_windows(
    created: Populated<(Entity, &Position, &Bounds, &ChildOf), Added<Window>>,
    windows: Query<(Entity, &Window, &Position, &Bounds, &ChildOf), With<Window>>,
    apps: Query<(Entity, &Application)>,
    mut workspaces: Query<(&mut LayoutStrip, Has<ActiveWorkspaceMarker>)>,
    window_manager: Res<WindowManager>,
    active_display: Single<&Display, With<ActiveDisplayMarker>>,
    mut commands: Commands,
) {
    let display_bounds = active_display.bounds();
    let Some(workspace_entities) = workspaces
        .iter()
        .find_map(|(strip, active)| active.then_some(strip.all_windows()))
    else {
        return;
    };

    for (entity, Position(position), Bounds(bounds), child) in created {
        let Ok((app_entity, app)) = apps.get(child.parent()) else {
            continue;
        };

        // First find all the windows which have the same size and the same parent app.
        // .. and in the same workspace.
        let mut same_size = workspace_entities
            .iter()
            .filter_map(|e| windows.get(*e).ok())
            .filter(|(leader, _, _, Bounds(leader_bounds), child)| {
                *leader != entity
                    && child.parent() == app_entity
                    && leader_bounds.chebyshev_distance(*bounds) <= 1
            })
            .collect::<Vec<_>>();
        if same_size.is_empty() {
            continue;
        }

        let on_screen = window_manager.windows_on_screen().unwrap_or_default();
        let ax_window_ids = app.ax_window_ids();
        // A leader the app has stopped showing is the tab this one replaced.
        let hidden_leader = |leader_id| !app_shows_window(&ax_window_ids, &on_screen, leader_id);

        // Now check whether any of these found windows have the same position?
        let tabbed = same_size
            .iter()
            .find_map(|(leader, window, Position(leader_position), _, _)| {
                // If the window has a positional match, it's tabbed! The hidden
                // test belongs here rather than after the search: a group the
                // app is already showing one member of would otherwise be
                // picked and then rejected, hiding the sibling that matches.
                (leader_position.chebyshev_distance(*position) <= 1 && hidden_leader(window.id()))
                    .then_some((*leader, window.id()))
            })
            .or_else(|| {
                // Otherwise if no windows were found by position, sort all the windows by distance
                // and then pick the one which is currently offscreen.
                // This heuristic relaxes the position matching, because the window is bumped into view.
                same_size.sort_by_key(|(_, _, Position(candidate_position), _, _)| {
                    position.x.abs_diff(candidate_position.x)
                });
                same_size.into_iter().find_map(
                    |(leader, window, Position(leader_position), Bounds(leader_bounds), _)| {
                        let offscreen = !display_bounds.contains(*leader_position)
                            || !display_bounds.contains(*leader_position + leader_bounds);
                        offscreen.then_some((leader, window.id()))
                    },
                )
            });

        if let Some((leader, leader_id)) = tabbed
            && hidden_leader(leader_id)
            && let Some((mut strip, _)) =
                workspaces.iter_mut().find(|strip| strip.0.contains(leader))
            && strip.contains(leader)
        {
            debug!("Tabbed window detected: adding {entity} to leader {leader}");
            if strip
                .convert_to_tabs(leader, entity)
                .inspect_err(|err| error!("Failed to convert to tabs: {err}"))
                .is_ok()
            {
                commands.focus_entity(entity, false);
            }
        }
    }
}

/// Listens for focus events for unknown window IDs and attempts to auto-discover
/// and manage them on the fly (e.g., when a user clicks an unmanaged tab or window).
/// Asks only the app that owns the window: each question blocks this frame
/// until the app answers, so asking every app lets any busy one freeze it.
#[allow(clippy::needless_pass_by_value)]
pub(crate) fn auto_discover_unmanaged_focused_windows(
    mut messages: MessageReader<Event>,
    windows: Query<&Window>,
    apps: Query<&Application>,
    window_manager: Res<WindowManager>,
    config: Res<Config>,
    mut cache: Local<HashSet<WinID>>,
    mut commands: Commands,
) {
    const CACHE_CLEANUP_SIZE: usize = 1000;
    if cache.len() > CACHE_CLEANUP_SIZE {
        cache.clear();
    }

    for event in messages.read() {
        let Event::WindowFocused { window_id } = *event else {
            continue;
        };

        if windows.iter().any(|w| w.id() == window_id) || cache.contains(&window_id) {
            continue;
        }

        trace!("Focus event for unknown window id {window_id}; attempting on-the-fly discovery.");

        let owner = window_manager
            .window_owner(window_id)
            .and_then(|pid| apps.iter().find(|app| app.pid() == pid));
        let mut answered = true;
        let discovered = owner.and_then(|app| {
            app.focused_window(&config)
                .filter(|window| window.id() == window_id)
                .or_else(|| {
                    let listed = app.window_list(&config);
                    answered = listed.complete;
                    listed
                        .windows
                        .into_iter()
                        .find(|window| window.id() == window_id)
                })
        });

        if let Some(window) = discovered {
            debug!("Discovered unknown focused window {window_id}.");
            commands.trigger(SpawnWindowTrigger(vec![window]));
        } else if !answered {
            debug!(
                "The app of focused window {window_id} did not answer; asking at its next focus."
            );
        } else {
            trace!(
                "Failed to discover manageable window for focused ID {window_id}; caching as unmanageable."
            );
            cache.insert(window_id);
        }
    }
}

#[cfg(test)]
mod frame_commit_tests {
    use std::sync::{Arc, Mutex};

    use bevy::{ecs::system::RunSystemOnce, prelude::*};

    use crate::ecs::layout::LayoutStrip;
    use crate::ecs::{ActiveDisplayMarker, ActiveWorkspaceMarker, Bounds, Position, WidthRatio};
    use crate::manager::window_writer::{PendingWrite, WriteSink, apply};
    use crate::manager::{Display, MockWindowApi, Origin, Size, Window};

    /// A window whose app limits each size it is given.
    struct Constrained<F> {
        frame: Arc<Mutex<IRect>>,
        constrain: F,
    }

    impl<F: Fn(IRect, Size) -> Size + Send + 'static> WriteSink for Constrained<F> {
        type Window = ();

        fn begin(&mut self) {}

        fn set_position(&mut self, (): &(), origin: Origin) {
            let mut frame = self.frame.lock().unwrap();
            *frame = IRect::from_corners(origin, origin + frame.size());
        }

        fn set_size(&mut self, (): &(), size: Size) {
            let mut frame = self.frame.lock().unwrap();
            frame.max = frame.min + (self.constrain)(*frame, size);
        }

        fn read_frame(&mut self, (): &()) -> Option<IRect> {
            Some(*self.frame.lock().unwrap())
        }

        fn raise(&mut self, _window: &()) {}

        fn finish(&mut self) {}
    }

    /// Commits `target` to a window at `initial` whose app limits sizes with
    /// `constrain`, through the same write sequence `WindowOS` uses.
    fn commit_with_resize_constraint(
        initial: IRect,
        target: IRect,
        constrain: impl Fn(IRect, Size) -> Size + Send + Sync + Clone + 'static,
    ) -> IRect {
        bevy::tasks::ComputeTaskPool::get_or_init(bevy::tasks::TaskPool::default);
        let native_frame = Arc::new(Mutex::new(initial));
        let mut window = MockWindowApi::new();
        let placed = Arc::clone(&native_frame);
        window.expect_place().times(1).returning(move |to| {
            let mut app = Constrained {
                frame: Arc::clone(&placed),
                constrain: constrain.clone(),
            };
            let from = *placed.lock().unwrap();
            apply(
                &mut app,
                &PendingWrite {
                    window: (),
                    from,
                    to,
                    position: true,
                    size: true,
                    size_limited: Arc::default(),
                    move_first: false,
                },
            );
        });

        let mut world = World::new();
        world.spawn((
            Display::new(1, IRect::new(0, 30, 2560, 1440), 30),
            ActiveDisplayMarker,
        ));
        world.spawn((LayoutStrip::new(1, 0), ActiveWorkspaceMarker));
        world.spawn((
            Window::new(Box::new(window)),
            Position(target.min),
            Bounds(target.size()),
            WidthRatio(0.25),
        ));
        world.run_system_once(super::commit_window_frame).unwrap();
        *native_frame.lock().unwrap()
    }

    #[test]
    fn frame_commit_shrinks_a_full_height_sibling_into_the_lower_stack_slot() {
        let target = IRect::new(640, 735, 1280, 1440);
        let actual = commit_with_resize_constraint(
            IRect::new(640, 30, 1280, 1440),
            target,
            |frame, mut size| {
                // Native AX accepted the request but returned height 775 after
                // the full-height sibling had moved below the display edge.
                if frame.max.y > 1440 && size.y < frame.height() {
                    size.y = size.y.max(775);
                }
                size
            },
        );
        assert_eq!(actual, target);
    }

    #[test]
    fn frame_commit_grows_at_the_target_position_when_the_old_position_limits_height() {
        let target = IRect::new(640, 30, 1280, 1440);
        let actual = commit_with_resize_constraint(
            IRect::new(640, 735, 1280, 1440),
            target,
            |frame, mut size| {
                size.y = size.y.min(1440 - frame.min.y);
                size
            },
        );
        assert_eq!(actual, target);
    }

    #[test]
    fn frame_commit_shrinks_height_and_grows_width_across_opposing_origin_constraints() {
        let target = IRect::new(1280, 735, 2560, 1440);
        let actual = commit_with_resize_constraint(
            IRect::new(1920, 30, 2560, 1440),
            target,
            |frame, mut size| {
                size.x = size.x.min(2560 - frame.min.x);
                if frame.max.y > 1440 && size.y < frame.height() {
                    size.y = size.y.max(775);
                }
                size
            },
        );
        assert_eq!(actual, target);
    }
}

#[cfg(test)]
mod startup_tests {
    use std::sync::mpsc::channel;

    use bevy::prelude::*;

    use super::gather_initial_processes;
    use crate::config::Config;
    use crate::events::Event;

    /// Ctrl-C or the parent's exit can arrive while startup gathers processes.
    /// The engine must still exit, and the frame that runs first must have the
    /// `Config` that `setup_bevy_app` inserts.
    #[test]
    fn an_exit_during_startup_exits_without_a_panic() {
        let (sender, receiver) = channel();
        sender.send(Event::Exit).expect("send exit");
        sender.send(Event::ProcessesLoaded).expect("send loaded");

        let mut app = App::new();
        app.insert_resource(Config::defaults().expect("defaults should parse"));
        app.insert_non_send(receiver);
        app.add_systems(Startup, gather_initial_processes);
        app.add_systems(Update, |_: Res<Config>| {});
        app.update();

        assert_eq!(app.should_exit(), Some(AppExit::Success));
    }
}

#[cfg(test)]
mod animation_step_tests {
    use super::animation_step;

    fn assert_secs(got: f64, want: f64) {
        assert!(
            (got - want).abs() < 1e-9,
            "stepped {got} s, expected {want} s"
        );
    }

    #[test]
    fn the_pass_that_starts_a_move_counts_one_frame_of_its_idle_sleep() {
        assert_secs(animation_step(0.5, false), 0.016);
    }

    #[test]
    fn a_pass_mid_slide_counts_its_whole_time_up_to_a_30fps_tick() {
        assert_secs(animation_step(0.005, true), 0.005);
        assert_secs(animation_step(0.025, true), 0.025);
        assert_secs(animation_step(0.5, true), 1.0 / 30.0);
    }
}

#[cfg(test)]
mod flash_tests {
    use std::time::Duration;

    use super::flash_opacity;

    #[test]
    fn a_flash_message_stays_opaque_until_its_fade() {
        assert!((flash_opacity(Duration::from_millis(2000)) - 1.0).abs() < f32::EPSILON);
        assert!((flash_opacity(Duration::from_millis(300)) - 1.0).abs() < f32::EPSILON);
        assert!((flash_opacity(Duration::from_millis(150)) - 0.5).abs() < 1e-6);
        assert!(flash_opacity(Duration::ZERO).abs() < f32::EPSILON);
    }
}

#[cfg(all(test, feature = "lua"))]
mod tests {
    use bevy::prelude::*;

    #[test]
    fn frame_commit_preserves_position_only_windows_without_an_active_display() {
        use crate::ecs::Position;
        use crate::manager::Origin;
        use bevy::ecs::system::RunSystemOnce;
        let mut harness = crate::tests::TestHarness::new().with_windows(1);
        harness.settle();
        let window = harness.mock_state.create_window(0);
        let mut world = World::new();
        world.spawn((window, Position(Origin::new(80, 90))));
        world.run_system_once(super::commit_window_frame).unwrap();
        assert_eq!(
            harness.mock_state.create_window(0).frame().min,
            Origin::new(80, 90)
        );
    }

    #[test]
    fn frame_commit_preserves_bounds_only_windows_with_size_metadata() {
        use crate::ecs::{Bounds, Position, WidthRatio};
        use bevy::ecs::system::RunSystemOnce;
        let mut harness = crate::tests::TestHarness::new().with_windows(1);
        harness.settle();
        let entity = crate::tests::find_window_entity(0, harness.world());
        harness.world().entity_mut(entity).remove::<Position>();
        harness.world().get_mut::<Bounds>(entity).unwrap().0.x = 700;
        harness
            .world()
            .run_system_once(super::commit_window_frame)
            .unwrap();
        assert_eq!(harness.mock_state.create_window(0).frame().width(), 700);
        assert!(
            (harness.world().get::<WidthRatio>(entity).unwrap().0
                - 700.0 / f64::from(crate::tests::TEST_DISPLAY_WIDTH))
            .abs()
                < f64::EPSILON
        );
    }
}

#[cfg(test)]
mod pump_timeout_tests {
    use super::{
        LOOP_MAX_TIMEOUT_FRAME_ACTIVE_MS, LOOP_MAX_TIMEOUT_LOWPOWER_MS, LOOP_MAX_TIMEOUT_MS,
        LOOP_TIMEOUT_STEP, next_pump_timeout,
    };

    /// Quiet passes from a reset until the timeout sits at `limit`.
    fn passes_to_reach(limit: u32) -> usize {
        let mut timeout = LOOP_TIMEOUT_STEP;
        let mut passes = 0;
        while timeout < limit {
            timeout = next_pump_timeout(timeout, limit);
            passes += 1;
            assert!(passes < 100, "timeout never reached {limit}");
        }
        passes
    }

    #[test]
    fn reaches_the_idle_cap_within_a_couple_of_seconds() {
        assert_eq!(passes_to_reach(LOOP_MAX_TIMEOUT_MS), 16);
        let mut timeout = LOOP_TIMEOUT_STEP;
        let mut waited = 0;
        while timeout < LOOP_MAX_TIMEOUT_MS {
            waited += timeout;
            timeout = next_pump_timeout(timeout, LOOP_MAX_TIMEOUT_MS);
        }
        assert!(waited < 2000, "took {waited} ms to reach the cap");
    }

    #[test]
    fn reaches_the_low_power_cap() {
        assert!(passes_to_reach(LOOP_MAX_TIMEOUT_LOWPOWER_MS) < 25);
    }

    #[test]
    fn holds_at_the_cap() {
        assert_eq!(
            next_pump_timeout(LOOP_MAX_TIMEOUT_MS, LOOP_MAX_TIMEOUT_MS),
            LOOP_MAX_TIMEOUT_MS
        );
    }

    #[test]
    fn clamps_to_a_lower_limit_when_a_frame_starts() {
        assert_eq!(
            next_pump_timeout(LOOP_MAX_TIMEOUT_MS, LOOP_MAX_TIMEOUT_FRAME_ACTIVE_MS),
            LOOP_MAX_TIMEOUT_FRAME_ACTIVE_MS
        );
    }

    #[test]
    fn always_grows_by_at_least_one_step_below_the_cap() {
        for timeout in 0..LOOP_MAX_TIMEOUT_MS {
            assert!(next_pump_timeout(timeout, LOOP_MAX_TIMEOUT_MS) > timeout);
        }
    }

    /// The wait after a quiet stretch stays a bounded fraction of the time
    /// already spent idle, so a timer armed by the event that reset the pump
    /// fires at most about half its delay late.
    #[test]
    fn wait_stays_proportional_to_idle_time() {
        let mut timeout = LOOP_TIMEOUT_STEP;
        let mut idle = 0;
        while timeout < LOOP_MAX_TIMEOUT_MS {
            idle += timeout;
            timeout = next_pump_timeout(timeout, LOOP_MAX_TIMEOUT_MS);
            if idle >= 10 {
                assert!(timeout <= idle, "waiting {timeout} ms after {idle} ms idle");
            }
        }
    }

    #[test]
    fn cocoa_wait_is_bounded_by_trust_check_interval_in_low_power_mode() {
        use super::{AX_TRUST_CHECK_INTERVAL, cocoa_wait_timeout_secs};
        use std::time::{Duration, Instant};

        let now = Instant::now();
        // Before the first trust check, do not block.
        assert!(cocoa_wait_timeout_secs(LOOP_MAX_TIMEOUT_LOWPOWER_MS, None, now).abs() < 1e-9);
        // Right after a trust check, low-power backoff (2000ms) is capped at AX_TRUST_CHECK_INTERVAL (500ms).
        let capped = cocoa_wait_timeout_secs(LOOP_MAX_TIMEOUT_LOWPOWER_MS, Some(now), now);
        assert!((capped - AX_TRUST_CHECK_INTERVAL.as_secs_f64()).abs() < 1e-9);
        // Halfway through the interval, only the remaining window is waited.
        let half = cocoa_wait_timeout_secs(
            LOOP_MAX_TIMEOUT_LOWPOWER_MS,
            Some(now),
            now + Duration::from_millis(300),
        );
        assert!((half - 0.2).abs() < 1e-9);
        // Short active timeouts stay untouched.
        let active = cocoa_wait_timeout_secs(16, Some(now), now);
        assert!((active - 0.016).abs() < 1e-9);
    }

    #[test]
    fn add_existing_process_removes_marker_when_new_application_fails() {
        use bevy::ecs::schedule::Schedule;
        use bevy::ecs::world::World;

        use crate::ecs::systems::add_existing_process;
        use crate::ecs::{BProcess, ExistingMarker};
        use crate::errors::Error;
        use crate::manager::{MockProcessApi, MockWindowManagerApi, WindowManager};

        let mut wm = MockWindowManagerApi::new();
        wm.expect_new_application()
            .once()
            .returning(|_| Err(Error::InvalidInput("process exited".to_string())));

        let mut process = MockProcessApi::new();
        process.expect_name().return_const("gone".to_string());

        let mut world = World::new();
        world.insert_resource(WindowManager(Box::new(wm)));
        let entity = world
            .spawn((BProcess(Box::new(process)), ExistingMarker))
            .id();

        let mut schedule = Schedule::default();
        schedule.add_systems(add_existing_process);
        schedule.run(&mut world);

        assert!(
            world.entity(entity).get::<ExistingMarker>().is_none(),
            "ExistingMarker must be removed even when new_application fails"
        );
    }
}
