use std::time::Duration;

use bevy::ecs::change_detection::{DetectChangesMut, Mut};
use bevy::ecs::entity::{Entity, EntityHashMap, EntityHashSet};
use bevy::ecs::hierarchy::{ChildOf, Children};
use bevy::ecs::lifecycle::{Add, Insert, Remove};
use bevy::ecs::message::{MessageReader, MessageWriter};
use bevy::ecs::observer::On;
use bevy::ecs::query::{Has, With, Without};
use bevy::ecs::resource::Resource;
use bevy::ecs::system::{Commands, Populated, Query, Res, ResMut, Single, SystemParam};
use bevy::ecs::world::{EntityWorldMut, World};
use bevy::math::IRect;
use bevy::time::{Time, Timer, TimerMode};
use tracing::{Level, debug, error, info, instrument, warn};

mod resize_verify;
mod rules;
mod spawn;
#[cfg(test)]
mod tests;

pub(super) use resize_verify::{
    drop_step_partners_trigger, settle_width_requests, window_resize_verifier,
};
#[cfg(any(test, feature = "lua"))]
pub(crate) use rules::apply_config_side_effects;
pub(crate) use rules::reapply_window_rules;
pub(super) use rules::{
    refresh_configuration_trigger, refresh_window_padding, refresh_window_placement,
    update_app_passthrough, update_bundle_passthrough, update_passthrough,
};
pub(super) use spawn::{
    apply_window_defaults, apply_window_positions, recheck_window_level,
    size_windows_restore_did_not_match, spawn_window_trigger,
};

use rules::clamped_window_padding;
use spawn::{NewColumnSpec, size_new_column};

use super::{
    ActiveDisplayMarker, AwaitingHandle, BProcess, DepartureConfirmed, DragReleasedOutsideMarker,
    FloatsWhenRestored, FocusOnDeminimize, FocusedMarker, FrontSwitchQuestion,
    MissionControlActive, MouseHeldMarker, OpenedHidden, OpenedOffScreen, PendingDestroyCheck,
    PreviousManagedStrip, Rejoin, StrayFocusEvent, SystemTheme, Timeout, Unmanaged,
    WindowFocusQuestion,
};
use crate::config::{Config, FocusOnClose};
use crate::ecs::focus::FocusHistory;
use crate::ecs::layout::{
    Column, DisplayViewports, ExposeFocusedSurvivorAfterRemoval, LayoutStrip, RemovableStrips,
};
use crate::ecs::maximize::FloatingMaximized;
use crate::ecs::native_membership::{NativeMembership, NativeScope};
use crate::ecs::overview::Overview;
use crate::ecs::params::{GlobalState, WindowCtx, Windows};
use crate::ecs::systems::{app_listing_watch, launch_watch};
use crate::ecs::tile_overrides::TileOverrides;
use crate::ecs::workspace::desktops::set_desktop_focus;
use crate::ecs::workspace::focus_hold::FocusHold;
use crate::ecs::workspace::full_screen::close_gap;
use crate::ecs::workspace::space_switch::{KeyboardGoal, SpaceSwitch};
use crate::ecs::workspace::{PreviousStripPosition, RestoreFocusMarker};
use crate::ecs::{
    ActiveWorkspaceMarker, Bounds, DockPosition, Initializing, LaunchWindows, Position,
    RepositionMarker, Scrolling, SendMessageTrigger, SpawnCommandsExt, VerifyWindowPosition,
    VerifyWindowSize, WidthLimits, WindowProperties,
};
use crate::events::{DestroySource, Event};
use crate::manager::{
    Application, Display, Origin, Process, Size, Window, WindowManager, WindowPadding,
    forget_enhanced_ui_state,
};
use crate::platform::WinID;
use crate::util::round_px;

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

/// Per-frame cache of `app.focused_window_id()` results already read in
/// `UpdateSet::Events` by same-frame `front_switched_trigger`, drained by
/// `window_focused_trigger` in `UpdateSet::Focus` of the same frame so app
/// switches do not issue a second AX round-trip. Deferred `answer_front_switch`
/// answers are intentionally excluded because they sampled an earlier moment
/// and could override a newer `WindowFocused` notification.
#[derive(Resource, Default)]
pub(crate) struct ConfirmedAppFocus(EntityHashMap<WinID>);

impl ConfirmedAppFocus {
    pub(crate) fn record(&mut self, app_entity: Entity, window_id: WinID) {
        self.0.insert(app_entity, window_id);
    }
}

#[derive(SystemParam)]
pub(super) struct FrontSwitchEnv<'w, 's> {
    processes: Query<'w, 's, (&'static BProcess, Option<&'static Children>)>,
    applications: Query<'w, 's, &'static Application>,
    questions: Query<'w, 's, Entity, With<FrontSwitchQuestion>>,
    window_manager: Res<'w, WindowManager>,
    app_config: Res<'w, Config>,
    config: GlobalState<'w>,
    confirmed_focus: Option<ResMut<'w, ConfirmedAppFocus>>,
}

