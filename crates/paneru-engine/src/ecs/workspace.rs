use bevy::app::{App, Plugin, PostUpdate, PreUpdate, Update};
use bevy::ecs::change_detection::{DetectChanges as _, DetectChangesMut as _, Ref};
use bevy::ecs::component::Component;
use bevy::ecs::entity::{Entity, EntityHashMap};
use bevy::ecs::hierarchy::ChildOf;
use bevy::ecs::lifecycle::Add;
use bevy::ecs::message::MessageReader;
use bevy::ecs::observer::On;
use bevy::ecs::query::{Added, Has, With, Without};
use bevy::ecs::schedule::IntoScheduleConfigs as _;
use bevy::ecs::schedule::common_conditions::{not, on_message, resource_exists};
use bevy::ecs::system::{
    Commands, In, Local, ParamSet, Populated, Query, Res, ResMut, Single, SystemParam,
};
use bevy::ecs::world::World;
use bevy::math::IRect;
use bevy::time::Time;
use bevy::time::common_conditions::on_timer;
use std::collections::HashSet;
use std::time::Duration;
use tracing::{Level, debug, info, instrument, warn};

pub(crate) mod desktops;
pub(crate) mod focus_hold;
pub(crate) mod full_screen;
pub(crate) mod parking;
pub mod row;
pub(crate) mod space_switch;

use self::desktops::DesktopFocus;
use self::focus_hold::{FocusHold, focus_nothing};
use self::space_switch::{KeyboardGoal, SpaceSwitch};
use super::ActiveDisplayMarker;
use crate::config::Config;
use crate::ecs::focus::FocusHistory;
use crate::ecs::layout::{LayoutStrip, PARKED_STRIP_SLIVER, origin_exposing};
use crate::ecs::native_membership::{NativeMembership, NativeScope};
use crate::ecs::overview::Overview;
use crate::ecs::params::Windows;
use crate::ecs::scroll;
use crate::ecs::strip_cover::CoverSlide;
use crate::ecs::{
    ActiveWorkspaceMarker, DockPosition, FocusedMarker, FullscreenOrigin, ManualStripOffset,
    NativeFullscreenMarker, PendingDestroyCheck, PointerFollowsFocus, Position, RaiseWindow,
    RepositionMarker, Scrolling, SelectedVirtualMarker, SendMessageTrigger, SpawnCommandsExt,
    Timeout, Unmanaged,
};
use crate::events::{DestroySource, Event};
use crate::manager::{Display, Origin, Window, WindowManager};
use crate::platform::{WinID, WorkspaceId};

pub struct WorkspaceEventsPlugin;

/// Suppresses the popup for a strip activated by startup session restore.
/// Removed after that activation so later user switches still flash.
#[derive(Component)]
pub(crate) struct RestoredActivation;

/// The saved origin and any in-flight `RepositionMarker`, as
/// [`show_active_workspace`] needs them to restore a strip.
type RestorableStrips<'w, 's> = Query<
    'w,
    's,
    (
        Entity,
        &'static mut Position,
        &'static LayoutStrip,
        &'static ChildOf,
        Option<&'static PreviousStripPosition>,
        Option<&'static RepositionMarker>,
        &'static DesktopFocus,
    ),
    Without<Window>,
>;

/// `p0`: strips added this tick. `p1`: every strip, to merge those sharing a
/// native Space. Must be a `ParamSet` since `p1` aliases `p0` mutably.
type MergeStrips<'w, 's> = ParamSet<
    'w,
    's,
    (
        Query<'static, 'static, &'static LayoutStrip, Added<LayoutStrip>>,
        Query<
            'static,
            'static,
            (
                Entity,
                &'static mut LayoutStrip,
                Option<&'static mut Position>,
                Has<ActiveWorkspaceMarker>,
                Has<SelectedVirtualMarker>,
            ),
        >,
    ),
>;

/// Workspace identity, display ownership, and popup-specific activation state.
type PopupStrips<'w, 's> = Query<
    'w,
    's,
    (
        Entity,
        &'static LayoutStrip,
        &'static ChildOf,
        Has<ActiveWorkspaceMarker>,
        Has<SelectedVirtualMarker>,
        Has<RestoredActivation>,
    ),
>;

type DestroyableStrips<'w, 's> = Populated<
    'w,
    's,
    (
        &'static mut LayoutStrip,
        Entity,
        Option<&'static ChildOf>,
        Option<&'static mut NativeFullscreenMarker>,
        Has<SelectedVirtualMarker>,
        Has<ActiveWorkspaceMarker>,
    ),
>;

fn workspace_or_display_activated(
    workspace_activated: Query<(), Added<ActiveWorkspaceMarker>>,
    display_activated: Query<(), Added<ActiveDisplayMarker>>,
) -> bool {
    !workspace_activated.is_empty() || !display_activated.is_empty()
}

impl Plugin for WorkspaceEventsPlugin {
    fn build(&self, app: &mut App) {
        const DISPLAY_CHANGE_CHECK_FREQ: Duration = Duration::from_secs(1);
        let switches_space = |switch: Res<SpaceSwitch>| switch.is_pending();

        app.add_systems(
            PreUpdate,
            desktops::change_desktops
                .run_if(on_message::<Event>)
                .in_set(super::PreUpdateSet::Dispatch),
        );
        app.init_resource::<FocusHold>()
            .init_resource::<SpaceSwitch>()
            .init_resource::<KeyboardGoal>()
            .register_required_components::<Display, row::Row>();
        app.add_systems(
            Update,
            desktops::reap_empty_desktops
                .run_if(|config: Option<Res<Config>>| {
                    config.is_some_and(|config| config.reap_empty_workspaces())
                })
                // The user sees every desktop there, and can go to an empty one.
                .run_if(|overview: Option<Res<Overview>>| {
                    overview.is_none_or(|overview| !overview.is_open())
                })
                .run_if(not(resource_exists::<super::Initializing>))
                .run_if(not(resource_exists::<super::restore::SessionRestore>))
                .in_set(super::UpdateSet::Housekeeping),
        );
        app.add_systems(
            Update,
            parking::return_windows_to_their_places
                .run_if(on_timer(parking::LOOK_INTERVAL))
                .run_if(not(resource_exists::<super::Initializing>))
                .run_if(not(super::conflict::conflict_tripped))
                .in_set(super::UpdateSet::Housekeeping),
        );
        // After the reports of this frame, which can be as old as the hold.
        app.add_systems(
            Update,
            (
                focus_hold::end_hold_at_finder,
                focus_hold::end_unanswered_hold,
                focus_hold::end_newcomers,
            )
                .chain()
                .run_if(not(switches_space))
                .after(super::triggers::window_focused_trigger)
                .in_set(super::UpdateSet::Focus),
        );
        app.add_systems(
            PreUpdate,
            find_orphaned_workspaces
                .in_set(super::PreUpdateSet::Dispatch)
                .after(crate::ecs::display::reconcile_displays)
                .run_if(on_timer(DISPLAY_CHANGE_CHECK_FREQ)),
        );
        app.add_systems(
            Update,
            (
                merge_strips_of_one_desktop,
                (
                    space_switch::finish_space_switch.run_if(switches_space),
                    (full_screen::note_clicks, full_screen::follow_visits)
                        .chain()
                        .run_if(full_screen::has_visits)
                        .run_if(not(super::conflict::conflict_tripped)),
                    workspace_change_handler.run_if(on_message::<Event>),
                )
                    .chain(),
                workspace_created_handler.run_if(on_message::<Event>),
            )
                .in_set(super::UpdateSet::Events),
        );
        app.add_systems(
            Update,
            (
                recognize_fullscreen_spaces,
                super::restore::load_rows.run_if(resource_exists::<super::restore::SessionRestore>),
                row::keep_rows.run_if(row::has_changed),
                desktops::keep_desktop_focus,
                show_active_workspace,
                parking::note_parked_windows,
            )
                .chain()
                .in_set(super::UpdateSet::Workspace),
        );
        app.add_systems(
            PostUpdate,
            (
                workspace_destroyed_handler
                    .run_if(on_message::<Event>)
                    .in_set(super::PostUpdateSet::Bookkeeping),
                flash_workspace_on_activation
                    .in_set(super::PostUpdateSet::Ui)
                    .run_if(workspace_or_display_activated)
                    .before(crate::ecs::systems::update_flash_messages),
            ),
        );
        app.add_observer(cleanup_active_workspace_marker)
            .add_observer(cleanup_selected_space_marker)
            .add_observer(desktops::clear_added_for_rule)
            .add_observer(focus_hold::follow_own_focus);
    }
}

