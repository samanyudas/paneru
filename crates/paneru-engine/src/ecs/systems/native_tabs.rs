use std::collections::HashSet;

use bevy::ecs::entity::{Entity, EntityHashMap};
use bevy::ecs::hierarchy::ChildOf;
use bevy::ecs::message::MessageReader;
use bevy::ecs::query::{Added, Has, With, Without};
use bevy::ecs::system::{Commands, Local, Populated, Query, Res, Single};
use bevy::math::IRect;
use tracing::{debug, error, trace};

use crate::config::Config;
use crate::ecs::layout::{Column, DisplayViewports, LayoutStrip, PARKED_STRIP_SLIVER};
use crate::ecs::{
    ActiveDisplayMarker, ActiveWorkspaceMarker, Bounds, FocusedMarker, MissionControlActive,
    Position, RepositionMarker, ResizeMarker, SpawnCommandsExt, SpawnWindowTrigger, Unmanaged,
};
use crate::events::Event;
use crate::manager::{Application, Display, Origin, Size, Window, WindowManager};
use crate::platform::WinID;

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
pub struct ColumnTopCandidate {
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

/// Whether a window frame sits clamped on an off-screen display sliver or the
/// bottom parked row, where unrelated same-size columns collide intentionally.
fn is_offscreen_sliver(
    position: Origin,
    bounds: Size,
    h_pad: i32,
    viewport: IRect,
    config: &Config,
) -> bool {
    let sliver = config.sliver_width();
    let (_, pad_right, _, pad_left) = config.edge_padding();
    let right_sliver_x = viewport.max.x - sliver + pad_right - h_pad;
    let left_sliver_max_x = viewport.min.x + sliver - pad_left + h_pad;
    let park_row = viewport.max.y - PARKED_STRIP_SLIVER;
    position.x >= right_sliver_x - 1
        || position.x + bounds.x <= left_sliver_max_x + 1
        || position.y >= park_row - 1
}

fn collect_onscreen_column_tops(
    strip: &LayoutStrip,
    windows: &SettledWindows,
    viewport: IRect,
    config: &Config,
) -> Vec<ColumnTopCandidate> {
    strip
        .columns()
        .filter_map(|column| {
            let is_single = matches!(column, Column::Single(_));
            let entity = column.top()?;
            let (_, window, Position(position), Bounds(bounds), child) =
                windows.get(entity).ok()?;
            if is_offscreen_sliver(
                *position,
                *bounds,
                window.horizontal_padding(),
                viewport,
                config,
            ) {
                return None;
            }
            Some(ColumnTopCandidate {
                entity,
                window_id: window.id(),
                position: *position,
                bounds: *bounds,
                app: child.parent(),
                is_single,
            })
        })
        .collect()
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
#[derive(bevy::ecs::system::SystemParam)]
pub struct NativeTabRegroupEnv<'w, 's> {
    apps: Query<'w, 's, &'static Application>,
    displays: DisplayViewports<'w, 's>,
    config: Res<'w, Config>,
    window_manager: Res<'w, WindowManager>,
    mission_control: Res<'w, MissionControlActive>,
}

/// Deliberately narrow. Two managed windows of one app share a frame exactly
/// only when they share a column, which is what this is repairing, and
/// [`app_shows_window`] is what tells a background tab from a window the user
/// can see.
pub fn regroup_stray_native_tabs(
    windows: SettledWindows,
    mut workspaces: Query<(
        &mut LayoutStrip,
        Option<&ChildOf>,
        Has<ActiveWorkspaceMarker>,
    )>,
    env: NativeTabRegroupEnv,
    mut last_snapshot: Local<Vec<ColumnTopCandidate>>,
    mut commands: Commands,
) {
    if env.mission_control.0 {
        return;
    }
    let Some((mut strip, parent)) = workspaces
        .iter_mut()
        .find_map(|(strip, parent, active)| active.then_some((strip, parent)))
    else {
        return;
    };
    let Some(viewport) = parent
        .and_then(|parent| env.displays.get(parent.parent()).ok())
        .map(|(display, dock)| display.actual_display_bounds(dock, &env.config))
    else {
        return;
    };

    // Column tops only: a window sharing a column is already grouped, and
    // stacked siblings never share a frame. Only a column of its own can be a
    // stray: pulling a window out of a stack or an existing tab group would
    // break a grouping the user set up.
    let candidates = collect_onscreen_column_tops(&strip, &windows, viewport, &env.config);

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

    let Some(on_screen) = env.window_manager.windows_on_screen() else {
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
                env.apps
                    .get(candidate.app)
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
        // A closing window whose AX element is already dead is not a background
        // native tab - folding it into an off-screen sibling parked at the same
        // sliver edge would disturb the strip right before despawn.
        if windows
            .get(hidden.entity)
            .is_ok_and(|(_, window, ..)| !window.is_alive())
        {
            continue;
        }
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

type TabCandidateWindows<'w, 's> = Query<
    'w,
    's,
    (
        Entity,
        &'static Window,
        &'static Position,
        &'static Bounds,
        &'static ChildOf,
        Has<FocusedMarker>,
    ),
>;

pub fn detect_tabbed_windows(
    created: Populated<(Entity, &Position, &Bounds, &ChildOf), Added<Window>>,
    windows: TabCandidateWindows,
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

    let mut on_screen: Option<Vec<WinID>> = None;
    let mut ax_windows: EntityHashMap<Vec<WinID>> = EntityHashMap::default();

    for (entity, Position(position), Bounds(bounds), child) in created {
        let Ok((app_entity, app)) = apps.get(child.parent()) else {
            continue;
        };

        // First find all the windows which have the same size and the same parent app.
        // .. and in the same workspace.
        let mut same_size = workspace_entities
            .iter()
            .filter_map(|e| windows.get(*e).ok())
            .filter(|(leader, _, _, Bounds(leader_bounds), child, _)| {
                *leader != entity
                    && child.parent() == app_entity
                    && leader_bounds.chebyshev_distance(*bounds) <= 1
            })
            .collect::<Vec<_>>();
        if same_size.is_empty() {
            continue;
        }

        let on_screen =
            on_screen.get_or_insert_with(|| window_manager.windows_on_screen().unwrap_or_default());
        let ax_window_ids = ax_windows
            .entry(app_entity)
            .or_insert_with(|| app.ax_window_ids());
        // A leader the app has stopped showing is the tab this one replaced.
        let hidden_leader = |leader_id| !app_shows_window(ax_window_ids, on_screen, leader_id);

        // Now check whether any of these found windows have the same position?
        let tabbed = same_size
            .iter()
            .find_map(
                |(leader, window, Position(leader_position), _, _, leader_focused)| {
                    // If the window has a positional match, it's tabbed! The hidden
                    // test belongs here rather than after the search: a group the
                    // app is already showing one member of would otherwise be
                    // picked and then rejected, hiding the sibling that matches.
                    (leader_position.chebyshev_distance(*position) <= 1
                        && hidden_leader(window.id()))
                    .then_some((*leader, window.id(), *leader_focused))
                },
            )
            .or_else(|| {
                // Otherwise if no windows were found by position, sort all the windows by distance
                // and then pick the one which is currently offscreen.
                // This heuristic relaxes the position matching, because the window is bumped into view.
                same_size.sort_by_key(|(_, _, Position(candidate_position), _, _, _)| {
                    position.x.abs_diff(candidate_position.x)
                });
                same_size.into_iter().find_map(
                    |(
                        leader,
                        window,
                        Position(leader_position),
                        Bounds(leader_bounds),
                        _,
                        leader_focused,
                    )| {
                        let offscreen = !display_bounds.contains(*leader_position)
                            || !display_bounds.contains(*leader_position + leader_bounds);
                        offscreen.then_some((leader, window.id(), leader_focused))
                    },
                )
            });

        if let Some((leader, leader_id, leader_focused)) = tabbed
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
                && (leader_focused || app.is_frontmost())
                && let Ok(mut entity_commands) = commands.get_entity(entity)
            {
                // The app already switched its native tab group from `leader`
                // to `entity`. Mirror the focus in ECS without sending a raw
                // SkyLight deactivate to the hidden sibling tab, which leaves
                // native-tabbed apps like Ghostty thinking the tab lost focus.
                entity_commands.try_insert(FocusedMarker);
            }
        }
    }
}

/// Listens for focus events for unknown window IDs and attempts to auto-discover
/// and manage them on the fly (e.g., when a user clicks an unmanaged tab or window).
/// Asks only the app that owns the window: each question blocks this frame
/// until the app answers, so asking every app lets any busy one freeze it.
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
