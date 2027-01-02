use std::time::Duration;

use bevy::ecs::change_detection::{DetectChangesMut, Mut};
use bevy::ecs::entity::Entity;
use bevy::ecs::hierarchy::ChildOf;
use bevy::ecs::observer::On;
use bevy::ecs::query::{Added, Has, With, Without};
use bevy::ecs::system::{Commands, ParamSet, Populated, Query, Res, SystemParam};
use bevy::ecs::world::World;
use bevy::math::IRect;
use bevy::time::{Time, Timer, TimerMode};
use tracing::{Level, debug, error, instrument, trace, warn};

use super::rules::clamped_window_padding;
use crate::config::Config;
use crate::ecs::display::size_for_arrival;
use crate::ecs::display_rules::{DeferredDisplayRule, RuleScope, place_new_window};
use crate::ecs::layout::LayoutStrip;
use crate::ecs::params::{WindowCtx, Windows};
use crate::ecs::state::PaneruState;
use crate::ecs::tile_overrides::TileOverrides;
use crate::ecs::workspace::is_in_fullscreen_space;
use crate::ecs::{
    AboveOrdinaryCheck, ActiveDisplayMarker, ActiveWorkspaceMarker, AwaitsTitleMatch, Bounds,
    DockPosition, FloatsWhenRestored, FocusedMarker, Initializing, LaunchWindows, LayoutPosition,
    OpenedHidden, OpenedOffScreen, Position, PreLaunchFrame, RepositionMarker, ResizeMarker,
    RestoreWindowState, SelectedVirtualMarker, SendMessageTrigger, SpawnCommandsExt,
    SpawnWindowTrigger, Unmanaged, VerifyWindowSize, WidthRatio, WindowProperties,
};
use crate::events::Event;
use crate::manager::{Application, Display, Origin, Size, Window, WindowManager, WindowPadding};
use crate::platform::WinID;
use crate::util::round_px;

type AddedWindowDefaults<'w, 's> = Populated<
    'w,
    's,
    (
        Entity,
        &'static mut Window,
        &'static mut Position,
        &'static mut Bounds,
        &'static mut WidthRatio,
        &'static ChildOf,
    ),
    Added<Window>,
>;

type WindowDefaultsQueries<'w, 's> = ParamSet<
    'w,
    's,
    (
        AddedWindowDefaults<'static, 'static>,
        Query<
            'static,
            'static,
            (&'static Bounds, Option<&'static ResizeMarker>),
            With<FocusedMarker>,
        >,
    ),
>;

#[derive(SystemParam)]
pub(in crate::ecs) struct SpawnResources<'w> {
    launch_windows: Option<Res<'w, LaunchWindows>>,
    initializing: Option<Res<'w, Initializing>>,
    restore: Option<Res<'w, crate::ecs::restore::SessionRestore>>,
}

fn log_spawned_window(window_id: WinID, window: &Window) {
    if tracing::enabled!(Level::DEBUG) {
        let title = window.title().unwrap_or_default();
        let role = window.role().unwrap_or_default();
        let subrole = window.subrole().unwrap_or_default();
        let element = window
            .element()
            .map(|element| format!("{element}"))
            .unwrap_or_default();
        debug!(
            "created {window_id} title: {title} role: {role} subrole: {subrole} element: {element}",
        );
    }
}