/// What a hidden strip had when it was parked, for when it shows again.
#[derive(Component, Debug)]
pub struct PreviousStripPosition {
    pub origin: Origin,
    /// The window with its focus, and how far right that was in the strip. The
    /// strip comes back at `origin` even if the user had scrolled this window
    /// out of view. It moves for another one, or when this one is elsewhere now.
    pub focus: Option<(Entity, i32)>,
}

impl PreviousStripPosition {
    /// `window`, which has the focus of the strip, if the strip has to move to
    /// show it.
    pub(crate) fn has_to_show(&self, window: Entity, windows: &Windows) -> Option<Entity> {
        let place = windows.layout_position(window)?.0.x;
        (self.focus != Some((window, place))).then_some(window)
    }

    /// Where the strip comes back on `viewport`. It moves from its origin only to
    /// show `exposed`.
    pub(crate) fn shown(
        &self,
        exposed: Option<Entity>,
        viewport: IRect,
        windows: &Windows,
    ) -> Origin {
        let moved = exposed.and_then(|window| {
            let layout = windows.layout_position(window)?.0;
            Some(origin_exposing(
                layout,
                windows.size(window)?,
                self.origin,
                viewport,
            ))
        });
        moved.unwrap_or(self.origin)
    }
}

/// Guard spawned alongside the re-focus of a restored strip's remembered
/// window. The OS's focus acknowledgment arrives several ticks after the
/// strip was already placed at its saved origin, so without this guard
/// `autocenter_window_on_focus` and `window_focused_trigger`'s reshuffle would
/// slide the strip away again (a visible wiggle on every switch); both skip
/// the named entity while this marker exists. It is despawned once focus
/// moves elsewhere, or expires via `timeout_ticker`.
#[derive(Component, Debug)]
pub(crate) struct RestoreFocusMarker {
    pub entity: Entity,
}

/// Long enough for the OS focus acknowledgments to arrive, short enough that
/// a user re-clicking the restored window soon after the switch gets the
/// normal expose-reshuffle back.
const RESTORE_FOCUS_GUARD_TIMEOUT: Duration = Duration::from_secs(2);

pub(crate) fn spawn_restore_focus_guard(entity: Entity, commands: &mut Commands) {
    let timeout = Timeout::new(RESTORE_FOCUS_GUARD_TIMEOUT, None, commands);
    commands.spawn((timeout, RestoreFocusMarker { entity }));
}

/// Guard spawned when `show_active_workspace` writes a restored strip's
/// `Position` directly. That write
/// only fixes the strip's own aggregate offset instantly; individual member
/// windows still get re-evaluated by `position_layout_windows` on a
/// following tick (via `position_layout_strips` reacting to the strip's now
/// -`Changed<Position>`), using whatever `Position` they were last left at —
/// which, for a lower stack member parked while its strip was hidden, can
/// land close enough to its restored target that neither the "offscreen
/// distance" nor the "parked at the corner" heuristic recognizes it as a
/// restore-driven move. Left to the ordinary heuristic, that move animates,
/// riding along even though the strip itself just snapped. While a live
/// guard names a strip, `position_layout_windows` snaps every member
/// window directly, bypassing that heuristic entirely. Expires via
/// `timeout_ticker` like `RestoreFocusMarker`.
#[derive(Component, Debug)]
pub struct SnapStripMarker {
    pub strip: Entity,
}

/// Long enough for the settle described above to actually finish (it can
/// take more than one tick), short enough that an ordinary layout change
/// shortly after a switch still animates normally.
const SNAP_STRIP_GUARD_TIMEOUT: Duration = Duration::from_millis(500);

pub(crate) fn spawn_snap_strip_guard(strip: Entity, commands: &mut Commands) -> Entity {
    let timeout = Timeout::new(SNAP_STRIP_GUARD_TIMEOUT, None, commands);
    commands.spawn((timeout, SnapStripMarker { strip })).id()
}

/// The window of `strip` that is in full screen. `listed` are the windows that
/// macOS has in the full-screen Space.
fn fullscreen_window_in_strip(
    listed: &[WinID],
    strip: &LayoutStrip,
    windows: &Windows,
) -> Option<Entity> {
    // macOS names the window, which can also float, be in another strip, or
    // not be managed at all.
    if !listed.is_empty() {
        return listed
            .iter()
            .filter_map(|window_id| windows.find(*window_id).map(|(_, entity)| entity))
            .find(|entity| strip.contains(*entity));
    }
    windows
        .managed_iter()
        .find_map(|(window, entity, _)| {
            (strip.contains(entity) && window.is_full_screen()).then_some(entity)
        })
        .or_else(|| {
            windows
                .focused()
                .map(|(_, entity)| entity)
                .filter(|entity| strip.contains(*entity))
        })
}

type ChangeableWorkspaces<'w, 's> = Query<
    'w,
    's,
    (
        &'static mut LayoutStrip,
        Entity,
        Has<ActiveWorkspaceMarker>,
        Has<SelectedVirtualMarker>,
        Option<&'static ChildOf>,
    ),
>;

fn spawn_fullscreen_strip(
    (old_strip_entity, old_strip): (Entity, &mut LayoutStrip),
    fullscreen_window: Entity,
    space_id: WorkspaceId,
    display: (Entity, &Display),
    selected: bool,
    commands: &mut Commands,
) -> Option<Entity> {
    let original_index = old_strip.index_of(fullscreen_window).ok()?;
    let marker = NativeFullscreenMarker {
        origin: Some(FullscreenOrigin {
            layout_strip: old_strip_entity,
            workspace_id: old_strip.id(),
            index: original_index,
        }),
    };
    old_strip.remove(fullscreen_window);
    let mut spawned = commands.spawn((
        Position(display.1.bounds().min),
        marker,
        LayoutStrip::fullscreen(space_id, fullscreen_window),
        ChildOf(display.0),
    ));
    if selected {
        spawned.insert(SelectedVirtualMarker);
    }
    let spawned = spawned.id();
    commands.queue(move |world: &mut World| full_screen::count_others(world, spawned));
    Some(spawned)
}

/// Whether macOS has window `id` in Space `space_id`, and that Space is full
/// screen.
pub(crate) fn is_in_fullscreen_space(
    window_manager: &WindowManager,
    space_id: WorkspaceId,
    id: WinID,
) -> bool {
    window_manager.space_is_fullscreen(space_id)
        && window_manager
            .windows_in_workspace(space_id)
            .is_ok_and(|members| members.contains(&id))
}

