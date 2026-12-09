use bevy::ecs::change_detection::{DetectChanges, DetectChangesMut, Mut, Ref};
use bevy::ecs::entity::{Entity, EntityHashSet};
use bevy::ecs::hierarchy::{ChildOf, Children};
use bevy::ecs::lifecycle::{Add, Remove};
use bevy::ecs::message::{MessageReader, MessageWriter};
use bevy::ecs::observer::On;
use bevy::ecs::query::{Added, Has, With, Without};
use bevy::ecs::system::{
    Commands, NonSendMut, ParamSet, Populated, Query, Res, ResMut, Single, SystemParam,
};
use bevy::ecs::world::{EntityWorldMut, World};
use bevy::math::IRect;
use bevy::time::{Time, Timer, TimerMode};
use notify::event::{DataChange, MetadataKind, ModifyKind};
use notify::{EventKind, Watcher};
use std::cmp::Ordering;
use std::time::Duration;
use tracing::{Level, debug, error, info, instrument, trace, warn};

use super::{
    AboveOrdinaryCheck, ActiveDisplayMarker, AwaitingHandle, AwaitsTitleMatch, BProcess,
    DepartureConfirmed, DragReleasedOutsideMarker, FloatsWhenRestored, FocusedMarker,
    FrontSwitchQuestion, MissionControlActive, MouseHeldMarker, OpenedHidden, PreviousManagedStrip,
    Rejoin, SelectedVirtualMarker, SpawnWindowTrigger, StrayFocusEvent, SystemTheme, Timeout,
    Unmanaged, WindowFocusQuestion,
};
use crate::config::{Config, FocusOnClose};
use crate::ecs::display::size_for_arrival;
use crate::ecs::display_rules::RuleScope;
use crate::ecs::focus::FocusHistory;
use crate::ecs::layout::{
    Column, DisplayViewports, ExposeFocusedSurvivorAfterRemoval, LayoutStrip, RemovableStrips,
    anchored_origin,
};
use crate::ecs::maximize::EDGE_RELEASE;
use crate::ecs::maximize::FloatingMaximized;
use crate::ecs::native_membership::{NativeMembership, NativeScope};
use crate::ecs::params::{ActiveDisplay, GlobalState, WindowCtx, Windows};
use crate::ecs::state::PaneruState;
use crate::ecs::systems::{app_listing_watch, launch_watch};
use crate::ecs::tile_overrides::TileOverrides;
use crate::ecs::workspace::{PreviousStripPosition, RestoreFocusMarker};
use crate::ecs::{
    ActiveWorkspaceMarker, Bounds, DockPosition, EnsureVisibleMarker, Initializing, LaunchWindows,
    LayoutPosition, ManualStripOffset, MaximumHeight, MinimumHeight, OversizedWidth,
    PendingWidthSettlement, Position, PreLaunchFrame, Release, RepositionMarker, ResizeMarker,
    RestoreWindowState, Scrolling, SendMessageTrigger, SpawnCommandsExt, StepPartners,
    VerifyWindowPosition, VerifyWindowSize, WidthLimits, WidthRatio, WidthRun,
    WidthSettlementPhase, WindowProperties,
};
use crate::events::{DestroySource, Event};
use crate::manager::{
    Application, Display, Origin, Process, Size, Window, WindowManager, WindowPadding,
    forget_enhanced_ui_state,
};
use crate::platform::WinID;
use crate::util::{round_px, symlink_target};

/// The display currently in front, paired with the Dock's edge — together they
/// give the usable viewport a window has to be fitted into.
type ActiveDisplayViewport<'w, 's> =
    Single<'w, 's, (&'static Display, Option<&'static DockPosition>), With<ActiveDisplayMarker>>;

type AwaitingWindow = (
    Entity,
    &'static mut Window,
    &'static ChildOf,
    &'static mut AwaitingHandle,
    Option<(&'static Position, &'static Bounds)>,
    Has<Unmanaged>,
);

type SizeCheckReady = (
    Without<ResizeMarker>,
    Without<RepositionMarker>,
    Without<AwaitingHandle>,
    Without<FloatingMaximized>,
);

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
        Query<'static, 'static, &'static Bounds, With<FocusedMarker>>,
    ),
>;

const MAX_WINDOW_PADDING: i32 = 50;

fn clamped_window_padding(properties: &WindowProperties) -> (i32, i32) {
    (
        properties.horizontal_padding().clamp(0, MAX_WINDOW_PADDING),
        properties.vertical_padding().clamp(0, MAX_WINDOW_PADDING),
    )
}

type ManagedWindowPadding<'w, 's> = Populated<
    'w,
    's,
    (
        &'static mut Window,
        &'static ChildOf,
        &'static mut Position,
        &'static mut Bounds,
        &'static mut LayoutPosition,
    ),
    Without<Unmanaged>,
>;

/// Re-applies per-window `horizontal_padding` and `vertical_padding` rules to
/// already-open managed windows whenever [`Config`] changes (TOML or Lua reload).
///
/// Only windows whose clamped padding actually changed are mutated or marked
/// dirty; floating, minimized, and hidden windows are excluded (becoming tiled
/// again re-applies padding in [`window_managed_trigger`]).
#[instrument(level = Level::DEBUG, skip_all)]
pub(super) fn refresh_window_padding(
    mut windows: ManagedWindowPadding,
    apps: Query<&Application>,
    config: Res<Config>,
) {
    for (mut window, child_of, mut position, mut bounds, mut layout_position) in &mut windows {
        let Ok(app) = apps.get(child_of.parent()) else {
            continue;
        };
        let properties = WindowProperties::new(app, &window, &config);
        let (horizontal, vertical) = clamped_window_padding(&properties);
        if horizontal == window.horizontal_padding() && vertical == window.vertical_padding() {
            continue;
        }
        window.set_padding(WindowPadding::Horizontal(horizontal));
        window.set_padding(WindowPadding::Vertical(vertical));
        if !window.is_full_screen() {
            layout_position.set_changed();
            position.set_changed();
            bounds.set_changed();
        }
    }
}

type ReloadPlacementWindows<'w, 's> = Query<
    'w,
    's,
    (
        Entity,
        &'static Window,
        &'static ChildOf,
        Option<&'static Unmanaged>,
        Option<&'static crate::ecs::ManualPlacementOverride>,
    ),
>;

type ReloadPlacementStrips<'w, 's> = Query<
    'w,
    's,
    (
        &'static mut LayoutStrip,
        &'static ChildOf,
        Has<ActiveWorkspaceMarker>,
        Has<crate::ecs::NativeFullscreenMarker>,
    ),
>;

/// Re-applies floating/tiled window rules to already-open windows after a live
/// config reload (TOML or Lua), using the remaining rules and normal defaults,
/// and moves each window to the display its rule names.
///
/// Manual Float or Tile overrides take priority until the user cancels them or
/// closes the window. Minimized windows update their `FloatsWhenRestored`
/// marker so deminimizing honors the current rules; hidden windows re-evaluate
/// rules when their app shows again, and native-fullscreen windows are left on
/// their fullscreen strip.
#[allow(clippy::too_many_arguments)]
#[instrument(level = Level::DEBUG, skip_all)]
pub(super) fn refresh_window_placement(
    windows: ReloadPlacementWindows,
    apps: Query<&Application>,
    mut workspaces: ReloadPlacementStrips,
    displays: Query<(&Display, Option<&DockPosition>)>,
    overrides: Res<TileOverrides>,
    config: Res<Config>,
    mut last_generation: bevy::ecs::system::Local<u64>,
    mut commands: Commands,
) {
    let generation = config.reload_generation();
    if *last_generation == generation {
        return;
    }
    *last_generation = generation;
    apply_window_rules(
        &windows,
        &apps,
        &mut workspaces,
        &displays,
        &overrides,
        &config,
        RuleScope::Display,
        &mut commands,
    );
}

/// Applies every `[windows]` rule to the open windows, as the `rules` display
/// layout policy does after a display change: floating or tiled, the display,
/// the width, and the column index.
pub(crate) fn reapply_window_rules(
    windows: ReloadPlacementWindows,
    apps: Query<&Application>,
    mut workspaces: ReloadPlacementStrips,
    displays: Query<(&Display, Option<&DockPosition>)>,
    overrides: Res<TileOverrides>,
    config: Res<Config>,
    mut commands: Commands,
) {
    apply_window_rules(
        &windows,
        &apps,
        &mut workspaces,
        &displays,
        &overrides,
        &config,
        RuleScope::All,
        &mut commands,
    );
}

#[allow(clippy::too_many_arguments)]
fn apply_window_rules(
    windows: &ReloadPlacementWindows,
    apps: &Query<&Application>,
    workspaces: &mut ReloadPlacementStrips,
    displays: &Query<(&Display, Option<&DockPosition>)>,
    overrides: &TileOverrides,
    config: &Config,
    scope: RuleScope,
    commands: &mut Commands,
) {
    let mut ordered = windows.iter().collect::<Vec<_>>();
    ordered.sort_by_key(|(entity, ..)| *entity);
    for (entity, window, child_of, unmanaged, manual_override) in ordered {
        if window.is_full_screen()
            || workspaces
                .iter()
                .any(|(strip, _, _, is_fs)| is_fs && strip.contains(entity))
        {
            continue;
        }
        let Ok(app) = apps.get(child_of.parent()) else {
            continue;
        };
        let properties = WindowProperties::new(app, window, config);
        if matches!(unmanaged, Some(Unmanaged::Hidden)) {
            if scope == RuleScope::All || properties.display_target().is_some() {
                commands.queue(move |world: &mut World| {
                    crate::ecs::display_rules::defer(world, entity, scope);
                });
            }
            continue;
        }
        if manual_override.is_none() && !overrides.contains(window, app) {
            let desired_floating = properties.floating();
            if matches!(unmanaged, Some(Unmanaged::Minimized)) {
                if let Ok(mut entity_commands) = commands.get_entity(entity) {
                    if desired_floating {
                        entity_commands.try_insert(FloatsWhenRestored);
                    } else {
                        entity_commands.try_remove::<FloatsWhenRestored>();
                    }
                }
                if scope == RuleScope::All || properties.display_target().is_some() {
                    commands.queue(move |world: &mut World| {
                        crate::ecs::display_rules::defer(world, entity, scope);
                    });
                }
                continue;
            }
            set_floating(
                entity,
                matches!(unmanaged, Some(Unmanaged::Floating)),
                desired_floating,
                workspaces,
                displays,
                config,
                commands,
            );
        }
        if matches!(unmanaged, Some(Unmanaged::Minimized)) {
            if scope == RuleScope::All || properties.display_target().is_some() {
                commands.queue(move |world: &mut World| {
                    crate::ecs::display_rules::defer(world, entity, scope);
                });
            }
            continue;
        }
        if scope == RuleScope::All || properties.display_target().is_some() {
            commands.queue(move |world: &mut World| {
                crate::ecs::display_rules::place(world, entity, &properties, scope);
            });
        }
    }
}

/// Floats tiled `entity` when `desired` and tiles floating `entity` when not.
fn set_floating(
    entity: Entity,
    is_floating: bool,
    desired: bool,
    workspaces: &mut ReloadPlacementStrips,
    displays: &Query<(&Display, Option<&DockPosition>)>,
    config: &Config,
    commands: &mut Commands,
) {
    if !is_floating && desired {
        let inactive_strip = workspaces
            .iter()
            .find(|(strip, _, active, _)| !active && strip.contains(entity))
            .and_then(|(strip, _, _, _)| {
                strip
                    .index_of(entity)
                    .ok()
                    .map(|index| PreviousManagedStrip {
                        workspace_id: strip.id(),
                        virtual_index: strip.virtual_index,
                        index,
                        rejoin: Rejoin::AnyRow,
                    })
            });
        if let Some((mut strip, strip_parent, _, _)) = workspaces
            .iter_mut()
            .find(|(strip, _, _, _)| strip.maximized(entity).is_some())
            && let Ok((display, dock)) = displays.get(strip_parent.parent())
        {
            let viewport = display.actual_display_bounds(dock, config);
            crate::ecs::maximize::restore_tiled(
                entity,
                &mut strip,
                crate::ecs::layout::RestoreTo::Float,
                viewport,
                commands,
            );
        }
        if let Ok(mut entity_commands) = commands.get_entity(entity) {
            entity_commands.try_insert(Unmanaged::Floating);
            // `window_unmanaged_trigger` records `Rejoin::VisibleRow`; for a
            // window on an inactive strip, allow a later rule removal to
            // return it to its original strip instead of pulling it onto the
            // active one.
            if let Some(previous) = inactive_strip {
                entity_commands.try_insert(previous);
            }
        }
    } else if is_floating
        && !desired
        && let Ok(mut entity_commands) = commands.get_entity(entity)
    {
        entity_commands.try_remove::<Unmanaged>();
    }
}

/// Computes the passthrough keybinding set for the given window/app and
/// publishes it to the input thread. Called on focus change and config reload.
pub(super) fn update_passthrough(window: &Window, app: &Application, config: &Config) {
    let properties = WindowProperties::new(app, window, config);
    crate::platform::input::set_focused_passthrough(properties.passthrough_keys());
}

/// Computes the app-level passthrough keybinding set for `bundle_id` (matching
/// rules that apply regardless of window title) and publishes it to the input
/// thread.
pub(super) fn update_bundle_passthrough(bundle_id: &str, config: &Config) {
    let keys = config
        .find_window_properties("", bundle_id, None, None, None)
        .into_iter()
        .flat_map(|p| p.passthrough_keys().to_vec())
        .collect();
    crate::platform::input::set_focused_passthrough(keys);
}

/// Computes the app-level passthrough keybinding set for `app` (matching rules
/// that apply regardless of window title) and publishes it to the input thread.
/// Used when an app becomes frontmost before (or without) a focused window, so
/// the previous app's passthrough keys do not linger.
pub(super) fn update_app_passthrough(app: &Application, config: &Config) {
    let bundle_id = app.bundle_id().unwrap_or_default();
    update_bundle_passthrough(&bundle_id, config);
}

/// Re-applies the configuration side effects that must follow any config change:
/// the per-display menubar-height override and the focused window's passthrough
/// keys. Shared by the TOML reload trigger ([`refresh_configuration_trigger`])
/// and the Lua reload system so both config sources behave identically on reload.
pub(crate) fn apply_config_side_effects(
    config: &Config,
    displays: &mut Query<&mut Display>,
    windows: &Windows,
    applications: &Query<&Application>,
) {
    let height = config.menubar_height();
    for mut display in &mut *displays {
        display.set_menubar_height_override(height);
    }

    // Recompute passthrough keys for the currently focused window only if its
    // app is still frontmost; otherwise fall back to the frontmost app so a
    // stale FocusedMarker does not restore exclusions after switching to an
    // app with no managed windows (e.g. Finder desktop).
    if let Some((window, entity)) = windows.focused()
        && let Some(parent) = windows.parent_of(entity)
        && let Ok(app) = applications.get(parent)
        && app.is_frontmost()
    {
        update_passthrough(window, app, config);
    } else if let Some(app) = applications.iter().find(|app| app.is_frontmost()) {
        update_app_passthrough(app, config);
    } else if let Some(bundle_id) = crate::manager::app::native_frontmost_bundle_id() {
        update_bundle_passthrough(&bundle_id, config);
    } else {
        crate::platform::input::set_focused_passthrough(Vec::new());
    }
}

/// Handles the event when an application switches to the front: asks the
/// application which window it focused, without waiting on it. A busy app
/// can take the whole Accessibility timeout to answer, and a frame that
/// waited on it stopped every window. [`answer_front_switch`] reads the
/// answer.
#[allow(clippy::too_many_arguments)]
pub(super) fn front_switched_trigger(
    mut messages: MessageReader<Event>,
    processes: Query<(&BProcess, Option<&Children>)>,
    applications: Query<&Application>,
    questions: Query<Entity, With<FrontSwitchQuestion>>,
    window_manager: Res<WindowManager>,
    app_config: Res<Config>,
    mut config: GlobalState,
    mut commands: Commands,
) {
    let mut latest = None;
    let mut latest_bundle: Option<Option<String>> = None;
    for event in messages.read() {
        let Event::ApplicationFrontSwitched { psn } = event else {
            continue;
        };

        let Some((BProcess(process), children)) =
            processes.iter().find(|process| &process.0.psn() == psn)
        else {
            debug!("Unable to find process with PSN {psn:?}");
            latest = None;
            latest_bundle = Some(None);
            continue;
        };

        latest_bundle = Some(process.bundle_id());
        let Some(children) = children else {
            error!("No application for process '{}'.", process.name());
            latest = None;
            continue;
        };

        if children.len() > 1 {
            warn!("Multiple apps registered to process '{}'.", process.name());
        }
        let Some(&app_entity) = children.first() else {
            error!("No application for process '{}'.", process.name());
            latest = None;
            continue;
        };
        let Ok(app) = applications.get(app_entity) else {
            error!("No application for process '{}'.", process.name());
            latest = None;
            continue;
        };

        debug!("front switching process: {}", process.name());
        latest = Some((process.name().to_string(), app_entity, app));
    }

    if let Some((_, _, app)) = latest {
        update_app_passthrough(app, &app_config);
    } else if let Some(bundle_id) = latest_bundle {
        match bundle_id.or_else(crate::manager::app::native_frontmost_bundle_id) {
            Some(id) => update_bundle_passthrough(&id, &app_config),
            None => crate::platform::input::set_focused_passthrough(Vec::new()),
        }
    }

    let Some((process_name, app_entity, app)) = latest else {
        return;
    };

    // The newest app in front is the one whose focus counts.
    for question in &questions {
        if let Ok(mut entity_commands) = commands.get_entity(question) {
            entity_commands.try_despawn();
        }
    }
    let answer = app.ask_focused_window_id();
    // An app that answers at once is followed in this frame.
    let retry = match answer.take() {
        Some(Ok(focused_id)) => {
            focus_front_window(
                focused_id,
                false,
                &window_manager,
                &mut config,
                &mut commands,
            );
            return;
        }
        Some(Err(err)) => {
            // Transient AX error (e.g. kAXErrorCannotComplete during app
            // transitions): ask again once the app is ready.
            warn!("can not get current focus: {err}");
            true
        }
        None => false,
    };
    let timeout = Timeout::new(
        Duration::from_secs(FRONT_SWITCH_ANSWER_SEC),
        Some(format!(
            "Front switch answer for '{process_name}' timed out."
        )),
        &mut commands,
    );
    commands.spawn((
        timeout,
        FrontSwitchQuestion {
            app: app_entity,
            answer: (!retry).then_some(answer),
            retry,
        },
    ));
}

/// Focuses `focused_id`, the window an app named after it came to the front.
/// A first answer that names another window than the one under the pointer
/// came from a Cmd-Tab, not the pointer, so it brings the window into view.
fn focus_front_window(
    focused_id: WinID,
    retry: bool,
    window_manager: &WindowManager,
    config: &mut GlobalState,
    commands: &mut Commands,
) {
    if retry {
        debug!("Front switch retry succeeded for window {focused_id}.");
    } else if let Some(point) = window_manager.cursor_position()
        && window_manager
            .find_window_at_point(&point)
            .is_ok_and(|window_id| window_id != focused_id)
    {
        // Window got focus without mouse movement - probably with a Cmd-Tab.
        // If so, bring it into view.
        config.set_skip_reshuffle(false);
        config.set_ffm_flag(None);
    }
    commands.trigger(SendMessageTrigger(Event::WindowFocused {
        window_id: focused_id,
    }));
}