/// Handles the event when a new window is created. It adds the window to the manager and sets focus.
///
/// # Arguments
///
/// * `trigger` - The Bevy event trigger containing the new windows.
/// * `windows` - A query for all windows.
/// * `apps` - A query for all applications.
/// * `displays` - A query for every display, which can hold no active one for
///   an update when the active display goes away.
/// * `resources` - Startup/restore state resources.
/// * `commands` - Bevy commands to manage components and trigger events.
#[instrument(level = Level::DEBUG, skip_all)]
pub(in crate::ecs) fn spawn_window_trigger(
    mut trigger: On<SpawnWindowTrigger>,
    windows: Query<&Window>,
    mut apps: Query<(Entity, &mut Application)>,
    displays: Query<(&Display, Has<ActiveDisplayMarker>)>,
    resources: SpawnResources,
    mut commands: Commands,
) {
    let new_windows = &mut trigger.event_mut().0;
    let Some((display, _)) = displays.iter().max_by_key(|(_, active)| *active) else {
        return;
    };

    while let Some(mut window) = new_windows.pop() {
        let window_id = window.id();

        if windows.iter().any(|window| window.id() == window_id) {
            continue;
        }

        let Ok(pid) = window.pid() else {
            trace!("Unable to get window pid for {window_id}");
            continue;
        };
        let Some((app_entity, mut app)) = apps.iter_mut().find(|(_, app)| app.pid() == pid) else {
            trace!("unable to find application with pid {pid}.");
            continue;
        };

        log_spawned_window(window_id, &window);

        if app.observe_window(&window).is_err() {
            warn!("Error observing window {window_id}.");
        }

        // update_frame expands the OS rect by the per-window padding, so calling it *after*
        // set_padding produces the correct logical frame for the ECS components below.
        let Ok(frame) = window.update_frame().inspect_err(|err| error!("{err}")) else {
            continue;
        };
        let margins = window.margins();
        let position = Position(frame.min);
        let bounds = Bounds(frame.size());
        let display_width = display.bounds().width();
        let width_ratio = WidthRatio(if display_width > 0 {
            f64::from(frame.width()) / f64::from(display_width)
        } else {
            0.5
        });
        let layout_position = LayoutPosition::default();
        let hidden = app.is_hidden();
        let spawned_event = window_spawned_event(window_id, pid, &app, &window, frame, !hidden);

        // Insert the window into the internal Bevy state.
        // This insertion triggers window attributes observer.
        if let Ok(mut app_commands) = commands.get_entity(app_entity) {
            app_commands.try_remove::<crate::ecs::systems::PendingWindowRecovery>();
        }
        let mut spawned = commands.spawn((
            position,
            bounds,
            width_ratio,
            window,
            layout_position,
            ChildOf(app_entity),
        ));
        if resources
            .launch_windows
            .as_ref()
            .is_some_and(|launch| launch.windows.contains(&window_id))
        {
            let pre_launch = margins.shown(frame);
            spawned.insert(PreLaunchFrame(pre_launch));
        }
        // The hide event reaches only apps that were known when it fired, so an app that was hidden
        // before the engine started, or that opens a window while hidden, is asked here. (#374)
        if hidden {
            spawned.insert(Unmanaged::Hidden);
            if resources.initializing.is_none() {
                let launch = resources.launch_windows.as_deref();
                let scope = RuleScope::of_new_window(window_id, launch);
                spawned.insert((OpenedHidden, DeferredDisplayRule(scope)));
            }
        }

        commands.trigger(SendMessageTrigger(spawned_event));
    }

    if resources.initializing.is_none()
        && resources
            .restore
            .as_deref()
            .is_some_and(crate::ecs::restore::SessionRestore::has_pending_windows)
    {
        commands.trigger(RestoreWindowState);
    }
}

#[cfg(feature = "lua")]
fn window_spawned_event(
    window_id: crate::platform::WinID,
    pid: crate::platform::Pid,
    app: &Application,
    window: &Window,
    frame: IRect,
    managed: bool,
) -> Event {
    Event::WindowSpawned {
        window_id,
        pid,
        app_name: app.name().to_string(),
        bundle_id: app.bundle_id().unwrap_or_default(),
        title: window.title().unwrap_or_default(),
        role: window.role().ok(),
        subrole: window.subrole().ok(),
        frame: crate::types::state::Frame {
            x: frame.min.x,
            y: frame.min.y,
            width: frame.width(),
            height: frame.height(),
        },
        floating: false,
        managed,
    }
}

#[cfg(not(feature = "lua"))]
fn window_spawned_event(
    window_id: crate::platform::WinID,
    _pid: crate::platform::Pid,
    _app: &Application,
    _window: &Window,
    _frame: IRect,
    _managed: bool,
) -> Event {
    Event::WindowSpawned { window_id }
}

/// The padded viewport width of the display showing most of `frame`.
fn viewport_width_under(
    frame: IRect,
    displays: &Query<(&Display, Option<&DockPosition>, Has<ActiveDisplayMarker>)>,
    config: &Config,
) -> Option<i32> {
    displays
        .iter()
        .map(|(display, dock, _)| {
            let shown = frame.intersect(display.bounds()).size();
            (i64::from(shown.x) * i64::from(shown.y), display, dock)
        })
        .filter(|(area, ..)| *area > 0)
        .max_by_key(|(area, ..)| *area)
        .map(|(_, display, dock)| display.actual_display_bounds(dock, config).width())
}