/// Makes the strip of a full-screen Space a full-screen strip once it has its
/// window. `workspace_change_handler` does that when a window enters full
/// screen. This covers a Space that was there before, as when the engine
/// starts, where every Space first gets an ordinary strip. It runs before the
/// layout, which would give the window the frame of an ordinary column.
pub(crate) fn recognize_fullscreen_spaces(
    mut strips: Query<
        (Entity, &mut LayoutStrip, &mut Position, &ChildOf),
        Without<NativeFullscreenMarker>,
    >,
    windows: Query<&Window>,
    displays: Query<&Display>,
    window_manager: Res<WindowManager>,
    mut commands: Commands,
) {
    let found: Vec<_> = strips
        .iter_mut()
        .filter(|(_, strip, _, _)| strip.is_changed())
        .filter_map(|(entity, strip, _, _)| {
            // Two apps that share a full-screen Space stay on an ordinary strip.
            let [window] = strip.all_windows()[..] else {
                return None;
            };
            // Any new window can be put on the strip of the shown Space until
            // the window server says where it is.
            let id = windows.get(window).ok()?.id();
            is_in_fullscreen_space(&window_manager, strip.id(), id).then_some((
                entity,
                strip.id(),
                window,
            ))
        })
        .collect();
    if found.is_empty() {
        return;
    }

    for (entity, space_id, window) in found {
        let Ok((_, mut strip, mut position, parent)) = strips.get_mut(entity) else {
            continue;
        };
        let Ok(display) = displays.get(parent.parent()) else {
            continue;
        };
        debug!("space {space_id} is already full screen");
        *strip = LayoutStrip::fullscreen(space_id, window);
        position.0 = display.bounds().min;
        if let Ok(mut entity_commands) = commands.get_entity(entity) {
            entity_commands.try_insert(NativeFullscreenMarker { origin: None });
        }
    }
}

fn reconcile_secondary_displays(
    displays: &Query<(&Display, Entity, Has<ActiveDisplayMarker>)>,
    workspaces: &mut ChangeableWorkspaces,
    windows: &Windows,
    window_manager: &WindowManager,
    native: &mut NativeMembership,
    commands: &mut Commands,
) {
    for (display, display_entity, is_active_display) in displays {
        if is_active_display {
            continue;
        }
        let Ok(sec_space_id) = window_manager.active_display_space(display.id()) else {
            continue;
        };
        let best = workspaces
            .iter()
            .filter(|(strip, _, _, _, _)| strip.id() == sec_space_id)
            .min_by_key(|(strip, _, _, selected, _)| (!*selected, strip.virtual_index))
            .map(|(_, entity, _, selected, _)| (entity, selected));
        match best {
            Some((strip_entity, selected)) => {
                if !selected && let Ok(mut ec) = commands.get_entity(strip_entity) {
                    ec.try_insert(SelectedVirtualMarker);
                }
                native.request(NativeScope::ActivatedSpace(sec_space_id));
            }
            None if window_manager.is_fullscreen_space(display.id()) => {
                let candidate = window_manager
                    .windows_in_workspace(sec_space_id)
                    .ok()
                    .and_then(|space_wids| {
                        workspaces
                            .iter()
                            .filter(|(strip, _, _, _, child)| {
                                !strip.is_fullscreen()
                                    && child.is_some_and(|c| c.parent() == display_entity)
                            })
                            .find_map(|(strip, entity, _, _, _)| {
                                let fs_win = space_wids.iter().find_map(|&wid| {
                                    let (_, win_entity) = windows.find_managed(wid)?;
                                    strip.contains(win_entity).then_some(win_entity)
                                })?;
                                Some((entity, fs_win))
                            })
                    });
                if let Some((old_entity, fs_win)) = candidate
                    && let Ok((mut old_strip, _, _, _, _)) = workspaces.get_mut(old_entity)
                {
                    let display_id = display.id();
                    debug!(
                        "workspace_change: secondary display {display_id} space={sec_space_id} fullscreen"
                    );
                    spawn_fullscreen_strip(
                        (old_entity, &mut old_strip),
                        fs_win,
                        sec_space_id,
                        (display_entity, display),
                        true,
                        commands,
                    );
                }
            }
            None => {}
        }
    }
}

#[instrument(level = Level::DEBUG, skip_all)]
fn workspace_change_handler(
    mut messages: MessageReader<Event>,
    windows: Windows,
    mut workspaces: ChangeableWorkspaces,
    displays: Query<(&Display, Entity, Has<ActiveDisplayMarker>)>,
    (window_manager, overview): (Res<WindowManager>, Option<Res<Overview>>),
    mut native: ResMut<NativeMembership>,
    mut commands: Commands,
) {
    let changes = messages.read().filter(|event| {
        matches!(
            event,
            Event::SpaceChanged | Event::SpaceCurrentChanged { .. }
        )
    });
    if changes.count() == 0 {
        return;
    }

    reconcile_secondary_displays(
        &displays,
        &mut workspaces,
        &windows,
        &window_manager,
        &mut native,
        &mut commands,
    );

    let marked = displays
        .iter()
        .find(|(_, _, active)| *active)
        .map(|(display, entity, _)| (display, entity));
    let resolved = marked
        .and_then(|(display, entity)| {
            window_manager
                .active_display_space(display.id())
                .ok()
                .map(|space| (display, entity, space, false))
        })
        .or_else(|| {
            let active_id = window_manager.active_display_id().ok()?;
            let (display, entity, _) = displays.iter().find(|(d, _, _)| d.id() == active_id)?;
            let space = window_manager.active_display_space(display.id()).ok()?;
            Some((display, entity, space, true))
        });
    let Some((active_display, display_entity, workspace_id, display_rebound)) = resolved else {
        debug!("Active display unavailable during SpaceChanged; waiting for display reconcile");
        return;
    };
    if display_rebound && let Ok(mut cmd) = commands.get_entity(display_entity) {
        cmd.try_insert(ActiveDisplayMarker);
    }

    native.request(NativeScope::ActivatedSpace(workspace_id));

    let mut remove_from = None;
    let mut insert_into = None;
    for (strip, entity, active, selected, _) in &workspaces {
        if active && strip.id() == workspace_id {
            debug!("Workspace id {} already active", strip.id());
            commands.queue(crate::ecs::display_homes::DisplayHomes::settle_deferred);
            return;
        }
        if active && strip.id() != workspace_id {
            debug!("Workspace id {} no longer active", strip.id());
            remove_from = Some(entity);
        }
        if !active && strip.id() == workspace_id && selected {
            debug!("Workspace id {} is active", strip.id());
            insert_into = Some(entity);
        }
    }

    if insert_into.is_none() {
        // Fallback: find any strip for this workspace, preferably the one with virtual_index 0.
        insert_into = workspaces
            .iter()
            .filter(|(strip, _, _, _, _)| strip.id() == workspace_id)
            .min_by_key(|(strip, _, _, _, _)| strip.virtual_index)
            .map(|(_, entity, _, _, _)| entity);
    }

    if insert_into.is_none()
        && let Some(old_space) = remove_from
    {
        insert_into = detect_active_fullscreen_strip(
            old_space,
            workspace_id,
            (display_entity, active_display),
            &mut workspaces,
            &windows,
            &window_manager,
            &mut commands,
        );
    }

    if let Some(into) = insert_into
        && let Ok(mut entity_commands) = commands.get_entity(into)
    {
        if overview.as_deref().is_some_and(Overview::is_open) {
            entity_commands.try_insert(SelectedVirtualMarker);
        } else {
            entity_commands.try_insert(ActiveWorkspaceMarker);
        }
    }
    commands.queue(crate::ecs::display_homes::DisplayHomes::settle_deferred);
}

fn detect_active_fullscreen_strip(
    old_space: Entity,
    workspace_id: WorkspaceId,
    (display_entity, active_display): (Entity, &Display),
    workspaces: &mut ChangeableWorkspaces,
    windows: &Windows,
    window_manager: &WindowManager,
    commands: &mut Commands,
) -> Option<Entity> {
    if !window_manager.is_fullscreen_space(active_display.id()) {
        return None;
    }
    let listed = window_manager
        .windows_in_workspace(workspace_id)
        .unwrap_or_default();
    // The window can come from another display than the active strip's.
    let (old_strip, fullscreen_window) = std::iter::once(old_space)
        .chain(workspaces.iter().map(|(_, entity, _, _, _)| entity))
        .find_map(|entity| {
            let (strip, ..) = workspaces.get(entity).ok()?;
            if strip.is_fullscreen() {
                return None;
            }
            fullscreen_window_in_strip(&listed, strip, windows).map(|window| (entity, window))
        })?;
    let Ok((mut old_strip, old_strip_entity, ..)) = workspaces.get_mut(old_strip) else {
        return None;
    };
    debug!("workspace_change: space={workspace_id} fullscreen");
    spawn_fullscreen_strip(
        (old_strip_entity, &mut old_strip),
        fullscreen_window,
        workspace_id,
        (display_entity, active_display),
        false,
        commands,
    )
}