/// How long an app in front has to name its focused window.
const FRONT_SWITCH_ANSWER_SEC: u64 = 2;

/// Reads the answers to [`FrontSwitchQuestion`]s, and focuses the window each
/// app named. An app that failed to answer is asked again each frame, until
/// the question's [`Timeout`] ends.
#[allow(clippy::too_many_arguments)]
pub(super) fn answer_front_switch(
    mut questions: Populated<(Entity, &mut FrontSwitchQuestion)>,
    applications: Query<&Application>,
    released_outside: Query<(Entity, &DragReleasedOutsideMarker)>,
    windows: Windows,
    window_manager: Res<WindowManager>,
    mut config: GlobalState,
    mut commands: Commands,
) {
    for (entity, mut question) in &mut questions {
        let Ok(app) = applications.get(question.app) else {
            // Application entity no longer exists, clean up.
            if let Ok(mut entity_commands) = commands.get_entity(entity) {
                entity_commands.try_despawn();
            }
            continue;
        };
        if !app.is_frontmost() {
            debug!("Discarding stale front switch question (app no longer frontmost).");
            if let Ok(mut entity_commands) = commands.get_entity(entity) {
                entity_commands.try_despawn();
            }
            continue;
        }
        // Keep a post-drag release guard alive while this app's front-switch
        // focus query is pending and across the focus notification it emits.
        for (guard_entity, guard) in &released_outside {
            if windows
                .get(guard.0)
                .and_then(|window| windows.find_parent(window.id()))
                .is_some_and(|(_, _, parent)| parent == question.app)
            {
                let refreshed = Timeout::new(Duration::from_millis(250), None, &mut commands);
                if let Ok(mut entity_commands) = commands.get_entity(guard_entity) {
                    entity_commands.try_insert(refreshed);
                }
            }
        }
        let answer = question
            .answer
            .get_or_insert_with(|| app.ask_focused_window_id());
        let Some(answer) = answer.take() else {
            continue;
        };
        question.answer = None;
        let focused_id = match answer {
            Ok(focused_id) => focused_id,
            Err(err) => {
                // Transient AX error (e.g. kAXErrorCannotComplete during app
                // transitions): ask again once the app is ready.
                if !question.retry {
                    warn!("can not get current focus: {err}");
                    question.retry = true;
                }
                continue;
            }
        };
        focus_front_window(
            focused_id,
            question.retry,
            &window_manager,
            &mut config,
            &mut commands,
        );
        if let Ok(mut entity_commands) = commands.get_entity(entity) {
            entity_commands.try_despawn();
        }
    }
}

pub(super) fn theme_change_trigger(
    mut messages: MessageReader<Event>,
    mut theme: Option<ResMut<SystemTheme>>,
) {
    for event in messages.read() {
        let Event::ThemeChanged = event else {
            continue;
        };

        let Some(ref mut theme) = theme else {
            continue;
        };

        let is_dark = crate::util::is_dark_mode();
        if theme.is_dark == is_dark {
            continue;
        }
        theme.is_dark = is_dark;
        info!("System theme changed: dark_mode={is_dark}");
    }
}

/// How long a frontmost app has to confirm its focused window after a
/// `WindowFocused` notification.
const WINDOW_FOCUS_ANSWER_SEC: u64 = 2;

/// Applies one `WindowFocused` notification once the app's `focused_window_id`
/// answer has arrived (or failed).
#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
fn apply_window_focus(
    window_id: WinID,
    parent: Entity,
    app: &Application,
    answer: crate::errors::Result<WinID>,
    suppressed_visit: Option<Entity>,
    workspaces: &mut Query<(Entity, &mut LayoutStrip, Has<ActiveWorkspaceMarker>)>,
    restore_guards: &Query<(Entity, &RestoreFocusMarker)>,
    released_outside: &Query<(Entity, &DragReleasedOutsideMarker)>,
    mouse_held: &Query<&MouseHeldMarker>,
    focus_history: &mut FocusHistory,
    global_state: &GlobalState,
    ctx: &mut WindowCtx,
    current_focused: &mut Option<(Entity, WinID)>,
    suppressed_visit_entity: &mut Option<Entity>,
) {
    let Some((window, entity, actual_parent)) = ctx.windows.find_parent(window_id) else {
        return;
    };
    if actual_parent != parent {
        return;
    }

    // Within the app, the window it says is focused wins over the id the
    // event carries, which may be a moment out of date. An app with native
    // tabs in particular answers with whichever member of the tab group it
    // decided to show. Follow it to that window rather than dropping the
    // event: dropping it leaves the strip parked where it was, so Cmd-Tab
    // into a tabbed terminal looks like nothing happened.
    let (window, entity, window_id) = match answer {
        Ok(current) if current != window_id => match ctx.windows.find_parent(current) {
            Some((current_window, current_entity, current_parent)) if current_parent == parent => {
                debug!(
                    "app {} reports window {current} focused, not {window_id}; following it",
                    app.name()
                );
                // An app can put a floating window of its own, such as
                // a dialog that opens with a document, in front of the
                // tiled window the event is for. That window keeps the
                // focus, but the tiled one still comes into view under
                // it and counts as the strip's last focus, so the
                // dialog does not leave it parked off screen.
                let floating = ctx
                    .windows
                    .get_managed(current_entity)
                    .is_some_and(|(_, _, managed)| matches!(managed, Some(Unmanaged::Floating)));
                if floating
                    && let Some((_, strip, _)) = workspaces
                        .iter()
                        .find(|(_, strip, _)| strip.contains(entity))
                {
                    focus_history.record(strip.id(), entity, None);
                    ctx.commands.ensure_visible(entity);
                }
                (current_window, current_entity, current)
            }
            // Nothing we track answers to that id, so the event really
            // is stale.
            _ => return,
        },
        _ => (window, entity, window_id),
    };

    // Always keep passthrough in sync. An internal focus_entity call races
    // with the OS WindowFocused event; without this the passthrough keys
    // remain stale from a previously focused window.
    update_passthrough(window, app, &ctx.config);
    if answer.is_ok() {
        ctx.commands.queue(|world: &mut bevy::ecs::world::World| {
            if let Some(mut confirmed) =
                world.get_resource_mut::<super::focus::ConfirmedTrackedFocus>()
            {
                confirmed.0 = confirmed.0.wrapping_add(1);
            }
        });
    } else {
        ctx.commands
            .queue(move |world: &mut bevy::ecs::world::World| {
                if let Some(mut fallback) =
                    world.get_resource_mut::<super::focus::UnconfirmedFallbackFocus>()
                {
                    fallback.0 = Some(window_id);
                }
            });
    }

    let already_focused = current_focused.is_some_and(|(_, id)| id == window_id);

    let managed = ctx
        .windows
        .get_managed(entity)
        .and_then(|(_, _, managed)| managed);
    if matches!(managed, Some(Unmanaged::Hidden)) {
        if let Ok(mut entity_commands) = ctx.commands.get_entity(entity) {
            entity_commands.try_remove::<Unmanaged>();
        }
        ctx.commands
            .trigger(SendMessageTrigger(Event::WindowFocused { window_id }));
        return;
    }

    // Handle tab switching: if the focused window is a tab, make it the leader.
    // Also reactivate the owning virtual strip before treating duplicate
    // focus as a no-op; the focus marker can be stale on a hidden strip.
    // Track the active workspace as a fallback so focus_history can record
    // a workspace id even when the entity hasn't been routed into a strip.
    let mut owner = None;
    let mut owning_workspace_id = None;
    let mut active_workspace_id = None;
    for (strip_entity, mut strip, active) in workspaces.iter_mut() {
        if active {
            active_workspace_id = Some(strip.id());
        }
        if owner.is_none() && strip.contains(entity) {
            // Only a real reorder counts as a layout change. A repeat
            // focus notification must not order the stack again.
            if let Ok(index) = strip.index_of(entity)
                && let Some(column) = strip.bypass_change_detection().get_column_mut(index)
                && column.move_to_front(entity)
            {
                strip.set_changed();
            }
            owning_workspace_id = Some(strip.id());
            owner = Some((strip_entity, active));
        }
    }

    if owner.is_none() && managed.is_none() {
        // The window just spawned and has not yet been inserted into the strip.
        return;
    }

    if let Some((strip_entity, active)) = owner
        && !active
        && let Ok(mut entity_commands) = ctx.commands.get_entity(strip_entity)
    {
        entity_commands.try_insert(ActiveWorkspaceMarker);
    }

    // Record before the already-focused short-circuit below: focus_entity
    // sets FocusedMarker synchronously, so OS-confirmed events for the
    // same entity would otherwise skip the write.
    if let Some(workspace_id) = owning_workspace_id.or(active_workspace_id) {
        let unmanaged = ctx.windows.get_managed(entity).and_then(|(_, _, u)| u);
        focus_history.record(workspace_id, entity, unmanaged);
    }

    // The restore guard absorbs the OS focus acknowledgment from a restore;
    // reshuffling on it would slide the strip away from where the restore
    // placed it. It may fire twice (front_switched_trigger synthesizes a
    // duplicate), so a match keeps the guard; focus moving elsewhere despawns it.
    let mut restored_focus = false;
    for (guard_entity, guard) in restore_guards {
        if guard.entity == entity {
            restored_focus = true;
        } else if let Ok(mut entity_commands) = ctx.commands.get_entity(guard_entity) {
            entity_commands.try_despawn();
        }
    }

    let mut drag_released_focus = false;
    for (guard_entity, guard) in released_outside {
        if guard.0 == entity {
            drag_released_focus = true;
        } else if let Ok(mut entity_commands) = ctx.commands.get_entity(guard_entity) {
            entity_commands.try_despawn();
        }
    }

    let held_focus = mouse_held.iter().any(|held| held.0 == entity);

    if already_focused {
        if restored_focus || drag_released_focus || held_focus {
            return;
        }
        // A repeat focus event for the window that already holds focus (a
        // new browser tab, an app re-activating) is not new layout
        // information, so it must not re-derive the strip offset — that
        // threw away a manual centering. Expose the window if it has been
        // scrolled off an edge, and otherwise leave the strip alone.
        if !global_state.skip_reshuffle() && !global_state.initializing() {
            ctx.commands.ensure_visible(entity);
        }
        return;
    }

    *suppressed_visit_entity = suppressed_visit.filter(|&suppressed| suppressed == entity);
    *current_focused = Some((entity, window_id));
}

/// Handles the event when a window gains focus. It updates the focused window, PSN, and reshuffles windows.
/// It also centers the mouse on the focused window if focus-follows-mouse is enabled.
///
/// # Arguments
///
/// * `messages` - The event stream carrying the window focused event.
/// * `applications` - A query for all applications.
/// * `questions` - Deferred focused-window questions from busy apps.
/// * `workspaces` - A query for the layout strips, to reorder the focused column.
/// * `restore_guards` - Guards absorbing the OS acknowledgment of a restored focus.
/// * `focus_history` - Per-workspace record of what was focused last.
/// * `global_state` - Focus-follows-mouse and reshuffle flags.
/// * `ctx` - Window queries, configuration and the command buffer.
#[instrument(level = Level::DEBUG, skip_all)]
#[allow(clippy::too_many_lines, clippy::too_many_arguments)]
pub(super) fn window_focused_trigger(
    mut messages: MessageReader<Event>,
    applications: Query<&Application>,
    questions: Query<(Entity, &WindowFocusQuestion)>,
    mut workspaces: Query<(Entity, &mut LayoutStrip, Has<ActiveWorkspaceMarker>)>,
    restore_guards: Query<(Entity, &RestoreFocusMarker)>,
    released_outside: Query<(Entity, &DragReleasedOutsideMarker)>,
    mouse_held: Query<&MouseHeldMarker>,
    mut focus_history: ResMut<FocusHistory>,
    global_state: GlobalState,
    mut ctx: WindowCtx,
) {
    const STRAY_FOCUS_RETRY_SEC: u64 = 2;

    let initial_focused = ctx
        .windows
        .focused()
        .map(|(window, entity)| (entity, window.id()));
    let mut current_focused = initial_focused;
    let mut suppressed_visit_entity = None;

    // Collect newer eligible focus notifications before applying any deferred
    // answers so a newer notification supersedes even a ready deferred answer.
    let mut eligible = Vec::new();
    let mut saw_untracked = false;
    for event in messages.read() {
        let Event::WindowFocused { window_id } = *event else {
            continue;
        };

        let Some((window, _, parent)) = ctx.windows.find_parent(window_id) else {
            let timeout = Timeout::new(
                Duration::from_secs(STRAY_FOCUS_RETRY_SEC),
                None,
                &mut ctx.commands,
            );
            ctx.commands.spawn((timeout, StrayFocusEvent(window_id)));
            eligible.clear();
            saw_untracked = true;
            continue;
        };

        let Ok(app) = applications.get(parent) else {
            warn!("Unable to get parent for window {}.", window.id());
            continue;
        };

        // Guard against stale focus events: a delayed one (from
        // FrontSwitchQuestion or a dont_focus re-assertion) must not pull
        // FocusedMarker back after focus has moved to another app.
        if !app.is_frontmost() {
            continue;
        }

        eligible.push((window_id, parent));
    }

    for (q_entity, question) in &questions {
        let Ok(app) = applications.get(question.app) else {
            if let Ok(mut entity_commands) = ctx.commands.get_entity(q_entity) {
                entity_commands.try_despawn();
            }
            continue;
        };
        if !app.is_frontmost() {
            if let Ok(mut entity_commands) = ctx.commands.get_entity(q_entity) {
                entity_commands.try_despawn();
            }
            continue;
        }
        if eligible.is_empty() && !saw_untracked {
            let Some(answer) = question.answer.take() else {
                continue;
            };
            if let Ok(mut entity_commands) = ctx.commands.get_entity(q_entity) {
                entity_commands.try_despawn();
            }
            apply_window_focus(
                question.window_id,
                question.app,
                app,
                answer,
                question.suppressed_visit,
                &mut workspaces,
                &restore_guards,
                &released_outside,
                &mouse_held,
                &mut focus_history,
                &global_state,
                &mut ctx,
                &mut current_focused,
                &mut suppressed_visit_entity,
            );
        } else if let Ok(mut entity_commands) = ctx.commands.get_entity(q_entity) {
            // Any newer eligible or untracked focus notification supersedes the
            // older question even when the window ID matches, because an
            // in-flight read may have sampled an earlier tab or pre-dialog window.
            entity_commands.try_despawn();
        }
    }

    let mut spawned: Option<Entity> = None;
    for (window_id, parent) in eligible {
        let Ok(app) = applications.get(parent) else {
            continue;
        };
        if let Some(q_entity) = spawned.take()
            && let Ok(mut entity_commands) = ctx.commands.get_entity(q_entity)
        {
            entity_commands.try_despawn();
        }

        let answer = app.ask_focused_window_id();
        if let Some(result) = answer.take() {
            apply_window_focus(
                window_id,
                parent,
                app,
                result,
                None,
                &mut workspaces,
                &restore_guards,
                &released_outside,
                &mouse_held,
                &mut focus_history,
                &global_state,
                &mut ctx,
                &mut current_focused,
                &mut suppressed_visit_entity,
            );
        } else {
            // A busy app can take longer than the brief same-frame wait (for
            // instance 10-50 ms for Chromium, or up to the 250 ms timeout).
            // Wait for its real answer on a later frame instead of skipping
            // stale-focus and native-tab redirection.
            let target_entity = ctx.windows.find(window_id).map(|(_, entity)| entity);
            let suppressed_visit = target_entity
                .filter(|&entity| focus_history.visits_mut().is_batch_suppressed(entity));
            if let Some(target_entity) = target_entity {
                for (guard_entity, guard) in &released_outside {
                    if guard.0 == target_entity {
                        let extended = Timeout::new(
                            Duration::from_secs(WINDOW_FOCUS_ANSWER_SEC),
                            None,
                            &mut ctx.commands,
                        );
                        if let Ok(mut entity_commands) = ctx.commands.get_entity(guard_entity) {
                            entity_commands.try_insert(extended);
                        }
                    }
                }
            }
            let timeout = Timeout::new(
                Duration::from_secs(WINDOW_FOCUS_ANSWER_SEC),
                None,
                &mut ctx.commands,
            );
            let q_entity = ctx
                .commands
                .spawn((
                    timeout,
                    WindowFocusQuestion {
                        window_id,
                        app: parent,
                        answer,
                        suppressed_visit,
                    },
                ))
                .id();
            spawned = Some(q_entity);
        }
    }

    // Apply `FocusedMarker` at most once for the final target in this frame's
    // batch: queueing `try_insert(FocusedMarker)` for multiple entities in one
    // deferred command buffer causes `maintain_focus_singleton` to queue
    // `try_remove::<FocusedMarker>()` on both of them, stripping focus entirely.
    if let Some((entity, window_id)) = current_focused
        && current_focused != initial_focused
        && let Ok(mut entity_commands) = ctx.commands.get_entity(entity)
    {
        if suppressed_visit_entity == Some(entity) {
            focus_history.visits_mut().suppress_batch(entity);
        }
        entity_commands.try_insert(FocusedMarker);
        debug!("window {window_id} ({entity}) focused.");
    }
}

/// Handles Mission Control events, updating the `MissionControlActive` resource.
///
/// # Arguments
///
/// * `trigger` - The Bevy event trigger containing the Mission Control event.
/// * `mission_control_active` - The `MissionControlActive` resource.
#[allow(clippy::too_many_arguments)]
#[instrument(level = Level::DEBUG, skip_all, fields(trigger))]
pub(super) fn mission_control_trigger(
    mut messages: MessageReader<Event>,
    mut workspaces: RemovableStrips,
    displays: DisplayViewports,
    mut mission_control_active: ResMut<MissionControlActive>,
    window_manager: Res<WindowManager>,
    mut native: ResMut<NativeMembership>,
    mut ctx: WindowCtx,
) {
    for event in messages.read() {
        match event {
            Event::MissionControlShowAllWindows
            | Event::MissionControlShowFrontWindows
            | Event::MissionControlShowDesktop => {
                mission_control_active.as_mut().0 = true;
                for item in &workspaces {
                    if item.scrolling.is_some()
                        && let Ok(mut entity_commands) = ctx.commands.get_entity(item.entity)
                    {
                        entity_commands.try_remove::<Scrolling>();
                    }
                }
            }
            Event::MissionControlExit => {
                mission_control_active.as_mut().0 = false;
                native.request(NativeScope::EverySpace);

                // Check if some windows disappeared from the current workspace
                // - e.g. they were moved away during mission control.
                if let Some(mut active_strip) = workspaces.iter_mut().find(|item| item.active)
                    && let Ok(present_windows) =
                        window_manager.windows_in_workspace(active_strip.strip.id())
                {
                    let focused = ctx.windows.focused().map(|(_, focused)| focused);
                    let moved_windows: Vec<_> = active_strip
                        .strip
                        .all_windows()
                        .into_iter()
                        .filter_map(|entity| ctx.windows.get(entity).zip(Some(entity)))
                        .filter(|(window, _)| !present_windows.contains(&window.id()))
                        .map(|(window, entity)| (window.id(), entity))
                        .collect();
                    for (window_id, entity) in moved_windows {
                        debug!(
                            "window {window_id} {entity} moved, removing from workspace {}",
                            active_strip.strip.id(),
                        );
                        // Simply removing them from the current strip is enough,
                        // they will be re-detected during the workspace change.
                        active_strip.remove_preserving_focus(
                            entity,
                            focused,
                            &ctx.windows,
                            &displays,
                            &ctx.config,
                        );
                    }
                }
            }
            _ => (),
        }
    }
}