pub(in crate::ecs) fn apply_window_defaults(
    mut windows: WindowDefaultsQueries,
    apps: Query<(Entity, &Application)>,
    displays: Query<(&Display, Option<&DockPosition>, Has<ActiveDisplayMarker>)>,
    config: Res<Config>,
    initializing: Option<Res<Initializing>>,
    overrides: Res<TileOverrides>,
    mut commands: Commands,
) {
    let Some(active_viewport) = displays
        .iter()
        .find_map(|(display, dock, active)| {
            active.then(|| display.actual_display_bounds(dock, &config))
        })
        .or_else(|| {
            displays
                .iter()
                .next()
                .map(|(display, dock, _)| display.actual_display_bounds(dock, &config))
        })
    else {
        return;
    };
    let active_width = f64::from(active_viewport.width());
    let focused_ratio = (active_width > 0.0).then_some(()).and_then(|()| {
        let focused = windows.p1();
        let (bounds, resize) = focused.single().ok()?;
        let width = resize.map_or(bounds.0.x, |marker| marker.0.x);
        Some(f64::from(width) / active_width)
    });
    for (entity, ref mut window, mut position, mut bounds, mut width_ratio, child) in windows.p0() {
        let Ok((_, app)) = apps.get(child.parent()) else {
            continue;
        };

        let properties = WindowProperties::new(app, window, &config);
        debug!("Applying window defaults for '{}'", window.id());

        let initializing = initializing.is_some();

        // Do not add padding to floating windows.
        if overrides.resolves_floating(window, app, properties.floating()) {
            // Skip grid_ratios during init: we don't know this window's display.
            if !initializing
                && properties.floating()
                && let Some((rx, ry, rw, rh)) = properties.grid_ratios()
            {
                let bounds = active_viewport;
                let x = bounds.min.x + round_px(f64::from(bounds.width()) * rx);
                let y = bounds.min.y + round_px(f64::from(bounds.height()) * ry);
                let w = round_px(f64::from(bounds.width()) * rw);
                let h = round_px(f64::from(bounds.height()) * rh);
                window.reposition(Origin::new(x, y));
                window.resize(Size::new(w, h));
            }
            continue;
        }
        let (hpadding, vpadding) = clamped_window_padding(&properties);
        window.set_padding(WindowPadding::Vertical(vpadding));
        window.set_padding(WindowPadding::Horizontal(hpadding));
        let frame = window.frame();
        position.0 = frame.min;
        bounds.bypass_change_detection().0 = frame.size();
        // During init or background spawns the window's display needn't be the active one.
        let viewport_width =
            viewport_width_under(frame, &displays, &config).map_or(active_width, f64::from);
        if viewport_width > 0.0 {
            width_ratio.0 = f64::from(frame.width()) / viewport_width;
        }

        // Apply configured width AFTER set_padding so it isn't overwritten.
        // A rule's width is a share of the display's padded viewport, as preset widths are.
        // Safe during init: this only resizes, it doesn't reposition, so a
        // window on an inactive display stays put.
        if let Some(width) = properties.width_ratio(focused_ratio) {
            let new_width = round_px(viewport_width * width);
            if new_width > 0 {
                let height = window.frame().height();
                window.resize(Size::new(new_width, height));
                // Re-read the actual OS size: the app may enforce a minimum width
                // that differs from our request. Keep the requested share in
                // `WidthRatio` so moving displays doesn't lock in a clamped size.
                if let Ok(frame) = window.update_frame() {
                    position.0 = frame.min;
                    bounds.bypass_change_detection().0 = frame.size();
                    width_ratio.0 = width;
                } else {
                    // The app has not taken the resize yet: keep the requested
                    // width, and check the size it takes once the write lands.
                    bounds.bypass_change_detection().0 = Size::new(new_width, height);
                    width_ratio.0 = width;
                    commands
                        .entity(entity)
                        .try_insert(VerifyWindowSize::default());
                }
            }
        }
    }
}

/// Gives a window that just opened focus. A window kept above ordinary
/// windows, such as Picture-in-Picture, often opens without focus, so the
/// engine focuses it once, unless it opened minimized or its app is in the
/// background. A background app's window must not take focus, the rule the
/// `WindowFocused` handler applies to every other window. For any other
/// window, macOS already focused it, and the engine only records that.
fn focus_opened_window(
    entity: Entity,
    window: &Window,
    app: &Application,
    properties: &WindowProperties,
    commands: &mut Commands,
) {
    if properties.above_ordinary() && !window.is_minimized() {
        if app.is_frontmost() {
            commands.focus_entity(entity, true);
        }
    } else {
        commands.trigger(SendMessageTrigger(Event::WindowFocused {
            window_id: window.id(),
        }));
    }
}

/// How long the engine keeps reading a new window's level. Chrome raised its
/// Picture-in-Picture window 20 to 90 ms after showing it in native checks.
const ABOVE_ORDINARY_CHECK: Duration = Duration::from_secs(1);

type ActiveDisplays<'w, 's> =
    Query<'w, 's, (&'static Display, Option<&'static DockPosition>), With<ActiveDisplayMarker>>;