fn should_float_after_fullscreen(
    window: Entity,
    windows: &Query<(
        &Window,
        &ChildOf,
        Option<&crate::ecs::ManualPlacementOverride>,
        Has<FocusedMarker>,
    )>,
    apps: &Query<&crate::manager::Application>,
    config: &Config,
    overrides: &crate::ecs::tile_overrides::TileOverrides,
) -> bool {
    let Ok((win, child_of, manual, _)) = windows.get(window) else {
        return false;
    };
    let Ok(app) = apps.get(child_of.parent()) else {
        return false;
    };
    match manual {
        Some(crate::ecs::ManualPlacementOverride::Float) => true,
        Some(crate::ecs::ManualPlacementOverride::Tile) => false,
        None => overrides.resolves_floating(
            win,
            app,
            crate::ecs::WindowProperties::new(app, win, config).floating(),
        ),
    }
}

#[derive(SystemParam)]
pub(crate) struct WorkspaceDestroyEnv<'w, 's> {
    displays: Query<'w, 's, (Entity, &'static Display, Has<ActiveDisplayMarker>)>,
    windows: Query<
        'w,
        's,
        (
            &'static Window,
            &'static ChildOf,
            Option<&'static crate::ecs::ManualPlacementOverride>,
            Has<FocusedMarker>,
        ),
    >,
    apps: Query<'w, 's, &'static crate::manager::Application>,
    config: Res<'w, Config>,
    overrides: Res<'w, crate::ecs::tile_overrides::TileOverrides>,
    window_manager: Res<'w, WindowManager>,
    focus_history: ResMut<'w, FocusHistory>,
    display_homes: ResMut<'w, crate::ecs::display_homes::DisplayHomes>,
    native: ResMut<'w, NativeMembership>,
    reconciling: Res<'w, crate::ecs::display::DisplayReconcileState>,
    time: Res<'w, Time>,
}

impl WorkspaceDestroyEnv<'_, '_> {
    /// Whether a display comes or goes, or has just done so.
    fn displays_change(&self) -> bool {
        let present = present_ids(&self.window_manager);
        let mut known = self.displays.iter();
        self.reconciling.is_reconciling()
            || known.any(|(_, display, _)| !present.contains(&display.id()))
    }
}

/// Whether a Space has several desktops.
fn has_several(strips: &DestroyableStrips) -> bool {
    strips
        .iter()
        .any(|(strip, _, _, fullscreen, _, _)| fullscreen.is_none() && strip.virtual_index > 0)
}

fn present_ids(window_manager: &WindowManager) -> HashSet<objc2_core_graphics::CGDirectDisplayID> {
    let displays = window_manager.present_displays().into_iter();
    displays.map(|(display, _)| display.id()).collect()
}

struct FullscreenReturn {
    destroyed: Entity,
    fs_parent: Option<Entity>,
    was_active: bool,
    focused: bool,
    window: Entity,
    marker: NativeFullscreenMarker,
}

#[instrument(level = Level::DEBUG, skip_all)]
pub(crate) fn workspace_destroyed_handler(
    mut messages: MessageReader<Event>,
    mut workspaces: DestroyableStrips,
    mut env: WorkspaceDestroyEnv,
    mut commands: Commands,
) {
    let mut present_display_ids = None;
    for event in messages.read() {
        let Event::SpaceDestroyed { space_id } = event else {
            continue;
        };
        env.focus_history.forget_workspace(*space_id);
        env.display_homes.space_destroyed(*space_id);

        let matching: Vec<_> = workspaces
            .iter()
            .filter(|(strip, _, _, _, _, _)| strip.id() == *space_id)
            .map(|(strip, entity, parent, fullscreen, _, active)| {
                if fullscreen.is_none() {
                    env.native.space_destroyed(strip, env.time.elapsed());
                }
                let window = strip.first().ok().and_then(crate::ecs::layout::Column::top);
                (
                    entity,
                    parent.map(ChildOf::parent),
                    window.zip(fullscreen.cloned()),
                    active,
                )
            })
            .collect();
        if matching.is_empty() {
            continue;
        }
        let mut full_screen = matching.iter().map(|(.., full_screen, _)| full_screen);
        if full_screen.all(Option::is_none) && has_several(&workspaces) && env.displays_change() {
            debug!("Space {space_id} is destroyed by a display change; its desktops stay");
            continue;
        }

        for (entity, parent, fullscreen, was_active) in matching {
            // macOS deletes the spaces of a removed display and moves their windows later.
            // Keep the strip, so that display reconciliation can move the windows in order.
            if fullscreen.is_none()
                && let Ok((strip, _, _, _, _, _)) = workspaces.get(entity)
                && !strip.is_empty()
            {
                let present_ids =
                    present_display_ids.get_or_insert_with(|| present_ids(&env.window_manager));
                let display_present = parent
                    .and_then(|parent| env.displays.get(parent).ok())
                    .is_some_and(|(_, display, _)| present_ids.contains(&display.id()));
                if !display_present {
                    debug!("Workspace destroyed {space_id} with its display; keeping its windows");
                    if let Some(parent) = parent {
                        crate::ecs::display::orphan_strip(strip, entity, parent, &mut commands);
                        let destroyed_space = *space_id;
                        commands.queue(move |world: &mut World| {
                            world
                                .resource_mut::<crate::ecs::display_homes::DisplayHomes>()
                                .space_destroyed(destroyed_space);
                        });
                    }
                    continue;
                }
            }

            if let Some((window, marker)) = fullscreen {
                if should_float_after_fullscreen(
                    window,
                    &env.windows,
                    &env.apps,
                    &env.config,
                    &env.overrides,
                ) {
                    debug!("previously fullscreened window {window} floats under current rules");
                    if let Ok(mut entity_commands) = commands.get_entity(window) {
                        entity_commands.try_insert(Unmanaged::Floating);
                    }
                } else {
                    let present_ids =
                        present_display_ids.get_or_insert_with(|| present_ids(&env.window_manager));
                    let focused = env.windows.get(window).is_ok_and(|(.., focused)| focused);
                    restore_exited_fullscreen(
                        FullscreenReturn {
                            destroyed: entity,
                            fs_parent: parent,
                            was_active,
                            focused,
                            window,
                            marker,
                        },
                        present_ids,
                        &mut workspaces,
                        &env.displays,
                        &env.window_manager,
                        &mut env.focus_history,
                        &mut commands,
                    );
                }
                commands.queue(crate::ecs::display_homes::DisplayHomes::settle_deferred);
            }

            if let Ok(mut entity_commands) = commands.get_entity(entity) {
                debug!("Workspace destroyed {space_id} {entity}");
                entity_commands.try_despawn();
            }
        }
    }
}

fn restore_exited_fullscreen(
    ret: FullscreenReturn,
    present_ids: &HashSet<objc2_core_graphics::CGDirectDisplayID>,
    workspaces: &mut DestroyableStrips,
    displays: &Query<(Entity, &Display, Has<ActiveDisplayMarker>)>,
    window_manager: &WindowManager,
    focus_history: &mut FocusHistory,
    commands: &mut Commands,
) {
    let target =
        find_fullscreen_return_strip(&ret, present_ids, workspaces, displays, window_manager);
    let FullscreenReturn {
        destroyed,
        was_active,
        focused,
        window,
        marker: NativeFullscreenMarker { origin },
        ..
    } = ret;
    let index = origin
        .filter(|_| target.is_some_and(|(_, preserve_index, _)| preserve_index))
        .map(|origin| {
            let strips = workspaces
                .iter()
                .filter_map(|(_, entity, _, marker, _, _)| Some((entity, marker?)));
            full_screen::place_among(strips, destroyed, &origin)
        });
    if let Some((target_entity, preserve_index, on_shown_space)) = target
        && let Ok((mut strip, _, _, _, _, _)) = workspaces.get_mut(target_entity)
    {
        let space = strip.id();
        debug!(
            "previously fullscreened window {window} returning to strip {target_entity} (space {space}, preserve_index={preserve_index})",
        );
        if let Some(index) = index {
            strip.insert_at(index, window);
        } else {
            strip.append(window);
        }
        if let Ok((mut full_screen, _, _, marker, _, _)) = workspaces.get_mut(destroyed) {
            full_screen.remove(window);
            if let Some(mut marker) = marker {
                marker.origin = None;
            }
        }
        if let Ok(mut cmd) = commands.get_entity(window) {
            cmd.try_insert(crate::ecs::RefreshWindowSizeOnFocus);
        }
        if was_active
            && on_shown_space
            && let Ok(mut cmd) = commands.get_entity(target_entity)
        {
            cmd.try_insert(ActiveWorkspaceMarker);
        }
        if focused {
            focus_history.record(space, window, None);
        }
        commands.reshuffle_around(window);
    } else {
        warn!(
            "no live desktop strip available for window {window} exiting fullscreen; floating it"
        );
        if let Ok(mut entity_commands) = commands.get_entity(window) {
            entity_commands.try_insert(Unmanaged::Floating);
        }
    }
}

/// Picks a live, display-attached, non-fullscreen strip for a window leaving
/// native fullscreen. Prefers the original strip and Space when known and still
/// live on a present display, otherwise falls back to the Space that the
/// fullscreen strip's display shows, which macOS returns the window to,
/// or the active display so a display unplug/replug never leaves the window
/// detached. Returns `(strip_entity, preserve_index, on_shown_space)`.
fn find_fullscreen_return_strip(
    ret: &FullscreenReturn,
    present_ids: &HashSet<objc2_core_graphics::CGDirectDisplayID>,
    workspaces: &DestroyableStrips,
    displays: &Query<(Entity, &Display, Has<ActiveDisplayMarker>)>,
    window_manager: &WindowManager,
) -> Option<(Entity, bool, bool)> {
    let destroyed = ret.destroyed;
    let fs_parent = ret.fs_parent;
    let origin = ret.marker.origin.as_ref();
    let live_desktop = |entity: Entity,
                        parent: Option<&ChildOf>,
                        fullscreen: Option<&NativeFullscreenMarker>|
     -> Option<(Entity, objc2_core_graphics::CGDirectDisplayID)> {
        if entity == destroyed || fullscreen.is_some() {
            return None;
        }
        let display_entity = parent?.parent();
        let (_, display, _) = displays.get(display_entity).ok()?;
        present_ids
            .contains(&display.id())
            .then_some((display_entity, display.id()))
    };

    if let Some((layout_strip, strip_space, display_id)) =
        workspaces
            .iter()
            .find_map(|(strip, entity, parent, fullscreen, _, _)| {
                if entity != origin?.layout_strip {
                    return None;
                }
                let (_, display_id) = live_desktop(entity, parent, fullscreen)?;
                Some((entity, strip.id(), display_id))
            })
    {
        let on_shown = window_manager.active_display_space(display_id).ok() == Some(strip_space);
        return Some((layout_strip, true, on_shown));
    }

    if let Some((entity, workspace_id, display_id)) = workspaces
        .iter()
        .filter_map(|(strip, entity, parent, fullscreen, selected, _)| {
            if strip.id() != origin?.workspace_id {
                return None;
            }
            let (_, display_id) = live_desktop(entity, parent, fullscreen)?;
            Some((
                (!selected, strip.virtual_index),
                (entity, strip.id(), display_id),
            ))
        })
        .min_by_key(|(rank, _)| *rank)
        .map(|(_, found)| found)
    {
        let on_shown = window_manager.active_display_space(display_id).ok() == Some(workspace_id);
        return Some((entity, true, on_shown));
    }

    let parent_active_space = fs_parent
        .and_then(|parent| displays.get(parent).ok())
        .filter(|(_, display, _)| present_ids.contains(&display.id()))
        .and_then(|(_, display, _)| window_manager.active_display_space(display.id()).ok());
    let active_display_entity = displays
        .iter()
        .find_map(|(entity, display, active)| {
            (active && present_ids.contains(&display.id())).then_some(entity)
        })
        .or_else(|| {
            let active_id = window_manager.active_display_id().ok()?;
            displays.iter().find_map(|(entity, display, _)| {
                (display.id() == active_id && present_ids.contains(&display.id())).then_some(entity)
            })
        });
    let active_display_space = active_display_entity
        .and_then(|entity| displays.get(entity).ok())
        .and_then(|(_, display, _)| window_manager.active_display_space(display.id()).ok());

    workspaces
        .iter()
        .filter_map(|(strip, entity, parent, fullscreen, _, _)| {
            let (display_entity, _) = live_desktop(entity, parent, fullscreen)?;
            let tier =
                if Some(display_entity) == fs_parent && parent_active_space == Some(strip.id()) {
                    0
                } else if Some(display_entity) == fs_parent {
                    1
                } else if Some(display_entity) == active_display_entity
                    && active_display_space == Some(strip.id())
                {
                    2
                } else if Some(display_entity) == active_display_entity {
                    3
                } else {
                    4
                };
            // One that was in full screen before the engine started belongs to
            // the first desktop.
            Some((
                (tier, strip.virtual_index),
                (entity, tier == 0 || tier == 2),
            ))
        })
        .min_by_key(|(rank, _)| *rank)
        .map(|(_, (entity, on_shown))| (entity, false, on_shown))
}

#[instrument(level = Level::DEBUG, skip_all)]
fn workspace_created_handler(
    mut messages: MessageReader<Event>,
    displays: Query<(
        &Display,
        Entity,
        Option<&DockPosition>,
        Has<ActiveDisplayMarker>,
    )>,
    workspaces: Query<&LayoutStrip>,
    window_manager: Res<WindowManager>,
    config: Res<Config>,
    mut display_homes: ResMut<crate::ecs::display_homes::DisplayHomes>,
    mut commands: Commands,
) {
    let mut spawned = HashSet::new();
    let mut present_displays = None;
    for event in messages.read() {
        let Event::SpaceCreated { space_id } = event else {
            continue;
        };
        display_homes.space_created(*space_id);

        if !spawned.insert(*space_id) || workspaces.iter().any(|strip| strip.id() == *space_id) {
            debug!("Workspace {space_id} already exists");
            continue;
        }
        let target_display_id = present_displays
            .get_or_insert_with(|| window_manager.present_displays())
            .iter()
            .find(|(_, spaces)| spaces.contains(space_id))
            .map(|(d, _)| d.id());
        let owner = target_display_id
            .and_then(|id| displays.iter().find(|(d, _, _, _)| d.id() == id))
            .or_else(|| displays.iter().find(|(_, _, _, active)| *active));
        let Some((target_disp, display_entity, dock, _)) = owner else {
            continue;
        };
        let disp_id = target_disp.id();
        debug!("Workspace create {space_id} on display {disp_id}");
        let strip = LayoutStrip::new(*space_id, 0);
        let origin = target_disp.actual_display_bounds(dock, &config).min;
        commands.spawn_layout_strip(strip, origin, display_entity, false);
    }
}

#[instrument(level = Level::DEBUG, skip_all)]
fn find_orphaned_workspaces(
    orphans: Populated<(&LayoutStrip, Entity, &Timeout, Option<&ChildOf>), With<Timeout>>,
    displays: Populated<(&Display, Entity)>,
    window_manager: Res<WindowManager>,
    reconciling: Res<crate::ecs::display::DisplayReconcileState>,
    mut commands: Commands,
) {
    let present = window_manager.present_displays();
    let mut rehomed = false;

    for (orphan, orphan_entity, timeout, child) in orphans {
        // Row 0 is the row every space is created with, so it is re-parented
        // like a populated strip: despawning it leaves the space numbered from
        // "2" with no row that any switch or reap path recreates.
        if orphan.is_empty() && orphan.virtual_index > 0 && !reconciling.is_reconciling() {
            if let Ok(mut cmd) = commands.get_entity(orphan_entity) {
                cmd.try_despawn();
            }
            debug!("despawning empty orphan workspace {}", orphan.id());
            continue;
        }
        if child.is_some() {
            // Was reparented, remove timer.
            if let Ok(mut cmd) = commands.get_entity(orphan_entity) {
                cmd.try_remove::<Timeout>();
            }
            debug!(
                "layout strip {} was re-parented, removing timeout.",
                orphan.id()
            );
            continue;
        }

        if timeout.timer.is_finished() {
            // Rescue windows from orphaned strips before despawning by floating them.
            debug!("Rescue windows from timed out orphan {}.", orphan.id());
            for lost_window in orphan.window_iter() {
                if let Ok(mut cmd) = commands.get_entity(lost_window) {
                    cmd.try_insert(Unmanaged::Floating);
                }
            }
            continue;
        }

        // Find which display now owns this space ID.
        let target = present.iter().find_map(|(present_display, spaces)| {
            if spaces.iter().any(|&id| id == orphan.id()) {
                displays
                    .iter()
                    .find(|(d, _)| d.id() == present_display.id())
            } else {
                None
            }
        });
        let Some((target_display, target_entity)) = target else {
            continue; // No display owns this space yet; wait for next tick.
        };

        debug!(
            "Re-parenting orphaned strip {} to display {}",
            orphan.id(),
            target_display.id(),
        );

        if let Ok(mut cmd) = commands.get_entity(orphan_entity) {
            cmd.try_remove::<Timeout>().insert(ChildOf(target_entity));
            commands.queue(move |world: &mut World| {
                crate::ecs::display::refresh_moved_strip(world, orphan_entity, None);
            });
            rehomed = true;
        }
    }
    if rehomed {
        commands.trigger(SendMessageTrigger(Event::DisplayChanged));
    }
}

#[expect(
    clippy::needless_pass_by_value,
    reason = "Bevy system parameters are passed by value"
)]
pub(crate) fn verify_pending_destroys(
    mut pending_windows: Populated<(Entity, &Window, &mut PendingDestroyCheck)>,
    window_manager: Res<WindowManager>,
    mut commands: Commands,
) {
    if window_manager.screen_locked_fresh() || window_manager.displays_unsettled() {
        return;
    }

    for (entity, window, mut pending) in &mut pending_windows {
        let window_id = window.id();
        if !window.is_alive() {
            if window_manager.screen_locked_fresh() {
                return;
            }
            debug!("Deferred destroy confirmed dead for window {window_id}; removing it.");
            if let Ok(mut entity_commands) = commands.get_entity(entity) {
                entity_commands.try_remove::<PendingDestroyCheck>();
            }
            commands.trigger(SendMessageTrigger(Event::WindowDestroyed {
                window_id,
                source: DestroySource::Accessibility { element: None },
            }));
        } else if pending.consume_attempt() {
            debug!("Deferred destroy cleared for live window {window_id}.");
            if let Ok(mut entity_commands) = commands.get_entity(entity) {
                entity_commands.try_remove::<PendingDestroyCheck>();
            }
        }
    }
}

