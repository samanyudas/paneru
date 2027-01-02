use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use bevy::app::AppExit;
use bevy::ecs::entity::Entity;
use bevy::ecs::hierarchy::ChildOf;
use bevy::ecs::message::{Message, MessageReader};
use bevy::ecs::query::{Added, Changed, Has, Or, With};
use bevy::ecs::resource::Resource;
use bevy::ecs::system::{Local, Query, Res, SystemParam};
use bevy::math::IRect;
use bevy::time::{Time, Virtual};
use objc2_core_graphics::CGDirectDisplayID;
use serde::{Deserialize, Serialize};
use tracing::{debug, error, info, warn};

use crate::config::Config;
use crate::ecs::display::DisplayReconcileState;
use crate::ecs::display_homes::DisplayHomes;
use crate::ecs::layout::{Before, Column, LayoutStrip, StackItem, ViewportAnchor, ViewportShare};
use crate::ecs::overview::Overview;
use crate::ecs::params::Windows;
use crate::ecs::restore::SessionRestore;
use crate::ecs::workspace::PreviousStripPosition;
use crate::ecs::workspace::desktops::DesktopFocus;
use crate::ecs::workspace::row::Row;
use crate::ecs::{
    ActiveDisplayMarker, ActiveWorkspaceMarker, DockPosition, Initializing, NativeFullscreenMarker,
    Position, SelectedVirtualMarker, Unmanaged,
};
use crate::manager::{Application, Display, Origin, WindowManager};
use crate::platform::{Pid, ProcessSerialNumber, WinID, WorkspaceId};
use crate::types::windowset::WindowSet;

pub const STATE_FILE_NAME: &str = "state.json";
const SUPPORTED_STATE_VERSION: u32 = 2;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Resource)]
pub struct PaneruState {
    pub version: u32,
    pub timestamp: u64,
    pub active_display_id: Option<CGDirectDisplayID>,
    #[serde(default)]
    pub displays: Vec<SavedDisplay>,
    pub workspaces: Vec<SavedWorkspace>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct SavedDisplay {
    pub display_id: CGDirectDisplayID,
    pub bounds: SavedRect,
    pub active: bool,
    pub workspace_ids: Vec<WorkspaceId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_uuid: Option<String>,
    /// The desktops and the full-screen windows of the display, in the order of
    /// its [`Row`]. An engine that does not know the field puts all windows of a
    /// Space on one desktop.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub row: Vec<SavedStop>,
}

impl SavedDisplay {
    /// Whether another display had its row, which is then in the rows of both.
    pub(crate) fn was_away(&self) -> bool {
        self.workspace_ids.is_empty() && !self.row.is_empty()
    }
}

/// One desktop or full-screen window in the row of a display.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct SavedStop {
    /// The strip of this desktop or window in the same file.
    #[serde(flatten)]
    pub strip: SavedStripKey,
    /// The display shows it. A display that is away shows it when it is back.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub shown: bool,
    /// Where a full-screen window goes when it leaves full screen.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub came_from: Option<SavedPlace>,
}

/// A column of a desktop.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct SavedPlace {
    pub desktop: SavedStripKey,
    pub column: usize,
}

/// Which strip of the file is meant.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct SavedStripKey {
    pub workspace_id: WorkspaceId,
    pub virtual_index: u32,
}