#[derive(SystemParam)]
pub(in crate::ecs) struct RecheckLevelEnv<'w, 's> {
    windows: Windows<'w, 's>,
    apps: Query<'w, 's, &'static Application>,
    workspaces: Query<'w, 's, (&'static mut LayoutStrip, Has<ActiveWorkspaceMarker>)>,
    displays: ActiveDisplays<'w, 's>,
    launch_windows: Option<Res<'w, LaunchWindows>>,
    restore: Option<Res<'w, crate::ecs::restore::SessionRestore>>,
    config: Res<'w, Config>,
    time: Res<'w, Time>,
}

/// Floats a newly tiled window once its app raises it above ordinary
/// windows, as [`apply_window_positions`] would have if the raise had come
/// first: the window gets back the frame it opened with and takes focus once.
/// A rule that decides whether the window floats still wins. A window that
/// waits for its check tiles only when the check ends without it floating.
pub(in crate::ecs) fn recheck_window_level(
    mut checks: Query<(Entity, &mut AboveOrdinaryCheck)>,
    mut env: RecheckLevelEnv,
    mut commands: Commands,
) {
    for (entity, mut check) in &mut checks {
        check.timer.tick(env.time.delta());
        let Some((window, _, unmanaged)) = env.windows.get_managed(entity) else {
            continue;
        };
        // A window the user floated, or that was minimized, is done with.
        let floated = unmanaged.is_some();
        let raised = !floated && window.refresh_above_ordinary_windows();
        if !floated && !raised && !check.timer.is_finished() {
            continue;
        }
        let Ok(mut entity_commands) = commands.get_entity(entity) else {
            continue;
        };
        entity_commands.try_remove::<AboveOrdinaryCheck>();
        let app = env
            .windows
            .parent_of(entity)
            .and_then(|parent| env.apps.get(parent).ok());
        let scope = RuleScope::of_new_window(window.id(), env.launch_windows.as_deref());
        let properties = app.map(|app| WindowProperties::new(app, window, &env.config));
        let Some(properties) = properties
            .as_ref()
            .filter(|properties| raised && properties.floating())
            .cloned()
        else {
            // Session restore may have placed the window while it waited, at
            // its saved width, and that placement stands.
            let placed = env
                .workspaces
                .iter()
                .any(|(strip, _)| strip.contains(entity));
            if !floated
                && !placed
                && check.tiled_from.is_none()
                && let Some(mut strip) = env
                    .workspaces
                    .iter_mut()
                    .find_map(|(strip, active)| active.then_some(strip))
            {
                strip.append(entity);
                if let Ok(display) = env.displays.single()
                    && let Some(app) = app
                {
                    size_new_column(
                        entity,
                        NewColumnSpec {
                            window,
                            app,
                            frame: env.windows.frame(entity),
                            display,
                            target_rule_width: None,
                            launch_windows: env.launch_windows.as_deref(),
                            restore: env.restore.as_deref(),
                            config: &env.config,
                        },
                        &mut commands,
                    );
                }
                commands.reshuffle_around(entity);
                if let Some(properties) = properties
                    && scope.has_place_in(&properties)
                {
                    commands.queue(move |world: &mut World| {
                        place_new_window(world, entity, &properties, scope);
                    });
                }
            }
            continue;
        };
        debug!(
            "window {} rose above ordinary windows after it opened, floating it",
            window.id()
        );
        entity_commands.try_insert(Unmanaged::Floating);
        // A window that waited was never tiled, so the frame its app gave it
        // stands. Any write makes Chrome's own resize of its
        // Picture-in-Picture window fall behind the pointer.
        if let Some(opened) = check.tiled_from {
            commands.reposition_entity(entity, opened.min);
            commands.resize_entity(entity, opened.size());
        }
        if scope.has_place_in(&properties) {
            let properties = properties.clone();
            commands.queue(move |world: &mut World| {
                place_new_window(world, entity, &properties, scope);
            });
        }
        // As in `focus_opened_window`, a background app's window does not
        // take focus.
        if !properties.dont_focus() && app.is_some_and(|app| app.is_frontmost()) {
            commands.focus_entity(entity, true);
        }
    }
}

#[derive(SystemParam)]
pub(in crate::ecs) struct TitleMatchEnv<'w, 's> {
    restore: Option<Res<'w, crate::ecs::restore::SessionRestore>>,
    workspaces: Query<'w, 's, (&'static LayoutStrip, &'static ChildOf)>,
    displays: Query<'w, 's, (&'static Display, Option<&'static DockPosition>)>,
    apps: Query<'w, 's, &'static Application>,
    launch_windows: Option<Res<'w, LaunchWindows>>,
    windows: Windows<'w, 's>,
    config: Res<'w, Config>,
}

/// Gives each window that waited for a match by its title the new-window
/// width, once the startup restore's grace period ends without a match, as
/// it would have had when it joined its strip. A window that floats or is
/// minimized by then keeps the width it has, and so does a native tab, and
/// one whose width changed while it waited, as when the user resized it.
pub(in crate::ecs) fn size_windows_restore_did_not_match(
    waiting: Query<(Entity, &AwaitsTitleMatch)>,
    env: TitleMatchEnv,
    mut commands: Commands,
) {
    if env.restore.is_some_and(|restore| restore.in_grace()) {
        return;
    }
    for (entity, awaits) in &waiting {
        commands.entity(entity).try_remove::<AwaitsTitleMatch>();
        let Some((window, _, None)) = env.windows.get_managed(entity) else {
            continue;
        };
        let frame = env.windows.frame(entity);
        if frame.is_none_or(|frame| frame.width() != awaits.width) {
            continue;
        }
        let Some(app) = env
            .windows
            .parent_of(entity)
            .and_then(|parent| env.apps.get(parent).ok())
        else {
            continue;
        };
        // A native tab takes its group's width, as it does when it opens.
        let Some(display) = env
            .workspaces
            .iter()
            .find_map(|(strip, child)| {
                (strip.contains(entity) && !strip.tabbed(entity)).then(|| child.parent())
            })
            .and_then(|display| env.displays.get(display).ok())
        else {
            continue;
        };
        size_new_column(
            entity,
            NewColumnSpec {
                window,
                app,
                frame,
                display,
                target_rule_width: None,
                launch_windows: env.launch_windows.as_deref(),
                restore: None,
                config: &env.config,
            },
            &mut commands,
        );
        commands.reshuffle_around(entity);
    }
}

/// The width a new window that joins the active strip as a column starts
/// at, or `None` to leave the width it has. A `[windows]` rule's width, which
/// `apply_window_defaults` already gave it, wins over `new_window_width`, a
/// share of `tiling_width` as the preset widths are, so two half-width columns
/// fit side by side. Either way the column is no wider than the display's
/// tiling area, as an app that remembers its size from a larger display would
/// make it. (miri#410, miri#305, miri#460)
pub(super) fn starting_width(
    width: i32,
    tiling_width: i32,
    new_window_width: Option<f64>,
    rule_sets_width: bool,
) -> Option<i32> {
    let wanted = match new_window_width {
        Some(ratio) if !rule_sets_width => round_px(f64::from(tiling_width) * ratio),
        _ => width,
    };
    let starting = wanted.min(tiling_width);
    (starting != width).then_some(starting)
}

pub(super) struct NewColumnSpec<'a> {
    pub(super) window: &'a Window,
    pub(super) app: &'a Application,
    pub(super) frame: Option<IRect>,
    pub(super) display: (&'a Display, Option<&'a DockPosition>),
    pub(super) target_rule_width: Option<f64>,
    pub(super) launch_windows: Option<&'a LaunchWindows>,
    pub(super) restore: Option<&'a crate::ecs::restore::SessionRestore>,
    pub(super) config: &'a Config,
}