fn resolve_active_native_spaces(
    displays: &Query<&Display>,
    workspaces: &Query<(&LayoutStrip, Has<ActiveWorkspaceMarker>)>,
    window_manager: &WindowManager,
) -> (Vec<WorkspaceId>, bool) {
    let active_strip_ids: Vec<WorkspaceId> = workspaces
        .iter()
        .filter_map(|(strip, active)| active.then_some(strip.id()))
        .collect();
    if displays.iter().len() == 1 && !active_strip_ids.is_empty() {
        return (active_strip_ids, true);
    }

    let mut ids = Vec::new();
    let mut display_count = 0usize;
    let mut all_resolved = true;
    for display in displays {
        display_count += 1;
        if let Ok(space_id) = window_manager.active_display_space(display.id()) {
            if !ids.contains(&space_id) {
                ids.push(space_id);
            }
        } else {
            all_resolved = false;
        }
    }
    (ids, display_count > 0 && all_resolved)
}

pub(crate) fn cleanup_unordered_windows(
    windows: Query<(Entity, &Window, Option<&Unmanaged>), Without<PendingDestroyCheck>>,
    workspaces: Query<(&LayoutStrip, Has<ActiveWorkspaceMarker>)>,
    displays: Query<&Display>,
    window_manager: Res<WindowManager>,
    mut commands: Commands,
) {
    // While the screen is locked, every AX element looks dead, and a wake
    // orders windows out for a moment as it moves them between displays.
    if window_manager.screen_locked() {
        return;
    }

    let mut active_spaces: Option<(Vec<WorkspaceId>, bool)> = None;
    let mut live_window_ids: Option<Vec<WinID>> = None;
    let mut active_space_windows: Option<HashSet<WinID>> = None;
    let mut displays_unsettled: Option<bool> = None;

    for (entity, window, unmanaged) in &windows {
        if matches!(unmanaged, Some(Unmanaged::Minimized | Unmanaged::Hidden)) {
            continue;
        }
        let window_id = window.id();
        if !matches!(window_manager.window_ordered_in(window_id), Ok(false)) {
            continue;
        }

        let (known_active_spaces, all_displays_covered) = active_spaces.get_or_insert_with(|| {
            resolve_active_native_spaces(&displays, &workspaces, &window_manager)
        });

        let eligible = if matches!(unmanaged, Some(Unmanaged::Floating)) {
            if *all_displays_covered {
                let live = live_window_ids.get_or_insert_with(|| window_manager.all_window_ids());
                if live.contains(&window_id) {
                    let on_active = active_space_windows.get_or_insert_with(|| {
                        known_active_spaces
                            .iter()
                            .flat_map(|&space| {
                                window_manager
                                    .windows_in_workspace(space)
                                    .unwrap_or_default()
                            })
                            .collect()
                    });
                    on_active.contains(&window_id)
                } else {
                    true
                }
            } else {
                true
            }
        } else {
            workspaces.iter().any(|(strip, _)| {
                (!*all_displays_covered || known_active_spaces.contains(&strip.id()))
                    && strip.contains(entity)
                    && !strip.tabbed(entity)
            })
        };

        if !eligible {
            continue;
        }

        // Re-verify lock state directly with macOS before dropping a window:
        // Rust's `Instant` pauses during sleep, so a cached `false` from right
        // before sleep can stay within TTL on wake until `didWake` arrives.
        if window_manager.screen_locked_fresh() {
            return;
        }
        if *displays_unsettled.get_or_insert_with(|| window_manager.displays_unsettled()) {
            return;
        }
        if !window.is_alive() {
            info!("Window {window_id} is ordered out with a dead AX element; removing it.");
            commands.trigger(SendMessageTrigger(Event::WindowDestroyed {
                window_id,
                source: DestroySource::Accessibility { element: None },
            }));
        }
    }
}