impl SavedStripKey {
    pub(crate) fn of(strip: &LayoutStrip) -> Self {
        Self {
            workspace_id: strip.id(),
            virtual_index: strip.virtual_index,
        }
    }
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct SavedRect {
    pub min_x: i32,
    pub min_y: i32,
    pub max_x: i32,
    pub max_y: i32,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct SavedWorkspace {
    pub workspace_id: WorkspaceId,
    pub display_id: Option<CGDirectDisplayID>,
    pub active_virtual_index: Option<u32>,
    pub strips: Vec<SavedStrip>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct SavedStrip {
    pub virtual_index: u32,
    pub columns: Vec<SavedColumn>,
    /// Where the row was scrolled. An engine that does not know the field
    /// shows the row from its first column.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub view: Option<SavedView>,
}

/// The window a row keeps in view, and where its column's left edge sits,
/// measured from the left edge of the row's display.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct SavedView {
    pub window_id: WinID,
    pub x: i32,
    /// The user has not seen the focus of the row, as when its window went to full
    /// screen. The row moves to show it when they come back.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub unseen: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub enum SavedColumn {
    Single(SavedWindow),
    Stack(Vec<SavedStackItem>),
    Tabs(Vec<SavedWindow>),
    Fullscreen(SavedWindow),
}

impl SavedColumn {
    pub fn windows(&self) -> impl Iterator<Item = &SavedWindow> {
        let (slice, stack) = match self {
            Self::Single(saved) | Self::Fullscreen(saved) => (std::slice::from_ref(saved), &[][..]),
            Self::Tabs(tabs) => (tabs.as_slice(), &[][..]),
            Self::Stack(items) => (&[][..], items.as_slice()),
        };
        slice
            .iter()
            .chain(stack.iter().flat_map(SavedStackItem::windows))
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub enum SavedStackItem {
    Single(SavedWindow),
    Tabs(Vec<SavedWindow>),
}

impl SavedStackItem {
    pub fn windows(&self) -> &[SavedWindow] {
        match self {
            Self::Single(saved) => std::slice::from_ref(saved),
            Self::Tabs(tabs) => tabs.as_slice(),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct SavedWindow {
    // Primary matching (stable across WM restarts)
    pub window_id: WinID,
    pub pid: Pid,
    pub psn: ProcessSerialNumber,

    // Heuristic matching (if IDs change or apps restarted)
    pub bundle_id: String,
    pub title: String,
    pub identifier: String,
    pub role: String,
    pub subrole: String,

    /// What the window returns to when it is restored, while it is
    /// maximized. On the top window of a maximized column only. An engine
    /// that does not know the field loads the window as a plain column.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub maximized: Option<SavedMaximize>,

    /// The window's width as a share of its strip viewport's width. Exit
    /// cleanup returns the window to its frame from before the engine
    /// started, so the next engine gives the window this width again. Not
    /// saved for a maximized or fullscreen window.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub width: Option<ViewportShare>,
}

/// A maximized window's size and place before it was maximized, as the
/// layout keeps it: lengths are shares of the strip viewport, so they carry
/// over to another display.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct SavedMaximize {
    pub width: ViewportShare,
    pub height: ViewportShare,
    pub anchor: ViewportAnchor,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stack: Option<SavedStackHome>,
}

/// The stack a maximized window left.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct SavedStackHome {
    /// The windows that stayed in the stack, top to bottom, by their
    /// `window_id` in the same file.
    pub mates: Vec<WinID>,
    /// The window's place among them.
    pub slot: usize,
}

/// Each strip with its display and whether its Space shows it, and where it is
/// scrolled: at its position while shown, or at its saved one while parked.
pub type SessionStrips<'w, 's> = Query<
    'w,
    's,
    (
        Option<&'static ChildOf>,
        &'static LayoutStrip,
        Has<SelectedVirtualMarker>,
        Option<&'static Position>,
        Option<&'static PreviousStripPosition>,
        &'static DesktopFocus,
        Option<&'static NativeFullscreenMarker>,
    ),
>;

/// Each display with whether it is the active one, and its row.
pub type SessionDisplays<'w, 's> = Query<
    'w,
    's,
    (
        &'static Display,
        Entity,
        Has<ActiveDisplayMarker>,
        &'static Row,
    ),
>;

/// Where the engine saves its session. The mock harness has none, so tests
/// never write the user's file, unless a test sets one.
#[derive(Clone, Debug, Resource)]
pub struct StateFile(pub PathBuf);

/// Saves the session now rather than at the next periodic save, after a
/// change a crash should not lose.
#[derive(Clone, Copy, Debug, Message)]
pub struct SaveSession;

// These wire-format types live in the shared `paneru_shared_types` crate;
// aliased here to the names the rest of the daemon already uses.
pub use crate::types::state::{
    ActiveState as PaneruActiveState, Frame, QueryState as PaneruQueryState, StateEvent,
    StateQueryKind, VirtualWorkspaceState as PaneruVirtualWorkspaceState,
    WindowState as PaneruWindowState,
};

/// Each tiled window's column in the strip and row within that column, both
/// zero-based. Tabs share their row; a stack's tab group is one row of it.
fn strip_positions(strip: &LayoutStrip) -> HashMap<Entity, (u32, u32)> {
    let mut positions = HashMap::new();
    for (column, windows) in (0u32..).zip(strip.columns()) {
        match windows {
            Column::Single(entity) | Column::Fullscreen(entity) => {
                positions.insert(*entity, (column, 0));
            }
            Column::Tabs(tabs) => {
                positions.extend(tabs.iter().map(|&entity| (entity, (column, 0))));
            }
            Column::Stack(items) => {
                for (row, item) in (0u32..).zip(items) {
                    positions.extend(item.window_iter().map(|entity| (entity, (column, row))));
                }
            }
            Column::Maximized(_) => {
                positions.extend(windows.window_iter().map(|entity| (entity, (column, 0))));
            }
        }
    }
    positions
}

/// Resolves which display a window frame is on and whether more than a sliver of
/// it is showing there. Returns `None` when the frame misses every display.
fn window_visibility(
    frame: IRect,
    displays: &Query<(&Display, Entity, Has<ActiveDisplayMarker>)>,
    sliver_width: i32,
) -> Option<(CGDirectDisplayID, bool)> {
    displays
        .iter()
        // Pick the display showing the largest slice of the window.
        .map(|(display, _, _)| {
            let overlap = frame.intersect(display.bounds());
            let (width, height) = (overlap.width().max(0), overlap.height().max(0));
            (display.id(), width, height)
        })
        .filter(|(_, width, height)| *width > 0 && *height > 0)
        .max_by_key(|(_, width, height)| i64::from(*width) * i64::from(*height))
        .map(|(display_id, width, height)| (display_id, width > sliver_width && height > 0))
}

impl From<IRect> for SavedRect {
    fn from(rect: IRect) -> Self {
        Self {
            min_x: rect.min.x,
            min_y: rect.min.y,
            max_x: rect.max.x,
            max_y: rect.max.y,
        }
    }
}

impl SavedMaximize {
    /// `before` as saved, with each stack mate known by its window id.
    fn of(before: &Before, windows: &Windows) -> Self {
        Self {
            width: before.width(),
            height: before.height(),
            anchor: before.anchor(),
            stack: before
                .stack_home()
                .map(|(mates, slot)| SavedStackHome {
                    mates: mates
                        .iter()
                        .filter_map(|&mate| windows.get(mate).map(|window| window.id()))
                        .collect(),
                    slot,
                })
                .filter(|home| !home.mates.is_empty()),
        }
    }

    /// What the window returns to, with each stack mate that `entity` finds
    /// by its saved window id. Without a mate it returns to a column of its
    /// own.
    pub(crate) fn before(&self, entity: impl Fn(WinID) -> Option<Entity>) -> Before {
        let before = Before::new(self.width, self.height, self.anchor);
        match &self.stack {
            Some(home) => before.with_stack_home(
                home.mates.iter().filter_map(|&mate| entity(mate)).collect(),
                home.slot,
            ),
            None => before,
        }
    }
}

impl SavedStop {
    pub(super) fn of(stop: Entity, strips: &SessionStrips) -> Option<Self> {
        let (_, strip, .., marker) = strips.get(stop).ok()?;
        let origin = marker.and_then(|marker| marker.origin.as_ref());
        let came_from = origin.and_then(|origin| {
            let (_, desktop, ..) = strips.get(origin.layout_strip).ok()?;
            Some(SavedPlace {
                desktop: SavedStripKey::of(desktop),
                column: origin.index,
            })
        });
        Some(Self {
            strip: SavedStripKey::of(strip),
            shown: false,
            came_from,
        })
    }
}

impl SavedView {
    /// The view of `strip` with its origin at `origin` on `display`. The
    /// window kept in view is the focused one, else the one a parked row
    /// returns to, else the one most on the display.
    fn of(
        strip: &LayoutStrip,
        origin: Origin,
        remembered: Option<Entity>,
        display: IRect,
        windows: &Windows,
    ) -> Option<Self> {
        let left = |entity| Some(origin.x + windows.layout_position(entity)?.0.x);
        let shown = |entity| {
            let left = left(entity)?;
            let right = left + windows.moving_frame(entity)?.width();
            Some(right.min(display.max.x) - left.max(display.min.x))
        };
        let focused = windows.focused().map(|(_, entity)| entity);
        let seen = [focused, remembered]
            .into_iter()
            .flatten()
            .find(|entity| strip.contains(*entity));
        let anchor = seen.or_else(|| {
            strip
                .columns()
                .filter_map(Column::top)
                .filter_map(|entity| Some((entity, shown(entity)?)))
                .max_by_key(|(_, shown)| *shown)
                .map(|(entity, _)| entity)
        })?;
        Some(Self {
            window_id: windows.get(anchor)?.id(),
            x: left(anchor)? - display.min.x,
            unseen: seen.is_none(),
        })
    }
}

/// Where the names and roles of the windows come from.
enum Names {
    /// From the apps, which can take long to answer.
    Apps,
    /// From the last save, so that no app has to answer. A window that it does
    /// not have is saved without them, and only its ID tells it.
    LastSave(HashMap<WinID, SavedWindow>),
}

impl SavedWindow {
    fn from_entity(
        entity: Entity,
        windows: &Windows,
        apps: &Query<&Application>,
        names: &Names,
    ) -> Option<Self> {
        let window = windows.get(entity)?;
        let app_entity = windows.parent_of(entity)?;
        let app = apps.get(app_entity).ok()?;

        let (window_id, pid) = (window.id(), window.pid().ok()?);
        let bundle_id = app.bundle_id().unwrap_or_default();
        let [title, identifier, role, subrole] = match names {
            Names::Apps => [
                window.title(),
                window.identifier(),
                window.role(),
                window.subrole(),
            ]
            .map(Result::unwrap_or_default),
            Names::LastSave(last) => last
                .get(&window_id)
                .filter(|last| last.hard_match(window_id, pid, &bundle_id))
                .map_or_else(Default::default, |last| {
                    [&last.title, &last.identifier, &last.role, &last.subrole].map(String::clone)
                }),
        };
        Some(Self {
            window_id,
            pid,
            psn: app.psn(),
            bundle_id,
            title,
            identifier,
            role,
            subrole,
            maximized: None,
            width: None,
        })
    }

    pub fn hard_match(&self, other_id: WinID, other_proc_id: Pid, other_bundle: &str) -> bool {
        // 1. Exact match (including bundle to avoid cross-app PID collisions in edge cases)
        self.window_id == other_id && self.pid == other_proc_id && self.bundle_id == other_bundle
    }
}

fn extract_saved_column(
    col: &Column,
    viewport_width: Option<i32>,
    windows: &Windows,
    apps: &Query<&Application>,
    names: &Names,
) -> Option<SavedColumn> {
    let tiled = |entity: Entity| {
        SavedWindow::from_entity(entity, windows, apps, names).map(|saved| SavedWindow {
            width: viewport_width
                .zip(windows.frame(entity))
                .map(|(viewport, frame)| ViewportShare::of(frame.width(), viewport)),
            ..saved
        })
    };
    match col {
        Column::Single(entity) => tiled(*entity).map(SavedColumn::Single),
        Column::Stack(items) => {
            let saved_items = items
                .iter()
                .filter_map(|item| match item {
                    StackItem::Single(entity) => tiled(*entity).map(SavedStackItem::Single),
                    StackItem::Tabs(tabs) => {
                        let saved_tabs: Vec<_> = tabs.iter().filter_map(|&e| tiled(e)).collect();
                        (!saved_tabs.is_empty()).then_some(SavedStackItem::Tabs(saved_tabs))
                    }
                })
                .collect::<Vec<_>>();
            (!saved_items.is_empty()).then_some(SavedColumn::Stack(saved_items))
        }
        Column::Tabs(tabs) => {
            let saved_tabs: Vec<_> = tabs.iter().filter_map(|&e| tiled(e)).collect();
            (!saved_tabs.is_empty()).then_some(SavedColumn::Tabs(saved_tabs))
        }
        Column::Fullscreen(entity) => {
            SavedWindow::from_entity(*entity, windows, apps, names).map(SavedColumn::Fullscreen)
        }
        Column::Maximized(maximized) => {
            let mut saved: Vec<_> = col
                .window_iter()
                .filter_map(|e| SavedWindow::from_entity(e, windows, apps, names))
                .collect();
            if let Some(top) = saved.first_mut() {
                top.maximized = Some(SavedMaximize::of(maximized.before(), windows));
            }
            match <[SavedWindow; 1]>::try_from(saved) {
                Ok([window]) => Some(SavedColumn::Single(window)),
                Err(tabs) if tabs.is_empty() => None,
                Err(tabs) => Some(SavedColumn::Tabs(tabs)),
            }
        }
    }
}

impl PaneruState {
    #[must_use]
    pub fn extract(
        workspaces: &SessionStrips,
        displays: &SessionDisplays,
        docks: &Query<&DockPosition>,
        config: &Config,
        windows: &Windows,
        apps: &Query<&Application>,
    ) -> Self {
        Self::extract_with(
            workspaces,
            displays,
            docks,
            config,
            windows,
            apps,
            &Names::Apps,
        )
    }

    fn extract_with(
        workspaces: &SessionStrips,
        displays: &SessionDisplays,
        docks: &Query<&DockPosition>,
        config: &Config,
        windows: &Windows,
        apps: &Query<&Application>,
        names: &Names,
    ) -> Self {
        let mut display_entity_ids = HashMap::new();
        let mut display_workspace_ids: HashMap<Entity, Vec<WorkspaceId>> = HashMap::new();
        let mut workspace_map: HashMap<WorkspaceId, SavedWorkspaceBuilder> = HashMap::new();
        let active_display_id = displays
            .iter()
            .find(|(_, _, active, _)| *active)
            .map(|(display, ..)| display.id());

        for (display, entity, ..) in displays {
            display_entity_ids.insert(entity, display.id());
            display_workspace_ids.insert(entity, Vec::new());
        }

        for (child, strip, selected, position, parked, focus, _) in workspaces {
            let display_entity = child.map(ChildOf::parent);
            let display_id =
                display_entity.and_then(|entity| display_entity_ids.get(&entity).copied());
            if let Some(entity) = display_entity
                && let Some(workspace_ids) = display_workspace_ids.get_mut(&entity)
                && !workspace_ids.contains(&strip.id())
            {
                workspace_ids.push(strip.id());
            }

            let viewport = display_entity
                .and_then(|entity| displays.get(entity).ok())
                .map(|(display, entity, ..)| {
                    display.actual_display_bounds(docks.get(entity).ok(), config)
                });
            let viewport_width = viewport.map(|viewport| viewport.width());
            let saved_columns = strip
                .columns()
                .filter_map(|col| extract_saved_column(col, viewport_width, windows, apps, names))
                .collect();

            let workspace =
                workspace_map
                    .entry(strip.id())
                    .or_insert_with(|| SavedWorkspaceBuilder {
                        display_id,
                        active_virtual_index: None,
                        strips: Vec::new(),
                    });
            if workspace.display_id.is_none() {
                workspace.display_id = display_id;
            }
            if selected {
                workspace.active_virtual_index = Some(strip.virtual_index);
            }
            let view = display_entity
                .and_then(|entity| displays.get(entity).ok())
                .and_then(|(display, ..)| {
                    let (origin, remembered) = match parked {
                        Some(previous) => {
                            let window = focus.window(strip);
                            let exposed = window.and_then(|it| previous.has_to_show(it, windows));
                            (previous.shown(exposed, viewport?, windows), window)
                        }
                        None => (position?.0, focus.seen(strip)),
                    };
                    SavedView::of(strip, origin, remembered, display.bounds(), windows)
                });
            workspace.strips.push(SavedStrip {
                virtual_index: strip.virtual_index,
                columns: saved_columns,
                view,
            });
        }

        let mut saved_spaces = workspace_map
            .into_iter()
            .map(|(workspace_id, mut workspace)| {
                workspace.strips.sort_by_key(|s| s.virtual_index);
                SavedWorkspace {
                    workspace_id,
                    display_id: workspace.display_id,
                    active_virtual_index: workspace.active_virtual_index,
                    strips: workspace.strips,
                }
            })
            .collect::<Vec<_>>();
        saved_spaces.sort_by_key(|space| space.workspace_id);
        let displays = displays
            .iter()
            .map(|(display, entity, active, row)| SavedDisplay {
                display_id: display.id(),
                bounds: display.bounds().into(),
                active,
                workspace_ids: display_workspace_ids.remove(&entity).unwrap_or_default(),
                display_uuid: display.uuid().map(str::to_owned),
                row: row
                    .strips()
                    .iter()
                    .filter_map(|&stop| SavedStop::of(stop, workspaces))
                    .collect(),
            })
            .collect();

        Self {
            version: SUPPORTED_STATE_VERSION,
            timestamp: now_timestamp(),
            active_display_id,
            displays,
            workspaces: saved_spaces,
        }
    }

    /// Whether `other` differs only in when it was saved.
    fn has_same_desktops(&self, other: &Self) -> bool {
        let timestamp = self.timestamp;
        let other = Self {
            timestamp,
            ..other.clone()
        };
        *self == other
    }

    pub fn save_to_file(&self, path: &Path) -> Result<(), std::io::Error> {
        crate::util::write_json_atomic(path, self)
    }

    pub fn load_from_file(path: &Path) -> Option<Self> {
        let data = fs::read_to_string(path).ok()?;
        let state: Self = serde_json::from_str(&data).ok()?;
        (state.version == SUPPORTED_STATE_VERSION).then_some(state)
    }

    pub fn default_state_file_path() -> PathBuf {
        crate::util::xdg_state_file(STATE_FILE_NAME)
    }

    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub fn find_match(
        &self,
        window_id: WinID,
        pid: Pid,
        bundle_id: &str,
    ) -> Option<(WorkspaceId, u32, usize, SavedWindow)> {
        for workspace in &self.workspaces {
            for strip in &workspace.strips {
                for (col_idx, column) in strip.columns.iter().enumerate() {
                    if let Some(matched) = column
                        .windows()
                        .find(|sw| sw.hard_match(window_id, pid, bundle_id))
                    {
                        return Some((
                            workspace.workspace_id,
                            strip.virtual_index,
                            col_idx,
                            matched.clone(),
                        ));
                    }
                }
            }
        }
        None
    }
}

#[derive(Default)]
struct SavedWorkspaceBuilder {
    display_id: Option<CGDirectDisplayID>,
    active_virtual_index: Option<u32>,
    strips: Vec<SavedStrip>,
}

/// The world access [`QueryState::extract`] needs, bundled so callers (the
/// socket query handler, the embedded Lua runtime) take one parameter instead
/// of six.
#[derive(SystemParam)]
pub struct QueryStateParams<'w, 's> {
    workspaces: Query<
        'w,
        's,
        (
            &'static ChildOf,
            &'static LayoutStrip,
            Has<ActiveWorkspaceMarker>,
            Has<SelectedVirtualMarker>,
        ),
    >,
    displays: Query<'w, 's, (&'static Display, Entity, Has<ActiveDisplayMarker>)>,
    windows: Windows<'w, 's>,
    apps: Query<'w, 's, &'static Application>,
    window_manager: Res<'w, WindowManager>,
    config: Res<'w, Config>,
    focus_history: Option<Res<'w, crate::ecs::focus::FocusHistory>>,
    overrides: Option<Res<'w, crate::ecs::tile_overrides::TileOverrides>>,
    manual_overrides: Query<'w, 's, &'static crate::ecs::ManualPlacementOverride>,
    previous_strips: Query<'w, 's, &'static crate::ecs::PreviousManagedStrip>,
    overview: Option<Res<'w, Overview>>,
}

impl QueryStateParams<'_, '_> {
    /// The window queries backing the extract, for callers that also need to
    /// look a window up directly rather than through the state document.
    pub fn windows(&self) -> &Windows<'_, '_> {
        &self.windows
    }

    /// Builds the state document from the current world.
    pub fn extract(&self) -> PaneruQueryState {
        extract_query_state(self)
    }

    /// Reads the layout as the tree a script transforms. Unlike
    /// [`QueryStateParams::extract`], which flattens each workspace into a list
    /// of windows, this keeps the strip's column structure - needed for
    /// `ws:swap`, `ws:east`, `ws:stack` and friends to know what is beside what.
    pub fn extract_window_set(&self) -> WindowSet {
        use crate::types::windowset::{ColumnSet, DisplaySet, WorkspaceSet};

        let focused_entity = self.windows.focused().map(|(_, entity)| entity);
        let sliver_width = self.config.sliver_width();
        let active_workspace_id = self
            .workspaces
            .iter()
            .find_map(|(_, strip, active, _)| active.then_some(strip.id()));

        // Group the workspace strips by the display entity that owns them, so
        // each display can be built with its own workspaces in one pass.
        let has_floating = has_floating_windows(&self.windows);
        let mut strips_by_display: HashMap<Entity, Vec<WorkspaceSet>> = HashMap::new();
        for (child, strip, active_workspace, selected_workspace) in self.workspaces {
            // Only ask for floating windows on a workspace that's actually
            // showing, since this read goes out to the window server.
            let query_space =
                active_workspace || selected_workspace && active_workspace_id != Some(strip.id());
            let floating_entities = untracked_floating_in_space(
                &self.window_manager,
                strip.id(),
                has_floating && query_space,
            );

            // A window stays tracked by the strip after it's floated (so it can
            // be re-tiled later), so it's the `Floating` marker — not strip
            // membership — that decides whether it goes in `columns` or `floating`.
            let mut floating = Vec::new();
            let mut columns: Vec<ColumnSet> = Vec::new();
            for column in strip.columns() {
                let mut tiled = Vec::new();
                for entity in column.window_iter() {
                    let Some(mut record) = self.window_record(entity, focused_entity, sliver_width)
                    else {
                        continue;
                    };
                    record.presence.visible &= selected_workspace || record.floating;
                    if record.floating {
                        floating.push(record);
                    } else {
                        tiled.push(record);
                    }
                }
                if tiled.is_empty() {
                    continue;
                }
                let width_ratio = column
                    .window_iter()
                    .find_map(|entity| self.windows.width_ratio(entity))
                    .unwrap_or(1.0);
                let selected = column
                    .top()
                    .and_then(|top| self.windows.get(top).map(|window| window.id()))
                    .and_then(|id| tiled.iter().position(|window| window.id == id))
                    .unwrap_or(0);
                columns.push(ColumnSet {
                    kind: column_kind(column),
                    width_ratio,
                    selected,
                    windows: std::sync::Arc::new(tiled),
                });
            }

            // Floating windows the strip never knew about.
            floating.extend(
                floating_entities
                    .into_iter()
                    .filter_map(|window_id| {
                        let (_, entity) = self.windows.find(window_id)?;
                        let (_, _, unmanaged) = self.windows.get_managed(entity)?;
                        (matches!(unmanaged, Some(Unmanaged::Floating)) && !strip.contains(entity))
                            .then_some(entity)
                    })
                    .filter_map(|entity| self.window_record(entity, focused_entity, sliver_width)),
            );

            strips_by_display
                .entry(child.parent())
                .or_default()
                .push(WorkspaceSet {
                    number: strip.virtual_index + 1,
                    native_id: strip.id(),
                    active: active_workspace,
                    columns: std::sync::Arc::new(columns),
                    floating: std::sync::Arc::new(floating),
                });
        }

        let displays = self
            .displays
            .iter()
            .map(|(display, entity, active)| {
                let bounds = display.bounds();
                let mut workspaces = strips_by_display.remove(&entity).unwrap_or_default();
                workspaces.sort_by_key(|workspace| workspace.number);
                DisplaySet {
                    id: display.id(),
                    frame: Frame {
                        x: bounds.min.x,
                        y: bounds.min.y,
                        width: bounds.width(),
                        height: bounds.height(),
                    },
                    active,
                    workspaces: std::sync::Arc::new(workspaces),
                }
            })
            .collect();

        let focused = focused_entity
            .and_then(|entity| self.windows.get(entity))
            .map(|window| window.id());
        WindowSet::new(displays, focused)
    }

    /// One window, as a script sees it. `None` for an entity that is no longer
    /// a window we know anything about.
    fn window_record(
        &self,
        entity: Entity,
        focused: Option<Entity>,
        sliver_width: i32,
    ) -> Option<crate::types::windowset::WindowRec> {
        let (window, _, unmanaged) = self.windows.get_managed(entity)?;
        let app_entity = self.windows.parent_of(entity)?;
        let app = self.apps.get(app_entity).ok()?;
        let frame = self.windows.frame(entity);
        // Minimized and hidden windows are never on screen, whatever their last
        // known frame says.
        let hidden = matches!(unmanaged, Some(Unmanaged::Minimized | Unmanaged::Hidden));
        let visible = frame
            .and_then(|frame| window_visibility(frame, &self.displays, sliver_width))
            .is_some_and(|(_, visible)| visible && !hidden);

        Some(crate::types::windowset::WindowRec {
            id: window.id(),
            app_name: app.name().to_string(),
            bundle_id: app.bundle_id().unwrap_or_default(),
            title: window.title().unwrap_or_default(),
            role: window.role().ok(),
            subrole: window.subrole().ok(),
            frame: frame.map(|frame| Frame {
                x: frame.min.x,
                y: frame.min.y,
                width: frame.width(),
                height: frame.height(),
            }),
            floating: matches!(unmanaged, Some(Unmanaged::Floating)),
            managed: unmanaged.is_none(),
            presence: crate::types::state::WindowPresence {
                visible,
                focused: focused == Some(entity),
            },
        })
    }
}

fn has_floating_windows(windows: &Windows) -> bool {
    windows.iter().any(|(_, entity)| {
        matches!(
            windows.get_managed(entity),
            Some((_, _, Some(Unmanaged::Floating)))
        )
    })
}

fn untracked_floating_in_space(
    window_manager: &WindowManager,
    workspace_id: WorkspaceId,
    should_query: bool,
) -> Vec<WinID> {
    if !should_query {
        return Vec::new();
    }
    window_manager
        .windows_in_workspace(workspace_id)
        .inspect_err(|err| {
            debug!("unable to query windows on workspace {workspace_id}: {err}");
        })
        .unwrap_or_default()
}

/// How a layout column arranges its windows, in the vocabulary a script sees.
fn column_kind(column: &Column) -> crate::types::windowset::ColumnKind {
    use crate::types::windowset::ColumnKind;
    match column {
        Column::Maximized(_) if column.window_iter().nth(1).is_some() => ColumnKind::Tabs,
        Column::Single(_) | Column::Maximized(_) => ColumnKind::Single,
        Column::Stack(_) => ColumnKind::Stack,
        Column::Tabs(_) => ColumnKind::Tabs,
        Column::Fullscreen(_) => ColumnKind::Fullscreen,
    }
}

fn build_query_window_state(
    params: &QueryStateParams,
    (display, strip, shown): (Entity, &LayoutStrip, bool),
    positions: &HashMap<Entity, (u32, u32)>,
    active_in_columns: &bevy::ecs::entity::EntityHashSet,
    focused_entity: Option<Entity>,
    entity: Entity,
) -> Option<PaneruWindowState> {
    let (window, _, unmanaged) = params.windows.get_managed(entity)?;
    let app_entity = params.windows.parent_of(entity)?;
    let app = params.apps.get(app_entity).ok()?;
    let bundle_id = app.bundle_id().unwrap_or_default();
    let app_name = app.name().to_string();
    let title = window.title().unwrap_or_default();
    let frame = params.windows.frame(entity);
    // Minimized and hidden windows are never on screen, whatever
    // their last known frame says. Nor are those of a hidden desktop, which
    // belong to its display wherever they are parked.
    let hidden = matches!(unmanaged, Some(Unmanaged::Minimized | Unmanaged::Hidden));
    let visibility = if shown || matches!(unmanaged, Some(Unmanaged::Floating)) {
        frame
            .and_then(|frame| {
                window_visibility(frame, &params.displays, params.config.sliver_width())
            })
            .map(|(display_id, visible)| (display_id, visible && !hidden))
    } else {
        (params.displays.get(display).ok()).map(|(display, ..)| (display.id(), false))
    };
    let (column, row) = positions
        .get(&entity)
        .map_or((None, None), |&(column, row)| (Some(column), Some(row)));
    let auto_floats = !window.is_resizable()
        || window.is_above_ordinary_windows()
        || (bundle_id == "com.apple.finder" && window.is_mounted_disk_image());
    let manual_override = params.manual_overrides.contains(entity)
        || params
            .overrides
            .as_deref()
            .is_some_and(|overrides| overrides.has_override(window, app));
    Some(PaneruWindowState {
        window_id: window.id(),
        bundle_id,
        app_name,
        title,
        role: window.role().ok(),
        subrole: window.subrole().ok(),
        presence: crate::types::state::WindowPresence {
            focused: focused_entity == Some(entity),
            visible: visibility.is_some_and(|(_, visible)| visible),
        },
        floating: matches!(unmanaged, Some(Unmanaged::Floating)),
        minimized: matches!(unmanaged, Some(Unmanaged::Minimized)),
        display_id: visibility.map(|(display_id, _)| display_id),
        frame: frame.map(|frame| Frame {
            x: frame.min.x,
            y: frame.min.y,
            width: frame.width(),
            height: frame.height(),
        }),
        column,
        row,
        tabbed: strip.is_full_height_stack(entity, &params.config),
        column_active: column.map(|_| active_in_columns.contains(&entity)),
        auto_floats: Some(auto_floats),
        manual_override: Some(manual_override),
        width_share: strip
            .contains(entity)
            .then(|| params.windows.width_ratio(entity))
            .flatten()
            .filter(|share| share.is_finite() && *share > 0.0),
    })
}

fn active_in_columns(
    strip: &LayoutStrip,
    focused_entity: Option<Entity>,
    focus_history: Option<&crate::ecs::focus::FocusHistory>,
) -> bevy::ecs::entity::EntityHashSet {
    strip
        .columns()
        .filter_map(|column| {
            focused_entity
                .filter(|entity| column.position_of(*entity).is_some())
                .or_else(|| focus_history.and_then(|history| history.last_focused_in(column)))
                .or_else(|| column.top())
        })
        .collect()
}

/// Builds the query/subscribe state document from the ECS world.
fn extract_query_state(params: &QueryStateParams) -> PaneruQueryState {
    let focused_entity = params.windows.focused().map(|(_, entity)| entity);

    let active_display = params
        .displays
        .iter()
        .find_map(|(display, entity, active)| active.then_some((display.id(), entity)));
    let active_workspace_id = params
        .workspaces
        .iter()
        .find_map(|(_, strip, active, _)| active.then_some(strip.id()));

    let mut virtual_workspaces = Vec::new();
    let mut spaces: HashMap<WorkspaceId, (u32, Option<CGDirectDisplayID>)> = HashMap::new();
    let mut active = PaneruActiveState {
        display_id: active_display.map(|(display_id, _)| display_id),
        ..PaneruActiveState::default()
    };

    let has_floating = has_floating_windows(&params.windows);
    let minimized_by_strip = collect_minimized_by_strip(params);
    for (child, strip, active_workspace, selected_workspace) in &params.workspaces {
        let positions = strip_positions(strip);
        let active_in_columns =
            active_in_columns(strip, focused_entity, params.focus_history.as_deref());
        let query_space =
            active_workspace || selected_workspace && active_workspace_id != Some(strip.id());
        let floating = untracked_floating_in_space(
            &params.window_manager,
            strip.id(),
            has_floating && query_space,
        )
        .into_iter()
        .filter_map(|window_id| {
            let (_, entity) = params.windows.find(window_id)?;
            let (_, _, unmanaged) = params.windows.get_managed(entity)?;
            (matches!(unmanaged, Some(Unmanaged::Floating)) && !strip.contains(entity))
                .then_some(entity)
        });
        let minimized = minimized_by_strip
            .get(&(strip.id(), strip.virtual_index))
            .map_or(&[][..], Vec::as_slice)
            .iter()
            .copied()
            .filter(|entity| !strip.contains(*entity));
        let row_windows = strip
            .window_iter()
            .chain(floating)
            .chain(minimized)
            .filter_map(|entity| {
                build_query_window_state(
                    params,
                    (child.parent(), strip, selected_workspace),
                    &positions,
                    &active_in_columns,
                    focused_entity,
                    entity,
                )
            })
            .collect::<Vec<_>>();

        let number = strip.virtual_index + 1;
        let display = params.displays.get(child.parent()).ok();
        let display_id = display.map(|(display, ..)| display.id());
        spaces
            .entry(strip.id())
            .and_modify(|(max, _)| *max = (*max).max(number))
            .or_insert((number, display_id));
        if active_workspace {
            active.native_workspace_id = Some(strip.id());
            active.virtual_workspace_number = Some(number);
        }

        if active_workspace
            && let Some(window) = row_windows.iter().find(|window| window.presence.focused)
        {
            active.focused_window_id = Some(window.window_id);
            active.focused_bundle_id = Some(window.bundle_id.clone());
            active.focused_app_name = Some(window.app_name.clone());
            active.focused_window_title = Some(window.title.clone());
        }

        virtual_workspaces.push(PaneruVirtualWorkspaceState {
            number,
            native_workspace_id: strip.id(),
            display_id,
            active: active_workspace,
            shown: query_space,
            windows: row_windows,
        });

        if active_workspace
            && let Some((display_id, display_entity)) = active_display
            && child.parent() == display_entity
        {
            active.display_id = Some(display_id);
        }
    }

    fill_missing_virtual_workspaces(&mut virtual_workspaces, spaces);
    virtual_workspaces.sort_by_key(|workspace| (workspace.native_workspace_id, workspace.number));

    PaneruQueryState {
        version: 1,
        timestamp: now_timestamp(),
        overview_open: params.overview.as_deref().is_some_and(Overview::is_open),
        active,
        virtual_workspaces,
    }
}

fn fill_missing_virtual_workspaces(
    virtual_workspaces: &mut Vec<PaneruVirtualWorkspaceState>,
    spaces: HashMap<WorkspaceId, (u32, Option<CGDirectDisplayID>)>,
) {
    let present_numbers = virtual_workspaces
        .iter()
        .map(|workspace| (workspace.native_workspace_id, workspace.number))
        .collect::<HashSet<_>>();
    for (workspace_id, (max_number, display_id)) in spaces {
        for number in 1..=max_number {
            if !present_numbers.contains(&(workspace_id, number)) {
                virtual_workspaces.push(PaneruVirtualWorkspaceState {
                    number,
                    native_workspace_id: workspace_id,
                    display_id,
                    active: false,
                    shown: false,
                    windows: Vec::new(),
                });
            }
        }
    }
}

type StripKey = (WorkspaceId, u32);
type MinimizedEntry = (usize, WinID, Entity);

/// Groups non-hidden minimized windows by the workspace strip they belong to:
/// their `PreviousManagedStrip` when that strip still exists, otherwise the
/// active workspace (or the first workspace if none is active).
fn collect_minimized_by_strip(params: &QueryStateParams) -> HashMap<StripKey, Vec<Entity>> {
    let mut strip_keys: HashSet<StripKey> = HashSet::new();
    let mut active_key = None;
    let mut first_key = None;
    for (_, strip, active, _) in &params.workspaces {
        let key = (strip.id(), strip.virtual_index);
        strip_keys.insert(key);
        if active {
            active_key = Some(key);
        }
        first_key = match first_key {
            Some(existing) if existing <= key => Some(existing),
            _ => Some(key),
        };
    }
    let Some(fallback_key) = active_key.or(first_key) else {
        return HashMap::new();
    };

    let mut grouped: HashMap<StripKey, Vec<MinimizedEntry>> = HashMap::new();
    for (window, entity) in params.windows.iter() {
        let Some((_, _, Some(Unmanaged::Minimized))) = params.windows.get_managed(entity) else {
            continue;
        };
        let is_app_hidden = params
            .windows
            .parent_of(entity)
            .and_then(|app| params.apps.get(app).ok())
            .is_some_and(|app| app.is_hidden());
        if is_app_hidden {
            continue;
        }
        let previous = params.previous_strips.get(entity).ok();
        let target_key = previous
            .map(|prev| (prev.workspace_id, prev.virtual_index))
            .filter(|key| strip_keys.contains(key))
            .unwrap_or(fallback_key);
        let sort_index = previous.map_or(usize::MAX, |prev| prev.index);
        grouped
            .entry(target_key)
            .or_default()
            .push((sort_index, window.id(), entity));
    }

    grouped
        .into_iter()
        .map(|(key, mut entries)| {
            entries.sort_by_key(|&(index, window_id, _)| (index, window_id));
            (
                key,
                entries.into_iter().map(|(_, _, entity)| entity).collect(),
            )
        })
        .collect()
}

fn now_timestamp() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

#[derive(SystemParam)]
pub struct SessionSaveEnv<'w, 's> {
    file: Option<Res<'w, StateFile>>,
    workspaces: SessionStrips<'w, 's>,
    displays: SessionDisplays<'w, 's>,
    docks: Query<'w, 's, &'static DockPosition>,
    config: Res<'w, Config>,
    windows: Windows<'w, 's>,
    apps: Query<'w, 's, &'static Application>,
    window_manager: Res<'w, WindowManager>,
    homes: Res<'w, DisplayHomes>,
    reconciling: Option<Res<'w, DisplayReconcileState>>,
    session: Option<Res<'w, SessionRestore>>,
}

impl SessionSaveEnv<'_, '_> {
    /// Whether windows are on their way to their desktops: the engine has just
    /// started, or displays come or go. The file from before that stays.
    fn is_unsettled(&self) -> bool {
        let session = self.session.as_ref();
        let reconciling = self.reconciling.as_ref();
        session.is_some_and(|session| session.in_grace())
            || reconciling.is_some_and(|displays| displays.is_reconciling())
    }

    fn extract(&self, names: &Names) -> PaneruState {
        let mut state = PaneruState::extract_with(
            &self.workspaces,
            &self.displays,
            &self.docks,
            &self.config,
            &self.windows,
            &self.apps,
            names,
        );
        for display in &mut state.displays {
            let space = self.window_manager.active_display_space(display.display_id);
            let Some(space) = space.ok().and_then(|shown| {
                let mut spaces = state.workspaces.iter();
                spaces.find(|space| space.workspace_id == shown)
            }) else {
                continue;
            };
            for stop in &mut display.row {
                stop.shown = stop.strip.workspace_id == space.workspace_id
                    && Some(stop.strip.virtual_index) == space.active_virtual_index;
            }
        }
        state.displays.extend(self.homes.away(&self.workspaces));
        state
    }
}

pub fn periodic_state_save(env: SessionSaveEnv) {
    let Some(StateFile(path)) = env.file.as_deref() else {
        return;
    };
    if env.is_unsettled() {
        return;
    }
    let state = env.extract(&Names::Apps);
    if let Err(e) = state.save_to_file(path) {
        warn!("Failed to save state: {e}");
    } else {
        debug!("State saved to {}", path.display());
    }
}

/// How long the desktops stay the same before they are saved.
const QUIET: Duration = Duration::from_secs(1);
/// How long a change waits at most, such as while the user scrolls.
const LONGEST_WAIT: Duration = Duration::from_secs(5);

/// What the user can change in the desktops: their windows, their places in the
/// row, which one is in view, and the focus and the scroll place of each.
type ChangedDesktops<'w, 's> = Query<
    'w,
    's,
    (),
    Or<(
        Changed<Row>,
        Changed<LayoutStrip>,
        Changed<DesktopFocus>,
        Added<SelectedVirtualMarker>,
        (Changed<Position>, With<LayoutStrip>),
    )>,
>;

/// When to save a change, and how long it has waited.
#[derive(Default)]
pub(super) struct Unsaved {
    since: Option<Duration>,
    quiet_from: Duration,
}

/// Saves the desktops soon after they change, so that the next start has them
/// after a crash or a yield, too. It asks no app, see [`Names::LastSave`].
///
/// A file from before a display change or before a start stays as it is until
/// the engine has put the windows in their places.
pub(super) fn save_soon(
    changed: ChangedDesktops,
    time: Res<Time<Virtual>>,
    env: SessionSaveEnv,
    mut unsaved: Local<Unsaved>,
) {
    let now = time.elapsed();
    if !changed.is_empty() {
        unsaved.since.get_or_insert(now);
        unsaved.quiet_from = now;
    }
    let Some(since) = unsaved.since else {
        return;
    };
    let due = now >= unsaved.quiet_from + QUIET || now >= since + LONGEST_WAIT;
    let Some(StateFile(path)) = env.file.as_deref().filter(|_| due) else {
        return;
    };
    if env.is_unsettled() {
        return;
    }
    unsaved.since = None;
    let last = PaneruState::load_from_file(path);
    let names = last
        .iter()
        .flat_map(|last| &last.workspaces)
        .flat_map(|space| &space.strips)
        .flat_map(|strip| &strip.columns)
        .flat_map(SavedColumn::windows)
        .map(|window| (window.window_id, window.clone()))
        .collect();
    let state = env.extract(&Names::LastSave(names));
    if last.is_some_and(|last| last.has_same_desktops(&state)) {
        return;
    }
    if let Err(e) = state.save_to_file(path) {
        warn!("Failed to save the desktops: {e}");
    }
}

pub fn cleanup_on_exit(
    mut exit_events: MessageReader<AppExit>,
    initializing: Option<Res<Initializing>>,
    conflict: Option<Res<crate::ecs::conflict::WindowConflictGuard>>,
    env: SessionSaveEnv,
) {
    let (saw_exit, saw_conflict) =
        exit_events
            .read()
            .fold((false, false), |(_, conflict), exit| {
                (
                    true,
                    conflict
                        || *exit == AppExit::from_code(crate::manager::WINDOW_CONFLICT_EXIT_CODE),
                )
            });
    if !saw_exit {
        return;
    }
    if conflict
        .as_deref()
        .is_some_and(crate::ecs::conflict::WindowConflictGuard::is_tripped)
        || saw_conflict
    {
        info!("Exiting after external window conflict, keeping the saved session");
        return;
    }
    if initializing.is_some() {
        // Startup has not placed the windows it is still discovering, so this
        // layout would replace the session that the next start restores.
        info!("Exiting before startup finished, keeping the saved session");
        return;
    }
    if env.is_unsettled() {
        info!("Exiting before the windows are in their places, keeping the saved session");
        return;
    }
    if let Some(StateFile(path)) = env.file.as_deref() {
        info!("Exiting, saving state...");
        let state = env.extract(&Names::Apps);
        if let Err(e) = state.save_to_file(path) {
            error!("Failed to save state on exit: {e}");
        }
    }
}