/// Sizes `entity`, a window of `app` that just joined a strip on `display`,
/// to its [`starting_width`]. A window that was open when the engine started
/// is not new, however late a scan finds it, so it gets no new-window width.
/// A minimized window keeps its width. A window without a width rule that the
/// startup `restore` may still match by its title waits for the grace period
/// to end before it gets the new-window width, so it does not take that width
/// on the way to its saved one.
pub(super) fn size_new_column(
    entity: Entity,
    spec: NewColumnSpec<'_>,
    commands: &mut Commands,
) -> Option<i32> {
    let frame = spec.frame.filter(|_| !spec.window.is_minimized())?;
    let launched = spec
        .launch_windows
        .is_some_and(|launch| launch.windows.contains(&spec.window.id()));
    let rule_sets_width = WindowProperties::new(spec.app, spec.window, spec.config).sets_width();
    let mut new_window_width = spec.config.new_window_width().filter(|_| !launched);
    let awaits_title_match = new_window_width.is_some()
        && !rule_sets_width
        && crate::ecs::restore::may_match_by_title_later(spec.window, spec.app, spec.restore);
    if awaits_title_match {
        new_window_width = None;
    }
    let (display, dock) = spec.display;
    let tiling_width = display.actual_display_bounds(dock, spec.config).width();
    let configured_ratio = spec.target_rule_width.or(new_window_width);
    let apply_ratio = (!rule_sets_width || spec.target_rule_width.is_some())
        .then_some(configured_ratio)
        .flatten();
    let width = starting_width(
        frame.width(),
        tiling_width,
        configured_ratio,
        rule_sets_width && spec.target_rule_width.is_none(),
    );
    if awaits_title_match && let Ok(mut entity_commands) = commands.get_entity(entity) {
        entity_commands.try_insert(AwaitsTitleMatch {
            width: width.unwrap_or(frame.width()),
        });
    }
    if let Some(ratio) = apply_ratio {
        commands.set_width_share(entity, ratio.min(1.0));
    } else if width.is_some() && tiling_width > 0 {
        commands.set_width_share(entity, 1.0);
    }
    if let Some(width) = width {
        size_for_arrival(entity, Size::new(width, frame.height()), commands);
    }
    width
}

/// Starts reading a new window's level again, because the read on arrival
/// can come too early for an app that raises the window just after it shows
/// it. Returns whether the window waits for the check to tile. A window
/// without a size yet may get its size and its level in one step, and tiling
/// it now would write over that size. A window without a full-screen button
/// may be a Picture-in-Picture window, and tiling it would move it.
fn start_level_check(
    entity: Entity,
    window: &Window,
    opened: Option<IRect>,
    commands: &mut Commands,
) -> bool {
    let (Some(opened), Ok(mut entity_commands)) = (opened, commands.get_entity(entity)) else {
        return false;
    };
    let waits = opened.is_empty() || !window.has_full_screen_button();
    entity_commands.try_insert(AboveOrdinaryCheck {
        timer: Timer::new(ABOVE_ORDINARY_CHECK, TimerMode::Once),
        tiled_from: (!waits).then_some(opened),
    });
    waits
}