/// Removes previous `ActiveWorkspaceMarker`s when a new one is inserted.
#[instrument(level = Level::DEBUG, skip_all, fields(entity = ?trigger.entity))]
fn cleanup_active_workspace_marker(
    trigger: On<Add<ActiveWorkspaceMarker>>,
    workspaces: Query<Entity, (With<LayoutStrip>, With<ActiveWorkspaceMarker>)>,
    mut commands: Commands,
) {
    if let Ok(mut entity_commands) = commands.get_entity(trigger.entity) {
        // Mark the currently selected VW with selected marker. This also removes the previously
        // selected markers from other VWs on the same workspace.
        entity_commands.try_insert(SelectedVirtualMarker);
    }
    for entity in &workspaces {
        if entity != trigger.entity
            && let Ok(mut entity_commands) = commands.get_entity(entity)
        {
            entity_commands.try_remove::<ActiveWorkspaceMarker>();
        }
    }
}

/// Shows the number of the desktop that a display goes to. A full-screen window
/// has none, and the desktop before it is still the last one of its display.
fn flash_workspace_on_activation(
    active_display: Single<Entity, With<ActiveDisplayMarker>>,
    displays: Query<(Entity, &Display)>,
    strips: PopupStrips,
    window_manager: Res<WindowManager>,
    config: Res<Config>,
    mut previous_by_display: Local<EntityHashMap<Entity>>,
    mut commands: Commands,
) {
    previous_by_display.retain(|display, _| displays.contains(*display));
    for (display_entity, display) in &displays {
        if previous_by_display.contains_key(&display_entity) {
            continue;
        }
        let Ok(space_id) = window_manager.active_display_space(display.id()) else {
            continue;
        };
        if window_manager.space_is_fullscreen(space_id) {
            continue;
        }
        let selected = strips
            .iter()
            .filter(|(_, strip, parent, _, _, _)| {
                parent.parent() == display_entity && strip.id() == space_id
            })
            .min_by_key(|(_, strip, _, _, selected, _)| (!*selected, strip.virtual_index));
        if let Some((strip_entity, _, _, _, _, _)) = selected {
            previous_by_display.insert(display_entity, strip_entity);
        }
    }

    let Some((entity, strip, display, _, _, restored)) =
        strips.iter().find(|(_, _, _, active, _, _)| *active)
    else {
        return;
    };
    if display.parent() != *active_display {
        // Focus can activate the destination strip before the OS notifies us
        // which display is active. Re-run when ActiveDisplayMarker moves so the
        // message is never rendered at the old display's coordinates.
        return;
    }
    if window_manager.space_is_fullscreen(strip.id()) {
        return;
    }

    // Compare only with the strip last active on this display. A focus move
    // between displays is not a workspace switch on either display.
    let switched = previous_by_display
        .insert(display.parent(), entity)
        .is_some_and(|old| old != entity);
    if restored {
        if let Ok(mut entity_commands) = commands.get_entity(entity) {
            entity_commands.try_remove::<RestoredActivation>();
        }
        return;
    }
    if switched && config.workspace_popup_status() {
        commands.flash_message(format!("{}", strip.virtual_index + 1), 1.0);
    }
}