/// Dispatches process-related messages, such as application launch and termination.
///
/// Handles application launch and termination events.
///
/// # Arguments
///
/// * `trigger` - The Bevy event trigger containing the application event.
/// * `processes` - A query for all processes.
/// * `commands` - Bevy commands to spawn or despawn entities.
pub(super) fn application_event_trigger(
    mut messages: MessageReader<Event>,
    processes: Query<(&BProcess, Entity, Has<Children>)>,
    mut commands: Commands,
) {
    let find_process = |psn| {
        processes
            .iter()
            .find(|(BProcess(process), ..)| process.psn() == psn)
    };

    for event in messages.read() {
        match event {
            Event::ApplicationLaunched { psn, .. }
                if let Some((BProcess(process), entity, false)) = find_process(*psn) =>
            {
                // The observers of a process that was not ready sent this.
                let watch = launch_watch(process.name(), &mut commands);
                if let Ok(mut entity_commands) = commands.get_entity(entity) {
                    entity_commands
                        .try_insert((watch, crate::ecs::systems::PendingWindowRecovery::default()));
                }
            }
            Event::ApplicationLaunched { psn, observer } if find_process(*psn).is_none() => {
                let process: BProcess = Process::new(psn, observer.clone()).into();
                if process.pid() == 0 {
                    debug!("Skipping process with PID 0 (likely kernel_task).");
                    continue;
                }
                let watch = launch_watch(process.name(), &mut commands);
                commands.spawn((
                    watch,
                    crate::ecs::systems::PendingWindowRecovery::default(),
                    process,
                ));
            }
            _ => (),
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn restore_hidden_windows(
    app_entity: Entity,
    app: &Application,
    children: Option<&Children>,
    windows: &Windows,
    unmanaged_query: &Query<&Unmanaged>,
    config: &Config,
    overrides: &TileOverrides,
    commands: &mut Commands,
) {
    if let Ok(mut entity_commands) = commands.get_entity(app_entity) {
        entity_commands.try_insert(app_listing_watch());
    }
    for &entity in children.into_iter().flatten() {
        // Only restore windows that were hidden by the app hide/show cycle.
        // Preserve Floating and Minimized states.
        if !matches!(unmanaged_query.get(entity), Ok(Unmanaged::Hidden)) {
            continue;
        }
        let (Some(window), Ok(mut entity_commands)) =
            (windows.get(entity), commands.get_entity(entity))
        else {
            continue;
        };
        // A window that spawned while its app was hidden was never sorted into
        // floating or minimized, so it is sorted now. (#380)
        let floating = WindowProperties::new(app, window, config).floating()
            && !overrides.contains(window, app);
        if window.is_minimized() {
            entity_commands.try_insert(Unmanaged::Minimized);
            if floating {
                entity_commands.try_insert(FloatsWhenRestored);
            }
        } else {
            if floating {
                entity_commands.try_insert(Unmanaged::Floating);
            } else {
                entity_commands.try_remove::<Unmanaged>();
            }
            commands.queue(move |world: &mut World| {
                crate::ecs::display_rules::apply_deferred(world, entity);
            });
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn hide_departing_windows(
    hidden_departing: &EntityHashSet,
    hidden_order: &[Entity],
    to_hide: &[Entity],
    windows: &Windows,
    applications: &Query<(Entity, &Application, Option<&Children>)>,
    workspaces: &Query<(&LayoutStrip, Option<&ChildOf>, Has<ActiveWorkspaceMarker>)>,
    displays: &Query<&Display>,
    window_manager: &WindowManager,
    focus_history: &FocusHistory,
    config: &Config,
    global_state: &mut GlobalState,
    commands: &mut Commands,
) {
    let (focused_departing, gave_focus) = hand_off_departing_focus(
        hidden_departing,
        hidden_order,
        windows,
        workspaces,
        displays,
        |entity| {
            windows
                .parent_of(entity)
                .and_then(|parent| applications.get(parent).ok())
                .is_some_and(|(_, app, _)| app.is_hidden())
        },
        window_manager,
        focus_history,
        config,
        global_state,
        commands,
    );
    if !gave_focus
        && let Some(focused) = focused_departing
        && let Ok(mut entity_commands) = commands.get_entity(focused)
    {
        entity_commands.try_remove::<FocusedMarker>();
    }
    for &entity in to_hide {
        if let Ok(mut entity_commands) = commands.get_entity(entity) {
            entity_commands.try_insert(Unmanaged::Hidden);
        }
    }
}

/// Dispatches application-related messages, such as window creation, destruction, and resizing.
///
/// # Arguments
///
/// * `trigger` - The Bevy event trigger containing the window event.
/// * `windows` - A query for all windows.
/// * `displays` - A query for the active display.
/// * `main_cid` - The main connection ID resource.
/// * `commands` - Bevy commands to spawn or despawn entities.
fn record_app_visibility(
    order: &mut Vec<crate::platform::Pid>,
    final_visibility: &mut std::collections::HashMap<crate::platform::Pid, bool>,
    pid: crate::platform::Pid,
    visible: bool,
) {
    if !final_visibility.contains_key(&pid) {
        order.push(pid);
    }
    final_visibility.insert(pid, visible);
}

#[allow(clippy::too_many_arguments)]
fn resolve_app_visibility(
    visibility_order: &[crate::platform::Pid],
    final_visibility: &std::collections::HashMap<crate::platform::Pid, bool>,
    pending_minimized: &EntityHashSet,
    windows: &Windows,
    applications: &Query<(Entity, &Application, Option<&Children>)>,
    unmanaged_query: &Query<&Unmanaged>,
    workspaces: &Query<(&LayoutStrip, Option<&ChildOf>, Has<ActiveWorkspaceMarker>)>,
    displays: &Query<&Display>,
    window_manager: &WindowManager,
    focus_history: &FocusHistory,
    config: &Config,
    overrides: &TileOverrides,
    global_state: &mut GlobalState,
    commands: &mut Commands,
) {
    let mut hidden_departing = EntityHashSet::new();
    let mut hidden_order = Vec::new();
    let mut to_hide = Vec::new();

    for &pid in visibility_order {
        let Some((app_entity, app, children)) =
            applications.iter().find(|(_, app, _)| app.pid() == pid)
        else {
            let label = if final_visibility[&pid] {
                "Unable to find application with pid"
            } else {
                "Unable to find with pid"
            };
            warn!("{label} {pid}");
            continue;
        };
        if final_visibility[&pid] {
            restore_hidden_windows(
                app_entity,
                app,
                children,
                windows,
                unmanaged_query,
                config,
                overrides,
                commands,
            );
        } else {
            for &entity in children.into_iter().flatten() {
                if hidden_departing.insert(entity) {
                    hidden_order.push(entity);
                    // Only hide windows that are currently managed (no Unmanaged component).
                    // Preserve existing Floating, Minimized, and Hidden states.
                    if unmanaged_query.get(entity).is_err() {
                        to_hide.push(entity);
                    }
                }
            }
        }
    }

    if !hidden_departing.is_empty() {
        hidden_departing.extend(pending_minimized.iter().copied());
        hide_departing_windows(
            &hidden_departing,
            &hidden_order,
            &to_hide,
            windows,
            applications,
            workspaces,
            displays,
            window_manager,
            focus_history,
            config,
            global_state,
            commands,
        );
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn dispatch_application_messages(
    mut messages: MessageReader<Event>,
    windows: Windows,
    applications: Query<(Entity, &Application, Option<&Children>)>,
    unmanaged_query: Query<&Unmanaged>,
    floats_when_restored: Query<(), With<FloatsWhenRestored>>,
    workspaces: Query<(&LayoutStrip, Option<&ChildOf>, Has<ActiveWorkspaceMarker>)>,
    displays: Query<&Display>,
    window_manager: Res<WindowManager>,
    focus_history: Res<FocusHistory>,
    mut global_state: GlobalState,
    config: Res<Config>,
    overrides: Res<TileOverrides>,
    mut commands: Commands,
) {
    let find_window = |window_id| windows.find(window_id);
    let mut pending_minimized = EntityHashSet::new();
    let mut final_visibility = std::collections::HashMap::new();
    let mut visibility_order = Vec::new();

    for event in messages.read() {
        match event {
            Event::WindowMinimized { window_id } => {
                if let Some((_, entity)) = find_window(*window_id)
                    && let Ok(mut entity_commands) = commands.get_entity(entity)
                {
                    pending_minimized.insert(entity);
                    if matches!(unmanaged_query.get(entity), Ok(Unmanaged::Floating)) {
                        entity_commands.try_insert(FloatsWhenRestored);
                    }
                    entity_commands.try_insert(Unmanaged::Minimized);
                }
            }

            Event::WindowDeminimized { window_id } => {
                if let Some((_, entity)) = find_window(*window_id)
                    && let Ok(mut entity_commands) = commands.get_entity(entity)
                {
                    pending_minimized.remove(&entity);
                    if matches!(unmanaged_query.get(entity), Ok(Unmanaged::Minimized)) {
                        if floats_when_restored.contains(entity) {
                            entity_commands
                                .try_remove::<FloatsWhenRestored>()
                                .try_insert(Unmanaged::Floating);
                        } else {
                            entity_commands.try_remove::<Unmanaged>();
                        }
                        commands.queue(move |world: &mut World| {
                            crate::ecs::display_rules::apply_deferred(world, entity);
                        });
                    }
                }
            }

            Event::ApplicationHidden { pid } => {
                record_app_visibility(&mut visibility_order, &mut final_visibility, *pid, false);
            }

            Event::ApplicationVisible { pid } => {
                record_app_visibility(&mut visibility_order, &mut final_visibility, *pid, true);
            }
            _ => (),
        }
    }

    if !visibility_order.is_empty() {
        resolve_app_visibility(
            &visibility_order,
            &final_visibility,
            &pending_minimized,
            &windows,
            &applications,
            &unmanaged_query,
            &workspaces,
            &displays,
            &window_manager,
            &focus_history,
            &config,
            &overrides,
            &mut global_state,
            &mut commands,
        );
    }
}

#[allow(clippy::too_many_arguments)]
#[instrument(level = Level::DEBUG, skip_all, fields(trigger))]
pub(super) fn window_unmanaged_trigger(
    trigger: On<Add<Unmanaged>>,
    apps: Query<(Entity, &Application)>,
    mut workspaces: RemovableStrips,
    displays: DisplayViewports,
    // `Option<Single>` rather than `Single`: an unresolvable display would skip the
    // whole observer, but the strip removal below must still run without one.
    active_display: Option<ActiveDisplayViewport>,
    initializing: Option<Res<Initializing>>,
    mut ctx: WindowCtx,
) {
    const UNMANAGED_MAX_SCREEN_RATIO_NUM: i32 = 4;
    const UNMANAGED_MAX_SCREEN_RATIO_DEN: i32 = 5;
    const UNMANAGED_POP_OFFSET: i32 = 32;

    fn clamp_origin_to_bounds(origin: IRect, size: Size, bounds: IRect) -> IRect {
        let max = (bounds.max - size).max(bounds.min);
        let min = origin.min.clamp(bounds.min, max);
        IRect::from_corners(min, min + size)
    }

    fn offset_frame_within_bounds(frame: IRect, bounds: IRect, offset: i32) -> IRect {
        let candidates = [
            (offset, offset),
            (offset, -offset),
            (-offset, offset),
            (-offset, -offset),
            (offset, 0),
            (-offset, 0),
            (0, offset),
            (0, -offset),
        ];

        for (dx, dy) in candidates {
            let moved = IRect::from_corners(
                Origin::new(frame.min.x + dx, frame.min.y + dy),
                Origin::new(frame.max.x + dx, frame.max.y + dy),
            );
            if moved.min.x >= bounds.min.x
                && moved.max.x <= bounds.max.x
                && moved.min.y >= bounds.min.y
                && moved.max.y <= bounds.max.y
            {
                return moved;
            }
        }

        frame
    }

    let entity = trigger.event().entity;
    let Some((_, _, Some(Unmanaged::Floating))) = ctx.windows.get_managed(entity) else {
        return;
    };

    debug!("Entity {entity} is floating.");

    // A window on a virtual row that isn't on screen is off-screen by design;
    // popping it onto the active display would paint it over the row the user
    // is actually looking at.
    let parked_out_of_view = workspaces
        .iter()
        .any(|item| !item.active && item.strip.contains(entity));

    // Drop the strip membership first, before anything below can bail early —
    // a floating window still reserves column space in the strip otherwise,
    // leaving a gap that never closes on its own.
    let focused = initializing
        .is_none()
        .then(|| ctx.windows.focused().map(|(_, focused)| focused))
        .flatten();
    for mut item in &mut workspaces {
        if item.strip.contains(entity) {
            remember_managed_strip(entity, &item.strip, Rejoin::VisibleRow, &mut ctx.commands);
            item.remove_preserving_focus(entity, focused, &ctx.windows, &displays, &ctx.config);
        }
    }

    let Some((display, dock)) = active_display.map(|display| *display) else {
        return;
    };
    let display_bounds = display.actual_display_bounds(dock, &ctx.config);

    let Some((window, frame)) = ctx.windows.get(entity).zip(ctx.windows.frame(entity)) else {
        return;
    };
    let Some((_, app)) = ctx
        .windows
        .parent_of(entity)
        .and_then(|parent| apps.get(parent).ok())
    else {
        return;
    };

    let properties = WindowProperties::new(app, window, &ctx.config);

    // Skip the active-display reposition/resize during init; the strip
    // removal below still has to run.
    if parked_out_of_view {
        debug!("Entity {entity} is floating on a hidden virtual row, keeping its frame.");
    } else if let Some((rx, ry, rw, rh)) = properties.grid_ratios() {
        let x = display_bounds.min.x + round_px(f64::from(display_bounds.width()) * rx);
        let y = display_bounds.min.y + round_px(f64::from(display_bounds.height()) * ry);
        let w = round_px(f64::from(display_bounds.width()) * rw);
        let h = round_px(f64::from(display_bounds.height()) * rh);
        ctx.commands.reposition_entity(entity, Origin::new(x, y));
        ctx.commands.resize_entity(entity, Size::new(w, h));
    } else if initializing.is_none() && !properties.floating() {
        let max_width = display_bounds.width() * UNMANAGED_MAX_SCREEN_RATIO_NUM
            / UNMANAGED_MAX_SCREEN_RATIO_DEN;
        let max_height = display_bounds.height() * UNMANAGED_MAX_SCREEN_RATIO_NUM
            / UNMANAGED_MAX_SCREEN_RATIO_DEN;
        let new_width = frame.width().min(max_width);
        let new_height = frame.height().min(max_height);

        let mut target_frame =
            IRect::from_corners(frame.min, frame.min + Origin::new(new_width, new_height));
        target_frame = clamp_origin_to_bounds(target_frame, target_frame.size(), display_bounds);
        target_frame =
            offset_frame_within_bounds(target_frame, display_bounds, UNMANAGED_POP_OFFSET);

        if target_frame.size() != frame.size() {
            ctx.commands.resize_entity(
                entity,
                Size::new(target_frame.width(), target_frame.height()),
            );
        }
        if target_frame.min != frame.min {
            ctx.commands.reposition_entity(entity, target_frame.min);
        }
    }
}

fn remember_managed_strip(
    entity: Entity,
    strip: &LayoutStrip,
    rejoin: Rejoin,
    commands: &mut Commands,
) {
    if let Ok(mut entity_commands) = commands.get_entity(entity) {
        entity_commands.try_insert(PreviousManagedStrip {
            workspace_id: strip.id(),
            virtual_index: strip.virtual_index,
            index: strip.index_of(entity).unwrap_or(strip.len()),
            rejoin,
        });
    }
}

#[allow(clippy::too_many_arguments)]
#[instrument(level = Level::DEBUG, skip_all, fields(trigger))]
pub(super) fn window_minimized_trigger(
    trigger: On<Add<Unmanaged>>,
    mut workspaces: RemovableStrips,
    displays: DisplayViewports,
    apps: Query<&Application>,
    window_manager: Res<WindowManager>,
    focus_history: Res<FocusHistory>,
    mut global_state: GlobalState,
    mut ctx: WindowCtx,
) {
    let entity = trigger.event().entity;
    let Some((_, _, Some(unmanaged @ (Unmanaged::Minimized | Unmanaged::Hidden)))) =
        ctx.windows.get_managed(entity)
    else {
        return;
    };

    debug!("Entity {entity} is minimized or hidden.");
    let is_focused = ctx
        .windows
        .focused()
        .is_some_and(|(_, focused)| focused == entity);
    let departing = EntityHashSet::from_iter([entity]);
    let has_focused_survivor = has_focused_survivor(&ctx.windows, &departing);
    let focused = (!global_state.initializing())
        .then(|| ctx.windows.focused().map(|(_, focused)| focused))
        .flatten();
    let is_minimized = matches!(unmanaged, Unmanaged::Minimized);
    let mut gave_focus = false;
    let is_app_hidden = |candidate: Entity| {
        ctx.windows
            .parent_of(candidate)
            .and_then(|parent| apps.get(parent).ok())
            .is_some_and(|app| app.is_hidden())
    };

    for mut item in &mut workspaces {
        // Focus handoff for `ApplicationHidden` already ran across the whole app in
        // `dispatch_application_messages`, and a window spawned hidden (#374) has no
        // focus to give away. Only individual minimizes hand off focus here.
        if is_minimized
            && item.active
            && !has_focused_survivor
            && (is_focused || item.strip.contains(entity))
        {
            let display_bounds = item
                .child_of
                .and_then(|parent| displays.get(parent.parent()).ok())
                .map(|(display, _)| display.bounds());
            gave_focus |= give_away_focus_for_departing(
                entity,
                &departing,
                &ctx.windows,
                is_app_hidden,
                &item.strip,
                display_bounds,
                &window_manager,
                &focus_history,
                &ctx.config,
                &mut global_state,
                &mut ctx.commands,
            );
        }
        if item.strip.contains(entity) {
            remember_managed_strip(entity, &item.strip, Rejoin::AnyRow, &mut ctx.commands);
            item.remove_preserving_focus(entity, focused, &ctx.windows, &displays, &ctx.config);
        }
    }

    if is_minimized
        && is_focused
        && !gave_focus
        && let Ok(mut entity_commands) = ctx.commands.get_entity(entity)
    {
        entity_commands.try_remove::<FocusedMarker>();
    }
}

type ManagedStrips<'w, 's> = Query<
    'w,
    's,
    (
        Entity,
        &'static mut LayoutStrip,
        &'static mut Position,
        Option<&'static mut RepositionMarker>,
        Option<&'static mut Scrolling>,
        Has<ActiveWorkspaceMarker>,
        Has<PreviousStripPosition>,
        Option<&'static ChildOf>,
    ),
    Without<Window>,
>;

/// Inserts `entity` into `strip` at `insertion`, shifting the strip left by
/// `column_width` when `preserve_viewport` is true and another focused window
/// sits at or right of `insertion`. Returns whether another focused window
/// belongs to `strip`.
#[allow(clippy::too_many_arguments)]
fn insert_preserving_focus(
    strip: &mut LayoutStrip,
    insertion: usize,
    entity: Entity,
    other_focused: Option<Entity>,
    preserve_viewport: bool,
    column_width: Option<i32>,
    position: &mut Position,
    reposition: Option<&mut RepositionMarker>,
    scrolling: Option<&mut Scrolling>,
    config: &Config,
) -> bool {
    let insertion = insertion.min(strip.len());
    let focused_index = other_focused.and_then(|focused| strip.index_of(focused).ok());
    strip.insert_at(insertion, entity);
    if preserve_viewport && let Some(width) = column_width {
        let shift_current = focused_index.is_some_and(|idx| insertion <= idx);
        crate::ecs::scroll::absorb_column_delta(
            strip,
            insertion,
            width,
            shift_current,
            None,
            position,
            reposition,
            scrolling,
            config,
        );
    }
    focused_index.is_some()
}

#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
#[instrument(level = Level::DEBUG, skip_all, fields(trigger))]
pub(super) fn window_managed_trigger(
    trigger: On<Remove<Unmanaged>>,
    displays: Query<(&Display, Option<&DockPosition>, Has<ActiveDisplayMarker>)>,
    apps: Query<(Entity, &Application)>,
    mut workspaces: ManagedStrips,
    previous_strips: Query<&PreviousManagedStrip>,
    width_limits: Query<&WidthLimits>,
    opened_hidden: Query<&Unmanaged, With<OpenedHidden>>,
    launch_windows: Option<Res<LaunchWindows>>,
    restore: Option<Res<crate::ecs::restore::SessionRestore>>,
    initializing: Option<Res<Initializing>>,
    mut ctx: WindowCtx,
) {
    // finish_setup handles the initial strip assignment during init.
    if initializing.is_some() {
        return;
    }
    let entity = trigger.event().entity;

    // A despawn removes every component, `Unmanaged` included, and has no
    // archetype after it. That is a hidden, minimized or floating window that
    // closed or whose app quit, not one coming back. Putting it back into a
    // strip would leave a dead column there, because `window_removal_trigger`
    // has already run for it (miri#478).
    if trigger.trigger().new_archetype.is_none() {
        return;
    }

    if ctx
        .windows
        .get(entity)
        .is_some_and(|window| !window.is_alive())
    {
        // The marker was removed because the windows was destroyed.
        return;
    }

    debug!("Entity {entity} is managed again.");
    if let Ok(mut entity_commands) = ctx.commands.get_entity(entity) {
        entity_commands.try_remove::<OversizedWidth>();
    }
    let Some((active_display, active_dock, _)) = displays.iter().find(|(_, _, active)| *active)
    else {
        return;
    };
    let previous = previous_strips
        .get(entity)
        .ok()
        .copied()
        .filter(|previous| {
            previous.rejoin == Rejoin::AnyRow
                || workspaces
                    .iter()
                    .any(|(_, strip, _, _, _, active, _, _)| active && previous.left(strip))
        });
    let target_display = previous
        .and_then(|previous| {
            workspaces
                .iter()
                .find(|(_, strip, ..)| previous.left(strip))
                .and_then(|(.., child)| child.map(ChildOf::parent))
                .and_then(|parent| displays.get(parent).ok())
                .map(|(display, dock, _)| (display, dock))
        })
        .unwrap_or((active_display, active_dock));
    let (display, dock) = target_display;
    let display_bounds = display.actual_display_bounds(dock, &ctx.config);
    let mut insert_at = previous.map(|previous| previous.index);
    let mut resized_width = None;

    if let Some(window) = ctx.windows.get(entity)
        && let Some((_, app)) = ctx
            .windows
            .parent_of(entity)
            .and_then(|parent| apps.get(parent).ok())
    {
        let properties = WindowProperties::new(app, window, &ctx.config);

        // A window that opened floating never got the padding that
        // `apply_window_defaults` gives a tiled one.
        let (horizontal, vertical) = clamped_window_padding(&properties);
        ctx.commands
            .entity(entity)
            .queue_silenced(move |mut entity: EntityWorldMut| {
                if let Some(mut window) = entity.get_mut::<Window>() {
                    window.set_padding(WindowPadding::Vertical(vertical));
                    window.set_padding(WindowPadding::Horizontal(horizontal));
                }
            });

        // Re-managing an existing window (e.g. after un-floating it) retains
        // its width under the dynamic rule. Fixed rules keep their old behavior.
        if let Some(width_ratio) = properties.fixed_width_ratio() {
            let width = round_px(f64::from(display_bounds.width()) * width_ratio);
            let height = display_bounds.height();
            if width > 0 && height > 0 {
                ctx.commands.resize_entity(entity, Size::new(width, height));
                resized_width = Some(width);
            }
        }

        // A rule's index places a new window, not a floated one that left a slot.
        if previous.is_none_or(|previous| previous.rejoin == Rejoin::AnyRow) {
            insert_at = properties.insertion().or(insert_at);
        }

        // A window that opened while its app was hidden tiles for the first
        // time now, as a new window, when it goes straight from hidden to
        // tiled. A window that floated or was minimized in between has a
        // width of its own by now. A width rule sized it above.
        if let Ok(unmanaged) = opened_hidden.get(entity) {
            ctx.commands.entity(entity).try_remove::<OpenedHidden>();
            if matches!(unmanaged, Unmanaged::Hidden) && properties.fixed_width_ratio().is_none() {
                resized_width = size_new_column(
                    entity,
                    window,
                    app,
                    ctx.windows.frame(entity),
                    (display, dock),
                    None,
                    launch_windows.as_deref(),
                    restore.as_deref(),
                    &ctx.config,
                    &mut ctx.commands,
                );
            }
        }
    }

    for (_, mut strip, ..) in &mut workspaces {
        strip.remove(entity);
    }

    let other_focused = ctx
        .windows
        .focused()
        .map(|(_, focused)| focused)
        .filter(|&focused| focused != entity);
    let limits = width_limits.get(entity).ok();
    let min_width = limits.and_then(|limits| limits.min);
    let max_width = limits.and_then(|limits| limits.max);
    let column_width = resized_width
        .filter(|&width| width > 0)
        .or_else(|| ctx.windows.moving_frame(entity).map(|frame| frame.width()))
        .map(|width| {
            let base = if display_bounds.width() > 0 {
                width.min(display_bounds.width())
            } else {
                width
            };
            let clamped = min_width.map_or(base, |min| base.max(min));
            max_width.map_or(clamped, |max| clamped.min(max))
        })
        .filter(|&width| width > 0);

    // The strip the window ended up in, whether that strip is currently on
    // screen, and whether another focused window already sits in it.
    let mut landed_in = None;
    if let Some(previous) = previous {
        for (
            strip_entity,
            mut strip,
            mut position,
            reposition,
            scrolling,
            active,
            has_previous_position,
            _,
        ) in &mut workspaces
        {
            if previous.left(&strip) {
                let has_other_focused = insert_preserving_focus(
                    &mut strip,
                    insert_at.unwrap_or(previous.index),
                    entity,
                    other_focused,
                    active && !has_previous_position,
                    column_width,
                    &mut position,
                    reposition.map(Mut::into_inner),
                    scrolling.map(Mut::into_inner),
                    &ctx.config,
                );
                landed_in = Some((strip_entity, active, has_other_focused));
                break;
            }
        }
    }

    if landed_in.is_none()
        && let Some((
            strip_entity,
            mut active_strip,
            mut position,
            reposition,
            scrolling,
            _,
            has_previous_position,
            _,
        )) = workspaces
            .iter_mut()
            .find(|(_, _, _, _, _, active, _, _)| *active)
    {
        let target_index = if let Some(index) = insert_at {
            index
        } else {
            // Insert at the column the floating window visually overlaps so the
            // strip doesn't have to scroll to the end to expose the new column.
            let insertion = ctx.windows.frame(entity).and_then(|frame| {
                let center_x = frame.center().x;
                active_strip.all_columns().into_iter().position(|top| {
                    ctx.windows
                        .frame(top)
                        .is_some_and(|col| col.center().x > center_x)
                })
            });
            insertion.unwrap_or(active_strip.len())
        };
        let has_other_focused = insert_preserving_focus(
            &mut active_strip,
            target_index,
            entity,
            other_focused,
            !has_previous_position,
            column_width,
            &mut position,
            reposition.map(Mut::into_inner),
            scrolling.map(Mut::into_inner),
            &ctx.config,
        );
        landed_in = Some((strip_entity, true, has_other_focused));
    }

    if let Ok(mut entity_commands) = ctx.commands.get_entity(entity) {
        entity_commands.try_remove::<PreviousManagedStrip>();
    }

    if let Some((strip_entity, false, _)) = landed_in {
        // This strip isn't on screen, so the window's current frame (possibly
        // popped onto the active display while unmanaged) must not be kept.
        // Marking the strip's position changed forces the layout to re-derive
        // this window's frame from the strip's off-screen origin, instead of
        // painting it over the active row while it still belongs to the hidden one.
        if let Ok((_, _, mut position, ..)) = workspaces.get_mut(strip_entity) {
            position.set_changed();
        }
        return;
    }

    if let Some(origin) = ctx.windows.origin(entity) {
        ctx.commands.reposition_entity(entity, origin);
    }
    if let Ok(mut entity_commands) = ctx.commands.get_entity(entity) {
        entity_commands.try_insert(VerifyWindowPosition::default());
    }
    // Keep an existing focused window in place when another window becomes
    // managed in its strip; the focus handler scrolls `entity` into view if it
    // takes focus.
    if !landed_in.is_some_and(|(_, _, has_other_focused)| has_other_focused) {
        ctx.commands.reshuffle_around(entity);
    }
}

const HANDLE_RECOVERY_TIMEOUT: Duration = Duration::from_secs(1);

/// Decides what an SLS "window left a Space" notification means, from one AX
/// read of the window. The notification also fires when a window only moves
/// to another Space, so a window whose AX element answers stays.
///
/// A window whose element is dead waits for the app to give it a new one
/// while the window stays ordered in, or while the screen is locked and no AX
/// read can tell a closed window from a moved one. Any other window gets
/// [`DepartureConfirmed`], and `window_destroyed_trigger` closes it.
///
/// This runs before [`recover_window_handles`], so a moved window adopts its
/// new element before the teardown of the old one is handled. It is the only
/// reader of the notification: a wake can leave an app unable to answer one
/// read and answering "invalid element" to the next, so two reads of the same
/// window can disagree.
pub(super) fn confirm_space_departures(
    mut messages: MessageReader<Event>,
    windows: Windows,
    awaiting: Query<(), With<AwaitingHandle>>,
    window_manager: Res<WindowManager>,
    mut commands: Commands,
) {
    for event in messages.read() {
        let Event::WindowDestroyed {
            window_id,
            source: DestroySource::SpaceNotification,
        } = event
        else {
            continue;
        };
        let Some((window, entity)) = windows.find(*window_id) else {
            debug!("Duplicate event: window {window_id} already destroyed.");
            continue;
        };
        if awaiting.contains(entity) {
            continue;
        }
        let Ok(mut entity_commands) = commands.get_entity(entity) else {
            continue;
        };
        if window.is_alive() {
            debug!("Window {window_id} still present, this was SLS workspace change.");
            entity_commands.try_remove::<DepartureConfirmed>();
        } else if window_manager.screen_locked()
            || matches!(window_manager.window_ordered_in(*window_id), Ok(true))
        {
            debug!("Window {window_id} has a dead AX element; waiting for its handle.");
            entity_commands
                .try_remove::<DepartureConfirmed>()
                .try_insert_if_new(AwaitingHandle(Timer::new(
                    HANDLE_RECOVERY_TIMEOUT,
                    TimerMode::Once,
                )));
        } else {
            entity_commands.try_insert(DepartureConfirmed);
        }
    }
}

/// Replaces stale AX handles while preserving window entities and layout state.
///
/// Geometry committed while the handle was dead never reached the window, and
/// `Changed<Bounds>`/`Changed<Position>` will not fire again for it, so a
/// recovered managed window gets its current layout frame written directly.
/// Writing here instead of marking the components changed keeps
/// `window_resize_verifier` from reading the stale native size back into `Bounds`.
pub(super) fn recover_window_handles(
    awaiting: Populated<AwaitingWindow>,
    mut apps: Query<&mut Application>,
    window_manager: Res<WindowManager>,
    config: Res<Config>,
    clock: Res<Time>,
    mut commands: Commands,
) {
    // macOS moves windows between Spaces on wake while the lock screen is
    // still up, and AX fails for every app until the unlock. Each window gets
    // its full timeout from the unlock instead.
    let screen_locked = window_manager.screen_locked();
    for (entity, mut window, child, mut deadline, geometry, unmanaged) in awaiting {
        if screen_locked {
            deadline.0.reset();
            continue;
        }
        deadline.0.tick(clock.delta());
        let window_id = window.id();
        let ordered_in = window_manager.window_ordered_in(window_id);
        let handle_recovered = matches!(ordered_in, Ok(true))
            && (window.is_alive()
                || apps
                    .get_mut(child.parent())
                    .is_ok_and(|mut app| adopt_fresh_handle(&mut window, &mut app, &config)));
        // A write the engine made to the window is still on its way: read
        // it once it lands rather than wait on the app.
        let frame_ready = handle_recovered
            && (unmanaged
                || geometry.is_none()
                || (!window.write_pending() && window.update_frame().is_ok()));

        if !frame_ready && !deadline.0.is_finished() && !matches!(ordered_in, Ok(false)) {
            continue;
        }
        if let Ok(mut entity_commands) = commands.get_entity(entity) {
            entity_commands.try_remove::<AwaitingHandle>();
            if frame_ready
                && !unmanaged
                && let Some((position, bounds)) = geometry
            {
                window.reposition(position.0);
                window.resize(bounds.0);
                entity_commands
                    .try_insert(VerifyWindowSize::default())
                    .try_insert_if_new(VerifyWindowPosition::default());
            }
        }
        if !handle_recovered {
            info!("Window {window_id} has no new AX element after its wait; closing it.");
            commands.trigger(SendMessageTrigger(Event::WindowDestroyed {
                window_id,
                source: DestroySource::Accessibility { element: None },
            }));
        }
    }
}

fn adopt_fresh_handle(window: &mut Window, app: &mut Application, config: &Config) -> bool {
    let window_id = window.id();
    let Some(old) = app
        .window_list(config)
        .windows
        .into_iter()
        .filter(|fresh| fresh.id() == window_id && fresh.is_alive())
        .find_map(|fresh| window.replace_handle(fresh).ok())
    else {
        return false;
    };
    debug!("Window {window_id} has a new AX element; keeping its entity.");
    app.unobserve_window(&old);
    if app.observe_window(window).is_err() {
        warn!("Error observing window {window_id}.");
    }
    true
}

/// Handles the event when a window is destroyed. The windows itself is not removed from the layout
/// strip. This happens in the On<Remove, Window> trigger.
///
/// # Arguments
///
/// * `messages` - The event stream carrying the ID of the destroyed window.
/// * `active_display` - The active display and its layout strip.
/// * `apps` - A query for all applications.
/// * `global_state` - Focus-follows-mouse and reshuffle flags.
/// * `windows` - A query for all windows with their parent.
/// * `confirmed` - Windows that `confirm_space_departures` found gone.
/// * `commands` - Bevy commands to despawn entities and trigger events.
#[allow(clippy::too_many_arguments)]
#[instrument(level = Level::DEBUG, skip_all)]
pub(super) fn window_destroyed_trigger(
    mut messages: MessageReader<Event>,
    workspaces: Query<(&LayoutStrip, Option<&ChildOf>, Has<ActiveWorkspaceMarker>)>,
    displays: Query<&Display>,
    processes: Query<(&BProcess, Entity)>,
    mut apps: Query<(&mut Application, Option<&Children>)>,
    window_manager: Res<WindowManager>,
    mut global_state: GlobalState,
    windows: Windows,
    confirmed: Query<(), With<DepartureConfirmed>>,
    focus_history: Res<FocusHistory>,
    config: Res<Config>,
    mut overrides: ResMut<TileOverrides>,
    mut commands: Commands,
) {
    let mut destroyed_order = Vec::new();
    let mut departing_set = EntityHashSet::new();

    for event in messages.read() {
        match event {
            Event::ApplicationTerminated { psn } => {
                let Some((BProcess(process), entity)) = processes
                    .iter()
                    .find(|(BProcess(process), _)| process.psn() == *psn)
                else {
                    continue;
                };
                let pid = process.pid();
                forget_enhanced_ui_state(pid);
                // Its windows despawn with it, without a destroy event.
                overrides.forget_process(pid);
                for (app, children) in &apps {
                    if app.pid() == pid {
                        departing_set.extend(children.into_iter().flatten().copied());
                    }
                }
                if let Ok(mut entity_commands) = commands.get_entity(entity) {
                    entity_commands.try_despawn();
                }
            }
            Event::WindowDestroyed { window_id, source } => {
                let Some((window, entity, parent)) = windows.find_parent(*window_id) else {
                    debug!("Duplicate event: window {window_id} already destroyed.");
                    continue;
                };
                if departing_set.contains(&entity) {
                    continue;
                }

                // Only the SLS notification is ambiguous: it also fires when a window merely leaves a
                // space. `confirm_space_departures` confirms it from one AX read and marks a window that
                // is gone with `DepartureConfirmed`, so only a marked window closes here. A `kAXUIElementDestroyedNotification` means the AX
                // element itself has been torn down and is taken at face value: confirming it against the
                // app is not just unnecessary but actively wrong, because both signals below lag the
                // teardown. `is_alive()` keeps succeeding on the dead element for apps that outlive their
                // windows, and the app's AX window list is still warm for a moment after the close.
                // Re-checking them raced the window back to life, leaving the entity in the strip and a
                // permanent gap where the window had been.
                let reason = match source {
                    DestroySource::SpaceNotification if !confirmed.contains(entity) => continue,
                    DestroySource::SpaceNotification => {
                        "a Space notification with a dead AX element"
                    }
                    DestroySource::Accessibility {
                        element: Some(element),
                    } if !window.is_current_element(element) => {
                        debug!("Window {window_id} lost a replaced AX element.");
                        continue;
                    }
                    DestroySource::Accessibility { element: Some(_) } => {
                        "its AX element was destroyed"
                    }
                    DestroySource::Accessibility { element: None } => "the engine found it gone",
                };
                info!("Closing window {window_id}: {reason}.");

                let Ok((mut app, _)) = apps.get_mut(parent) else {
                    error!("Window {} has no parent!", window.id());
                    continue;
                };

                app.unobserve_window(window);
                overrides.forget(window.id());
                departing_set.insert(entity);
                destroyed_order.push(entity);

                if let Ok(mut entity_commands) = commands.get_entity(entity) {
                    entity_commands.try_despawn();
                }

                // The window entity will be removed from the layout strip in the On<Remove> trigger.
            }
            _ => (),
        }
    }

    if departing_set.is_empty() {
        return;
    }

    hand_off_departing_focus(
        &departing_set,
        &destroyed_order,
        &windows,
        &workspaces,
        &displays,
        |candidate| {
            windows
                .parent_of(candidate)
                .and_then(|parent| apps.get(parent).ok())
                .is_some_and(|(app, _)| app.is_hidden())
        },
        &window_manager,
        &focus_history,
        &config,
        &mut global_state,
        &mut commands,
    );
}

#[allow(clippy::too_many_arguments)]
fn hand_off_departing_focus(
    departing: &EntityHashSet,
    fallback_order: &[Entity],
    windows: &Windows,
    workspaces: &Query<(&LayoutStrip, Option<&ChildOf>, Has<ActiveWorkspaceMarker>)>,
    displays: &Query<&Display>,
    is_app_hidden: impl Fn(Entity) -> bool,
    window_manager: &WindowManager,
    focus_history: &FocusHistory,
    config: &Config,
    global_state: &mut GlobalState,
    commands: &mut Commands,
) -> (Option<Entity>, bool) {
    let focused_departing = windows
        .focused()
        .map(|(_, focused)| focused)
        .filter(|focused| departing.contains(focused));
    let Some((strip, child_of, _)) = workspaces.iter().find(|(_, _, active)| *active) else {
        return (focused_departing, false);
    };
    let anchor = focused_departing.or_else(|| {
        (!has_focused_survivor(windows, departing))
            .then(|| {
                fallback_order
                    .iter()
                    .copied()
                    .find(|entity| strip.contains(*entity))
            })
            .flatten()
    });
    let Some(anchor) = anchor else {
        return (focused_departing, false);
    };
    let display_bounds = child_of
        .and_then(|parent| displays.get(parent.parent()).ok())
        .map(Display::bounds);
    let gave_focus = give_away_focus_for_departing(
        anchor,
        departing,
        windows,
        is_app_hidden,
        strip,
        display_bounds,
        window_manager,
        focus_history,
        config,
        global_state,
        commands,
    );
    (focused_departing, gave_focus)
}

/// Returns true when the currently focused window is still visible (tiled or floating)
/// and not part of the departing set.
fn has_focused_survivor(windows: &Windows, departing: &EntityHashSet) -> bool {
    windows
        .focused()
        .and_then(|(_, focused)| windows.get_managed(focused))
        .is_some_and(|(_, focused, unmanaged)| {
            !departing.contains(&focused)
                && !matches!(unmanaged, Some(Unmanaged::Minimized | Unmanaged::Hidden))
        })
}

/// Drops a window's cached title when its app reports the title changed.
///
/// Must run before the broadcast handler reads titles in `PostUpdate`, so a
/// subscriber sees the new title in the same frame it changed.
pub(super) fn invalidate_window_title(mut messages: MessageReader<Event>, windows: Windows) {
    for event in messages.read() {
        let Event::WindowTitleChanged { window_id } = event else {
            continue;
        };
        if let Some((window, _)) = windows.find(*window_id) {
            window.invalidate_title();
        }
    }
}

/// Picks the most recently focused visible floating survivor on `display_bounds`,
/// excluding any entity in `departing` or owned by a hidden application.
fn pick_visible_floating_survivor(
    departing: &EntityHashSet,
    windows: &Windows,
    is_app_hidden: impl Fn(Entity) -> bool,
    workspace_id: crate::platform::WorkspaceId,
    display_bounds: IRect,
    window_manager: &WindowManager,
    focus_history: &FocusHistory,
) -> Option<Entity> {
    let on_screen: Option<std::collections::HashSet<_>> = window_manager
        .windows_on_screen()
        .map(|ids| ids.into_iter().collect());
    crate::commands::visible_floating_entities(
        windows,
        window_manager,
        workspace_id,
        display_bounds,
    )
    .into_iter()
    .filter(|entity| !departing.contains(entity) && !is_app_hidden(*entity))
    .filter_map(|entity| {
        let window = windows.get(entity)?;
        if on_screen
            .as_ref()
            .is_some_and(|visible| !visible.contains(&window.id()))
        {
            return None;
        }
        let recency = focus_history.window_recency(entity);
        let last_floating = focus_history.last_floating(workspace_id) == Some(entity);
        Some((
            recency,
            last_floating,
            std::cmp::Reverse(window.id()),
            entity,
        ))
    })
    .max_by_key(|(recency, last_floating, rev_id, _)| (*recency, *last_floating, *rev_id))
    .map(|(_, _, _, entity)| entity)
}

fn pick_tiled_survivor(
    entity: Entity,
    departing: &EntityHashSet,
    windows: &Windows,
    is_app_hidden: &impl Fn(Entity) -> bool,
    active_strip: &LayoutStrip,
    focus_history: &FocusHistory,
    config: &Config,
) -> Option<Entity> {
    let pick_in_column = |column: &Column| -> Option<Entity> {
        let mut best: Option<(Entity, Option<u64>)> = None;
        for candidate in column.window_iter() {
            if departing.contains(&candidate)
                || is_app_hidden(candidate)
                || !matches!(windows.get_managed(candidate), Some((_, _, None)))
            {
                continue;
            }
            let recency = focus_history.recency(candidate);
            if best.is_none_or(|(_, best_recency)| recency > best_recency) {
                best = Some((candidate, recency));
            }
        }
        best.map(|(candidate, _)| candidate)
    };

    if let Ok(index) = active_strip.index_of(entity) {
        active_strip
            .get(index)
            .ok()
            .and_then(|column| pick_in_column(&column))
            .or_else(|| {
                let left = (0..index).rev();
                let right = (index + 1)..active_strip.len();
                let mut search_order = Vec::with_capacity(active_strip.len().saturating_sub(1));
                match config.focus_on_close() {
                    FocusOnClose::Left => {
                        search_order.extend(left);
                        search_order.extend(right);
                    }
                    FocusOnClose::Right => {
                        search_order.extend(right);
                        search_order.extend(left);
                    }
                }
                search_order.into_iter().find_map(|col_idx| {
                    active_strip
                        .get(col_idx)
                        .ok()
                        .and_then(|column| pick_in_column(&column))
                })
            })
    } else {
        focus_history
            .last_managed(active_strip.id())
            .filter(|last| {
                !departing.contains(last)
                    && !is_app_hidden(*last)
                    && active_strip.contains(*last)
                    && matches!(windows.get_managed(*last), Some((_, _, None)))
            })
            .or_else(|| active_strip.columns().find_map(pick_in_column))
    }
}

/// Moves focus to a surviving neighbour when a window closes, hides, minimizes,
/// or its application terminates. Returns `true` when focus was queued for a
/// surviving window.
#[allow(clippy::too_many_arguments)]
fn give_away_focus_for_departing(
    entity: Entity,
    departing: &EntityHashSet,
    windows: &Windows,
    is_app_hidden: impl Fn(Entity) -> bool,
    active_strip: &LayoutStrip,
    display_bounds: Option<IRect>,
    window_manager: &WindowManager,
    focus_history: &FocusHistory,
    config: &Config,
    global_state: &mut GlobalState,
    commands: &mut Commands,
) -> bool {
    // A closing floating window, such as a dialog, hands focus back to the
    // surviving strip window that had it last.
    if windows
        .get_managed(entity)
        .is_some_and(|(_, _, managed)| matches!(managed, Some(Unmanaged::Floating)))
        && let Some(last) = focus_history
            .last_managed(active_strip.id())
            .filter(|last| {
                !departing.contains(last)
                    && !is_app_hidden(*last)
                    && active_strip.contains(*last)
                    && matches!(windows.get_managed(*last), Some((_, _, None)))
            })
    {
        global_state.set_ffm_flag(None);
        commands.focus_entity(last, true);
        return true;
    }

    if active_strip.is_tabbed_display(entity)
        && let Some(sibling) = active_strip.tab_display_sibling(entity).filter(|sibling| {
            !departing.contains(sibling)
                && !is_app_hidden(*sibling)
                && matches!(windows.get_managed(*sibling), Some((_, _, None)))
        })
    {
        global_state.set_ffm_flag(None);
        commands.focus_entity(sibling, true);
        return true;
    }

    if active_strip.tabbed(entity)
        && active_strip
            .tab_group(entity)
            .is_some_and(|group| group.iter().any(|member| !departing.contains(member)))
    {
        // Do not give away focus while a surviving native tab remains in this group.
        return false;
    }

    let target = pick_tiled_survivor(
        entity,
        departing,
        windows,
        &is_app_hidden,
        active_strip,
        focus_history,
        config,
    )
    .or_else(|| {
        display_bounds.and_then(|bounds| {
            pick_visible_floating_survivor(
                departing,
                windows,
                &is_app_hidden,
                active_strip.id(),
                bounds,
                window_manager,
                focus_history,
            )
        })
    });

    if let Some(neighbour) = target {
        global_state.set_ffm_flag(None);
        // Use focus_entity instead of triggering Event::WindowFocused: the
        // OS has usually handed focus to a different app after the current
        // window closed/hid, so window_focused_trigger's frontmost/focused
        // guards would reject a fabricated event. focus_entity calls the
        // AX API to raise the neighbour and inserts FocusedMarker directly.
        commands.focus_entity(neighbour, true);
        true
    } else {
        false
    }
}

/// Handles the event when a new window is created. It adds the window to the manager and sets focus.
///
/// # Arguments
///
/// * `trigger` - The Bevy event trigger containing the new windows.
/// * `windows` - A query for all windows.
/// * `apps` - A query for all applications.
/// * `active_display` - A query for the active display.
/// * `main_cid` - The main connection ID resource.
/// * `commands` - Bevy commands to manage components and trigger events.
#[allow(clippy::too_many_arguments)]
#[instrument(level = Level::DEBUG, skip_all)]
pub(super) fn spawn_window_trigger(
    mut trigger: On<SpawnWindowTrigger>,
    windows: Query<&Window>,
    mut apps: Query<(Entity, &mut Application)>,
    active_display: ActiveDisplay,
    launch_windows: Option<Res<LaunchWindows>>,
    initializing: Option<Res<Initializing>>,
    restore: Option<Res<crate::ecs::restore::SessionRestore>>,
    mut commands: Commands,
) {
    let new_windows = &mut trigger.event_mut().0;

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
        let width_ratio =
            WidthRatio(f64::from(frame.width()) / f64::from(active_display.bounds().width()));
        let layout_position = LayoutPosition::default();

        let title = window.title().unwrap_or_default();
        let role = window.role().ok();
        let subrole = window.subrole().ok();
        let app_name = app.name().to_string();
        let bundle_id = app.bundle_id().unwrap_or_default().clone();
        let window_frame = crate::types::state::Frame {
            x: frame.min.x,
            y: frame.min.y,
            width: frame.width(),
            height: frame.height(),
        };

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
        if launch_windows
            .as_ref()
            .is_some_and(|launch| launch.0.contains(&window_id))
        {
            let pre_launch = margins.shown(frame);
            spawned.insert(PreLaunchFrame(pre_launch));
        }
        // The hide event reaches only apps that were known when it fired, so an app that was hidden
        // before the engine started, or that opens a window while hidden, is asked here. (#374)
        let hidden = app.is_hidden();
        if hidden {
            spawned.insert(Unmanaged::Hidden);
            if initializing.is_none() {
                spawned.insert((
                    OpenedHidden,
                    crate::ecs::display_rules::DeferredDisplayRule(RuleScope::Display),
                ));
            }
        }

        commands.trigger(SendMessageTrigger(Event::WindowSpawned {
            window_id,
            pid,
            app_name,
            bundle_id,
            title,
            role,
            subrole,
            frame: window_frame,
            floating: false,
            managed: !hidden,
        }));
    }

    if initializing.is_none() && restore.is_some() {
        commands.trigger(RestoreWindowState);
    }
}

pub(super) fn apply_window_defaults(
    mut windows: WindowDefaultsQueries,
    apps: Query<(Entity, &Application)>,
    active_display: ActiveDisplay,
    config: Res<Config>,
    initializing: Option<Res<Initializing>>,
    overrides: Res<TileOverrides>,
    mut commands: Commands,
) {
    let tiling_width = f64::from(active_display.actual_bounds(&config).width());
    let focused_ratio = windows
        .p1()
        .single()
        .ok()
        .map(|bounds| f64::from(bounds.0.x) / tiling_width);
    for (entity, ref mut window, mut position, mut bounds, mut width_ratio, child) in windows.p0() {
        let Ok((_, app)) = apps.get(child.parent()) else {
            continue;
        };

        let properties = WindowProperties::new(app, window, &config);
        debug!("Applying window defaults for '{}'", window.id());

        let initializing = initializing.is_some();

        // Do not add padding to floating windows.
        if properties.floating() && !overrides.contains(window, app) {
            // Skip grid_ratios during init: we don't know this window's display.
            if !initializing && let Some((rx, ry, rw, rh)) = properties.grid_ratios() {
                let bounds = active_display.actual_bounds(&config);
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
        let display_width = f64::from(active_display.bounds().width());
        if let Ok(frame) = window.update_frame() {
            position.0 = frame.min;
            bounds.bypass_change_detection().0 = frame.size();
            width_ratio.0 = f64::from(frame.width()) / display_width;
        }

        // Apply configured width AFTER update_frame so it isn't overwritten.
        // A rule's width is a share of the tiling area, as the preset widths
        // are, while WidthRatio and commit_window_frame keep the display's raw
        // bounds. (miri#464)
        // Safe during init: this only resizes, it doesn't reposition, so a
        // window on an inactive display stays put.
        if let Some(width) = properties.width_ratio(focused_ratio) {
            let new_width = round_px(tiling_width * width);
            let height = window.frame().height();
            window.resize(Size::new(new_width, height));
            // Re-read the actual OS size: the app may enforce a minimum width
            // that differs from our request.
            if let Ok(frame) = window.update_frame() {
                position.0 = frame.min;
                bounds.bypass_change_detection().0 = frame.size();
                width_ratio.0 = f64::from(frame.width()) / display_width;
            } else {
                // The app has not taken the resize yet: keep the requested
                // width, and check the size it takes once the write lands.
                bounds.bypass_change_detection().0 = Size::new(new_width, height);
                width_ratio.0 = f64::from(new_width) / display_width;
                commands
                    .entity(entity)
                    .try_insert(VerifyWindowSize::default());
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

/// Floats a newly tiled window once its app raises it above ordinary
/// windows, as [`apply_window_positions`] would have if the raise had come
/// first: the window gets back the frame it opened with and takes focus once.
/// A rule that decides whether the window floats still wins. A window that
/// waits for its check tiles only when the check ends without it floating.
#[allow(clippy::too_many_arguments)]
pub(super) fn recheck_window_level(
    mut checks: Query<(Entity, &mut AboveOrdinaryCheck)>,
    windows: Windows,
    apps: Query<&Application>,
    mut workspaces: Query<(&mut LayoutStrip, Has<ActiveWorkspaceMarker>)>,
    displays: ActiveDisplays,
    launch_windows: Option<Res<LaunchWindows>>,
    restore: Option<Res<crate::ecs::restore::SessionRestore>>,
    config: Res<Config>,
    time: Res<Time>,
    mut commands: Commands,
) {
    for (entity, mut check) in &mut checks {
        check.timer.tick(time.delta());
        let Some((window, _, unmanaged)) = windows.get_managed(entity) else {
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
        let app = windows
            .parent_of(entity)
            .and_then(|parent| apps.get(parent).ok());
        let properties = app.map(|app| WindowProperties::new(app, window, &config));
        let Some(properties) = properties
            .as_ref()
            .filter(|properties| raised && properties.floating())
            .cloned()
        else {
            // Session restore may have placed the window while it waited, at
            // its saved width, and that placement stands.
            let placed = workspaces.iter().any(|(strip, _)| strip.contains(entity));
            if !floated
                && !placed
                && check.tiled_from.is_none()
                && let Some(mut strip) = workspaces
                    .iter_mut()
                    .find_map(|(strip, active)| active.then_some(strip))
            {
                strip.append(entity);
                if let Ok(display) = displays.single()
                    && let Some(app) = app
                {
                    size_new_column(
                        entity,
                        window,
                        app,
                        windows.frame(entity),
                        display,
                        None,
                        launch_windows.as_deref(),
                        restore.as_deref(),
                        &config,
                        &mut commands,
                    );
                }
                commands.reshuffle_around(entity);
                if let Some(properties) = properties
                    && properties.display_target().is_some()
                {
                    commands.queue(move |world: &mut World| {
                        crate::ecs::display_rules::place(
                            world,
                            entity,
                            &properties,
                            RuleScope::Display,
                        );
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
        if properties.display_target().is_some() {
            let properties = properties.clone();
            commands.queue(move |world: &mut World| {
                crate::ecs::display_rules::place(world, entity, &properties, RuleScope::Display);
            });
        }
        // As in `focus_opened_window`, a background app's window does not
        // take focus.
        if !properties.dont_focus() && app.is_some_and(|app| app.is_frontmost()) {
            commands.focus_entity(entity, true);
        }
    }
}

/// Gives each window that waited for a match by its title the new-window
/// width, once the startup restore's grace period ends without a match, as
/// it would have had when it joined its strip. A window that floats or is
/// minimized by then keeps the width it has, and so does a native tab, and
/// one whose width changed while it waited, as when the user resized it.
#[allow(clippy::too_many_arguments)]
pub(super) fn size_windows_restore_did_not_match(
    waiting: Query<(Entity, &AwaitsTitleMatch)>,
    restore: Option<Res<crate::ecs::restore::SessionRestore>>,
    workspaces: Query<(&LayoutStrip, &ChildOf)>,
    displays: Query<(&Display, Option<&DockPosition>)>,
    apps: Query<&Application>,
    launch_windows: Option<Res<LaunchWindows>>,
    windows: Windows,
    config: Res<Config>,
    mut commands: Commands,
) {
    if restore.is_some() {
        return;
    }
    for (entity, awaits) in &waiting {
        commands.entity(entity).try_remove::<AwaitsTitleMatch>();
        let Some((window, _, None)) = windows.get_managed(entity) else {
            continue;
        };
        let frame = windows.frame(entity);
        if frame.is_none_or(|frame| frame.width() != awaits.width) {
            continue;
        }
        let Some(app) = windows
            .parent_of(entity)
            .and_then(|parent| apps.get(parent).ok())
        else {
            continue;
        };
        // A native tab takes its group's width, as it does when it opens.
        let Some(display) = workspaces
            .iter()
            .find_map(|(strip, child)| {
                (strip.contains(entity) && !strip.tabbed(entity)).then(|| child.parent())
            })
            .and_then(|display| displays.get(display).ok())
        else {
            continue;
        };
        size_new_column(
            entity,
            window,
            app,
            frame,
            display,
            None,
            launch_windows.as_deref(),
            None,
            &config,
            &mut commands,
        );
        commands.reshuffle_around(entity);
    }
}

type ActiveDisplays<'w, 's> =
    Query<'w, 's, (&'static Display, Option<&'static DockPosition>), With<ActiveDisplayMarker>>;

/// The width a new window that joins the active strip as a column starts
/// at, or `None` to leave the width it has. A `[windows]` rule's width, which
/// `apply_window_defaults` already gave it, wins over `new_window_width`, a
/// share of `tiling_width` as the preset widths are, so two half-width columns
/// fit side by side. Either way the column is no wider than the display's
/// tiling area, as an app that remembers its size from a larger display would
/// make it. (miri#410, miri#305, miri#460)
fn starting_width(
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

/// Sizes `entity`, a window of `app` that just joined a strip on `display`,
/// to its [`starting_width`]. A window that was open when the engine started
/// is not new, however late a scan finds it, so it gets no new-window width.
/// A minimized window keeps its width. A window without a width rule that the
/// startup `restore` may still match by its title waits for the grace period
/// to end before it gets the new-window width, so it does not take that width
/// on the way to its saved one.
#[allow(clippy::too_many_arguments)]
fn size_new_column(
    entity: Entity,
    window: &Window,
    app: &Application,
    frame: Option<IRect>,
    (display, dock): (&Display, Option<&DockPosition>),
    target_rule_width: Option<f64>,
    launch_windows: Option<&LaunchWindows>,
    restore: Option<&crate::ecs::restore::SessionRestore>,
    config: &Config,
    commands: &mut Commands,
) -> Option<i32> {
    let frame = frame.filter(|_| !window.is_minimized())?;
    let launched = launch_windows.is_some_and(|launch| launch.0.contains(&window.id()));
    let rule_sets_width = WindowProperties::new(app, window, config).sets_width();
    let mut new_window_width = config.new_window_width().filter(|_| !launched);
    let awaits_title_match = new_window_width.is_some()
        && !rule_sets_width
        && crate::ecs::restore::may_match_by_title_later(window, app, restore);
    if awaits_title_match {
        new_window_width = None;
    }
    let width = starting_width(
        frame.width(),
        display.actual_display_bounds(dock, config).width(),
        target_rule_width.or(new_window_width),
        rule_sets_width && target_rule_width.is_none(),
    );
    if awaits_title_match && let Ok(mut entity_commands) = commands.get_entity(entity) {
        entity_commands.try_insert(AwaitsTitleMatch {
            width: width.unwrap_or(frame.width()),
        });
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
    let (active_entity, active_id) = strips
        .iter()
        .find_map(|&(entity, strip, active, _)| active.then_some((entity, strip.id())))?;
    let on_space = |space_id| {
        window_manager
            .windows_in_workspace(space_id)
            .is_ok_and(|windows| windows.contains(&window_id))
    };
    if on_space(active_id) {
        return Some((active_entity, true));
    }

    let mut checked = vec![active_id];
    for (_, strip, _, _) in strips {
        if checked.contains(&strip.id()) {
            continue;
        }
        checked.push(strip.id());
        if !on_space(strip.id()) {
            continue;
        }
        let target = strips
            .iter()
            .filter(|(_, other, _, _)| other.id() == strip.id() && !other.is_fullscreen())
            .min_by_key(|(_, other, _, selected)| (!selected, other.virtual_index))
            .map(|(entity, _, _, _)| entity);
        if let Some(entity) = target {
            return Some((*entity, false));
        }
    }
    debug!("Space of new window {window_id} unknown, using the active strip.");
    Some((active_entity, true))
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

#[instrument(level = Level::DEBUG, skip_all)]
#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
pub(super) fn apply_window_positions(
    added: Populated<Entity, Added<Window>>,
    mut workspaces: SpawnStrips,
    displays: Query<(
        Entity,
        &Display,
        Option<&DockPosition>,
        Has<ActiveDisplayMarker>,
    )>,
    window_manager: Res<WindowManager>,
    apps: Query<&Application>,
    initializing: Option<Res<Initializing>>,
    restore: Option<Res<crate::ecs::restore::SessionRestore>>,
    restoration: Option<Res<PaneruState>>,
    launch_windows: Option<Res<LaunchWindows>>,
    overrides: Res<TileOverrides>,
    mut ctx: WindowCtx,
) {
    for entity in added {
        if workspaces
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
        let Ok(app) = apps.get(parent) else {
            continue;
        };

        let properties = WindowProperties::new(app, window, &ctx.config);

        // A floating rule wins over a saved tiled placement, so a rule added
        // after the session was saved still applies, unless the user tiled
        // this window against the rule.
        if properties.floating() && !overrides.contains(window, app) {
            if let Some(mut strip) = workspaces
                .iter_mut()
                .find_map(|(_, strip, _, _, _, _, _, _)| strip.contains(entity).then_some(strip))
            {
                strip.remove(entity);
            }
            let minimized = window.is_minimized();
            if let Ok(mut entity_commands) = ctx.commands.get_entity(entity) {
                // Avoid managing window if it's floating. A minimized one
                // floats once it is restored.
                if minimized {
                    entity_commands.try_insert((Unmanaged::Minimized, FloatsWhenRestored));
                    if initializing.is_none() && properties.display_target().is_some() {
                        entity_commands.try_insert(crate::ecs::display_rules::DeferredDisplayRule(
                            RuleScope::Display,
                        ));
                    }
                } else {
                    entity_commands.try_insert(Unmanaged::Floating);
                }
            }
            // macOS reported the new window's focus before it was tracked, so
            // it takes focus here, as a tiled window does below.
            if initializing.is_none() && !minimized && !properties.dont_focus() {
                focus_opened_window(entity, window, app, &properties, &mut ctx.commands);
            }
            if initializing.is_none() && !minimized && properties.display_target().is_some() {
                ctx.commands.queue(move |world: &mut World| {
                    crate::ecs::display_rules::place(
                        world,
                        entity,
                        &properties,
                        RuleScope::Display,
                    );
                });
            }
            continue;
        }

        if initializing.is_none()
            && !properties.above_ordinary()
            && !window.is_minimized()
            && start_level_check(entity, window, ctx.windows.frame(entity), &mut ctx.commands)
        {
            continue;
        }

        if crate::ecs::restore::matches_startup_restore_state(
            window,
            app,
            restore.as_deref(),
            restoration.as_deref(),
            &ctx.config,
        ) {
            continue;
        }

        // During startup, the window is already inserted into some strip by finish_setup.
        let allready_inserted = workspaces
            .iter()
            .any(|(_, strip, _, _, _, _, _, _)| strip.contains(entity));
        let mut on_hidden_space = false;
        if initializing.is_none()
            && !allready_inserted
            && let Some((target, is_active)) = home_strip(
                window.id(),
                &workspaces
                    .iter()
                    .map(|(e, s, _, _, _, active, sel, _)| (e, s, active, sel))
                    .collect::<Vec<_>>(),
                &window_manager,
            )
            && let Ok((
                _,
                mut strip,
                mut strip_position,
                strip_reposition,
                strip_scrolling,
                _,
                _,
                target_child,
            )) = workspaces.get_mut(target)
        {
            let active_display_entity = displays
                .iter()
                .find_map(|(display_entity, _, _, active)| active.then_some(display_entity));
            let target_display = target_child
                .map(ChildOf::parent)
                .and_then(|parent| displays.get(parent).ok())
                .or_else(|| displays.iter().find(|(_, _, _, active)| *active))
                .map(|(display_entity, display, dock, _)| (display_entity, display, dock));
            let resized_width = target_display.and_then(|(display_entity, display, dock)| {
                let target_rule_width = (Some(display_entity) != active_display_entity)
                    .then(|| properties.fixed_width_ratio())
                    .flatten();
                size_new_column(
                    entity,
                    window,
                    app,
                    ctx.windows.frame(entity),
                    (display, dock),
                    target_rule_width,
                    launch_windows.as_deref(),
                    restore.as_deref(),
                    &ctx.config,
                    &mut ctx.commands,
                )
            });
            if is_active {
                let focused_index = ctx
                    .windows
                    .focused()
                    .and_then(|(_, focused)| strip.index_of(focused).ok());
                // Attempt inserting the window at a pre-defined position.
                let insert_at = properties.insertion().or_else(|| {
                    // Otherwise attempt inserting it after the current focus.
                    focused_index.and_then(|idx| (idx + 1 < strip.len()).then_some(idx + 1))
                });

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
                            && let Some(width) = resized_width.or_else(|| {
                                ctx.windows.moving_frame(entity).map(|frame| frame.width())
                            })
                        {
                            crate::ecs::scroll::absorb_inserted_column(
                                &strip,
                                insertion,
                                width,
                                &mut strip_position,
                                strip_reposition.map(Mut::into_inner),
                                strip_scrolling.map(Mut::into_inner),
                                &ctx.config,
                            );
                        }
                    }
                    None => strip.append(entity),
                }
            } else {
                // The window opened on a Space the user is not looking at.
                debug!("New window {entity} appended to inactive {}", *strip);
                strip.append(entity);
                on_hidden_space = true;
            }
        }

        // During init, skip per-window reshuffles. finish_setup does a single
        // reshuffle after all windows are added.
        if initializing.is_none() {
            if properties.display_target().is_some() {
                let properties = properties.clone();
                ctx.commands.queue(move |world: &mut World| {
                    crate::ecs::display_rules::place(
                        world,
                        entity,
                        &properties,
                        RuleScope::Display,
                    );
                });
            }
            if properties.dont_focus() {
                if let Some((focus, prev)) = ctx.windows.focused() {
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
                        crate::ecs::workspace::spawn_restore_focus_guard(prev, &mut ctx.commands);
                    }
                    ctx.commands.focus_entity(prev, true);
                }
            } else if !on_hidden_space {
                debug!("Focusing newly spawned window {entity}");
                focus_opened_window(entity, window, app, &properties, &mut ctx.commands);
            }
        }
    }
}

pub(super) fn refresh_configuration_trigger(
    mut messages: MessageReader<Event>,
    window_manager: Res<WindowManager>,
    mut config: ResMut<Config>,
    mut watcher: Option<NonSendMut<Box<dyn Watcher>>>,
    windows: Windows,
    mut displays: Query<&mut Display>,
    applications: Query<&Application>,
) {
    for event in messages.read() {
        let Event::ConfigRefresh(event) = event else {
            continue;
        };

        let Some(ref mut watcher) = watcher else {
            continue;
        };

        match &event.kind {
            EventKind::Modify(
                // When using the RecommendedWatcher, the event triggers on file data.
                // When using PollWatcher, it triggers on modification time.
                ModifyKind::Metadata(MetadataKind::WriteTime)
                | ModifyKind::Data(DataChange::Content),
            ) => (),
            EventKind::Remove(_) => {
                for path in &event.paths {
                    _ = watcher.unwatch(path).inspect_err(|err| {
                        error!("unwatching the config '{}': {err}", path.display());
                    });
                }
                continue;
            }
            _ => continue,
        }

        // An init.lua disables the TOML path entirely, so there is nothing here
        // to reload — see `CONFIGURATION_FILE`.
        if crate::config::CONFIGURATION_FILE.is_none() {
            continue;
        }

        for path in &event.paths {
            // The Lua init script shares this watcher and `ConfigRefresh` event;
            // it is reloaded separately by `lua_reload_system`. Skip it here so
            // we never try to TOML-parse a Lua file.
            if path
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("lua"))
            {
                continue;
            }
            if let Some(symlink) = symlink_target(path) {
                debug!(
                    "symlink '{}' changed, replacing the watcher.",
                    symlink.display()
                );
                if let Some(new_watcher) =
                    crate::ecs::rewatch_configs(&window_manager, path.as_path())
                {
                    **watcher = new_watcher;
                }
            }
            info!("Reloading configuration file; {}", path.display());
            _ = config.reload_config(path.as_path()).inspect_err(|err| {
                error!("loading config '{}': {err}", path.display());
            });
        }

        apply_config_side_effects(&config, &mut displays, &windows, &applications);
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn window_removal_trigger(
    trigger: On<Remove<Window>>,
    windows: Windows,
    mut workspaces: RemovableStrips,
    displays: DisplayViewports,
    initializing: Option<Res<Initializing>>,
    config: Res<Config>,
    mut focus_history: ResMut<FocusHistory>,
    mut commands: Commands,
) {
    let entity = trigger.event().entity;
    focus_history.forget(entity);
    let focused = initializing
        .is_none()
        .then(|| windows.focused().map(|(_, focused)| focused))
        .flatten();

    for mut item in &mut workspaces {
        if item.strip.contains(entity) {
            // Every path that stops managing a window ends here, so this line
            // names each loss even when the path that caused it logs nothing.
            info!(
                "Stopped managing window {} (entity {entity}): removed from strip {}.",
                windows.get(entity).map_or(0, |window| window.id()),
                item.strip.id()
            );
            item.remove_preserving_focus(entity, focused, &windows, &displays, &config);
            commands
                .entity(item.entity)
                .try_insert(ExposeFocusedSurvivorAfterRemoval);
        }
    }
}

/// Takes out of every strip each entry whose window entity no longer exists.
///
/// `window_removal_trigger` takes a despawned window out of its strip, so this
/// should find nothing. It is the safety net for a path that misses it: a dead
/// entry swallows every focus move onto its column until the engine restarts
/// (miri#478). The warning names the leak so it can be fixed at its source.
pub(super) fn prune_dead_strip_entries(
    mut workspaces: Query<(Entity, &mut LayoutStrip)>,
    windows: Query<(), With<Window>>,
    mut commands: Commands,
) {
    for (strip_entity, mut strip) in &mut workspaces {
        let mut dead = strip
            .all_windows()
            .into_iter()
            .filter(|entity| !windows.contains(*entity))
            .collect::<Vec<_>>();
        dead.sort_unstable();
        dead.dedup();
        if dead.is_empty() {
            continue;
        }
        for entity in dead {
            warn!(
                "Pruning dead window entity {entity} from strip {}",
                strip.id()
            );
            // `remove` takes out one entry, and a leak can leave several.
            for _ in 0..=strip.len() {
                if !strip.contains(entity) {
                    break;
                }
                strip.remove(entity);
            }
        }
        commands
            .entity(strip_entity)
            .try_insert(ExposeFocusedSurvivorAfterRemoval);
    }
}

pub(super) fn send_message_trigger(
    trigger: On<SendMessageTrigger>,
    mut messages: MessageWriter<Event>,
) {
    let event = &trigger.event().0;
    messages.write(event.clone());
}

#[instrument(level = Level::DEBUG, skip_all, fields(trigger))]
pub(super) fn cleanup_timeout_trigger(
    trigger: On<Remove<Timeout>>,
    all_timeouts: Query<&Timeout>,
    mut commands: Commands,
) {
    if let Ok(timeout) = all_timeouts.get(trigger.entity)
        && let Some(system_id) = timeout.system_id
    {
        commands.unregister_system(system_id);
    }
}

type NativeSizeWindows<'w, 's> = Query<
    'w,
    's,
    (
        &'static mut Window,
        Ref<'static, Position>,
        &'static mut Bounds,
    ),
    Without<FloatingMaximized>,
>;

#[derive(SystemParam)]
pub(super) struct SizeVerification<'w, 's> {
    windows: NativeSizeWindows<'w, 's>,
    layout_strips: Query<'w, 's, &'static LayoutStrip>,
    resizes: Query<'w, 's, &'static ResizeMarker>,
    width_limits: Query<'w, 's, &'static WidthLimits>,
    native_resizes: Query<'w, 's, &'static crate::ecs::drag::NativeResizeStart>,
    step_partners: Query<'w, 's, &'static StepPartners>,
    time: Res<'w, Time>,
}

pub(super) fn drop_step_partners_trigger(
    trigger: On<Remove<VerifyWindowSize>>,
    mut commands: Commands,
) {
    if let Ok(mut entity_commands) = commands.get_entity(trigger.entity) {
        entity_commands.try_remove::<StepPartners>();
    }
}

/// How long a window may stay taller than the engine asked for before its
/// height counts as the window's minimum. Chromium-based apps apply a size
/// after the write returns, and a busy app applies it later still, so a
/// readback right after the write can show the old height.
const LATE_RESIZE_GRACE: Duration = Duration::from_millis(500);

pub(super) fn window_resize_verifier(
    mut requested: Query<(Entity, &mut VerifyWindowSize), SizeCheckReady>,
    mut verification: SizeVerification,
    mut commands: Commands,
) {
    let mut updated_limits = std::collections::HashMap::new();
    let mut updated_resizes = std::collections::HashMap::new();
    for (entity, mut request) in &mut requested {
        let Ok((mut window, position, bounds)) = verification.windows.get_mut(entity) else {
            if let Ok(mut entity_commands) = commands.get_entity(entity) {
                entity_commands.try_remove::<VerifyWindowSize>();
            }
            continue;
        };
        // A maximized window takes the viewport whatever size it shows, and a
        // limit read while it fills the edge padding would be off by the gaps.
        if window.fill().is_some() {
            if let Ok(mut entity_commands) = commands.get_entity(entity) {
                entity_commands.try_remove::<VerifyWindowSize>();
            }
            continue;
        }
        // Checked once the engine's own write has landed, without spending
        // an attempt on the frame the window is leaving.
        if position.is_changed() || bounds.is_changed() || window.write_pending() {
            continue;
        }
        // A window being released moves on once it shows each step.
        let now = verification.time.elapsed();
        if step_release(&mut request, &mut window, bounds.0, now) {
            continue;
        }
        if !matches!(updated_resizes.get(&entity), Some(Some(_)))
            && retire_during_native_restore(
                entity,
                &mut window,
                verification.native_resizes.get(entity).ok(),
                now,
                &mut commands,
            )
        {
            continue;
        }
        if request
            .mismatched_since
            .is_some_and(|since| now < since + LATE_RESIZE_GRACE)
        {
            continue;
        }
        let frame = window.update_frame();
        if frame.is_err() {
            request.remaining = request.remaining.saturating_sub(1);
            if request.remaining > 0 {
                continue;
            }
        }
        // A tile restore that got the slot's place and width back but kept
        // the tile's taller height meets macOS's bottom-edge zone, not an
        // app applying the size late, so the release starts at once.
        let kept_tile_height = frame.as_ref().is_ok_and(|frame| {
            verification
                .native_resizes
                .get(entity)
                .is_ok_and(|start| start.restores_tile() && start.misses_only_height(*frame))
        });
        // A window still taller than asked for, or of another width, may not
        // have applied the size yet, so it is read again before the size
        // counts as a limit.
        if request.mismatched_since.is_none()
            && !kept_tile_height
            && frame.as_ref().is_ok_and(|frame| {
                fuzzy_equal(frame.height(), bounds.0.y) == Ordering::Less
                    || fuzzy_equal(frame.width(), bounds.0.x) != Ordering::Equal
            })
        {
            request.mismatched_since = Some(now);
            continue;
        }
        // A resizable window that kept a taller height is released once
        // before that height counts as its minimum. See [`Release`].
        if request.release == Release::Untried
            && window.is_resizable()
            && frame
                .as_ref()
                .is_ok_and(|frame| fuzzy_equal(frame.height(), bounds.0.y) == Ordering::Less)
        {
            let lift = EDGE_RELEASE.min(bounds.0.y / 2);
            window.resize(Size::new(bounds.0.x, bounds.0.y - lift));
            request.release = Release::Lowering(None);
            continue;
        }
        if let Ok(frame) = frame
            && verification.retry_width_at_accepted_height(
                entity,
                &mut request,
                frame.size(),
                &mut updated_resizes,
                &mut commands,
            )
        {
            continue;
        }
        if let Ok(mut entity_commands) = commands.get_entity(entity) {
            entity_commands.try_remove::<VerifyWindowSize>();
        }
        if let Ok(frame) = frame {
            verification.reconcile(
                entity,
                frame.size(),
                &mut updated_limits,
                &mut updated_resizes,
                &mut commands,
            );
        } else if let Some(Some(queued)) = updated_resizes.get(&entity).copied() {
            commands.resize_entity(entity, queued);
        }
    }
}

fn retire_during_native_restore(
    entity: Entity,
    window: &mut Window,
    start: Option<&crate::ecs::drag::NativeResizeStart>,
    now: Duration,
    commands: &mut Commands,
) -> bool {
    let Some(start) = start else {
        return false;
    };
    let frame = window.update_frame().ok();
    if frame.is_some_and(|frame| start.misses_only_height(frame)) {
        return false;
    }
    if start.held_size(now).is_some() {
        let seen = frame.and_then(|frame| start.seen(frame.size()));
        if let Ok(mut entity_commands) = commands.get_entity(entity) {
            entity_commands.try_remove::<VerifyWindowSize>();
            if let Some(seen) = seen {
                entity_commands.try_insert(seen);
            }
        }
        return true;
    }
    if start.reached() {
        if let Ok(mut entity_commands) = commands.get_entity(entity) {
            entity_commands.try_remove::<VerifyWindowSize>();
        }
        return true;
    }
    false
}

/// Takes the next step of a release once the window shows the last one, and
/// tells whether the check waits. See [`Release`].
fn step_release(
    request: &mut VerifyWindowSize,
    window: &mut Window,
    asked: Size,
    now: Duration,
) -> bool {
    let shorter = |window: &mut Window| {
        window
            .update_frame()
            .is_ok_and(|frame| fuzzy_equal(frame.height(), asked.y) == Ordering::Greater)
    };
    match request.release {
        Release::Lowering(None) => request.release = Release::Lowering(Some(now)),
        Release::Lowering(Some(since)) => {
            if shorter(window) {
                window.resize(asked);
                request.release = Release::Regrowing(None);
            } else if now >= since + LATE_RESIZE_GRACE {
                // It refused even a large shrink, so its height is a minimum.
                request.release = Release::Done;
                request.mismatched_since = Some(since);
                return false;
            }
        }
        Release::Regrowing(None) => request.release = Release::Regrowing(Some(now)),
        Release::Regrowing(Some(since)) => {
            if !shorter(window) || now >= since + LATE_RESIZE_GRACE {
                request.release = Release::Done;
                request.mismatched_since = Some(since);
                return false;
            }
        }
        Release::Untried | Release::Done => return false,
    }
    true
}

impl SizeVerification<'_, '_> {
    fn frame(&self, entity: Entity) -> Option<IRect> {
        self.windows
            .get(entity)
            .ok()
            .map(|(_, position, bounds)| IRect::from_corners(position.0, position.0 + bounds.0))
    }

    /// A resizable window that refused a shorter height can also answer wider
    /// than asked (e.g. Helium adding 19 pt when clamped to its minimum
    /// height). Adopt the accepted height, keep the asked width, and ask once
    /// more before treating the width as refused.
    fn retry_width_at_accepted_height(
        &mut self,
        entity: Entity,
        request: &mut VerifyWindowSize,
        actual_size: Size,
        updated_resizes: &mut std::collections::HashMap<Entity, Option<Size>>,
        commands: &mut Commands,
    ) -> bool {
        if request.retried_width {
            return false;
        }
        let Ok((window, _, mut bounds)) = self.windows.get_mut(entity) else {
            return false;
        };
        if !window.is_resizable()
            || fuzzy_equal(actual_size.y, bounds.0.y) != Ordering::Less
            || fuzzy_equal(actual_size.x, bounds.0.x) != Ordering::Less
        {
            return false;
        }
        let asked_height = bounds.0.y;
        bounds.0.y = actual_size.y;
        if let Some(Some(queued)) = updated_resizes.get(&entity).copied()
            && queued.y != actual_size.y
        {
            let next = queued.with_y(actual_size.y);
            commands.resize_entity(entity, next);
            updated_resizes.insert(entity, Some(next));
        }
        if let Ok(mut entity_commands) = commands.get_entity(entity) {
            entity_commands.try_insert(MinimumHeight(actual_size.y));
        }
        request.retried_width = true;
        request.mismatched_since = None;
        request.release = Release::Done;
        self.return_refused_step(
            entity,
            actual_size.y - asked_height,
            updated_resizes,
            commands,
        );
        true
    }

    fn layout_frame(
        &self,
        member: Entity,
        updated_resizes: &std::collections::HashMap<Entity, Option<Size>>,
    ) -> Option<IRect> {
        self.windows.get(member).ok().map(|(_, position, bounds)| {
            let width = match updated_resizes.get(&member) {
                Some(Some(target)) => target.x,
                Some(None) => bounds.0.x,
                None => self
                    .resizes
                    .get(member)
                    .ok()
                    .map_or(bounds.0.x, |resize| resize.0.x),
            };
            IRect::from_corners(position.0, position.0 + bounds.0.with_x(width))
        })
    }

    fn member_limits(
        &self,
        member: Entity,
        updated_limits: &std::collections::HashMap<Entity, WidthLimits>,
    ) -> WidthLimits {
        updated_limits
            .get(&member)
            .copied()
            .or_else(|| self.width_limits.get(member).ok().copied())
            .unwrap_or_default()
    }

    fn reconcile(
        &mut self,
        entity: Entity,
        actual_size: Size,
        updated_limits: &mut std::collections::HashMap<Entity, WidthLimits>,
        updated_resizes: &mut std::collections::HashMap<Entity, Option<Size>>,
        commands: &mut Commands,
    ) {
        let column = self.layout_strips.iter().find_map(|strip| {
            strip
                .index_of(entity)
                .ok()
                .and_then(|idx| strip.get(idx).ok())
        });
        let old_col_width = column
            .as_ref()
            .filter(|col| !matches!(col, Column::Maximized(_) | Column::Fullscreen(_)))
            .and_then(|col| {
                col.effective_width(
                    0,
                    &|member| self.layout_frame(member, updated_resizes),
                    &|member| self.member_limits(member, updated_limits),
                    &|_| false,
                )
            });
        let limits = updated_limits
            .get(&entity)
            .copied()
            .or_else(|| self.width_limits.get(entity).ok().copied());
        let (refused, asked, refused_height, adopted_bounds) = {
            let Ok((window, _, mut bounds)) = self.windows.get_mut(entity) else {
                return;
            };
            let asked = bounds.0.y;
            let expected_size = bounds.0;
            let refused = adopt_refused_size(
                entity,
                &window,
                &mut bounds,
                expected_size,
                actual_size,
                limits,
                commands,
            );
            (refused, asked, bounds.0.y - asked, bounds.0)
        };
        self.return_refused_step(entity, refused_height, updated_resizes, commands);
        if let Some((_, _, new_limits)) = refused.width_change {
            updated_limits.insert(entity, new_limits);
        }
        let effective_limits = refused.width_change.map_or_else(
            || limits.unwrap_or_default(),
            |(_, _, new_limits)| new_limits,
        );
        reconcile_queued_widening(
            entity,
            adopted_bounds,
            effective_limits,
            (!refused.height_refused).then_some(asked),
            false,
            updated_resizes,
            commands,
        );
        if refused.wider
            && let Some(column) = &column
        {
            let widened = widen_column_siblings(
                entity,
                column,
                |sibling| self.layout_frame(sibling, updated_resizes),
                |sibling| match updated_resizes.get(&sibling) {
                    Some(Some(target)) => Some(target.y),
                    Some(None) => None,
                    None => self.resizes.get(sibling).ok().map(|resize| resize.0.y),
                },
                commands,
            );
            for (sibling, target) in widened {
                updated_resizes.insert(sibling, Some(target));
            }
        }
        if let Some(old_col_width) = old_col_width
            && let Some(column) = &column
            && let Some(new_col_width) = column.effective_width(
                0,
                &|member| self.layout_frame(member, updated_resizes),
                &|member| self.member_limits(member, updated_limits),
                &|_| false,
            )
        {
            queue_column_width_delta(entity, old_col_width, new_col_width, commands);
        }
    }

    /// Gives the `refused` part of a height step on `entity` back to the
    /// windows the step moved height to or from, up to what each moved.
    fn return_refused_step(
        &mut self,
        entity: Entity,
        mut refused: i32,
        updated_resizes: &mut std::collections::HashMap<Entity, Option<Size>>,
        commands: &mut Commands,
    ) {
        let Ok(partners) = self.step_partners.get(entity) else {
            return;
        };
        for &(partner, moved) in &partners.0 {
            let back = if refused > 0 {
                refused.min(moved).max(0)
            } else {
                refused.max(moved).min(0)
            };
            if back == 0 {
                continue;
            }
            refused -= back;
            let pending = match updated_resizes.get(&partner).copied() {
                Some(Some(target)) => Some(target),
                Some(None) => None,
                None => self.resizes.get(partner).ok().map(|resize| resize.0),
            };
            if let Some(target) = pending {
                let next = target.with_y(target.y - back);
                commands.resize_entity(partner, next);
                updated_resizes.insert(partner, Some(next));
            } else if let Ok((_, _, mut bounds)) = self.windows.get_mut(partner) {
                bounds.0.y -= back;
                if back > 0
                    && let Ok(mut entity_commands) = commands.get_entity(partner)
                {
                    entity_commands.try_insert(VerifyWindowSize::default());
                }
            }
        }
    }

    fn read_column(&mut self, members: &[Entity], commands: &mut Commands) -> bool {
        let mut frames = Vec::with_capacity(members.len());
        for member in members {
            if let Ok((mut window, _, _)) = self.windows.get_mut(*member)
                && let Ok(frame) = window.update_frame()
            {
                frames.push((*member, frame));
            }
        }
        if frames.len() != members.len() {
            return false;
        }
        let mut updated_limits = std::collections::HashMap::new();
        let mut updated_resizes = std::collections::HashMap::new();
        for (member, frame) in frames {
            self.reconcile(
                member,
                frame.size(),
                &mut updated_limits,
                &mut updated_resizes,
                commands,
            );
        }
        true
    }
}

pub(crate) struct RefusedSize {
    pub(crate) wider: bool,
    pub(crate) height_refused: bool,
    pub(crate) width_change: Option<(i32, i32, WidthLimits)>,
}

pub(crate) fn adopt_refused_size(
    entity: Entity,
    window: &Window,
    bounds: &mut Mut<Bounds>,
    expected_size: Size,
    actual_size: Size,
    window_limits: Option<WidthLimits>,
    commands: &mut Commands,
) -> RefusedSize {
    let width_ord = fuzzy_equal(actual_size.x, expected_size.x);
    let height_ord = fuzzy_equal(actual_size.y, expected_size.y);
    if width_ord == Ordering::Equal && height_ord == Ordering::Equal {
        return RefusedSize {
            wider: false,
            height_refused: false,
            width_change: None,
        };
    }
    debug!(
        "window '{}'({}) did not fully resize to {}, was {} instead",
        window.title().unwrap_or_default(),
        window.id(),
        expected_size,
        actual_size
    );
    bounds.0 = actual_size;
    let mut width_change = None;
    if let Ok(mut entity_commands) = commands.get_entity(entity) {
        // A window that cannot be resized has one height, whichever way it
        // refused. Only such a window gets a maximum: a resizable one can
        // come back shorter for a moment, such as at the screen's bottom edge.
        if height_ord != Ordering::Equal && !window.is_resizable() {
            entity_commands
                .try_insert((MinimumHeight(actual_size.y), MaximumHeight(actual_size.y)));
        } else if height_ord == Ordering::Less {
            entity_commands.try_insert(MinimumHeight(actual_size.y));
        }
        if width_ord != Ordering::Equal {
            let mut limits = window_limits.unwrap_or_default();
            if width_ord == Ordering::Less {
                limits.min = Some(actual_size.x);
                // The strip scrolled for the narrower width. Only the focused
                // window pulls the view along, so another window's refusal
                // leaves what the user looks at alone.
                entity_commands.queue(|mut entity: EntityWorldMut| {
                    if entity.contains::<FocusedMarker>() {
                        entity.insert(EnsureVisibleMarker { snap: false });
                    }
                });
            } else {
                limits.max = Some(actual_size.x);
            }
            entity_commands.try_insert(limits);
            width_change = Some((expected_size.x, actual_size.x, limits));
        }
    }
    RefusedSize {
        wider: width_ord == Ordering::Less,
        height_refused: height_ord != Ordering::Equal,
        width_change,
    }
}

/// Queues strip compensation when an adopted refusal changes a column's
/// effective width.
pub(crate) fn queue_column_width_delta(
    entity: Entity,
    old_col_width: i32,
    new_col_width: i32,
    commands: &mut Commands,
) {
    let delta = new_col_width - old_col_width;
    if delta == 0 {
        return;
    }
    commands.queue(move |world: &mut World| {
        compensate_refused_column_width(world, entity, delta);
    });
}

/// Shifts an active strip (or retargets a swipe settle) when a column left of
/// the focused window or swipe destination adopts a refused width so the
/// focused column stays anchored in its viewport slot.
fn compensate_refused_column_width(world: &mut World, entity: Entity, delta: i32) {
    if delta == 0 {
        return;
    }
    let focused = world
        .query_filtered::<Entity, With<FocusedMarker>>()
        .iter(world)
        .next();
    let Some((strip_entity, col_idx, parent_display)) = world
        .query_filtered::<(Entity, &LayoutStrip, &ChildOf), (
            With<ActiveWorkspaceMarker>,
            Without<PreviousStripPosition>,
        )>()
        .iter(world)
        .find_map(|(strip_entity, strip, child_of)| {
            let col_idx = strip.index_of(entity).ok()?;
            let column = strip.get(col_idx).ok()?;
            if matches!(column, Column::Maximized(_) | Column::Fullscreen(_)) {
                return None;
            }
            Some((strip_entity, col_idx, child_of.parent()))
        })
    else {
        return;
    };
    let Some(viewport_min_x) = world.get::<Display>(parent_display).map(|display| {
        display
            .actual_display_bounds(
                world.get::<DockPosition>(parent_display),
                world.resource::<Config>(),
            )
            .min
            .x
    }) else {
        return;
    };

    world.resource_scope::<Config, _>(|world, config| {
        if let Ok((strip, mut position, reposition, scrolling, has_manual_offset)) = world
            .query::<(
                &LayoutStrip,
                &mut Position,
                Option<&mut RepositionMarker>,
                Option<&mut Scrolling>,
                Has<ManualStripOffset>,
            )>()
            .get_mut(world, strip_entity)
        {
            let shift_current = focused
                .and_then(|focused| strip.index_of(focused).ok())
                .is_some_and(|focused_idx| col_idx < focused_idx);
            let clamp_rightward =
                (!config.auto_center() && !has_manual_offset).then_some(viewport_min_x);
            crate::ecs::scroll::absorb_column_delta(
                strip,
                col_idx,
                delta,
                shift_current,
                clamp_rightward,
                &mut position,
                reposition.map(Mut::into_inner),
                scrolling.map(Mut::into_inner),
                &config,
            );
        }
    });
}

pub(crate) fn widen_column_siblings(
    entity: Entity,
    column: &Column,
    frame: impl Fn(Entity) -> Option<IRect>,
    resizing_height: impl Fn(Entity) -> Option<i32>,
    commands: &mut Commands,
) -> Vec<(Entity, Size)> {
    let Some(column_width) = column.width(&frame) else {
        return Vec::new();
    };
    let mut widened = Vec::new();
    for sibling in column.window_iter().filter(|sibling| *sibling != entity) {
        if let Some(frame) = frame(sibling)
            && frame.width() < column_width
        {
            let height = resizing_height(sibling).unwrap_or(frame.height());
            if column_width > 0 && height > 0 {
                let target = Size::new(column_width, height);
                commands.resize_entity(sibling, target);
                widened.push((sibling, target));
            }
        }
    }
    if !widened.is_empty() {
        let members: Vec<Entity> = widened.iter().map(|(sibling, _)| *sibling).collect();
        crate::ecs::drag::tiling::supersede_native_resize(&members, commands);
    }
    widened
}

pub(crate) fn reconcile_queued_widening(
    entity: Entity,
    adopted_bounds: Size,
    effective_limits: WidthLimits,
    asked_height: Option<i32>,
    marker_removed: bool,
    updated_resizes: &mut std::collections::HashMap<Entity, Option<Size>>,
    commands: &mut Commands,
) {
    let Some(queued) = updated_resizes.get(&entity).copied().flatten() else {
        if marker_removed {
            updated_resizes.insert(entity, None);
        }
        return;
    };
    let target_x = effective_limits
        .max
        .map_or(queued.x, |max| max.min(queued.x))
        .max(adopted_bounds.x);
    let target_y = if asked_height.is_some_and(|asked| queued.y != asked) {
        queued.y
    } else {
        adopted_bounds.y
    };
    let target = Size::new(target_x, target_y);
    if (target.x > adopted_bounds.x || target.y != adopted_bounds.y) && target.x > 0 && target.y > 0
    {
        commands.resize_entity(entity, target);
        if marker_removed && let Ok(mut entity_commands) = commands.get_entity(entity) {
            entity_commands.try_remove::<crate::ecs::drag::NativeResizeStart>();
        }
        updated_resizes.insert(entity, Some(target));
    } else {
        updated_resizes.insert(entity, None);
        if !marker_removed && let Ok(mut entity_commands) = commands.get_entity(entity) {
            entity_commands.try_remove::<ResizeMarker>();
        }
    }
}

type WidthSettlementRequests<'w, 's> = Populated<
    'w,
    's,
    (
        Entity,
        &'static mut PendingWidthSettlement,
        Option<&'static WidthRun>,
        Has<FocusedMarker>,
        Has<Unmanaged>,
    ),
>;

type SettledSize = (
    Without<ResizeMarker>,
    Without<RepositionMarker>,
    Without<AwaitingHandle>,
    Without<VerifyWindowSize>,
);

pub(super) fn settle_width_requests(
    mut requests: WidthSettlementRequests,
    mut verification: SizeVerification,
    ready: Query<(), SettledSize>,
    active_display: ActiveDisplay,
    config: Res<Config>,
    time: Res<Time>,
    mut commands: Commands,
) {
    for (entity, mut request, run, focused, unmanaged) in &mut requests {
        let strip = active_display.active_strip();
        let column = strip
            .index_of(entity)
            .ok()
            .and_then(|idx| strip.get(idx).ok());
        let (Some(run), Some(column)) = (run, column) else {
            commands
                .entity(entity)
                .try_remove::<PendingWidthSettlement>();
            continue;
        };
        let members: Vec<_> = column.window_iter().collect();
        if time.elapsed() >= request.expires
            || !focused
            || unmanaged
            || request.strip != active_display.active_strip_entity()
            || request.viewport != active_display.actual_bounds(&config)
            || members
                .iter()
                .any(|member| !verification.windows.contains(*member))
        {
            commands
                .entity(entity)
                .try_remove::<PendingWidthSettlement>();
            continue;
        }
        // A member whose write is still on its way has not settled either:
        // reading it would wait on its app.
        if !ready.contains(request.strip)
            || members.iter().any(|member| {
                !ready.contains(*member)
                    || verification.windows.get_mut(*member).is_ok_and(
                        |(window, position, bounds)| {
                            position.is_changed() || bounds.is_changed() || window.write_pending()
                        },
                    )
            })
        {
            continue;
        }
        let Some(width) = column.width(&|member| verification.frame(member)) else {
            commands
                .entity(entity)
                .try_remove::<PendingWidthSettlement>();
            continue;
        };
        match &mut request.phase {
            WidthSettlementPhase::InitialReadback => {
                if fuzzy_equal(width, request.requested_width) == Ordering::Equal {
                    commands
                        .entity(entity)
                        .try_remove::<PendingWidthSettlement>();
                } else {
                    request.phase = WidthSettlementPhase::Grace {
                        deadline: time.elapsed() + Duration::from_secs(1),
                        reads_remaining: 3,
                    };
                }
            }
            WidthSettlementPhase::Grace {
                deadline,
                reads_remaining,
            } => {
                if time.elapsed() < *deadline {
                    continue;
                }
                if !verification.read_column(&members, &mut commands) {
                    *reads_remaining -= 1;
                    if *reads_remaining == 0 {
                        commands
                            .entity(entity)
                            .try_remove::<PendingWidthSettlement>();
                    }
                    continue;
                }
                request.phase = WidthSettlementPhase::Reconciled;
            }
            WidthSettlementPhase::Reconciled => {
                commands
                    .entity(entity)
                    .try_remove::<PendingWidthSettlement>();
                if fuzzy_equal(width, request.requested_width) == Ordering::Equal {
                    continue;
                }
                let Some(frame) = verification.frame(entity) else {
                    continue;
                };
                let origin = anchored_origin(
                    run.anchor,
                    frame,
                    frame.size().with_x(width),
                    request.viewport,
                );
                commands.reposition_entity(entity, origin);
                commands.reshuffle_around(entity);
            }
        }
    }
}

fn fuzzy_equal<N>(actual_size: N, expected_size: N) -> Ordering
where
    N: std::ops::Sub<Output = N> + Ord + From<i8>,
{
    let diff = expected_size - actual_size;

    if diff < N::from(-1) {
        Ordering::Less
    } else if diff > N::from(1) {
        Ordering::Greater
    } else {
        Ordering::Equal
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::{TestHarness, find_window_entity};
    use bevy::ecs::system::RunSystemOnce;
    use bevy::math::IVec2;
    use std::time::Duration;

    #[test]
    fn a_new_column_starts_at_the_share_of_the_tiling_area() {
        assert_eq!(starting_width(380, 2552, Some(0.5), false), Some(1276));
        assert_eq!(starting_width(1500, 2552, Some(0.5), false), Some(1276));
        assert_eq!(starting_width(1276, 2552, Some(0.5), false), None);
        assert_eq!(starting_width(330, 990, Some(1.0 / 3.0), false), None);
    }

    #[test]
    fn a_new_column_is_never_wider_than_the_tiling_area() {
        assert_eq!(starting_width(380, 2544, Some(1.0), false), Some(2544));
        assert_eq!(starting_width(3000, 2544, None, false), Some(2544));
        assert_eq!(starting_width(3000, 2544, Some(0.5), true), Some(2544));
    }

    #[test]
    fn a_rule_width_or_no_option_keeps_the_width_the_window_has() {
        assert_eq!(starting_width(640, 2544, Some(0.5), true), None);
        assert_eq!(starting_width(380, 2544, None, false), None);
        assert_eq!(starting_width(2544, 2544, None, false), None);
    }

    #[test]
    fn test_persistent_frame_refresh_failure_keeps_the_live_window() {
        let mut harness = TestHarness::new().with_windows(1);
        harness.settle();
        harness.advance(Duration::from_millis(2000));
        let entity = find_window_entity(0, harness.world());
        harness.mock_state.update_window(0, |window| {
            window.frame_read_failures = u8::MAX;
        });
        harness
            .world()
            .entity_mut(entity)
            .insert(AwaitingHandle(Timer::new(
                HANDLE_RECOVERY_TIMEOUT,
                TimerMode::Once,
            )));
        harness.advance(Duration::from_millis(1500));
        assert!(
            harness.world().get::<Window>(entity).is_some(),
            "an ordered-in window with a valid handle must not be closed"
        );
        assert!(harness.world().get::<AwaitingHandle>(entity).is_none());
        assert!(
            !harness
                .world()
                .run_system_once(|activity: crate::ecs::params::FrameActivity| activity.mid_frame())
                .unwrap()
        );
        crate::assert_focused!(harness.world(), 0);
    }

    #[test]
    fn test_handle_recovery_retries_a_transient_frame_refresh_failure() {
        let mut harness = TestHarness::new().with_windows(1);
        harness.settle();
        harness.advance(Duration::from_millis(2000));
        harness.advance(Duration::from_millis(20));
        let entity = find_window_entity(0, harness.world());
        let mut size = harness.world().get::<Bounds>(entity).unwrap().0;
        size.x = 800;
        harness.world().get_mut::<Bounds>(entity).unwrap().0 = size;
        harness.mock_state.update_window(0, |window| {
            window.frame_read_failures = 1;
        });
        harness
            .world()
            .entity_mut(entity)
            .insert(AwaitingHandle(Timer::new(
                HANDLE_RECOVERY_TIMEOUT,
                TimerMode::Once,
            )));
        harness
            .world()
            .run_system_once(super::recover_window_handles)
            .unwrap();
        assert!(
            harness.world().get::<AwaitingHandle>(entity).is_some(),
            "a failed frame refresh must not finish recovery"
        );
        harness
            .world()
            .run_system_once(super::recover_window_handles)
            .unwrap();
        assert!(harness.world().get::<AwaitingHandle>(entity).is_none());
        assert_eq!(harness.mock_state.create_window(0).frame().width(), 800);
    }

    fn column_of(
        world: &mut bevy::ecs::world::World,
        window_id: WinID,
    ) -> Option<(Entity, crate::platform::WorkspaceId, usize)> {
        let entity = world
            .query::<(&Window, Entity)>()
            .iter(world)
            .find_map(|(window, entity)| (window.id() == window_id).then_some(entity))?;
        world
            .query::<&LayoutStrip>()
            .iter(world)
            .find_map(|strip| Some((entity, strip.id(), strip.index_of(entity).ok()?)))
    }

    #[test]
    fn test_locked_screen_keeps_a_window_whose_handle_died() {
        let mut harness = TestHarness::new().with_windows(2);
        harness.run(vec![Event::MenuOpened { window_id: 1 }]);
        harness.advance(Duration::from_millis(2000));
        let before = column_of(harness.world(), 1);
        assert!(before.is_some(), "window 1 starts in a strip");

        harness.mock_state.os_lock_screen(true);
        harness
            .mock_state
            .os_transfer_window_late(1, crate::tests::TEST_WORKSPACE_ID);
        harness.advance(Duration::from_millis(3000));
        assert_eq!(
            column_of(harness.world(), 1),
            before,
            "a locked screen must not close a window whose AX element went dead"
        );

        harness.mock_state.os_lock_screen(false);
        harness.mock_state.os_list_window(1);
        harness.advance(Duration::from_millis(2000));
        assert_eq!(
            column_of(harness.world(), 1),
            before,
            "the window keeps its entity and column after the unlock"
        );
        let (entity, _, _) = before.unwrap();
        assert!(harness.world().get::<AwaitingHandle>(entity).is_none());
    }

    /// A wake moves windows between displays while the lock screen is still
    /// up, and a moved window can be ordered out for a moment.
    #[test]
    fn test_locked_screen_keeps_a_window_ordered_out_for_a_moment() {
        let mut harness = TestHarness::new().with_windows(2);
        harness.run(vec![Event::MenuOpened { window_id: 1 }]);
        harness.advance(Duration::from_millis(2000));
        let before = column_of(harness.world(), 1);
        assert!(before.is_some(), "window 1 starts in a strip");

        harness.mock_state.os_lock_screen(true);
        harness.mock_state.set_window_unordered(1, true);
        harness.advance(Duration::from_millis(3000));
        assert_eq!(
            column_of(harness.world(), 1),
            before,
            "a locked screen must not close an ordered-out window whose AX element looks dead"
        );

        harness.mock_state.set_window_unordered(1, false);
        harness.mock_state.os_lock_screen(false);
        harness.advance(Duration::from_millis(2000));
        assert_eq!(column_of(harness.world(), 1), before);
    }

    #[test]
    fn test_locked_screen_keeps_a_window_that_left_a_space_while_ordered_out() {
        let mut harness = TestHarness::new().with_windows(2);
        harness.run(vec![Event::MenuOpened { window_id: 1 }]);
        harness.advance(Duration::from_millis(2000));
        let before = column_of(harness.world(), 1);
        assert!(before.is_some(), "window 1 starts in a strip");

        harness.mock_state.os_lock_screen(true);
        harness.mock_state.set_window_unordered(1, true);
        harness.mock_state.os_repeat_space_destroy(1);
        harness.advance(Duration::from_millis(100));
        harness.mock_state.set_window_unordered(1, false);
        harness.advance(Duration::from_millis(3000));
        assert_eq!(
            column_of(harness.world(), 1),
            before,
            "a space notification during a lock must not close a window whose AX element looks dead"
        );

        harness.mock_state.os_lock_screen(false);
        harness.advance(Duration::from_millis(2000));
        assert_eq!(column_of(harness.world(), 1), before);
        let (entity, _, _) = before.unwrap();
        assert!(harness.world().get::<AwaitingHandle>(entity).is_none());
    }

    /// On a wake, an app can leave one AX read unanswered and answer the next
    /// as an invalid element. The engine closed Notes this way in a live run
    /// (#210): one read let it skip the wait, and the next one closed it.
    #[test]
    fn test_locked_screen_keeps_a_window_whose_app_answers_late() {
        let mut harness = TestHarness::new().with_windows(2);
        harness.run(vec![Event::MenuOpened { window_id: 1 }]);
        harness.advance(Duration::from_millis(2000));
        let before = column_of(harness.world(), 1);
        assert!(before.is_some(), "window 1 starts in a strip");

        harness.mock_state.os_lock_screen(true);
        harness.mock_state.os_leave_role_reads_unanswered(1, 1);
        harness.mock_state.os_repeat_space_destroy(1);
        harness.advance(Duration::from_millis(3000));
        assert_eq!(
            column_of(harness.world(), 1),
            before,
            "a late AX answer during a lock must not close a window that is still there"
        );

        harness.mock_state.os_lock_screen(false);
        harness.advance(Duration::from_millis(2000));
        assert_eq!(column_of(harness.world(), 1), before);
    }

    #[test]
    fn test_window_that_vanished_during_a_lock_is_forgotten_after_the_unlock() {
        let mut harness = TestHarness::new().with_windows(2);
        harness.run(vec![Event::MenuOpened { window_id: 1 }]);
        harness.advance(Duration::from_millis(2000));

        harness.mock_state.os_lock_screen(true);
        harness.mock_state.os_vanish_window(1);
        harness.mock_state.os_repeat_space_destroy(1);
        harness.advance(Duration::from_millis(3000));

        harness.mock_state.os_lock_screen(false);
        harness.advance(Duration::from_millis(3000));
        assert_eq!(
            column_of(harness.world(), 1),
            None,
            "a window that really closed during the lock is dropped after the unlock"
        );
        assert!(column_of(harness.world(), 0).is_some());
    }
    #[test]
    fn test_size_verification_retries_a_transient_read_failure() {
        let mut harness = TestHarness::new().with_windows(1);
        harness.settle();
        harness.advance(Duration::from_millis(2000));
        let entity = find_window_entity(0, harness.world());
        let mut size = harness.world().get::<crate::ecs::Bounds>(entity).unwrap().0;
        size.x = 800;
        harness.mock_state.update_window(0, |window| {
            window.maximum_size = Some(IVec2::new(600, 2000));
            window.frame_read_failures = 1;
        });
        harness
            .world()
            .get_mut::<Window>(entity)
            .unwrap()
            .resize(size);
        harness
            .world()
            .get_mut::<crate::ecs::Bounds>(entity)
            .unwrap()
            .0 = size;
        harness
            .world()
            .entity_mut(entity)
            .insert(crate::ecs::VerifyWindowSize::default());
        let verifier = harness
            .world()
            .register_system(super::window_resize_verifier);
        // The fourth pass reads the width again after the late-resize grace.
        for _ in 0..4 {
            harness.world().run_system(verifier).unwrap();
            harness
                .world()
                .resource_mut::<Time>()
                .advance_by(super::LATE_RESIZE_GRACE);
        }
        assert_eq!(
            harness
                .world()
                .get::<crate::ecs::Bounds>(entity)
                .unwrap()
                .0
                .x,
            600,
            "a successful retry must reconcile the native size constraint"
        );
        assert!(
            harness
                .world()
                .get::<crate::ecs::VerifyWindowSize>(entity)
                .is_none()
        );
    }

    #[test]
    fn test_size_verification_stops_after_persistent_read_failures() {
        let mut harness = TestHarness::new().with_windows(1);
        harness.settle();
        harness.advance(Duration::from_millis(2000));
        let entity = find_window_entity(0, harness.world());
        harness.mock_state.update_window(0, |window| {
            window.frame_read_failures = u8::MAX;
        });
        harness
            .world()
            .entity_mut(entity)
            .insert(crate::ecs::VerifyWindowSize::default());
        let verifier = harness
            .world()
            .register_system(super::window_resize_verifier);
        for _ in 0..4 {
            harness.world().run_system(verifier).unwrap();
        }
        assert!(
            harness
                .world()
                .get::<crate::ecs::VerifyWindowSize>(entity)
                .is_none()
        );
        assert!(
            !harness
                .world()
                .run_system_once(|activity: crate::ecs::params::FrameActivity| activity.mid_frame())
                .unwrap()
        );
    }

    #[test]
    fn test_size_verification_widening_preserves_pending_sibling_resize_target() {
        let mut harness = TestHarness::new().with_windows(2);
        harness.settle();
        harness.mock_state.focus_window(1);
        harness.settle();
        harness.world().write_message(crate::tests::window_command(
            crate::commands::Operation::Stack(crate::commands::Side::West),
        ));
        for _ in 0..40 {
            harness.advance(Duration::from_millis(200));
            harness.settle();
        }
        harness.mock_state.focus_window(0);
        harness.settle();
        harness.world().write_message(crate::tests::window_command(
            crate::commands::Operation::SetWidth(500.0 / 1024.0),
        ));
        for _ in 0..40 {
            harness.advance(Duration::from_millis(200));
            harness.settle();
        }

        let e0 = find_window_entity(0, harness.world());
        let e1 = find_window_entity(1, harness.world());
        let h0 = harness
            .world()
            .get::<crate::ecs::Bounds>(e0)
            .expect("e0 has Bounds")
            .0
            .y;
        harness
            .world()
            .entity_mut(e0)
            .insert(crate::ecs::ResizeMarker(Size::new(700, h0)));
        harness.mock_state.update_window(1, |window| {
            window.minimum_size = Some(Size::new(650, 0));
            window.frame.max.x = window.frame.min.x + 650;
        });
        harness
            .world()
            .entity_mut(e1)
            .insert(crate::ecs::VerifyWindowSize::default());

        let verifier = harness
            .world()
            .register_system(super::window_resize_verifier);
        for _ in 0..4 {
            harness.world().run_system(verifier).unwrap();
            harness
                .world()
                .resource_mut::<Time>()
                .advance_by(super::LATE_RESIZE_GRACE);
        }

        assert_eq!(
            harness
                .world()
                .get::<crate::ecs::WidthLimits>(e1)
                .and_then(|limits| limits.min),
            Some(650)
        );
        assert_eq!(
            harness
                .world()
                .get::<crate::ecs::Bounds>(e0)
                .map(|bounds| bounds.0.x),
            Some(500)
        );
        assert_eq!(
            harness
                .world()
                .get::<crate::ecs::ResizeMarker>(e0)
                .map(|marker| marker.0.x),
            Some(700)
        );
    }

    fn run_queued_height_reconcile_case(
        b_width: i32,
        expected_target_x: i32,
        expected_limits: (Option<i32>, Option<i32>),
    ) {
        let mut harness = TestHarness::new().with_windows(4);
        harness.settle();
        for id in [1, 2] {
            harness.mock_state.focus_window(id);
            harness.settle();
            harness.world().write_message(crate::tests::window_command(
                crate::commands::Operation::Stack(crate::commands::Side::West),
            ));
            for _ in 0..40 {
                harness.advance(Duration::from_millis(200));
                harness.settle();
            }
        }
        harness.mock_state.focus_window(0);
        harness.settle();
        harness.world().write_message(crate::tests::window_command(
            crate::commands::Operation::SetWidth(600.0 / 1024.0),
        ));
        for _ in 0..40 {
            harness.advance(Duration::from_millis(200));
            harness.settle();
        }
        harness.mock_state.focus_window(3);
        harness.settle();

        let e0 = find_window_entity(0, harness.world());
        let e1 = find_window_entity(1, harness.world());
        let e2 = find_window_entity(2, harness.world());
        let h1 = harness
            .world()
            .get::<crate::ecs::Bounds>(e1)
            .expect("e1")
            .0
            .y;
        let h2 = harness
            .world()
            .get::<crate::ecs::Bounds>(e2)
            .expect("e2")
            .0
            .y;

        let verifier = harness
            .world()
            .register_system(super::window_resize_verifier);
        harness.world().run_system(verifier).unwrap();

        harness.mock_state.update_window(0, |window| {
            window.minimum_size = Some(Size::new(750, 0));
            window.frame.max.x = window.frame.min.x + 750;
        });
        harness.mock_state.update_window(1, |window| {
            window.fixed_size = true;
            window.frame.max.y = window.frame.min.y + h1 + 40;
        });
        harness.mock_state.update_window(2, |window| {
            window.frame.max.x = window.frame.min.x + b_width;
        });
        harness.world().entity_mut(e0).insert((
            crate::ecs::VerifyWindowSize::default(),
            crate::ecs::StepPartners(vec![]),
        ));
        harness.world().entity_mut(e1).insert((
            crate::ecs::VerifyWindowSize::default(),
            crate::ecs::StepPartners(vec![(e2, 40)]),
        ));
        harness.world().entity_mut(e2).insert((
            crate::ecs::VerifyWindowSize::default(),
            crate::ecs::StepPartners(vec![]),
        ));

        let order: Vec<Entity> = harness
            .world()
            .query_filtered::<Entity, (With<crate::ecs::VerifyWindowSize>, super::SizeCheckReady)>()
            .iter(harness.world())
            .collect();
        assert_eq!(order, vec![e0, e1, e2]);

        harness.world().run_system(verifier).unwrap();
        harness
            .world()
            .resource_mut::<Time>()
            .advance_by(super::LATE_RESIZE_GRACE);
        harness.world().run_system(verifier).unwrap();

        assert_eq!(
            harness
                .world()
                .get::<crate::ecs::WidthLimits>(e2)
                .map(|limits| (limits.min, limits.max)),
            Some(expected_limits)
        );
        assert_eq!(
            harness
                .world()
                .get::<crate::ecs::ResizeMarker>(e2)
                .map(|marker| marker.0),
            Some(Size::new(expected_target_x, h2 - 40))
        );
        assert!(
            harness
                .world()
                .get::<crate::ecs::VerifyWindowSize>(e2)
                .is_some()
        );
    }

    #[test]
    fn test_size_verification_preserves_queued_height_correction_on_width_refusal() {
        run_queued_height_reconcile_case(640, 750, (Some(640), None));
        run_queued_height_reconcile_case(500, 500, (None, Some(500)));
        run_queued_height_reconcile_case(800, 800, (Some(800), None));
    }
}