/// Finds the strip a newly created window belongs to, as `(strip, is_active)`.
///
/// Asks the window server which Space holds the window, starting with the active strip's
/// Space. For another Space the target is its selected virtual row, else its lowest
/// `virtual_index` (the same pick as `workspace_change_handler`). When the Space cannot be
/// determined the active strip is returned, which is the historical behavior.
fn home_strip(
    window_id: WinID,
    strips: &[(Entity, &LayoutStrip, bool, bool)],
    window_manager: &WindowManager,
) -> Option<(Entity, bool)> {
    let active = strips.iter().find_map(|&(entity, strip, active, _)| {
        active.then_some((entity, strip.id(), strip.is_fullscreen()))
    });
    let shown_in = |space_id| {
        strips
            .iter()
            .filter(|(_, other, _, _)| other.id() == space_id && !other.is_fullscreen())
            .min_by_key(|(_, other, _, selected)| (!selected, other.virtual_index))
            .map(|(entity, ..)| *entity)
    };
    let on_space = |space_id| {
        window_manager
            .windows_in_workspace(space_id)
            .is_ok_and(|windows| windows.contains(&window_id))
    };
    if let Some((active_entity, active_id, active_is_fs)) = active
        && on_space(active_id)
    {
        let target = if active_is_fs {
            active_entity
        } else {
            shown_in(active_id).unwrap_or(active_entity)
        };
        return Some((target, true));
    }

    let mut checked: Vec<_> = active.into_iter().map(|(_, id, _)| id).collect();
    for (_, strip, _, _) in strips {
        if checked.contains(&strip.id()) {
            continue;
        }
        checked.push(strip.id());
        if !on_space(strip.id()) {
            continue;
        }
        if let Some(entity) = shown_in(strip.id()) {
            return Some((entity, false));
        }
    }
    let (active_entity, active_id, _) = active?;
    debug!("Space of new window {window_id} unknown, using the active strip.");
    Some((shown_in(active_id).unwrap_or(active_entity), true))
}

type SpawnStrips<'w, 's> = Query<
    'w,
    's,
    (
        Entity,
        &'static mut LayoutStrip,
        &'static mut Position,
        Option<&'static mut RepositionMarker>,
        Option<&'static mut crate::ecs::Scrolling>,
        Has<ActiveWorkspaceMarker>,
        Has<SelectedVirtualMarker>,
        Option<&'static ChildOf>,
    ),
    Without<Window>,
>;

type SpawnDisplays<'w, 's> = Query<
    'w,
    's,
    (
        Entity,
        &'static Display,
        Option<&'static DockPosition>,
        Has<ActiveDisplayMarker>,
    ),
>;

#[derive(SystemParam)]
pub(in crate::ecs) struct ApplyPositionsEnv<'w, 's> {
    workspaces: SpawnStrips<'w, 's>,
    displays: SpawnDisplays<'w, 's>,
    window_manager: Res<'w, WindowManager>,
    apps: Query<'w, 's, &'static Application>,
    initializing: Option<Res<'w, Initializing>>,
    restore: Option<Res<'w, crate::ecs::restore::SessionRestore>>,
    restoration: Option<Res<'w, PaneruState>>,
    launch_windows: Option<Res<'w, LaunchWindows>>,
    overrides: Res<'w, TileOverrides>,
}

fn place_floating_new_window(
    entity: Entity,
    window: &Window,
    app: &Application,
    (properties, scope): (WindowProperties, RuleScope),
    (workspaces, window_manager, initializing): (&mut SpawnStrips, &WindowManager, bool),
    commands: &mut Commands,
) {
    if let Some(mut strip) = workspaces
        .iter_mut()
        .find_map(|(_, strip, _, _, _, _, _, _)| strip.contains(entity).then_some(strip))
    {
        strip.remove(entity);
    }
    let minimized = window.is_minimized();
    if let Ok(mut entity_commands) = commands.get_entity(entity) {
        // Avoid managing window if it's floating. A minimized one
        // floats once it is restored.
        if minimized {
            entity_commands.try_insert((Unmanaged::Minimized, FloatsWhenRestored));
            if !initializing && scope.has_place_in(&properties) {
                entity_commands.try_insert(DeferredDisplayRule(scope));
            }
        } else {
            entity_commands.try_insert(Unmanaged::Floating);
            if matches!(window_manager.window_ordered_in(window.id()), Ok(false)) {
                entity_commands.try_insert(OpenedOffScreen);
            }
        }
    }
    // macOS reported the new window's focus before it was tracked, so
    // it takes focus here, as a tiled window does below.
    if !initializing && !minimized && !properties.dont_focus() {
        focus_opened_window(entity, window, app, &properties, commands);
    }
    if !initializing && !minimized && scope.has_place_in(&properties) {
        commands.queue(move |world: &mut World| {
            place_new_window(world, entity, &properties, scope);
        });
    }
}