/// Removes previous `SelectedVirtualMarker`s on the same workspace when a new
/// one is inserted.
#[instrument(level = Level::DEBUG, skip_all, fields(entity = ?trigger.entity))]
fn cleanup_selected_space_marker(
    trigger: On<Add<SelectedVirtualMarker>>,
    workspaces: Query<(Entity, &LayoutStrip), With<SelectedVirtualMarker>>,
    mut commands: Commands,
) {
    let Ok((_, strip)) = workspaces.get(trigger.entity) else {
        return;
    };
    let workspace_id = strip.id();

    // Remove the marker from other strips on the same workspace.
    for (entity, strip) in &workspaces {
        if entity != trigger.entity
            && strip.id() == workspace_id
            && let Ok(mut entity_commands) = commands.get_entity(entity)
        {
            entity_commands.try_remove::<SelectedVirtualMarker>();
        }
    }
}

#[derive(SystemParam)]
pub(crate) struct ShowWorkspaceEnv<'w, 's> {
    displays: Query<'w, 's, (&'static Display, Option<&'static DockPosition>)>,
    focus_markers: Query<'w, 's, Ref<'static, FocusedMarker>>,
    scrollings: Query<'w, 's, &'static Scrolling>,
    slides: Query<'w, 's, &'static CoverSlide>,
    pointer_follows: Query<'w, 's, (), With<PointerFollowsFocus>>,
    hold: Res<'w, FocusHold>,
    window_manager: Res<'w, WindowManager>,
    config: Res<'w, Config>,
}

impl ShowWorkspaceEnv<'_, '_> {
    /// Whether `window`, which is on no strip, is in view on `display` while
    /// that shows native Space `space`. The frame alone does not tell: a window
    /// of another Space keeps its own.
    fn floats_in_view(
        &self,
        window: Entity,
        space: WorkspaceId,
        display: Entity,
        windows: &Windows,
    ) -> bool {
        let here = self.displays.get(display).is_ok_and(|(display, _)| {
            windows
                .frame(window)
                .is_some_and(|frame| display.bounds().contains(frame.center()))
        });
        here && windows.get(window).is_some_and(|window| {
            self.window_manager
                .windows_in_workspace(space)
                .is_ok_and(|listed| listed.contains(&window.id()))
        })
    }

    /// Where strip `entity` at `position` would have come to rest, so that it
    /// comes back there: a swiped strip as [`scroll::headed_for`] has it, else
    /// the end of the move or slide it was in.
    fn headed_for(
        &self,
        entity: Entity,
        strip: &LayoutStrip,
        child: &ChildOf,
        position: Origin,
        moving: Option<&RepositionMarker>,
        windows: &Windows,
    ) -> Origin {
        let swiped = || {
            let scroll = self.scrollings.get(entity).ok()?;
            let (display, dock) = self.displays.get(child.parent()).ok()?;
            let views = (
                display.bounds(),
                display.actual_display_bounds(dock, &self.config),
            );
            scroll::headed_for(scroll, strip, windows, views, &self.config)
        };
        let slide = || self.slides.get(entity).ok()?.heading();
        swiped()
            .map(|x| position.with_x(x))
            .or_else(|| moving.map(|target| target.0))
            .or_else(slide)
            .unwrap_or(position)
    }
}

/// Parks the other strips of the Space, and returns whether one of them was
/// shown until now.
fn park_other_strips(
    workspace_id: WorkspaceId,
    activated: Entity,
    windows: &Windows,
    workspaces: &mut RestorableStrips,
    env: &ShowWorkspaceEnv,
    commands: &mut Commands,
) -> bool {
    let mut parked = false;
    let current_workspace = workspaces
        .iter_mut()
        .filter(|(entity, _, strip, ..)| strip.id() == workspace_id && *entity != activated);

    for (entity, mut position, strip, child, previous, moving, focus) in current_workspace {
        let Ok((active_display, _)) = env.displays.get(child.parent()) else {
            continue;
        };
        if previous.is_none() {
            parked = true;
            let focus = focus
                .seen(strip)
                .and_then(|window| Some((window, windows.layout_position(window)?.0.x)));
            let origin = env.headed_for(entity, strip, child, position.0, moving, windows);
            if let Ok(mut entity_commands) = commands.get_entity(entity) {
                entity_commands.try_insert(PreviousStripPosition { origin, focus });
            }
        }

        if let Ok(mut cmd) = commands.get_entity(entity) {
            cmd.try_remove::<Scrolling>()
                .try_remove::<RepositionMarker>()
                .try_remove::<ManualStripOffset>();
        }

        position.0 = active_display.bounds().max - PARKED_STRIP_SLIVER;
    }
    parked
}

/// Where a strip that was parked with `previous` comes back on its display.
fn shown_origin(
    previous: &PreviousStripPosition,
    exposed: Option<Entity>,
    child: &ChildOf,
    windows: &Windows,
    env: &ShowWorkspaceEnv,
) -> Origin {
    let Ok((display, dock)) = env.displays.get(child.parent()) else {
        return previous.origin;
    };
    let viewport = display.actual_display_bounds(dock, &env.config);
    previous.shown(exposed, viewport, windows)
}