/// Handles the event when an application switches to the front: asks the
/// application which window it focused, without waiting on it. A busy app
/// can take the whole Accessibility timeout to answer, and a frame that
/// waited on it stopped every window. [`answer_front_switch`] reads the
/// answer.
pub(super) fn front_switched_trigger(
    mut messages: MessageReader<Event>,
    mut env: FrontSwitchEnv,
    mut commands: Commands,
) {
    let mut latest = None;
    let mut latest_bundle: Option<Option<String>> = None;
    for event in messages.read() {
        let Event::ApplicationFrontSwitched { psn } = event else {
            continue;
        };

        let Some((BProcess(process), children)) =
            env.processes.iter().find(|process| &process.0.psn() == psn)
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
        let Ok(app) = env.applications.get(app_entity) else {
            error!("No application for process '{}'.", process.name());
            latest = None;
            continue;
        };

        debug!("front switching process: {}", process.name());
        latest = Some((process.name().to_string(), app_entity, app));
    }

    if let Some((_, _, app)) = latest {
        update_app_passthrough(app, &env.app_config);
    } else if let Some(bundle_id) = latest_bundle {
        match bundle_id.or_else(crate::manager::app::native_frontmost_bundle_id) {
            Some(id) => update_bundle_passthrough(&id, &env.app_config),
            None => crate::platform::input::set_focused_passthrough(Vec::new()),
        }
    }

    let Some((process_name, app_entity, app)) = latest else {
        return;
    };

    // The newest app in front is the one whose focus counts.
    for question in &env.questions {
        if let Ok(mut entity_commands) = commands.get_entity(question) {
            entity_commands.try_despawn();
        }
    }
    let answer = app.ask_focused_window_id();
    // An app that answers at once is followed in this frame.
    let mut no_window = false;
    let retry = match answer.take() {
        Some(Ok(focused_id)) => {
            if let Some(confirmed) = env.confirmed_focus.as_mut() {
                confirmed.record(app_entity, focused_id);
            }
            focus_front_window(
                focused_id,
                false,
                &env.window_manager,
                &mut env.config,
                &mut commands,
            );
            return;
        }
        Some(Err(err)) => {
            // Transient AX error (e.g. kAXErrorCannotComplete during app
            // transitions): ask again once the app is ready.
            warn!("can not get current focus: {err}");
            no_window = names_no_window(&err);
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
            no_window,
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

/// Whether an app that failed to name its focused window with `err` did answer,
/// so that it has none.
fn names_no_window(err: &crate::errors::Error) -> bool {
    !matches!(err, crate::errors::Error::CannotComplete(_))
}

/// How long an app in front has to name its focused window.
const FRONT_SWITCH_ANSWER_SEC: u64 = 2;

#[derive(SystemParam)]
pub(super) struct AnswerFrontSwitchEnv<'w, 's> {
    applications: Query<'w, 's, &'static Application>,
    released_outside: Query<'w, 's, (Entity, &'static DragReleasedOutsideMarker)>,
    windows: Windows<'w, 's>,
    window_manager: Res<'w, WindowManager>,
    config: GlobalState<'w>,
}

/// Reads the answers to [`FrontSwitchQuestion`]s, and focuses the window each
/// app named. An app that failed to answer is asked again each frame, until
/// the question's [`Timeout`] ends.
pub(super) fn answer_front_switch(
    mut questions: Populated<(Entity, &mut FrontSwitchQuestion)>,
    mut env: AnswerFrontSwitchEnv,
    mut commands: Commands,
) {
    for (entity, mut question) in &mut questions {
        let Ok(app) = env.applications.get(question.app) else {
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
        for (guard_entity, guard) in &env.released_outside {
            if env
                .windows
                .get(guard.0)
                .and_then(|window| env.windows.find_parent(window.id()))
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
                question.no_window = names_no_window(&err);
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
            &env.window_manager,
            &mut env.config,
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

#[derive(SystemParam)]
pub(super) struct WindowFocusEnv<'w, 's> {
    workspaces: Query<'w, 's, (Entity, &'static mut LayoutStrip, Has<ActiveWorkspaceMarker>)>,
    displays: Query<'w, 's, &'static Display>,
    restore_guards: Query<'w, 's, (Entity, &'static RestoreFocusMarker)>,
    released_outside: Query<'w, 's, (Entity, &'static DragReleasedOutsideMarker)>,
    mouse_held: Query<'w, 's, &'static MouseHeldMarker>,
    focus_history: ResMut<'w, FocusHistory>,
    global_state: GlobalState<'w>,
    confirmed_focus: Option<ResMut<'w, ConfirmedAppFocus>>,
    hold: ResMut<'w, FocusHold>,
    switch: Res<'w, SpaceSwitch>,
    goal: ResMut<'w, KeyboardGoal>,
    window_manager: Res<'w, WindowManager>,
    opened_off_screen: Query<'w, 's, (), With<OpenedOffScreen>>,
    overview: ResMut<'w, Overview>,
    time: Res<'w, Time>,
}

struct FocusBatchState {
    current_focused: Option<(Entity, WinID)>,
    suppressed_visit_entity: Option<Entity>,
    /// Whether macOS has the focus on a window that the hold refused.
    refused: bool,
}

/// Resolves the window the app actually reports focused, following tab-group
/// redirection and revealing any tiled window covered by an app dialog.
fn resolve_reported_focus<'a>(
    window_id: WinID,
    parent: Entity,
    app: &Application,
    answer: &crate::errors::Result<WinID>,
    env: &mut WindowFocusEnv,
    (windows, commands): (&'a Windows, &mut Commands),
) -> Option<(Entity, &'a Window, Entity, WinID)> {
    let (window, entity, actual_parent) = windows.find_parent(window_id)?;
    if actual_parent != parent {
        return None;
    }

    // Within the app, the window it says is focused wins over the id the
    // event carries, which may be a moment out of date. An app with native
    // tabs in particular answers with whichever member of the tab group it
    // decided to show. Follow it to that window rather than dropping the
    // event: dropping it leaves the strip parked where it was, so Cmd-Tab
    // into a tabbed terminal looks like nothing happened.
    let requested_entity = entity;
    match *answer {
        Ok(current) if current != window_id => match windows.find_parent(current) {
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
                let floating = windows
                    .get_managed(current_entity)
                    .is_some_and(|(_, _, managed)| matches!(managed, Some(Unmanaged::Floating)));
                if !env.overview.is_open()
                    && floating
                    && let Some((_, strip, _)) = env
                        .workspaces
                        .iter()
                        .find(|(_, strip, _)| strip.contains(entity))
                {
                    env.focus_history.record(strip.id(), entity, None);
                    commands.ensure_visible(entity);
                }
                Some((requested_entity, current_window, current_entity, current))
            }
            // Nothing we track answers to that id, so the event really
            // is stale.
            _ => None,
        },
        _ => Some((requested_entity, window, entity, window_id)),
    }
}

fn record_focus_confirmation(
    answer_ok: bool,
    (requested_entity, entity, window_id): (Entity, Entity, WinID),
    env: &WindowFocusEnv,
    windows: &Windows,
    commands: &mut Commands,
) {
    if answer_ok {
        let confirmed_tab_sibling = (requested_entity != entity
            && super::focus::shares_a_tab_group_in_strips(
                env.workspaces.iter().map(|(_, strip, _)| strip),
                windows,
                requested_entity,
                entity,
            ))
        .then_some(requested_entity);
        commands.queue(move |world: &mut bevy::ecs::world::World| {
            if let Some(mut confirmed) =
                world.get_resource_mut::<super::focus::ConfirmedTrackedFocus>()
            {
                confirmed.0 = confirmed.0.wrapping_add(1);
            }
            if let Some(mut messages) = world
                .get_resource_mut::<bevy::ecs::message::Messages<super::focus::PageFocusConfirmed>>(
                )
            {
                messages.write(super::focus::PageFocusConfirmed(entity));
                if let Some(sibling) = confirmed_tab_sibling {
                    messages.write(super::focus::PageFocusConfirmed(sibling));
                }
            }
        });
    } else {
        commands.queue(move |world: &mut bevy::ecs::world::World| {
            if let Some(mut fallback) =
                world.get_resource_mut::<super::focus::UnconfirmedFallbackFocus>()
            {
                fallback.0 = Some(window_id);
            }
        });
    }
}

fn consume_focus_guards(entity: Entity, env: &WindowFocusEnv, commands: &mut Commands) -> bool {
    // The restore guard absorbs the OS focus acknowledgment from a restore;
    // reshuffling on it would slide the strip away from where the restore
    // placed it. It may fire twice (front_switched_trigger synthesizes a
    // duplicate), so a match keeps the guard; focus moving elsewhere despawns it.
    let mut restored_focus = false;
    for (guard_entity, guard) in &env.restore_guards {
        if guard.entity == entity {
            restored_focus = true;
        } else if let Ok(mut entity_commands) = commands.get_entity(guard_entity) {
            entity_commands.try_despawn();
        }
    }

    let mut drag_released_focus = false;
    for (guard_entity, guard) in &env.released_outside {
        if guard.0 == entity {
            drag_released_focus = true;
        } else if let Ok(mut entity_commands) = commands.get_entity(guard_entity) {
            entity_commands.try_despawn();
        }
    }

    let held_focus = env.mouse_held.iter().any(|held| held.0 == entity);
    restored_focus || drag_released_focus || held_focus
}

/// Whether `entity` is a window that has not been on screen since it opened, and
/// there are several desktops, or one and a window in full screen. The user
/// cannot have picked it. With its focus, an empty desktop would have a window
/// for commands to act on, and it would look like one that closed in
/// [`replaces_a_gone_window`].
fn was_never_in_view((entity, window): (Entity, &Window), env: &WindowFocusEnv) -> bool {
    env.opened_off_screen.contains(entity)
        && env
            .workspaces
            .iter()
            .any(|(_, strip, _)| strip.virtual_index > 0 || strip.is_fullscreen())
        && matches!(env.window_manager.window_ordered_in(window.id()), Ok(false))
}

/// Whether macOS gave `entity` the focus because the focused window went away:
/// `entity` is on a hidden desktop of the Space in view, and the focused window
/// is gone already. The engine hears that it closed a moment later, and then
/// picks the window to focus on the desktop in view.
fn replaces_a_gone_window(entity: Entity, env: &WindowFocusEnv, windows: &Windows) -> bool {
    let space_of = |shown: bool, holds: Option<Entity>| {
        env.workspaces
            .iter()
            .find(|(_, strip, active)| {
                *active == shown && holds.is_none_or(|window| strip.contains(window))
            })
            .map(|(_, strip, _)| strip.id())
    };
    let hidden = space_of(false, Some(entity));
    hidden.is_some()
        && hidden == space_of(true, None)
        && windows.focused().is_some_and(|(window, _)| {
            matches!(env.window_manager.window_ordered_in(window.id()), Ok(false))
        })
}

/// Holds the focus on the window that closed, and not on `follower`, which macOS
/// picked on a hidden desktop.
fn keep_the_gone_window(follower: Entity, ctx: &mut WindowCtx) {
    debug!("{follower} is hidden and follows a window that closed");
    let gone = ctx.windows.focused().map(|(_, gone)| gone);
    ctx.commands
        .queue(move |world: &mut World| FocusHold::begin(world, gone));
}

/// Handles a focus report while the overview is open or a Space switch is in
/// flight. Returns `true` when the report is consumed and normal focus handling
/// should stop.
fn refused_by_overview_or_switch(
    (entity, window, window_id): (Entity, &Window, WinID),
    managed: Option<&Unmanaged>,
    env: &mut WindowFocusEnv,
    commands: &mut Commands,
) -> bool {
    let at = env.overview.at();
    if at.is_none() && !env.switch.is_pending() {
        return false;
    }
    let tiled_owner = env
        .workspaces
        .iter()
        .find(|(_, strip, _)| strip.contains(entity))
        .map(|(strip_entity, ..)| strip_entity);
    if let Some(at) = at {
        if tiled_owner.is_none() && managed.is_none() {
            return true;
        }
        let on_stop = tiled_owner == Some(at.stop)
            || (matches!(managed, Some(Unmanaged::Floating))
                && env.workspaces.get(at.stop).is_ok_and(|(_, strip, _)| {
                    !strip.is_fullscreen()
                        && env
                            .window_manager
                            .windows_in_workspace(strip.id())
                            .is_ok_and(|listed| listed.contains(&window_id))
                })
                && env.displays.iter().any(|display| {
                    display.id() == at.display && display.bounds().contains(window.frame().center())
                }));
        if env
            .overview
            .take_focus_report(entity, window_id, on_stop, env.time.elapsed())
            && tiled_owner == Some(at.stop)
        {
            let stop = at.stop;
            commands.queue(move |world: &mut World| set_desktop_focus(world, stop, entity, true));
        }
        return true;
    }
    if env
        .goal
        .refuses_during_switch(&env.switch, entity, tiled_owner)
    {
        debug!("window {window_id} ({entity}) ignored while a Space switch is in flight");
        return true;
    }
    false
}

/// Promotes `entity` to the front of its tab group if tiled, returning its
/// owning strip `(strip_entity, is_active)`, owning workspace ID, and active
/// workspace ID fallback.
fn promote_tab_and_find_owner(
    entity: Entity,
    workspaces: &mut Query<(Entity, &mut LayoutStrip, Has<ActiveWorkspaceMarker>)>,
) -> (
    Option<(Entity, bool)>,
    Option<crate::platform::WorkspaceId>,
    Option<crate::platform::WorkspaceId>,
) {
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
    (owner, owning_workspace_id, active_workspace_id)
}

/// Applies one `WindowFocused` notification once the app's `focused_window_id`
/// answer has arrived (or failed).
fn apply_window_focus(
    (window_id, parent, app): (WinID, Entity, &Application),
    answer: crate::errors::Result<WinID>,
    suppressed_visit: Option<Entity>,
    env: &mut WindowFocusEnv,
    ctx: &mut WindowCtx,
    batch: &mut FocusBatchState,
) {
    let Some((requested_entity, window, entity, window_id)) = resolve_reported_focus(
        window_id,
        parent,
        app,
        &answer,
        env,
        (&ctx.windows, &mut ctx.commands),
    ) else {
        return;
    };

    if was_never_in_view((entity, window), env) {
        debug!("window {window_id} ({entity}) was never in view");
        return;
    }
    let managed = ctx
        .windows
        .get_managed(entity)
        .and_then(|(_, _, managed)| managed);
    if refused_by_overview_or_switch((entity, window, window_id), managed, env, &mut ctx.commands) {
        return;
    }

    let strips = env.workspaces.iter().map(|(_, strip, _)| strip);
    if !env.hold.accepts(entity, |focus, window| {
        super::focus::shares_a_tab_group_in_strips(strips, &ctx.windows, focus, window)
    }) {
        debug!("window {window_id} ({entity}) did not get the focus from the user");
        batch.refused = true;
        return;
    }
    batch.refused = false;
    if replaces_a_gone_window(entity, env, &ctx.windows) {
        keep_the_gone_window(entity, ctx);
        return;
    }

    // Always keep passthrough in sync. An internal focus_entity call races
    // with the OS WindowFocused event; without this the passthrough keys
    // remain stale from a previously focused window.
    update_passthrough(window, app, &ctx.config);
    record_focus_confirmation(
        answer.is_ok(),
        (requested_entity, entity, window_id),
        env,
        &ctx.windows,
        &mut ctx.commands,
    );

    let already_focused = batch.current_focused.is_some_and(|(_, id)| id == window_id);

    if matches!(managed, Some(Unmanaged::Hidden)) {
        if let Ok(mut entity_commands) = ctx.commands.get_entity(entity) {
            entity_commands.try_remove::<Unmanaged>();
        }
        ctx.commands
            .trigger(SendMessageTrigger(Event::WindowFocused { window_id }));
        return;
    }

    let (owner, owning_workspace_id, active_workspace_id) =
        promote_tab_and_find_owner(entity, &mut env.workspaces);

    if owner.is_none() && managed.is_none() {
        // The window just spawned and has not yet been inserted into the strip.
        // Remember that macOS already gave it the keyboard so parking it later
        // returns focus to the user.
        env.hold.note_unplaced_focus(entity);
        return;
    }
    env.hold.clear_unplaced_focus();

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
        env.focus_history.record(workspace_id, entity, unmanaged);
        if !already_focused && matches!(unmanaged, Some(Unmanaged::Floating)) {
            ctx.commands
                .trigger(crate::ecs::focus::PromoteFloatingLayer(Some(workspace_id)));
        }
    }

    let guarded = consume_focus_guards(entity, env, &mut ctx.commands);

    if already_focused {
        if guarded {
            return;
        }
        // A repeat focus event for the window that already holds focus (a
        // new browser tab, an app re-activating) is not new layout
        // information, so it must not re-derive the strip offset — that
        // threw away a manual centering. Expose the window if it has been
        // scrolled off an edge, and otherwise leave the strip alone.
        if !env.global_state.skip_reshuffle() && !env.global_state.initializing() {
            ctx.commands.ensure_visible(entity);
        }
        return;
    }

    batch.suppressed_visit_entity = suppressed_visit.filter(|&suppressed| suppressed == entity);
    batch.current_focused = Some((entity, window_id));
}

#[derive(Clone, Copy)]
enum FocusChoice {
    None,
    /// Clicked a tracked window: ends `held` without dropping unrelated newcomers.
    Window(Entity),
    /// Clicked outside any tracked window (Dock, menu bar) or exited Mission Control.
    Outside,
}

impl FocusChoice {
    fn is_chosen(self) -> bool {
        !matches!(self, Self::None)
    }

    fn release(self, hold: &mut FocusHold) {
        match self {
            Self::None => {}
            Self::Window(entity) => hold.release_for(Some(entity)),
            Self::Outside => hold.release_for(None),
        }
    }
}

struct CollectedFocus {
    eligible: Vec<(WinID, Entity, FocusChoice)>,
    saw_untracked: bool,
    choice: FocusChoice,
    mouse_window: Option<WinID>,
}

impl CollectedFocus {
    fn clicked_window(&self) -> Option<WinID> {
        self.eligible
            .last()
            .map(|(window_id, ..)| *window_id)
            .or(self.mouse_window)
    }
}

fn finish_focus_choice(
    clicked_window: Option<WinID>,
    choice: FocusChoice,
    refused: bool,
    env: &mut WindowFocusEnv,
    ctx: &mut WindowCtx,
) {
    if choice.is_chosen() {
        choice.release(&mut env.hold);
        env.goal.clear();
        if env.switch.is_pending()
            && !env.overview.is_open()
            && let Some((_, entity)) =
                clicked_window.and_then(|window_id| ctx.windows.find(window_id))
        {
            ctx.commands.queue(move |world: &mut World| {
                KeyboardGoal::adopt_clicked(world, entity);
            });
        }
    } else if refused && !env.switch.is_pending() {
        ctx.commands.queue(FocusHold::ask_again);
    }
}

/// The focus notifications that count, each with its app and whether it comes
/// after a choice of the user. Also returns whether one was for a window that
/// the engine does not know, what kind of user choice happened, and any window
/// named by `MouseDown`.
fn collect_eligible_focus_events(
    messages: &mut MessageReader<Event>,
    applications: &Query<&Application>,
    ctx: &mut WindowCtx,
) -> CollectedFocus {
    const STRAY_FOCUS_RETRY_SEC: u64 = 2;

    let mut eligible = Vec::new();
    let mut saw_untracked = false;
    let mut choice = FocusChoice::None;
    let mut mouse_window = None;
    for event in messages.read() {
        match *event {
            Event::MissionControlExit => choice = FocusChoice::Outside,
            Event::MouseDown { window_id, .. } => {
                if let Some(id) = window_id {
                    mouse_window = Some(id);
                }
                match window_id.and_then(|id| ctx.windows.find(id)) {
                    Some((_, entity)) => {
                        if !matches!(choice, FocusChoice::Outside) {
                            choice = FocusChoice::Window(entity);
                        }
                    }
                    None => choice = FocusChoice::Outside,
                }
            }
            _ => {}
        }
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

        eligible.push((window_id, parent, choice));
    }
    CollectedFocus {
        eligible,
        saw_untracked,
        choice,
        mouse_window,
    }
}

fn process_pending_focus_questions(
    questions: &Query<(Entity, &WindowFocusQuestion)>,
    applications: &Query<&Application>,
    superseded: bool,
    env: &mut WindowFocusEnv,
    ctx: &mut WindowCtx,
    batch: &mut FocusBatchState,
) {
    for (q_entity, question) in questions {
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
        if !superseded {
            let Some(answer) = question.answer.take() else {
                continue;
            };
            if let Ok(mut entity_commands) = ctx.commands.get_entity(q_entity) {
                entity_commands.try_despawn();
            }
            apply_window_focus(
                (question.window_id, question.app, app),
                answer,
                question.suppressed_visit,
                env,
                ctx,
                batch,
            );
        } else if let Ok(mut entity_commands) = ctx.commands.get_entity(q_entity) {
            // Any newer eligible or untracked focus notification supersedes the
            // older question even when the window ID matches, because an
            // in-flight read may have sampled an earlier tab or pre-dialog window.
            entity_commands.try_despawn();
        }
    }
}

/// Spawns a bounded [`WindowFocusQuestion`] when a busy app takes longer than
/// the brief same-frame wait, extending any outside-release guard on that
/// window so its focus confirmation is not outlived.
fn spawn_window_focus_question(
    window_id: WinID,
    parent: Entity,
    answer: crate::manager::Answer<crate::errors::Result<WinID>>,
    env: &mut WindowFocusEnv,
    ctx: &mut WindowCtx,
) -> Entity {
    let target_entity = ctx.windows.find(window_id).map(|(_, entity)| entity);
    let suppressed_visit =
        target_entity.filter(|&entity| env.focus_history.visits_mut().is_batch_suppressed(entity));
    if let Some(target_entity) = target_entity {
        for (guard_entity, guard) in &env.released_outside {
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
    ctx.commands
        .spawn((
            timeout,
            WindowFocusQuestion {
                window_id,
                app: parent,
                answer,
                suppressed_visit,
            },
        ))
        .id()
}

/// Handles the event when a window gains focus. It updates the focused window, PSN, and reshuffles windows.
/// It also centers the mouse on the focused window if focus-follows-mouse is enabled.
#[instrument(level = Level::DEBUG, skip_all)]
pub(super) fn window_focused_trigger(
    mut messages: MessageReader<Event>,
    applications: Query<&Application>,
    questions: Query<(Entity, &WindowFocusQuestion)>,
    mut env: WindowFocusEnv,
    mut ctx: WindowCtx,
) {
    let mut frame_app_focus: EntityHashMap<Option<WinID>> = env
        .confirmed_focus
        .as_mut()
        .map(|confirmed| confirmed.0.drain().map(|(k, v)| (k, Some(v))).collect())
        .unwrap_or_default();

    let initial_focused = ctx
        .windows
        .focused()
        .map(|(window, entity)| (entity, window.id()));
    let mut batch = FocusBatchState {
        current_focused: initial_focused,
        suppressed_visit_entity: None,
        refused: false,
    };

    let shown = env.workspaces.iter().find(|(_, _, active)| *active);
    env.hold.stay_in(shown.map(|(_, strip, _)| strip.id()));

    // Collect newer eligible focus notifications before applying any deferred
    // answers so a newer notification supersedes even a ready deferred answer.
    let collected = collect_eligible_focus_events(&mut messages, &applications, &mut ctx);
    let clicked_window = collected.clicked_window();
    let CollectedFocus {
        eligible,
        saw_untracked,
        choice,
        ..
    } = collected;
    process_pending_focus_questions(
        &questions,
        &applications,
        !eligible.is_empty() || saw_untracked,
        &mut env,
        &mut ctx,
        &mut batch,
    );

    let mut spawned: Option<Entity> = None;
    for (window_id, parent, event_choice) in eligible {
        let Ok(app) = applications.get(parent) else {
            continue;
        };
        if event_choice.is_chosen() {
            event_choice.release(&mut env.hold);
            env.goal.clear();
        }
        if let Some(q_entity) = spawned.take()
            && let Ok(mut entity_commands) = ctx.commands.get_entity(q_entity)
        {
            entity_commands.try_despawn();
        }

        if let Some(&cached) = frame_app_focus.get(&parent) {
            let result = cached.ok_or_else(|| {
                crate::errors::Error::Generic("cached app focus query failed".into())
            });
            apply_window_focus(
                (window_id, parent, app),
                result,
                None,
                &mut env,
                &mut ctx,
                &mut batch,
            );
            continue;
        }

        let answer = app.ask_focused_window_id();
        if let Some(result) = answer.take() {
            frame_app_focus.insert(parent, result.as_ref().ok().copied());
            apply_window_focus(
                (window_id, parent, app),
                result,
                None,
                &mut env,
                &mut ctx,
                &mut batch,
            );
        } else {
            spawned = Some(spawn_window_focus_question(
                window_id, parent, answer, &mut env, &mut ctx,
            ));
        }
    }

    finish_focus_choice(clicked_window, choice, batch.refused, &mut env, &mut ctx);

    // Apply `FocusedMarker` at most once for the final target in this frame's
    // batch: queueing `try_insert(FocusedMarker)` for multiple entities in one
    // deferred command buffer causes `maintain_focus_singleton` to queue
    // `try_remove::<FocusedMarker>()` on both of them, stripping focus entirely.
    if let Some((entity, window_id)) = batch.current_focused
        && batch.current_focused != initial_focused
        && let Ok(mut entity_commands) = ctx.commands.get_entity(entity)
    {
        if batch.suppressed_visit_entity == Some(entity) {
            env.focus_history.visits_mut().suppress_batch(entity);
        }
        entity_commands.try_insert(FocusedMarker);
        debug!("window {window_id} ({entity}) focused.");
    }
}

/// Handles Mission Control events, updating the `MissionControlActive` resource.
#[instrument(level = Level::DEBUG, skip_all)]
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

#[derive(SystemParam)]
pub(super) struct AppMessageEnv<'w, 's> {
    windows: Windows<'w, 's>,
    applications: Query<'w, 's, (Entity, &'static Application, Option<&'static Children>)>,
    unmanaged_query: Query<'w, 's, &'static Unmanaged>,
    floats_when_restored: Query<'w, 's, (), With<FloatsWhenRestored>>,
    focus_on_deminimize: Query<'w, 's, (), With<FocusOnDeminimize>>,
    workspaces: Query<
        'w,
        's,
        (
            &'static LayoutStrip,
            Option<&'static ChildOf>,
            Has<ActiveWorkspaceMarker>,
        ),
    >,
    displays: Query<'w, 's, &'static Display>,
    window_manager: Res<'w, WindowManager>,
    focus_history: Res<'w, FocusHistory>,
    global_state: GlobalState<'w>,
    config: Res<'w, Config>,
    overrides: Res<'w, TileOverrides>,
}

fn restore_hidden_windows(
    app_entity: Entity,
    app: &Application,
    children: Option<&Children>,
    env: &AppMessageEnv,
    commands: &mut Commands,
) {
    if let Ok(mut entity_commands) = commands.get_entity(app_entity) {
        entity_commands.try_insert(app_listing_watch());
    }
    for &entity in children.into_iter().flatten() {
        // Only restore windows that were hidden by the app hide/show cycle.
        // Preserve Floating and Minimized states.
        if !matches!(env.unmanaged_query.get(entity), Ok(Unmanaged::Hidden)) {
            continue;
        }
        let (Some(window), Ok(mut entity_commands)) =
            (env.windows.get(entity), commands.get_entity(entity))
        else {
            continue;
        };
        // A window that spawned while its app was hidden was never sorted into
        // floating or minimized, so it is sorted now. (#380)
        if let Some(choice) = env.overrides.get(window, app) {
            entity_commands.try_insert(choice);
        }
        let floating = env.overrides.resolves_floating(
            window,
            app,
            WindowProperties::new(app, window, &env.config).floating(),
        );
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

fn hide_departing_windows(
    hidden_departing: &EntityHashSet,
    hidden_order: &[Entity],
    to_hide: &[Entity],
    env: &mut AppMessageEnv,
    commands: &mut Commands,
) {
    let is_app_hidden = |entity| {
        env.windows
            .parent_of(entity)
            .and_then(|parent| env.applications.get(parent).ok())
            .is_some_and(|(_, app, _)| app.is_hidden())
    };
    let mut svc = DepartureFocusServices {
        windows: &env.windows,
        window_manager: &env.window_manager,
        focus_history: &env.focus_history,
        config: &env.config,
        global_state: &mut env.global_state,
        commands,
    };
    let (focused_departing, gave_focus) = hand_off_departing_focus(
        hidden_departing,
        hidden_order,
        &env.workspaces,
        &env.displays,
        is_app_hidden,
        &mut svc,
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

fn resolve_app_visibility(
    visibility_order: &[crate::platform::Pid],
    final_visibility: &std::collections::HashMap<crate::platform::Pid, bool>,
    pending_minimized: &EntityHashSet,
    env: &mut AppMessageEnv,
    commands: &mut Commands,
) {
    let mut hidden_departing = EntityHashSet::new();
    let mut hidden_order = Vec::new();
    let mut to_hide = Vec::new();

    for &pid in visibility_order {
        let Some((app_entity, app, children)) =
            env.applications.iter().find(|(_, app, _)| app.pid() == pid)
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
            restore_hidden_windows(app_entity, app, children, env, commands);
        } else {
            for &entity in children.into_iter().flatten() {
                if hidden_departing.insert(entity) {
                    hidden_order.push(entity);
                    // Only hide windows that are currently managed (no Unmanaged component).
                    // Preserve existing Floating, Minimized, and Hidden states.
                    if env.unmanaged_query.get(entity).is_err() {
                        to_hide.push(entity);
                    }
                }
            }
        }
    }

    if !hidden_departing.is_empty() {
        hidden_departing.extend(pending_minimized.iter().copied());
        hide_departing_windows(&hidden_departing, &hidden_order, &to_hide, env, commands);
    }
}

pub(super) fn dispatch_application_messages(
    mut messages: MessageReader<Event>,
    mut env: AppMessageEnv,
    mut commands: Commands,
) {
    let mut pending_minimized = EntityHashSet::new();
    let mut final_visibility = std::collections::HashMap::new();
    let mut visibility_order = Vec::new();

    for event in messages.read() {
        match event {
            Event::WindowMinimized { window_id } => {
                if let Some((_, entity)) = env.windows.find(*window_id)
                    && let Ok(mut entity_commands) = commands.get_entity(entity)
                {
                    pending_minimized.insert(entity);
                    if env.focus_on_deminimize.contains(entity) {
                        entity_commands.try_remove::<(FocusOnDeminimize, Timeout)>();
                    }
                    // A repeated notification keeps the marker. Any state but
                    // floating clears one left over from an earlier minimize.
                    match env.unmanaged_query.get(entity) {
                        Ok(Unmanaged::Minimized) => {}
                        Ok(Unmanaged::Floating) => {
                            entity_commands.try_insert((Unmanaged::Minimized, FloatsWhenRestored));
                        }
                        _ => {
                            entity_commands
                                .try_remove::<FloatsWhenRestored>()
                                .try_insert(Unmanaged::Minimized);
                        }
                    }
                }
            }

            Event::WindowDeminimized { window_id } => {
                if let Some((_, entity)) = env.windows.find(*window_id)
                    && let Ok(mut entity_commands) = commands.get_entity(entity)
                {
                    pending_minimized.remove(&entity);
                    if matches!(env.unmanaged_query.get(entity), Ok(Unmanaged::Minimized)) {
                        let floats = env.floats_when_restored.contains(entity);
                        let should_focus = env.focus_on_deminimize.contains(entity);
                        if should_focus {
                            entity_commands.try_remove::<(FocusOnDeminimize, Timeout)>();
                        }
                        if floats {
                            entity_commands
                                .try_remove::<FloatsWhenRestored>()
                                .try_insert(Unmanaged::Floating);
                        } else {
                            entity_commands.try_remove::<Unmanaged>();
                        }
                        commands.queue(move |world: &mut World| {
                            crate::ecs::display_rules::apply_deferred(world, entity);
                        });
                        if should_focus {
                            let focused = env.windows.focused().map(|(_, focused)| focused);
                            crate::commands::focus_with_verification(
                                entity,
                                focused,
                                None,
                                crate::commands::FocusSource::Command,
                                &mut commands,
                            );
                            if !floats {
                                commands.reshuffle_around(entity);
                            }
                        }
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
            &mut env,
            &mut commands,
        );
    }
}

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

#[instrument(level = Level::DEBUG, skip_all, fields(entity = ?trigger.event().entity))]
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

    let entity = trigger.event().entity;
    let Some((_, _, Some(Unmanaged::Floating))) = ctx.windows.get_managed(entity) else {
        return;
    };

    debug!("Entity {entity} is floating.");

    if let Ok(mut entity_commands) = ctx.commands.get_entity(entity) {
        entity_commands.try_remove::<crate::ecs::VerifyWindowPosition>();
    }

    // A window on a virtual row that isn't on screen is off-screen by design;
    // popping it onto a display would paint it over the row the user is
    // actually looking at. Every display shows a row, not just the active one.
    let home = workspaces.iter().find(|item| item.strip.contains(entity));
    let parked_out_of_view = home
        .as_ref()
        .is_some_and(|item| !item.active && !item.selected);
    let home_display = home.and_then(|item| item.child_of.map(ChildOf::parent));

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

    // The window pops out where it is tiled, also on a display that is not the
    // active one. A window caught on its way there can still be off screen.
    let Some((display, dock)) = home_display
        .and_then(|display| displays.get(display).ok())
        .or_else(|| active_display.map(|display| *display))
    else {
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

#[derive(SystemParam)]
pub(super) struct WindowMinimizedEnv<'w, 's> {
    workspaces: RemovableStrips<'w, 's>,
    displays: DisplayViewports<'w, 's>,
    apps: Query<'w, 's, &'static Application>,
    window_manager: Res<'w, WindowManager>,
    focus_history: Res<'w, FocusHistory>,
    global_state: GlobalState<'w>,
}

#[instrument(level = Level::DEBUG, skip_all, fields(entity = ?trigger.event().entity))]
pub(super) fn window_minimized_trigger(
    trigger: On<Insert<Unmanaged>>,
    mut env: WindowMinimizedEnv,
    mut ctx: WindowCtx,
) {
    let entity = trigger.event().entity;
    let Some((_, _, Some(unmanaged @ (Unmanaged::Minimized | Unmanaged::Hidden)))) =
        ctx.windows.get_managed(entity)
    else {
        return;
    };

    debug!("Entity {entity} is minimized or hidden.");
    if let Ok(mut entity_commands) = ctx.commands.get_entity(entity) {
        entity_commands.try_remove::<crate::ecs::VerifyWindowPosition>();
    }
    let is_focused = ctx
        .windows
        .focused()
        .is_some_and(|(_, focused)| focused == entity);
    let departing = EntityHashSet::from_iter([entity]);
    let has_focused_survivor = has_focused_survivor(&ctx.windows, &departing);
    let focused = (!env.global_state.initializing())
        .then(|| ctx.windows.focused().map(|(_, focused)| focused))
        .flatten();
    let is_minimized = matches!(unmanaged, Unmanaged::Minimized);
    let mut gave_focus = false;
    let is_app_hidden = |candidate: Entity| {
        ctx.windows
            .parent_of(candidate)
            .and_then(|parent| env.apps.get(parent).ok())
            .is_some_and(|app| app.is_hidden())
    };

    for mut item in &mut env.workspaces {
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
                .and_then(|parent| env.displays.get(parent.parent()).ok())
                .map(|(display, _)| display.bounds());
            let mut svc = DepartureFocusServices {
                windows: &ctx.windows,
                window_manager: &env.window_manager,
                focus_history: &env.focus_history,
                config: &ctx.config,
                global_state: &mut env.global_state,
                commands: &mut ctx.commands,
            };
            gave_focus |= give_away_focus_for_departing(
                entity,
                &departing,
                &item.strip,
                display_bounds,
                is_app_hidden,
                &mut svc,
            );
            hold_focus_after_departure(&departing, svc.commands);
        }
        if item.strip.contains(entity) {
            remember_managed_strip(entity, &item.strip, Rejoin::AnyRow, &mut ctx.commands);
            item.remove_preserving_focus(entity, focused, &ctx.windows, &env.displays, &ctx.config);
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

struct InsertFocusSpec {
    insertion: usize,
    entity: Entity,
    other_focused: Option<Entity>,
    preserve_viewport: bool,
    column_width: Option<i32>,
}

struct StripMotionMut<'a> {
    position: &'a mut Position,
    reposition: Option<&'a mut RepositionMarker>,
    scrolling: Option<&'a mut Scrolling>,
}

/// Inserts `spec.entity` into `strip` at `spec.insertion`, shifting the strip left by
/// `spec.column_width` when `spec.preserve_viewport` is true and another focused window
/// sits at or right of `spec.insertion`. Returns whether another focused window
/// belongs to `strip`.
fn insert_preserving_focus(
    strip: &mut LayoutStrip,
    spec: InsertFocusSpec,
    motion: StripMotionMut<'_>,
    config: &Config,
) -> bool {
    let insertion = spec.insertion.min(strip.len());
    let focused_index = spec
        .other_focused
        .and_then(|focused| strip.index_of(focused).ok());
    strip.insert_at(insertion, spec.entity);
    if spec.preserve_viewport
        && let Some(width) = spec.column_width
    {
        let shift_current = focused_index.is_some_and(|idx| insertion <= idx);
        crate::ecs::scroll::absorb_column_delta(
            strip,
            crate::ecs::scroll::ColumnDelta {
                column_index: insertion,
                delta_width: width,
                shift_current,
                clamp_rightward: None,
            },
            motion.position,
            motion.reposition,
            motion.scrolling,
            config,
        );
    }
    focused_index.is_some()
}

#[derive(SystemParam)]
pub(super) struct ManagedTriggerEnv<'w, 's> {
    window_manager: Res<'w, WindowManager>,
    native: ResMut<'w, NativeMembership>,
    unmanaged: Query<'w, 's, &'static Unmanaged>,
    displays: Query<
        'w,
        's,
        (
            &'static Display,
            Option<&'static DockPosition>,
            Has<ActiveDisplayMarker>,
        ),
    >,
    apps: Query<'w, 's, (Entity, &'static Application)>,
    workspaces: ManagedStrips<'w, 's>,
    previous_strips: Query<'w, 's, &'static PreviousManagedStrip>,
    width_limits: Query<'w, 's, &'static WidthLimits>,
    opened_hidden: Query<'w, 's, &'static Unmanaged, With<OpenedHidden>>,
    launch_windows: Option<Res<'w, LaunchWindows>>,
    restore: Option<Res<'w, crate::ecs::restore::SessionRestore>>,
    initializing: Option<Res<'w, Initializing>>,
}

fn apply_managed_window_rules(
    entity: Entity,
    (display, dock): (&Display, Option<&DockPosition>),
    display_bounds: IRect,
    previous: Option<PreviousManagedStrip>,
    env: &ManagedTriggerEnv,
    ctx: &mut WindowCtx,
) -> (Option<usize>, Option<i32>) {
    let mut insert_at = previous.map(|previous| previous.index);
    let mut resized_width = None;
    let Some(window) = ctx.windows.get(entity) else {
        return (insert_at, resized_width);
    };
    let Some((_, app)) = ctx
        .windows
        .parent_of(entity)
        .and_then(|parent| env.apps.get(parent).ok())
    else {
        return (insert_at, resized_width);
    };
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
    let keep_share = previous.is_some_and(|p| p.rejoin == Rejoin::AnyRow);
    let viewport_width = f64::from(display_bounds.width());
    if let Some(width_ratio) = properties.fixed_width_ratio() {
        let width = round_px(viewport_width * width_ratio);
        let height = display_bounds.height();
        if width > 0 && height > 0 {
            ctx.commands.resize_entity(entity, Size::new(width, height));
            ctx.commands.set_width_share(entity, width_ratio);
            resized_width = Some(width);
        }
    } else if !keep_share
        && env.opened_hidden.get(entity).is_err()
        && viewport_width > 0.0
        && let Some(frame) = ctx.windows.moving_frame(entity)
    {
        ctx.commands
            .set_width_share(entity, f64::from(frame.width()) / viewport_width);
    }

    // A rule's index places a new window, not a floated one that left a slot.
    if previous.is_none_or(|previous| previous.rejoin == Rejoin::AnyRow) {
        insert_at = properties.insertion().or(insert_at);
    }

    // A window that opened while its app was hidden tiles for the first
    // time now, as a new window, when it goes straight from hidden to
    // tiled. A window that floated or was minimized in between has a
    // width of its own by now. A width rule sized it above.
    if let Ok(unmanaged) = env.opened_hidden.get(entity) {
        ctx.commands.entity(entity).try_remove::<OpenedHidden>();
        if matches!(unmanaged, Unmanaged::Hidden) && properties.fixed_width_ratio().is_none() {
            resized_width = size_new_column(
                entity,
                NewColumnSpec {
                    window,
                    app,
                    frame: ctx.windows.frame(entity),
                    display: (display, dock),
                    target_rule_width: None,
                    launch_windows: env.launch_windows.as_deref(),
                    restore: env.restore.as_deref(),
                    config: &ctx.config,
                },
                &mut ctx.commands,
            );
        }
    }
    (insert_at, resized_width)
}

fn place_managed_window_in_strip(
    entity: Entity,
    previous: Option<PreviousManagedStrip>,
    insert_at: Option<usize>,
    (other_focused, column_width): (Option<Entity>, Option<i32>),
    workspaces: &mut ManagedStrips,
    ctx: &WindowCtx,
) -> Option<(Entity, bool, bool)> {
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
        ) in workspaces.iter_mut()
        {
            if previous.left(&strip) {
                let has_other_focused = insert_preserving_focus(
                    &mut strip,
                    InsertFocusSpec {
                        insertion: insert_at.unwrap_or(previous.index),
                        entity,
                        other_focused,
                        preserve_viewport: active && !has_previous_position,
                        column_width,
                    },
                    StripMotionMut {
                        position: &mut position,
                        reposition: reposition.map(Mut::into_inner),
                        scrolling: scrolling.map(Mut::into_inner),
                    },
                    &ctx.config,
                );
                return Some((strip_entity, active, has_other_focused));
            }
        }
    }

    // A native full-screen Space holds only its own window, so the window
    // joins a desktop of the same display.
    let (active, _, _, _, _, _, _, display) = workspaces
        .iter()
        .find(|(_, _, _, _, _, active, _, _)| *active)?;
    let display = display.map(ChildOf::parent);
    let target = workspaces
        .iter()
        .filter(|(_, strip, _, _, _, _, _, parent)| {
            !strip.is_fullscreen() && parent.map(ChildOf::parent) == display
        })
        .min_by_key(|(entity, strip, ..)| (*entity != active, strip.virtual_index))
        .map(|(entity, ..)| entity)?;
    let (
        strip_entity,
        mut active_strip,
        mut position,
        reposition,
        scrolling,
        active,
        has_previous_position,
        _,
    ) = workspaces.get_mut(target).ok()?;
    let target_index = insert_at.unwrap_or_else(|| {
        // Insert at the column the floating window visually overlaps so the
        // strip doesn't have to scroll to the end to expose the new column.
        ctx.windows
            .frame(entity)
            .and_then(|frame| {
                let center_x = frame.center().x;
                active_strip.all_columns().into_iter().position(|top| {
                    ctx.windows
                        .frame(top)
                        .is_some_and(|col| col.center().x > center_x)
                })
            })
            .unwrap_or(active_strip.len())
    });
    let has_other_focused = insert_preserving_focus(
        &mut active_strip,
        InsertFocusSpec {
            insertion: target_index,
            entity,
            other_focused,
            preserve_viewport: active && !has_previous_position,
            column_width,
        },
        StripMotionMut {
            position: &mut position,
            reposition: reposition.map(Mut::into_inner),
            scrolling: scrolling.map(Mut::into_inner),
        },
        &ctx.config,
    );
    Some((strip_entity, active, has_other_focused))
}

fn clamped_managed_column_width(
    entity: Entity,
    resized_width: Option<i32>,
    display_bounds: IRect,
    width_limits: &Query<&WidthLimits>,
    windows: &Windows,
) -> Option<i32> {
    let limits = width_limits.get(entity).ok();
    let min_width = limits.and_then(|limits| limits.min);
    let max_width = limits.and_then(|limits| limits.max);
    resized_width
        .filter(|&width| width > 0)
        .or_else(|| windows.moving_frame(entity).map(|frame| frame.width()))
        .map(|width| {
            let base = if display_bounds.width() > 0 {
                width.min(display_bounds.width())
            } else {
                width
            };
            let clamped = min_width.map_or(base, |min| base.max(min));
            max_width.map_or(clamped, |max| clamped.min(max))
        })
        .filter(|&width| width > 0)
}

/// The strip that window `entity` left when it stopped being managed, if it
/// can go back there. A strip on no display belongs to a Space that macOS
/// removed.
fn previous_strip(entity: Entity, env: &ManagedTriggerEnv) -> Option<PreviousManagedStrip> {
    let previous = env.previous_strips.get(entity).ok().copied()?;
    env.workspaces
        .iter()
        .any(|(_, strip, _, _, _, active, _, parent)| {
            previous.left(strip)
                && parent.is_some()
                && (active || previous.rejoin == Rejoin::AnyRow)
        })
        .then_some(previous)
}

#[instrument(level = Level::DEBUG, skip_all, fields(entity = ?trigger.event().entity))]
pub(super) fn window_managed_trigger(
    trigger: On<Remove<Unmanaged>>,
    mut env: ManagedTriggerEnv,
    mut ctx: WindowCtx,
) {
    // finish_setup handles the initial strip assignment during init.
    if env.initializing.is_some() {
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
        && !env.window_manager.screen_locked_fresh()
    {
        // The marker was removed because the windows was destroyed. Every
        // window looks destroyed while the screen is locked.
        return;
    }

    debug!("Entity {entity} is managed again.");
    ctx.commands.set_oversized_width(entity, false);
    // A maximized floating window keeps its frame out of the layout, so it
    // takes its size from before.
    if let Ok(mut entity_commands) = ctx.commands.get_entity(entity) {
        entity_commands.try_remove::<FloatingMaximized>();
    }
    let Some((active_display, active_dock, _)) = env.displays.iter().find(|(_, _, active)| *active)
    else {
        return;
    };
    let previous = previous_strip(entity, &env);
    let target_display = previous
        .and_then(|previous| {
            env.workspaces
                .iter()
                .find(|(_, strip, ..)| previous.left(strip))
                .and_then(|(.., child)| child.map(ChildOf::parent))
                .and_then(|parent| env.displays.get(parent).ok())
                .map(|(display, dock, _)| (display, dock))
        })
        .unwrap_or((active_display, active_dock));
    let (display, dock) = target_display;
    let display_bounds = display.actual_display_bounds(dock, &ctx.config);

    let (insert_at, resized_width) = apply_managed_window_rules(
        entity,
        target_display,
        display_bounds,
        previous,
        &env,
        &mut ctx,
    );

    for (_, mut strip, ..) in &mut env.workspaces {
        strip.remove(entity);
    }

    let other_focused = ctx
        .windows
        .focused()
        .map(|(_, focused)| focused)
        .filter(|&focused| focused != entity);
    let column_width = clamped_managed_column_width(
        entity,
        resized_width,
        display_bounds,
        &env.width_limits,
        &ctx.windows,
    );

    let landed_in = place_managed_window_in_strip(
        entity,
        previous,
        insert_at,
        (other_focused, column_width),
        &mut env.workspaces,
        &ctx,
    );
    record_focused_deminimized(entity, landed_in, &env.workspaces, &mut ctx);

    if let Ok(mut entity_commands) = ctx.commands.get_entity(entity) {
        entity_commands
            .try_remove::<PreviousManagedStrip>()
            .try_remove::<FloatsWhenRestored>();
    }
    // macOS can move a hidden or minimized window to another Space, and the
    // shown strip is a guess for a window that left none, so macOS is asked.
    if previous.is_none()
        || matches!(
            env.unmanaged.get(entity),
            Ok(Unmanaged::Hidden | Unmanaged::Minimized)
        )
    {
        env.native.request(NativeScope::EverySpace);
    }

    if let Some((strip_entity, false, _)) = landed_in {
        // This strip isn't on screen, so the window's current frame (possibly
        // popped onto the active display while unmanaged) must not be kept.
        // Marking the strip's position changed forces the layout to re-derive
        // this window's frame from the strip's off-screen origin, instead of
        // painting it over the active row while it still belongs to the hidden one.
        if let Ok((_, _, mut position, ..)) = env.workspaces.get_mut(strip_entity) {
            position.set_changed();
        }
        show_hidden_desktop_of(entity, strip_entity, &env, &mut ctx);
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

fn record_focused_deminimized(
    entity: Entity,
    landed_in: Option<(Entity, bool, bool)>,
    workspaces: &ManagedStrips,
    ctx: &mut WindowCtx,
) {
    if let Some((strip_entity, ..)) = landed_in
        && ctx.windows.focused().is_some_and(|(_, f)| f == entity)
        && let Ok((_, strip, ..)) = workspaces.get(strip_entity)
    {
        let space = strip.id();
        ctx.commands.queue(move |world: &mut World| {
            world
                .resource_mut::<FocusHistory>()
                .record(space, entity, None);
        });
    }
}

/// Shows the desktop `strip_entity`, which `entity` came back to, if it is a
/// hidden one and the window has the focus. macOS gives that to every window
/// that comes out of the Dock, and can report it before the window is back.
fn show_hidden_desktop_of(
    entity: Entity,
    strip_entity: Entity,
    env: &ManagedTriggerEnv,
    ctx: &mut WindowCtx,
) {
    let Ok((_, desktop, ..)) = env.workspaces.get(strip_entity) else {
        return;
    };
    let of_several = env
        .workspaces
        .iter()
        .any(|(other, strip, ..)| other != strip_entity && strip.id() == desktop.id());
    let from_the_dock = matches!(env.unmanaged.get(entity), Ok(Unmanaged::Minimized));
    let focused = ctx
        .windows
        .focused()
        .is_some_and(|(_, focused)| focused == entity);
    if of_several && (from_the_dock || focused) {
        if let Ok(mut entity_commands) = ctx.commands.get_entity(strip_entity) {
            entity_commands.try_insert(ActiveWorkspaceMarker);
        }
        ctx.commands.focus_entity(entity, true);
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
    mut native: ResMut<NativeMembership>,
    mut commands: Commands,
) {
    let mut displays_unsettled: Option<bool> = None;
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
            native.request(NativeScope::EverySpace);
            entity_commands.try_remove::<DepartureConfirmed>();
        } else if window_manager.screen_locked_fresh()
            || matches!(window_manager.window_ordered_in(*window_id), Ok(true))
        {
            debug!("Window {window_id} has a dead AX element; waiting for its handle.");
            entity_commands
                .try_remove::<DepartureConfirmed>()
                .try_insert_if_new(AwaitingHandle(Timer::new(
                    HANDLE_RECOVERY_TIMEOUT,
                    TimerMode::Once,
                )));
        } else if *displays_unsettled.get_or_insert_with(|| window_manager.displays_unsettled()) {
            debug!("Window {window_id} Space departure deferred while displays are unsettled.");
            entity_commands
                .try_remove::<DepartureConfirmed>()
                .try_insert(PendingDestroyCheck::new());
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
        if !handle_recovered && window_manager.screen_locked_fresh() {
            deadline.0.reset();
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

#[derive(SystemParam)]
pub(super) struct WindowDestroyedEnv<'w, 's> {
    workspaces: Query<
        'w,
        's,
        (
            &'static LayoutStrip,
            Option<&'static ChildOf>,
            Has<ActiveWorkspaceMarker>,
        ),
    >,
    displays: Query<'w, 's, &'static Display>,
    processes: Query<'w, 's, (&'static BProcess, Entity)>,
    apps: Query<'w, 's, (&'static mut Application, Option<&'static Children>)>,
    window_manager: Res<'w, WindowManager>,
    global_state: GlobalState<'w>,
    windows: Windows<'w, 's>,
    confirmed: Query<'w, 's, (), With<DepartureConfirmed>>,
    focus_history: Res<'w, FocusHistory>,
    config: Res<'w, Config>,
    overrides: ResMut<'w, TileOverrides>,
}

/// Maps a [`DestroySource`] to its log reason, or `None` when the event is
/// unconfirmed or refers to a replaced AX element.
fn window_destroy_reason(
    window_id: WinID,
    window: &Window,
    entity: Entity,
    source: &DestroySource,
    confirmed: &Query<(), With<DepartureConfirmed>>,
) -> Option<&'static str> {
    match source {
        DestroySource::SpaceNotification if !confirmed.contains(entity) => None,
        DestroySource::SpaceNotification => Some("a Space notification with a dead AX element"),
        DestroySource::Accessibility {
            element: Some(element),
        } if !window.is_current_element(element) => {
            debug!("Window {window_id} lost a replaced AX element.");
            None
        }
        DestroySource::Accessibility { element: Some(_) } => Some("its AX element was destroyed"),
        DestroySource::Accessibility { element: None } => Some("the engine found it gone"),
    }
}

/// Handles the event when a window is destroyed. The windows itself is not removed from the layout
/// strip. This happens in the On<Remove, Window> trigger.
#[instrument(level = Level::DEBUG, skip_all)]
pub(super) fn window_destroyed_trigger(
    mut messages: MessageReader<Event>,
    mut env: WindowDestroyedEnv,
    mut commands: Commands,
) {
    let mut destroyed_order = Vec::new();
    let mut departing_set = EntityHashSet::new();
    let mut destroy_suppressed: Option<bool> = None;

    for event in messages.read() {
        match event {
            Event::ApplicationTerminated { psn } => {
                let Some((BProcess(process), entity)) = env
                    .processes
                    .iter()
                    .find(|(BProcess(process), _)| process.psn() == *psn)
                else {
                    continue;
                };
                let pid = process.pid();
                forget_enhanced_ui_state(pid);
                // Its windows despawn with it, without a destroy event.
                env.overrides.forget_process(pid);
                for (app, children) in &env.apps {
                    if app.pid() == pid {
                        departing_set.extend(children.into_iter().flatten().copied());
                    }
                }
                if let Ok(mut entity_commands) = commands.get_entity(entity) {
                    entity_commands.try_despawn();
                }
            }
            Event::WindowDestroyed { window_id, source } => {
                let Some((window, entity, parent)) = env.windows.find_parent(*window_id) else {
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
                let Some(reason) =
                    window_destroy_reason(*window_id, window, entity, source, &env.confirmed)
                else {
                    continue;
                };
                if *destroy_suppressed.get_or_insert_with(|| {
                    env.window_manager.screen_locked_fresh()
                        || env.window_manager.displays_unsettled()
                }) {
                    debug!(
                        "Window {window_id} destroy ({source:?}) deferred while the screen is locked or displays are unsettled."
                    );
                    if let Ok(mut entity_commands) = commands.get_entity(entity) {
                        entity_commands.try_insert(PendingDestroyCheck::new());
                    }
                    continue;
                }
                info!("Closing window {window_id}: {reason}.");

                let Ok((mut app, _)) = env.apps.get_mut(parent) else {
                    error!("Window {} has no parent!", window.id());
                    continue;
                };

                app.unobserve_window(window);
                env.overrides.forget(window.id());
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

    let is_app_hidden = |candidate| {
        env.windows
            .parent_of(candidate)
            .and_then(|parent| env.apps.get(parent).ok())
            .is_some_and(|(app, _)| app.is_hidden())
    };
    let mut svc = DepartureFocusServices {
        windows: &env.windows,
        window_manager: &env.window_manager,
        focus_history: &env.focus_history,
        config: &env.config,
        global_state: &mut env.global_state,
        commands: &mut commands,
    };
    hand_off_departing_focus(
        &departing_set,
        &destroyed_order,
        &env.workspaces,
        &env.displays,
        is_app_hidden,
        &mut svc,
    );
}

struct DepartureFocusServices<'a, 'w1, 's1, 'w2, 'w3, 's3> {
    windows: &'a Windows<'w1, 's1>,
    window_manager: &'a WindowManager,
    focus_history: &'a FocusHistory,
    config: &'a Config,
    global_state: &'a mut GlobalState<'w2>,
    commands: &'a mut Commands<'w3, 's3>,
}

fn hand_off_departing_focus(
    departing: &EntityHashSet,
    fallback_order: &[Entity],
    workspaces: &Query<(&LayoutStrip, Option<&ChildOf>, Has<ActiveWorkspaceMarker>)>,
    displays: &Query<&Display>,
    is_app_hidden: impl Fn(Entity) -> bool,
    svc: &mut DepartureFocusServices<'_, '_, '_, '_, '_, '_>,
) -> (Option<Entity>, bool) {
    let focused_departing = svc
        .windows
        .focused()
        .map(|(_, focused)| focused)
        .filter(|focused| departing.contains(focused));
    let Some((strip, child_of, _)) = workspaces.iter().find(|(_, _, active)| *active) else {
        return (focused_departing, false);
    };
    let anchor = focused_departing.or_else(|| {
        (!has_focused_survivor(svc.windows, departing))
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
    let gave_focus =
        give_away_focus_for_departing(anchor, departing, strip, display_bounds, is_app_hidden, svc);
    hold_focus_after_departure(departing, svc.commands);
    (focused_departing, gave_focus)
}

/// Keeps macOS from moving the focus somewhere else, once the focus given away
/// for `departing` is set.
fn hold_focus_after_departure(departing: &EntityHashSet, commands: &mut Commands) {
    let departing = departing.clone();
    commands.queue(move |world: &mut World| FocusHold::after_departure(world, &departing));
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
            .and_then(pick_in_column)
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
                search_order
                    .into_iter()
                    .find_map(|col_idx| active_strip.get(col_idx).ok().and_then(pick_in_column))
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
fn give_away_focus_for_departing(
    entity: Entity,
    departing: &EntityHashSet,
    active_strip: &LayoutStrip,
    display_bounds: Option<IRect>,
    is_app_hidden: impl Fn(Entity) -> bool,
    svc: &mut DepartureFocusServices<'_, '_, '_, '_, '_, '_>,
) -> bool {
    // A closing floating window, such as a dialog, hands focus back to the
    // surviving strip window that had it last.
    if svc
        .windows
        .get_managed(entity)
        .is_some_and(|(_, _, managed)| matches!(managed, Some(Unmanaged::Floating)))
        && let Some(last) = svc
            .focus_history
            .last_managed(active_strip.id())
            .filter(|last| {
                !departing.contains(last)
                    && !is_app_hidden(*last)
                    && active_strip.contains(*last)
                    && matches!(svc.windows.get_managed(*last), Some((_, _, None)))
            })
    {
        svc.global_state.set_ffm_flag(None);
        svc.commands.focus_entity(last, true);
        return true;
    }

    if active_strip.is_full_height_stack(entity, svc.config)
        && let Some(sibling) = active_strip.tab_display_sibling(entity).filter(|sibling| {
            !departing.contains(sibling)
                && !is_app_hidden(*sibling)
                && matches!(svc.windows.get_managed(*sibling), Some((_, _, None)))
        })
    {
        svc.global_state.set_ffm_flag(None);
        svc.commands.focus_entity(sibling, true);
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
        svc.windows,
        &is_app_hidden,
        active_strip,
        svc.focus_history,
        svc.config,
    )
    .or_else(|| {
        display_bounds.and_then(|bounds| {
            pick_visible_floating_survivor(
                departing,
                svc.windows,
                &is_app_hidden,
                active_strip.id(),
                bounds,
                svc.window_manager,
                svc.focus_history,
            )
        })
    });

    if let Some(neighbour) = target {
        svc.global_state.set_ffm_flag(None);
        // Use focus_entity instead of triggering Event::WindowFocused: the
        // OS has usually handed focus to a different app after the current
        // window closed/hid, so window_focused_trigger's frontmost/focused
        // guards would reject a fabricated event. focus_entity calls the
        // AX API to raise the neighbour and inserts FocusedMarker directly.
        svc.commands.focus_entity(neighbour, true);
        true
    } else {
        false
    }
}

pub(super) fn window_removal_trigger(
    trigger: On<Remove<Window>>,
    mut workspaces: RemovableStrips,
    displays: DisplayViewports,
    initializing: Option<Res<Initializing>>,
    mut focus_history: ResMut<FocusHistory>,
    mut launch_windows: Option<ResMut<LaunchWindows>>,
    mut ctx: WindowCtx,
) {
    let entity = trigger.event().entity;
    focus_history.forget(entity);
    if let Some(launch_windows) = &mut launch_windows
        && let Some(window) = ctx.windows.get(entity)
        && launch_windows.windows.contains(&window.id())
    {
        launch_windows.closed.insert(window.id());
    }
    let focused = initializing
        .is_none()
        .then(|| ctx.windows.focused().map(|(_, focused)| focused))
        .flatten();

    for mut item in &mut workspaces {
        if item.strip.contains(entity) {
            // Every path that stops managing a window ends here, so this line
            // names each loss even when the path that caused it logs nothing.
            info!(
                "Stopped managing window {} (entity {entity}): removed from strip {}.",
                ctx.windows.get(entity).map_or(0, |window| window.id()),
                item.strip.id()
            );
            let strip = item.entity;
            if let Ok(index) = item.strip.index_of(entity)
                && item
                    .strip
                    .get(index)
                    .is_ok_and(|column| column.window_iter().count() == 1)
            {
                ctx.commands
                    .queue(move |world: &mut World| close_gap(world, strip, index));
            }
            item.remove_preserving_focus(entity, focused, &ctx.windows, &displays, &ctx.config);
            ctx.commands
                .entity(strip)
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

#[instrument(level = Level::DEBUG, skip_all, fields(entity = ?trigger.entity))]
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