fn insert_new_window_into_strip(
    entity: Entity,
    (window, app, properties, scope): (&Window, &Application, &WindowProperties, RuleScope),
    (workspaces, displays, window_manager): (&mut SpawnStrips, &SpawnDisplays, &WindowManager),
    (initializing, launch_windows, restore): (
        bool,
        Option<&LaunchWindows>,
        Option<&crate::ecs::restore::SessionRestore>,
    ),
    (windows, config, commands): (&Windows, &Config, &mut Commands),
) -> bool {
    let already_inserted = workspaces
        .iter()
        .any(|(_, strip, _, _, _, _, _, _)| strip.contains(entity));
    if initializing || already_inserted {
        return false;
    }
    let Some((target, is_active)) = home_strip(
        window.id(),
        &workspaces
            .iter()
            .map(|(e, s, _, _, _, active, sel, _)| (e, s, active, sel))
            .collect::<Vec<_>>(),
        window_manager,
    ) else {
        return false;
    };
    let Ok((
        _,
        mut strip,
        mut strip_position,
        strip_reposition,
        strip_scrolling,
        _,
        _,
        target_child,
    )) = workspaces.get_mut(target)
    else {
        return false;
    };

    let active_display_entity = displays
        .iter()
        .find_map(|(display_entity, _, _, active)| active.then_some(display_entity));
    let target_display = target_child
        .map(ChildOf::parent)
        .and_then(|parent| displays.get(parent).ok())
        .or_else(|| displays.iter().find(|(_, _, _, active)| *active))
        .map(|(display_entity, display, dock, _)| (display_entity, display, dock));
    // A window in full screen is no column, and macOS keeps its size.
    let in_untracked_fullscreen = displays.iter().any(|(_, display, _, _)| {
        window_manager
            .active_display_space(display.id())
            .is_ok_and(|space| {
                space != strip.id() && is_in_fullscreen_space(window_manager, space, window.id())
            })
    });
    if in_untracked_fullscreen {
        commands.trigger(SendMessageTrigger(Event::SpaceChanged));
    }
    let sizing_display = target_display.filter(|_| {
        !in_untracked_fullscreen && !is_in_fullscreen_space(window_manager, strip.id(), window.id())
    });
    let resized_width = sizing_display.and_then(|(display_entity, display, dock)| {
        let target_rule_width = (Some(display_entity) != active_display_entity)
            .then(|| properties.fixed_width_ratio())
            .flatten();
        size_new_column(
            entity,
            NewColumnSpec {
                window,
                app,
                frame: windows.frame(entity),
                display: (display, dock),
                target_rule_width,
                launch_windows,
                restore,
                config,
            },
            commands,
        )
    });
    if is_active {
        insert_into_active_strip(
            entity,
            (app, properties, scope, resized_width),
            (
                &mut strip,
                &mut strip_position,
                strip_reposition.map(Mut::into_inner),
                strip_scrolling.map(Mut::into_inner),
            ),
            (windows, config),
        );
        false
    } else {
        // The window opened on a Space the user is not looking at.
        debug!("New window {entity} appended to inactive {}", *strip);
        strip.append(entity);
        true
    }
}

fn insert_into_active_strip(
    entity: Entity,
    (app, properties, scope, resized_width): (
        &Application,
        &WindowProperties,
        RuleScope,
        Option<i32>,
    ),
    (strip, strip_position, strip_reposition, strip_scrolling): (
        &mut LayoutStrip,
        &mut Position,
        Option<&mut RepositionMarker>,
        Option<&mut crate::ecs::Scrolling>,
    ),
    (windows, config): (&Windows, &Config),
) {
    let focused_index = windows
        .focused()
        .and_then(|(_, focused)| strip.index_of(focused).ok());
    // Attempt inserting the window at a pre-defined position.
    let insert_at = properties.insertion().or_else(|| {
        // Otherwise attempt inserting it after the current focus.
        focused_index.and_then(|idx| (idx + 1 < strip.len()).then_some(idx + 1))
    });
    // The rule then moves it from there to its desktop.
    let names_desktop = scope > RuleScope::Display && properties.desktop().is_some();
    let insert_at = insert_at.filter(|_| !names_desktop);

    debug!("New window {entity} adding at {}", *strip);
    match insert_at {
        Some(after) => {
            debug!("New window inserted at {after}");
            let insertion = after.min(strip.len());
            strip.insert_at(insertion, entity);
            // Keep the focused column at the same screen x when a
            // window that will not take focus (dont_focus rule or
            // background app) lands at or left of it: shifting the
            // strip origin and any in-flight animation/scroll state
            // by the new column's width absorbs the slot shift on
            // the left without moving existing windows.
            if (properties.dont_focus() || !app.is_frontmost())
                && focused_index.is_some_and(|idx| insertion <= idx)
                && let Some(width) = resized_width
                    .or_else(|| windows.moving_frame(entity).map(|frame| frame.width()))
            {
                crate::ecs::scroll::absorb_inserted_column(
                    strip,
                    insertion,
                    width,
                    strip_position,
                    strip_reposition,
                    strip_scrolling,
                    config,
                );
            }
        }
        None => strip.append(entity),
    }
}