/// Shows strip `shown` on a display that does not have the keyboard, and leaves
/// the keyboard where it is.
pub(crate) fn show_beside_the_keyboard(
    In(shown): In<Entity>,
    windows: Windows,
    mut workspaces: RestorableStrips,
    env: ShowWorkspaceEnv,
    mut commands: Commands,
) {
    let Ok(space) = workspaces.get(shown).map(|(_, _, strip, ..)| strip.id()) else {
        return;
    };
    park_other_strips(space, shown, &windows, &mut workspaces, &env, &mut commands);
    let Ok((_, mut position, strip, child, previous, _, focus)) = workspaces.get_mut(shown) else {
        return;
    };
    if let Some(previous) = previous {
        let exposed = focus
            .window(strip)
            .and_then(|window| previous.has_to_show(window, &windows));
        position.0 = shown_origin(previous, exposed, child, &windows, &env);
        spawn_snap_strip_guard(shown, &mut commands);
        if let Some(focus) = exposed {
            commands.ensure_visible_snap(focus, true);
        }
    }
    if let Ok(mut entity_commands) = commands.get_entity(shown) {
        entity_commands
            .try_remove::<PreviousStripPosition>()
            .try_insert(SelectedVirtualMarker);
    }
}

#[instrument(level = Level::DEBUG, skip_all)]
pub(crate) fn show_active_workspace(
    activated: Single<Entity, Added<ActiveWorkspaceMarker>>,
    windows: Windows,
    mut workspaces: RestorableStrips,
    env: ShowWorkspaceEnv,
    mut commands: Commands,
) {
    // A command that switched to this strip moves the pointer to the focus it
    // restores. `clear_pointer_follows_focus` drops the tag after this frame.
    let from_command = env.pointer_follows.contains(*activated);

    let Some(workspace_id) = workspaces
        .iter()
        .find_map(|(entity, _, strip, ..)| (entity == *activated).then_some(strip.id()))
    else {
        return;
    };

    // Hide other strips on the current workspace
    let switched = park_other_strips(
        workspace_id,
        *activated,
        &windows,
        &mut workspaces,
        &env,
        &mut commands,
    );

    let focused = windows.focused().map(|(_, entity)| entity);
    let several = workspaces
        .iter()
        .any(|(entity, _, strip, ..)| entity != *activated && strip.id() == workspace_id);
    let tiled = focused.is_some_and(|focused| {
        workspaces
            .iter()
            .any(|(_, _, strip, ..)| strip.contains(focused))
    });
    let Ok((_, mut position, strip, child, previous_position, _, desktop_focus)) =
        workspaces.get_mut(*activated)
    else {
        return;
    };
    debug!("showing virtual workspace {} ({})", strip.id(), *activated);

    // The user picked a floating window there before macOS showed the Space.
    let picked = !tiled && focused.is_some_and(|focused| env.hold.is_on(focused));
    if picked {
        // It keeps the focus.
    } else if switched && strip.is_empty() {
        commands.queue(focus_nothing);
    } else if several
        && strip.is_empty()
        && let Some(focused) = focused
        && (tiled || !env.floats_in_view(focused, workspace_id, child.parent(), &windows))
        && let Ok(mut entity_commands) = commands.get_entity(focused)
    {
        // The user came from another display or Space. macOS takes the keyboard
        // from that window by itself. A floating window in view can keep it.
        entity_commands.try_remove::<FocusedMarker>();
    }

    // If no previous strip position exists, then the workspace was not hidden.
    if let Some(previous) = previous_position {
        if let Ok(mut entity_commands) = commands.get_entity(*activated) {
            entity_commands.try_remove::<PreviousStripPosition>();
        }

        // A window of this strip already holding focus is what activated it in
        // the first place - a Cmd-Tab straight into one of its windows. The
        // remembered focus is a fallback for a plain workspace switch, so it
        // must not pull focus away from that window.
        let focused = focused.filter(|entity| strip.contains(*entity));

        // Only a focus that arrived with this activation gets the strip moved
        // for it. A window that held focus all along - switching back from an
        // empty workspace, say - keeps the offset the user left behind, even
        // if they had scrolled it out of sight.
        let arriving_focus = focused.filter(|entity| {
            env.focus_markers
                .get(*entity)
                .is_ok_and(|marker| marker.is_added())
        });

        // The same goes for a window that got the focus while the strip was
        // hidden, or that has another place in it now.
        let exposed = arriving_focus.or_else(|| {
            let window = focused.or_else(|| desktop_focus.window(strip))?;
            previous.has_to_show(window, &windows)
        });

        // The saved origin describes where the strip sat when it was parked,
        // which says nothing about such a window: it can easily land mostly
        // off-screen. Scroll the strip the minimum amount needed to expose it,
        // the same correction `ensure_visible_in_strip` makes - it cannot do it
        // here, because it skips a strip on the frame its
        // `ActiveWorkspaceMarker` is added.
        let origin = shown_origin(previous, exposed, child, &windows, &env);

        position.0 = origin;
        // The strip's own offset is fixed instantly, but member windows
        // (a lower stack member especially) can still need a correction
        // on a following tick that the ordinary offscreen/parking
        // heuristic in `position_layout_windows` won't recognize as
        // restore-driven, see `SnapStripMarker`.
        spawn_snap_strip_guard(*activated, &mut commands);

        // The layout of a strip that has just been unparked can still settle
        // over the next frames (widths recomputed, windows the workspace picked
        // up while it was hidden). Re-check the exposed window then:
        // `ensure_visible_in_strip` only scrolls if the slot it ends up in
        // really falls off an edge. That correction fires a tick after this one
        // (its own `is_added` guard skips the activation tick), so it must
        // snap: otherwise the strip (and everything in it) visibly slides on
        // top of the restore this function just did instantly.
        if let Some(focus_entity) = exposed {
            commands.ensure_visible_snap(focus_entity, true);
        }
        if focused.is_some() || picked {
            return;
        }

        // Focus on the previous window
        if let Some(focus) = desktop_focus.window(strip) {
            spawn_restore_focus_guard(focus, &mut commands);

            if from_command {
                commands.focus_entity_for_command(focus, true);
            } else {
                commands.focus_entity(focus, false);
            }
            commands.trigger(RaiseWindow {
                entity: focus,
                with_strip: true,
            });
        }
    }
}

/// Keeps one strip per desktop. A strip added with the Space and number of
/// another one merges with it, the active or selected strip first. Fullscreen
/// strips stay on their own.
pub(crate) fn merge_strips_of_one_desktop(mut set: MergeStrips, mut commands: Commands) {
    let added: HashSet<(WorkspaceId, u32)> = set
        .p0()
        .iter()
        .filter(|strip| !strip.is_fullscreen())
        .map(|strip| (strip.id(), strip.virtual_index))
        .collect();
    if added.is_empty() {
        return;
    }

    let mut strips = set.p1();
    for desktop in added {
        let mut rows = strips
            .iter_mut()
            .filter(|(_, strip, _, _, _)| {
                (strip.id(), strip.virtual_index) == desktop && !strip.is_fullscreen()
            })
            .collect::<Vec<_>>();
        rows.sort_by_key(|(entity, _, _, active, selected)| (!*active, !*selected, *entity));
        let Some(((_, kept, kept_position, _, _), others)) = rows.split_first_mut() else {
            continue;
        };
        if others.is_empty() {
            continue;
        }
        for (entity, strip, _, _, _) in others {
            warn!("Merging a second strip of desktop {desktop:?} into its first");
            kept.append_strip(strip);
            if let Ok(mut entity_commands) = commands.get_entity(*entity) {
                entity_commands.try_despawn();
            }
        }
        // The arriving windows may sit parked with their old strip, in a slot
        // that the merge leaves the same, so lay the whole strip out again.
        if let Some(position) = kept_position {
            position.set_changed();
        }
    }
}