fn finalize_new_window_focus(
    entity: Entity,
    (window, app, properties, scope): (&Window, &Application, WindowProperties, RuleScope),
    on_hidden_space: bool,
    workspaces: &SpawnStrips,
    (windows, commands): (&Windows, &mut Commands),
) {
    if scope.has_place_in(&properties) {
        let properties = properties.clone();
        commands.queue(move |world: &mut World| {
            place_new_window(world, entity, &properties, scope);
        });
    }
    if properties.dont_focus() {
        if let Some((focus, prev)) = windows.focused() {
            debug!(
                "Not focusing new window {entity}, keeping focus on '{}'",
                focus.title().unwrap_or_default()
            );
            // Re-asserting OS focus on `prev` echoes a repeat
            // `WindowFocused` event that would otherwise call
            // `ensure_visible(prev)` and abort an in-flight settle.
            if workspaces
                .iter()
                .any(|(_, strip, _, _, scrolling, _, _, _)| {
                    scrolling.is_some() && strip.contains(prev)
                })
            {
                crate::ecs::workspace::spawn_restore_focus_guard(prev, commands);
            }
            commands.focus_entity(prev, true);
        }
    } else if !on_hidden_space {
        debug!("Focusing newly spawned window {entity}");
        focus_opened_window(entity, window, app, &properties, commands);
    }
}

#[instrument(level = Level::DEBUG, skip_all)]
pub(in crate::ecs) fn apply_window_positions(
    added: Populated<Entity, Added<Window>>,
    mut env: ApplyPositionsEnv,
    mut ctx: WindowCtx,
) {
    let initializing = env.initializing.is_some();
    for entity in added {
        if env
            .workspaces
            .iter()
            .any(|(_, strip, _, _, _, _, _, _)| strip.tabbed(entity))
        {
            debug!("Ignoring tabbed {entity} attributes.");
            continue;
        }

        // A window of a hidden app joins a strip when the app shows again.
        let Some((window, parent)) = ctx
            .windows
            .get_managed(entity)
            .filter(|(_, _, unmanaged)| !matches!(unmanaged, Some(Unmanaged::Hidden)))
            .and_then(|(window, _, _)| Some((window, ctx.windows.parent_of(entity)?)))
        else {
            continue;
        };
        let Ok(app) = env.apps.get(parent) else {
            continue;
        };

        let properties = WindowProperties::new(app, window, &ctx.config);
        let scope = RuleScope::of_new_window(window.id(), env.launch_windows.as_deref());

        let manual_override = env.overrides.get(window, app);
        if let Some(choice) = manual_override
            && let Ok(mut entity_commands) = ctx.commands.get_entity(entity)
        {
            entity_commands.try_insert(choice);
        }

        // A floating rule or persisted manual float override wins over a saved
        // tiled placement, unless the user tiled this window against the rule.
        if env
            .overrides
            .resolves_floating(window, app, properties.floating())
        {
            place_floating_new_window(
                entity,
                window,
                app,
                (properties, scope),
                (&mut env.workspaces, &env.window_manager, initializing),
                &mut ctx.commands,
            );
            continue;
        }

        if !initializing && window.is_minimized() {
            if let Ok(mut entity_commands) = ctx.commands.get_entity(entity) {
                entity_commands.try_insert(Unmanaged::Minimized);
                if scope.has_place_in(&properties) {
                    entity_commands.try_insert(DeferredDisplayRule(scope));
                }
            }
            continue;
        }

        if !initializing
            && !properties.above_ordinary()
            && start_level_check(entity, window, ctx.windows.frame(entity), &mut ctx.commands)
        {
            continue;
        }

        if crate::ecs::restore::matches_startup_restore_state(
            entity,
            window,
            app,
            env.restore.as_deref(),
            env.restoration.as_deref(),
            &ctx.config,
        ) {
            continue;
        }

        // During init, skip per-window reshuffles. finish_setup does a single
        // reshuffle after all windows are added.
        let on_hidden_space = insert_new_window_into_strip(
            entity,
            (window, app, &properties, scope),
            (&mut env.workspaces, &env.displays, &env.window_manager),
            (
                initializing,
                env.launch_windows.as_deref(),
                env.restore.as_deref(),
            ),
            (&ctx.windows, &ctx.config, &mut ctx.commands),
        );
        if !initializing {
            finalize_new_window_focus(
                entity,
                (window, app, properties, scope),
                on_hidden_space,
                &env.workspaces,
                (&ctx.windows, &mut ctx.commands),
            );
        }
    }
}
