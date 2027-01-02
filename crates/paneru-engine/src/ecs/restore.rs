mod desktops;
mod rows;

use std::collections::{HashMap, HashSet};
use std::time::Duration;

use bevy::ecs::entity::{Entity, EntityHashMap, EntityHashSet};
use bevy::ecs::hierarchy::ChildOf;
use bevy::ecs::observer::On;
use bevy::ecs::query::{Has, With};
use bevy::ecs::resource::Resource;
use bevy::ecs::system::{Commands, Query, Res, ResMut, SystemParam};
use bevy::ecs::world::World;
use bevy::math::IRect;
use bevy::time::{Time, Timer, TimerMode, Virtual};
use objc2_core_graphics::CGDirectDisplayID;
use tracing::{Level, info, instrument, warn};

use self::desktops::{LiveSpaces, SavedDesktops};
use self::rows::SavedRows;
pub(crate) use self::rows::load_rows;
use crate::config::{Config, MissingWindowBehavior};
use crate::ecs::focus::FocusHistory;
use crate::ecs::layout::{
    Column, ColumnWidthSource, LayoutStrip, PARKED_STRIP_SLIVER, StackItem, ViewportShare,
};
use crate::ecs::params::{WindowCtx, Windows};
use crate::ecs::state::{
    PaneruState, SavedColumn, SavedMaximize, SavedStackItem, SavedStrip, SavedStripKey, SavedView,
    SavedWindow, SavedWorkspace,
};
use crate::ecs::tile_overrides::TileOverrides;
use crate::ecs::workspace::desktops::{DesktopFocus, keep_keyboard_in_view};
use crate::ecs::workspace::{PreviousStripPosition, RestoredActivation};
use crate::ecs::{
    ActiveDisplayMarker, ActiveWorkspaceMarker, AwaitsTitleMatch, DockPosition, Position,
    RestoreWindowState, SelectedVirtualMarker, SendMessageTrigger, SpawnCommandsExt, Unmanaged,
    WidthLimits, WindowProperties,
};
use crate::events::Event;
use crate::manager::{Application, Display, Size, Window, WindowManager};
use crate::platform::{Pid, WinID, WorkspaceId};
use crate::types::commands::Side;

/// How long after the start the windows of an app that had none still find
/// their desktop. After a restart of the Mac, macOS opens the apps again one
/// after the other.
const LATE_APPS: Duration = Duration::from_mins(2);

#[derive(Debug, Resource)]
pub struct SessionRestore {
    state: PaneruState,
    timer: Timer,
    /// The apps that had a window when the grace period ended. From then on, a
    /// new window of theirs is the user's. `None` during the grace period.
    settled_apps: Option<EntityHashSet>,
    saved_hard_keys: HashSet<WindowHardMatchKey>,
    /// Original `(saved_workspace_id, column_index)` of each saved window so
    /// late grace-period passes insert recovering windows at their saved
    /// relative position instead of always appending at the right end.
    saved_column_rank: HashMap<SavedWindowKey, (WorkspaceId, usize)>,
    /// Saved column rank of each entity restored in an earlier pass.
    entity_saved_rank: EntityHashMap<(WorkspaceId, usize)>,
    /// Entities already placed by an earlier restore pass during this grace
    /// window, so late windows do not pull them back if the user moved them.
    restored_entities: EntityHashSet,
    /// Workspaces whose active row was already restored by an earlier pass,
    /// so late windows merge into their strip without clobbering user edits.
    activated_workspaces: HashSet<WorkspaceId>,
    desktops: SavedDesktops,
    rows: SavedRows,
}

impl SessionRestore {
    fn new(state: PaneruState, grace: Duration) -> Self {
        let saved_hard_keys = saved_hard_match_keys(&state);
        let mut saved_column_rank = HashMap::new();
        for workspace in &state.workspaces {
            for strip in &workspace.strips {
                for (col_idx, column) in strip.columns.iter().enumerate() {
                    for saved in column.windows() {
                        saved_column_rank
                            .entry(saved.identity_key())
                            .or_insert((workspace.workspace_id, col_idx));
                    }
                }
            }
        }
        Self {
            desktops: SavedDesktops::of(&state),
            rows: SavedRows::of(&state),
            state,
            timer: Timer::new(grace, TimerMode::Once),
            settled_apps: None,
            saved_hard_keys,
            saved_column_rank,
            entity_saved_rank: EntityHashMap::default(),
            restored_entities: EntityHashSet::default(),
            activated_workspaces: HashSet::new(),
        }
    }

    /// Whether the grace period goes on, in which any window can be a saved one.
    pub(crate) fn in_grace(&self) -> bool {
        self.settled_apps.is_none()
    }

    pub(crate) fn has_pending_windows(&self) -> bool {
        !self.state.workspaces.is_empty()
    }

    fn entity_ranks_with(&self, plan: &RestorePlan) -> EntityHashMap<(WorkspaceId, usize)> {
        let mut ranks = self.entity_saved_rank.clone();
        for (key, &entity) in &plan.matched_saved_entities {
            if let Some(&rank) = self.saved_column_rank.get(key) {
                ranks.insert(entity, rank);
            }
        }
        ranks
    }

    /// Records that `plan` was applied, with the strips that its desktops became.
    fn record_applied(&mut self, plan: &RestorePlan, strips: &[(&PlannedStrip, Entity)]) {
        for (planned, strip) in strips {
            self.desktops.record(planned, *strip);
            self.rows.incomplete = true;
        }
        self.restored_entities
            .extend(plan.consumed_entities.iter().copied());
        for (key, &entity) in &plan.matched_saved_entities {
            if let Some(&rank) = self.saved_column_rank.get(key) {
                self.entity_saved_rank.insert(entity, rank);
            }
        }
        for strip in &plan.strips {
            self.activated_workspaces.insert(strip.workspace_id);
        }
        let matched_keys: HashSet<SavedWindowKey> =
            plan.matched_saved_entities.keys().cloned().collect();
        prune_matched_saved_windows(&mut self.state, &matched_keys);
        self.saved_hard_keys = saved_hard_match_keys(&self.state);
    }
}

/// Ends the grace period. With several desktops, the session stays for the apps
/// that are still to open their windows, or these would all land on the desktop
/// in view.
pub(super) fn tick_restore_grace(
    time: Res<Time<Virtual>>,
    mut session: Option<ResMut<SessionRestore>>,
    windows: Query<&ChildOf, With<Window>>,
    mut commands: Commands,
) {
    let Some(session) = session.as_mut() else {
        return;
    };

    session.timer.tick(time.delta());
    if !session.timer.is_finished() {
        return;
    }
    let goes_on =
        session.in_grace() && session.desktops.has_several() && session.has_pending_windows();
    if goes_on {
        info!("Session restore goes on for apps without a window");
        session.settled_apps = Some(windows.iter().map(ChildOf::parent).collect());
        session.timer = Timer::new(LATE_APPS, TimerMode::Once);
    } else {
        info!("Session restore ended");
        commands.remove_resource::<SessionRestore>();
    }
    commands.remove_resource::<PaneruState>();
}

/// Whether the session is being restored to windows of any app.
pub(super) fn is_restoring(session: Option<Res<SessionRestore>>) -> bool {
    session.is_some_and(|session| session.in_grace())
}

#[derive(Clone, Debug)]
pub struct CurrentWindowIdentity {
    pub entity: Entity,
    pub window_id: WinID,
    pub pid: Pid,
    pub bundle_id: String,
    pub title: String,
    pub identifier: String,
    pub role: String,
    pub subrole: String,
    /// Space of the strip holding the window at restore time; `None` when it is in no strip yet.
    pub workspace_id: Option<WorkspaceId>,
}

impl CurrentWindowIdentity {
    fn hard_key(&self) -> WindowHardMatchKey {
        WindowHardMatchKey::new(self.window_id, self.pid, self.bundle_id.clone())
    }

    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub fn fallback_only(entity: Entity, bundle_id: &str, title: &str) -> Self {
        Self {
            entity,
            window_id: -1,
            pid: -1,
            bundle_id: bundle_id.to_string(),
            title: title.to_string(),
            identifier: "main".to_string(),
            role: "AXWindow".to_string(),
            subrole: "AXStandardWindow".to_string(),
            workspace_id: None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct WindowHardMatchKey {
    window_id: WinID,
    pid: Pid,
    bundle_id: String,
}

impl WindowHardMatchKey {
    fn new(window_id: WinID, pid: Pid, bundle_id: String) -> Self {
        Self {
            window_id,
            pid,
            bundle_id,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct SavedWindowKey {
    window_id: WinID,
    pid: Pid,
    bundle_id: String,
    title: String,
    identifier: String,
    role: String,
    subrole: String,
}

#[derive(Clone, Debug, PartialEq)]
pub enum PlannedColumn {
    Single(Entity),
    Stack(Vec<PlannedStackItem>),
    Tabs(Vec<Entity>),
    /// A maximized window or native tab group, with what it returns to.
    Maximized(PlannedStackItem, SavedMaximize),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PlannedStackItem {
    Single(Entity),
    Tabs(Vec<Entity>),
}

enum WindowMatch {
    Matched(Entity),
    /// Already pulled into the plan when a sibling in the same live native tab
    /// group matched an earlier saved entry.
    AlreadyGrouped,
    Unmatched,
}

#[derive(Clone, Debug, PartialEq)]
pub struct PlannedStrip {
    pub workspace_id: WorkspaceId,
    pub display_id: Option<CGDirectDisplayID>,
    pub virtual_index: u32,
    pub columns: Vec<PlannedColumn>,
    pub view: Option<SavedView>,
    /// The saved strips that its windows come from.
    saved: Vec<SavedStripKey>,
    /// Its window was in full screen, so it has no desktop of its own.
    left_full_screen: bool,
    /// The strip that an earlier pass made for it.
    into: Option<Entity>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct RestorePlan {
    pub strips: Vec<PlannedStrip>,
    pub active_virtual_by_workspace: HashMap<WorkspaceId, u32>,
    pub consumed_entities: HashSet<Entity>,
    /// The window each saved window id matched.
    pub matched: HashMap<WinID, Entity>,
    /// The saved width of each matched window that has one.
    pub widths: HashMap<Entity, ViewportShare>,
    matched_saved_entities: HashMap<SavedWindowKey, Entity>,
    pub ignored_missing_windows: usize,
    pub skipped_ambiguous_matches: usize,
}

impl RestorePlan {
    /// Records that `entity` is the window `saved` describes.
    fn claim(&mut self, saved: &SavedWindow, entity: Entity) -> Entity {
        self.consumed_entities.insert(entity);
        self.matched.insert(saved.window_id, entity);
        self.matched_saved_entities
            .insert(saved.identity_key(), entity);
        if let Some(width) = saved.width {
            self.widths.insert(entity, width);
        }
        entity
    }
}

pub struct RestorePlanner<'a> {
    state: &'a PaneruState,
    saved_hard_keys: HashSet<WindowHardMatchKey>,
    live_tab_groups: EntityHashMap<Vec<Entity>>,
    trust_saved_tabs: bool,
}

impl<'a> RestorePlanner<'a> {
    pub fn new(state: &'a PaneruState) -> Self {
        Self {
            state,
            saved_hard_keys: saved_hard_match_keys(state),
            live_tab_groups: EntityHashMap::default(),
            trust_saved_tabs: true,
        }
    }

    /// Configures live native-tab awareness.
    ///
    /// Any matched window belonging to `live_tab_groups` carries its entire
    /// live tab group atomically (preserving active tab order). Setting
    /// `trust_saved_tabs` to `false` prevents stale `SavedColumn::Tabs` /
    /// `SavedStackItem::Tabs` snapshots from fusing windows that are no longer
    /// tabbed together in the live world.
    pub fn with_live_tabs(
        mut self,
        live_tab_groups: EntityHashMap<Vec<Entity>>,
        trust_saved_tabs: bool,
    ) -> Self {
        self.live_tab_groups = live_tab_groups;
        self.trust_saved_tabs = trust_saved_tabs;
        self
    }

    pub fn plan(&self, current: &[CurrentWindowIdentity]) -> RestorePlan {
        let mut plan = RestorePlan::default();
        let mut expanded_siblings = EntityHashSet::default();

        // A window that has left full screen joins the end of its desktop.
        let mut workspaces: Vec<_> = self.state.workspaces.iter().collect();
        workspaces.sort_by_key(|workspace| workspace.strips.iter().all(was_fullscreen));
        for workspace in workspaces {
            let space = self.space_of_saved(workspace, current, &plan, &expanded_siblings);
            // A window that is in another Space now stays there.
            let candidates: Vec<_> = current
                .iter()
                .filter(|window| window.workspace_id.is_none_or(|id| id == space))
                .cloned()
                .collect();
            let surviving_strips = self.plan_workspace(
                workspace,
                space,
                &candidates,
                &mut plan,
                &mut expanded_siblings,
            );
            Self::record_active_virtual(workspace, space, &surviving_strips, &mut plan);
            plan.strips.extend(surviving_strips);
        }

        plan
    }

    /// The Space that `workspace` is restored to. macOS can give a Space a new
    /// ID while its windows stay put, so a saved Space that none of `current`
    /// is in becomes the Space that holds most of its windows.
    fn space_of_saved(
        &self,
        workspace: &SavedWorkspace,
        current: &[CurrentWindowIdentity],
        plan: &RestorePlan,
        expanded_siblings: &EntityHashSet,
    ) -> WorkspaceId {
        let saved = workspace.workspace_id;
        if current
            .iter()
            .any(|window| window.workspace_id == Some(saved))
        {
            return saved;
        }
        let mut trial = plan.clone();
        self.plan_workspace(
            workspace,
            saved,
            current,
            &mut trial,
            &mut expanded_siblings.clone(),
        );
        let mut windows_in: HashMap<WorkspaceId, usize> = HashMap::new();
        for window in current {
            if let Some(space) = window.workspace_id
                && trial.consumed_entities.contains(&window.entity)
                && !plan.consumed_entities.contains(&window.entity)
            {
                *windows_in.entry(space).or_default() += 1;
            }
        }
        windows_in
            .into_iter()
            .max_by_key(|&(space, count)| (count, space))
            .map_or(saved, |(space, _)| space)
    }

    fn plan_workspace(
        &self,
        workspace: &SavedWorkspace,
        space: WorkspaceId,
        current: &[CurrentWindowIdentity],
        plan: &mut RestorePlan,
        expanded_siblings: &mut EntityHashSet,
    ) -> Vec<PlannedStrip> {
        workspace
            .strips
            .iter()
            .filter_map(|strip| {
                self.plan_strip(workspace, space, strip, current, plan, expanded_siblings)
            })
            .collect()
    }

    fn plan_strip(
        &self,
        workspace: &SavedWorkspace,
        space: WorkspaceId,
        strip: &SavedStrip,
        current: &[CurrentWindowIdentity],
        plan: &mut RestorePlan,
        expanded_siblings: &mut EntityHashSet,
    ) -> Option<PlannedStrip> {
        let mut columns = Vec::new();
        for column in &strip.columns {
            self.plan_column(column, current, plan, expanded_siblings, &mut columns);
        }

        (!columns.is_empty()).then_some(PlannedStrip {
            workspace_id: space,
            display_id: workspace.display_id,
            virtual_index: strip.virtual_index,
            columns,
            // Says nothing about the desktop that the window is in now.
            view: strip.view.filter(|_| !was_fullscreen(strip)),
            saved: vec![SavedStripKey {
                workspace_id: workspace.workspace_id,
                virtual_index: strip.virtual_index,
            }],
            left_full_screen: was_fullscreen(strip),
            into: None,
        })
    }

    fn plan_column(
        &self,
        column: &SavedColumn,
        current: &[CurrentWindowIdentity],
        plan: &mut RestorePlan,
        expanded_siblings: &mut EntityHashSet,
        out: &mut Vec<PlannedColumn>,
    ) {
        match column {
            // Only windows that are not in full screen now are matched, so this
            // one has left it.
            SavedColumn::Single(saved) | SavedColumn::Fullscreen(saved) => {
                self.push_live_group_column(saved, current, plan, expanded_siblings, out);
            }
            SavedColumn::Tabs(tabs) if self.trust_saved_tabs => {
                let entities = tabs
                    .iter()
                    .flat_map(|saved| {
                        match self.match_window(saved, current, plan, expanded_siblings) {
                            WindowMatch::Matched(entity) => {
                                self.expand_tab_group(entity, plan, expanded_siblings)
                            }
                            WindowMatch::AlreadyGrouped | WindowMatch::Unmatched => Vec::new(),
                        }
                    })
                    .collect();
                if let Some(item) = compact_stack_tabs(entities) {
                    out.push(planned_column(
                        item,
                        tabs.iter().find_map(|tab| tab.maximized.as_ref()),
                    ));
                }
            }
            SavedColumn::Tabs(tabs) => {
                for saved in tabs {
                    self.push_live_group_column(saved, current, plan, expanded_siblings, out);
                }
            }
            SavedColumn::Stack(items) => {
                let mut planned_items = Vec::new();
                for item in items {
                    self.plan_stack_item(
                        item,
                        current,
                        plan,
                        expanded_siblings,
                        &mut planned_items,
                    );
                }
                if let Some(planned) = compact_stack_items(planned_items) {
                    out.push(planned);
                }
            }
        }
    }

    fn push_live_group_column(
        &self,
        saved: &SavedWindow,
        current: &[CurrentWindowIdentity],
        plan: &mut RestorePlan,
        expanded_siblings: &mut EntityHashSet,
        out: &mut Vec<PlannedColumn>,
    ) {
        if let WindowMatch::Matched(entity) =
            self.match_window(saved, current, plan, expanded_siblings)
            && let Some(item) =
                compact_stack_tabs(self.expand_tab_group(entity, plan, expanded_siblings))
        {
            out.push(planned_column(item, saved.maximized.as_ref()));
        }
    }

    fn plan_stack_item(
        &self,
        item: &SavedStackItem,
        current: &[CurrentWindowIdentity],
        plan: &mut RestorePlan,
        expanded_siblings: &mut EntityHashSet,
        out: &mut Vec<PlannedStackItem>,
    ) {
        match item {
            SavedStackItem::Single(saved) => {
                self.push_live_group_stack_item(saved, current, plan, expanded_siblings, out);
            }
            SavedStackItem::Tabs(tabs) if self.trust_saved_tabs => {
                let mut entities = Vec::new();
                for saved in tabs {
                    match self.match_window(saved, current, plan, expanded_siblings) {
                        WindowMatch::Matched(entity) => {
                            entities.extend(self.expand_tab_group(entity, plan, expanded_siblings));
                        }
                        WindowMatch::AlreadyGrouped | WindowMatch::Unmatched => {}
                    }
                }
                if let Some(planned) = compact_stack_tabs(entities) {
                    out.push(planned);
                }
            }
            SavedStackItem::Tabs(tabs) => {
                for saved in tabs {
                    self.push_live_group_stack_item(saved, current, plan, expanded_siblings, out);
                }
            }
        }
    }

    fn push_live_group_stack_item(
        &self,
        saved: &SavedWindow,
        current: &[CurrentWindowIdentity],
        plan: &mut RestorePlan,
        expanded_siblings: &mut EntityHashSet,
        out: &mut Vec<PlannedStackItem>,
    ) {
        if let WindowMatch::Matched(entity) =
            self.match_window(saved, current, plan, expanded_siblings)
            && let Some(planned) =
                compact_stack_tabs(self.expand_tab_group(entity, plan, expanded_siblings))
        {
            out.push(planned);
        }
    }

    fn expand_tab_group(
        &self,
        matched: Entity,
        plan: &mut RestorePlan,
        expanded_siblings: &mut EntityHashSet,
    ) -> Vec<Entity> {
        let Some(group) = self.live_tab_groups.get(&matched) else {
            return vec![matched];
        };
        let mut expanded = Vec::with_capacity(group.len());
        for &member in group {
            if member == matched {
                expanded.push(member);
            } else if plan.consumed_entities.insert(member) {
                expanded_siblings.insert(member);
                expanded.push(member);
            }
        }
        if expanded.is_empty() {
            vec![matched]
        } else {
            expanded
        }
    }

    fn match_window(
        &self,
        saved: &SavedWindow,
        current: &[CurrentWindowIdentity],
        plan: &mut RestorePlan,
        expanded_siblings: &mut EntityHashSet,
    ) -> WindowMatch {
        if let Some(window) = current.iter().find(|window| {
            !plan.consumed_entities.contains(&window.entity)
                && saved.hard_match(window.window_id, window.pid, &window.bundle_id)
        }) {
            plan.claim(saved, window.entity);
            return WindowMatch::Matched(window.entity);
        }

        if let Some(window) = current.iter().find(|window| {
            expanded_siblings.contains(&window.entity)
                && saved.hard_match(window.window_id, window.pid, &window.bundle_id)
        }) {
            expanded_siblings.remove(&window.entity);
            plan.claim(saved, window.entity);
            return WindowMatch::AlreadyGrouped;
        }

        let fallback_matches = current
            .iter()
            .filter(|window| {
                (!plan.consumed_entities.contains(&window.entity)
                    || expanded_siblings.contains(&window.entity))
                    && saved.fallback_match(window)
                    && !self.current_window_has_saved_hard_match(window)
            })
            .collect::<Vec<_>>();

        match fallback_matches.as_slice() {
            [window] if expanded_siblings.remove(&window.entity) => {
                plan.claim(saved, window.entity);
                WindowMatch::AlreadyGrouped
            }
            [window] => {
                plan.claim(saved, window.entity);
                WindowMatch::Matched(window.entity)
            }
            [] => {
                plan.ignored_missing_windows += 1;
                WindowMatch::Unmatched
            }
            _ => {
                plan.skipped_ambiguous_matches += 1;
                WindowMatch::Unmatched
            }
        }
    }

    fn current_window_has_saved_hard_match(&self, current: &CurrentWindowIdentity) -> bool {
        self.saved_hard_keys.contains(&current.hard_key())
    }

    fn record_active_virtual(
        workspace: &SavedWorkspace,
        space: WorkspaceId,
        surviving_strips: &[PlannedStrip],
        plan: &mut RestorePlan,
    ) {
        let Some(saved_active) = workspace.active_virtual_index else {
            if let Some(first_survivor) = surviving_strips
                .iter()
                .map(|strip| strip.virtual_index)
                .min()
            {
                plan.active_virtual_by_workspace
                    .insert(space, first_survivor);
            }
            return;
        };
        let Some(nearest_active) = surviving_strips
            .iter()
            .map(|strip| strip.virtual_index)
            .min_by_key(|virtual_index| (virtual_index.abs_diff(saved_active), *virtual_index))
        else {
            return;
        };

        plan.active_virtual_by_workspace
            .insert(space, nearest_active);
    }
}

fn saved_windows_in_state(state: &PaneruState) -> impl Iterator<Item = &SavedWindow> {
    state
        .workspaces
        .iter()
        .flat_map(|workspace| &workspace.strips)
        .flat_map(|strip| &strip.columns)
        .flat_map(SavedColumn::windows)
}

impl SavedWindow {
    fn hard_key(&self) -> WindowHardMatchKey {
        WindowHardMatchKey::new(self.window_id, self.pid, self.bundle_id.clone())
    }

    fn identity_key(&self) -> SavedWindowKey {
        SavedWindowKey {
            window_id: self.window_id,
            pid: self.pid,
            bundle_id: self.bundle_id.clone(),
            title: self.title.clone(),
            identifier: self.identifier.clone(),
            role: self.role.clone(),
            subrole: self.subrole.clone(),
        }
    }

    fn fallback_match(&self, current: &CurrentWindowIdentity) -> bool {
        !self.title.is_empty()
            && self.bundle_id == current.bundle_id
            && self.title == current.title
            && self.identifier == current.identifier
            && self.role == current.role
            && self.subrole == current.subrole
    }
}

fn saved_hard_match_keys(state: &PaneruState) -> HashSet<WindowHardMatchKey> {
    saved_windows_in_state(state)
        .map(SavedWindow::hard_key)
        .collect()
}

fn prune_matched_saved_windows(state: &mut PaneruState, matched: &HashSet<SavedWindowKey>) {
    if matched.is_empty() {
        return;
    }
    for workspace in &mut state.workspaces {
        for strip in &mut workspace.strips {
            strip.columns.retain_mut(|column| match column {
                SavedColumn::Single(saved) | SavedColumn::Fullscreen(saved) => {
                    !matched.contains(&saved.identity_key())
                }
                SavedColumn::Tabs(tabs) => {
                    tabs.retain(|saved| !matched.contains(&saved.identity_key()));
                    !tabs.is_empty()
                }
                SavedColumn::Stack(items) => {
                    items.retain_mut(|item| match item {
                        SavedStackItem::Single(saved) => !matched.contains(&saved.identity_key()),
                        SavedStackItem::Tabs(tabs) => {
                            tabs.retain(|saved| !matched.contains(&saved.identity_key()));
                            !tabs.is_empty()
                        }
                    });
                    !items.is_empty()
                }
            });
        }
        workspace.strips.retain(|strip| !strip.columns.is_empty());
    }
    state
        .workspaces
        .retain(|workspace| !workspace.strips.is_empty());
}

fn has_saved_fallback_windows(state: &PaneruState) -> bool {
    saved_windows_in_state(state).any(|window| !window.title.is_empty())
}

/// Whether a later pass of the startup restore `session` may still match
/// `window` by its title: the window has no title yet, and a saved window of
/// its app has one.
pub fn may_match_by_title_later(
    window: &Window,
    app: &Application,
    session: Option<&SessionRestore>,
) -> bool {
    let Some(session) = session.filter(|session| session.in_grace()) else {
        return false;
    };
    if !window.title().unwrap_or_default().is_empty() {
        return false;
    }
    let bundle_id = app.bundle_id().unwrap_or_default();
    saved_windows_in_state(&session.state)
        .any(|saved| !saved.title.is_empty() && saved.bundle_id == bundle_id)
}

pub fn matches_startup_restore_state(
    entity: Entity,
    window: &Window,
    app: &Application,
    session: Option<&SessionRestore>,
    restoration: Option<&PaneruState>,
    config: &Config,
) -> bool {
    if !config.restore_enabled() || (session.is_none() && restoration.is_none()) {
        return false;
    }

    // Once a session is being restored, a window goes through a restore pass as
    // it spawns, so one that no pass took is placed like any new window.
    if let Some(session) = session {
        return session.restored_entities.contains(&entity);
    }

    let Ok(pid) = window.pid() else {
        return false;
    };
    let bundle_id = app.bundle_id().unwrap_or_default();

    let Some(state) = restoration else {
        return false;
    };
    saved_windows_in_state(state).any(|saved| saved.hard_match(window.id(), pid, &bundle_id))
}

type RestoreDisplays<'w, 's> = Query<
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
pub(super) struct RestoreEnv<'w, 's> {
    displays: RestoreDisplays<'w, 's>,
    width_limits: Query<'w, 's, &'static WidthLimits>,
    apps: Query<'w, 's, &'static Application>,
    session: Option<ResMut<'w, SessionRestore>>,
    restoration: Option<Res<'w, PaneruState>>,
    overrides: Res<'w, TileOverrides>,
    window_manager: Res<'w, WindowManager>,
}

type RestoreWorkspaces<'w, 's> = Query<
    'w,
    's,
    (
        Entity,
        &'static mut LayoutStrip,
        Option<&'static ChildOf>,
        Has<ActiveWorkspaceMarker>,
    ),
>;

struct RestoreColumnSizing<'a, 'w1, 's1, 'w2, 's2> {
    windows: &'a Windows<'w1, 's1>,
    widths: &'a HashMap<Entity, ViewportShare>,
    limits: &'a Query<'w2, 's2, &'static WidthLimits>,
    viewport_width: i32,
}

impl ColumnWidthSource for RestoreColumnSizing<'_, '_, '_, '_, '_> {
    fn window_frame(&self, entity: Entity) -> Option<IRect> {
        let mut frame = self.windows.moving_frame(entity)?;
        if let Some(width) = self.widths.get(&entity) {
            frame.max.x = frame.min.x
                + width
                    .of_viewport(self.viewport_width)
                    .min(self.viewport_width);
        }
        Some(frame)
    }

    fn width_limits(&self, entity: Entity) -> WidthLimits {
        self.limits.get(entity).copied().unwrap_or_default()
    }
}

struct RestorePassState {
    existing_workspace_parents: HashMap<WorkspaceId, Entity>,
    active_workspace_ids: HashSet<WorkspaceId>,
    emptied_existing_strips: HashSet<Entity>,
    activated_workspaces: HashSet<WorkspaceId>,
    entity_ranks: EntityHashMap<(WorkspaceId, usize)>,
}

fn prepare_restore_strips(
    plan: &RestorePlan,
    activated_workspaces: HashSet<WorkspaceId>,
    entity_ranks: EntityHashMap<(WorkspaceId, usize)>,
    workspaces: &mut RestoreWorkspaces,
    commands: &mut Commands,
) -> RestorePassState {
    let mut existing_workspace_parents = HashMap::new();
    let mut active_workspace_ids = HashSet::new();
    let mut emptied_existing_strips = HashSet::new();
    for (entity, mut strip, child, active) in workspaces {
        if active {
            active_workspace_ids.insert(strip.id());
        }
        if let Some(child) = child {
            existing_workspace_parents
                .entry(strip.id())
                .or_insert_with(|| child.parent());
        }
        let had_consumed_window = plan
            .consumed_entities
            .iter()
            .any(|entity| strip.contains(*entity));
        for entity in &plan.consumed_entities {
            strip.remove(*entity);
        }
        // Row 0 is the row every space is created with; keep and reuse it.
        // Also keep every row of a workspace that is already settled.
        if !activated_workspaces.contains(&strip.id())
            && had_consumed_window
            && strip.is_empty()
            && strip.virtual_index > 0
        {
            emptied_existing_strips.insert(entity);
        }
    }
    for entity in &emptied_existing_strips {
        if let Ok(mut entity_commands) = commands.get_entity(*entity) {
            entity_commands.try_despawn();
        }
    }
    for entity in &plan.consumed_entities {
        if let Ok(mut entity_commands) = commands.get_entity(*entity) {
            entity_commands
                .try_remove::<Unmanaged>()
                .try_remove::<AwaitsTitleMatch>();
        }
    }
    RestorePassState {
        existing_workspace_parents,
        active_workspace_ids,
        emptied_existing_strips,
        activated_workspaces,
        entity_ranks,
    }
}

fn park_competing_strips(
    workspace_id: WorkspaceId,
    display: &Display,
    viewport: IRect,
    emptied_existing_strips: &HashSet<Entity>,
    workspaces: &mut RestoreWorkspaces,
    commands: &mut Commands,
) {
    let parked = display.bounds().max - PARKED_STRIP_SLIVER;
    for (entity, strip, _, _) in workspaces.iter_mut() {
        if strip.id() == workspace_id
            && !emptied_existing_strips.contains(&entity)
            && let Ok(mut entity_commands) = commands.get_entity(entity)
        {
            let existing_previous = PreviousStripPosition {
                origin: viewport.min,
                focus: None,
            };
            entity_commands
                .try_remove::<ActiveWorkspaceMarker>()
                .try_remove::<SelectedVirtualMarker>()
                .try_insert((Position(parked), existing_previous));
        }
    }
}

fn restore_view_anchor(
    planned: &PlannedStrip,
    plan: &RestorePlan,
    strip: &LayoutStrip,
    display: &Display,
    viewport: IRect,
    env: &RestoreEnv,
    windows: &Windows,
) -> Option<(Entity, i32, i32)> {
    let view = planned.view?;
    let anchor = *plan.matched.get(&view.window_id)?;
    let sizing = RestoreColumnSizing {
        windows,
        widths: &plan.widths,
        limits: &env.width_limits,
        viewport_width: viewport.width(),
    };
    let (_, x) = strip
        .column_positions(viewport.width(), &sizing)
        .find(|(column, _)| column.position_of(anchor).is_some())?;
    Some((anchor, x, display.bounds().min.x + view.x - x))
}

/// Merges late-arriving columns from `incoming` into `existing`, placing each
/// column before the first already-restored sibling that came after it in the
/// original saved strip, without moving any already-restored column.
fn merge_strip_preserving_saved_order(
    existing: &mut LayoutStrip,
    incoming: &mut LayoutStrip,
    entity_ranks: &EntityHashMap<(WorkspaceId, usize)>,
) {
    while let Some(column) = incoming.take_column(0) {
        let incoming_rank = column
            .windows()
            .into_iter()
            .find_map(|entity| entity_ranks.get(&entity).copied());
        let insert_at = incoming_rank
            .and_then(|(saved_ws, col_idx)| {
                existing.columns().enumerate().find_map(|(idx, col)| {
                    col.window_iter()
                        .filter_map(|entity| entity_ranks.get(&entity).copied())
                        .any(|(ws, other_idx)| ws == saved_ws && other_idx > col_idx)
                        .then_some(idx)
                })
            })
            .unwrap_or_else(|| existing.len());
        existing.insert_column(insert_at, column);
    }
}

/// Resizes every window in `strip` that has a saved width in `plan` to its
/// share of `viewport`, capped at the viewport width.
fn apply_planned_widths(
    strip: &LayoutStrip,
    plan: &RestorePlan,
    viewport: IRect,
    ctx: &mut WindowCtx,
) {
    for entity in strip.window_iter() {
        if let Some(width) = plan.widths.get(&entity)
            && let Some(frame) = ctx.windows.frame(entity)
        {
            ctx.commands.resize_entity(
                entity,
                Size::new(
                    width.of_viewport(viewport.width()).min(viewport.width()),
                    frame.height(),
                ),
            );
            ctx.commands.set_width_share(entity, width.share());
        }
    }
}

/// Merges a late grace-period strip into an already-restored workspace without
/// moving already-restored columns or stealing `ActiveWorkspaceMarker`.
/// Returns the strip that has the windows now.
fn restore_into_activated_workspace(
    planned: &PlannedStrip,
    mut strip: LayoutStrip,
    (display_entity, display, viewport): (Entity, &Display, IRect),
    state: &RestorePassState,
    workspaces: &mut RestoreWorkspaces,
    commands: &mut Commands,
) -> Entity {
    if let Some(into) = planned.into
        && let Ok((_, mut existing, ..)) = workspaces.get_mut(into)
    {
        merge_strip_preserving_saved_order(&mut existing, &mut strip, &state.entity_ranks);
        return into;
    }
    let previous = PreviousStripPosition {
        origin: viewport.min,
        focus: None,
    };
    let parked = display.bounds().max - PARKED_STRIP_SLIVER;
    commands
        .spawn_parked_strip(strip, parked, display_entity)
        .insert(previous)
        .id()
}

/// Returns the strip that has the windows of `planned` now.
fn restore_planned_strip(
    planned: &PlannedStrip,
    plan: &RestorePlan,
    state: &mut RestorePassState,
    workspaces: &mut RestoreWorkspaces,
    env: &RestoreEnv,
    ctx: &mut WindowCtx,
) -> Option<Entity> {
    let Some((display_entity, display, dock)) = select_display(
        planned.workspace_id,
        planned.display_id,
        &state.existing_workspace_parents,
        &env.displays,
    ) else {
        warn!(
            "Skipping restore for workspace {} virtual {} because no display exists",
            planned.workspace_id, planned.virtual_index
        );
        return None;
    };

    let mut strip = layout_strip_from_plan(planned, &plan.matched);

    let viewport = display.actual_display_bounds(dock, &ctx.config);
    apply_planned_widths(&strip, plan, viewport, ctx);

    // Once a workspace's active row was already restored by an earlier pass,
    // late-arriving windows merge into their existing row without replacing
    // user swaps, moves, or resizes on already-restored windows. Since then, its
    // desktops can have moved to another Space.
    if planned.into.is_some() || state.activated_workspaces.contains(&planned.workspace_id) {
        return Some(restore_into_activated_workspace(
            planned,
            strip,
            (display_entity, display, viewport),
            state,
            workspaces,
            &mut ctx.commands,
        ));
    }

    // Keep unmatched startup windows on the same normal row.
    if let Some((entity, mut existing, _, _)) =
        workspaces.iter_mut().find(|(entity, existing, _, _)| {
            !state.emptied_existing_strips.contains(entity)
                && existing.id() == planned.workspace_id
                && existing.virtual_index == planned.virtual_index
                && !existing.is_fullscreen()
        })
    {
        strip.append_strip(&mut existing);
        state.emptied_existing_strips.insert(entity);
        if let Ok(mut entity_commands) = ctx.commands.get_entity(entity) {
            entity_commands.try_despawn();
        }
    }

    let is_active = plan
        .active_virtual_by_workspace
        .get(&planned.workspace_id)
        .is_some_and(|active| *active == planned.virtual_index);
    let is_global_active = is_active && state.active_workspace_ids.contains(&planned.workspace_id);
    let view = restore_view_anchor(planned, plan, &strip, display, viewport, env, &ctx.windows);
    let shown = view.map_or(viewport.min, |(.., x)| viewport.min.with_x(x));
    let origin = if is_active {
        park_competing_strips(
            planned.workspace_id,
            display,
            viewport,
            &state.emptied_existing_strips,
            workspaces,
            &mut ctx.commands,
        );
        shown
    } else {
        display.bounds().max - PARKED_STRIP_SLIVER
    };
    // On another display than before, the anchor can be past its edge, where the
    // user did not scroll it.
    let same_display = planned.display_id.is_none_or(|id| id == display.id());
    let focus = view.filter(|_| same_display).map(|(a, x, _)| (a, x));
    let previous = PreviousStripPosition {
        origin: shown,
        focus,
    };
    let unseen = planned.view.is_some_and(|view| view.unseen);
    let desktop_focus = match view {
        Some((anchor, ..)) if unseen => DesktopFocus::unseen_on(anchor),
        Some((anchor, ..)) => DesktopFocus::on(anchor),
        None => DesktopFocus::default(),
    };
    if let Some((anchor, ..)) = view.filter(|_| is_active && !unseen) {
        // The user can go to this display before a window of it has the focus.
        let space = planned.workspace_id;
        ctx.commands.queue(move |world: &mut World| {
            world.resource_mut::<FocusHistory>().resume(space, anchor);
        });
    }
    let focused = ctx
        .windows
        .focused()
        .map(|(_, entity)| entity)
        .filter(|entity| is_active && strip.contains(*entity));
    if let Some(entity) = focused {
        ctx.commands.ensure_visible(entity);
    }

    let commands = &mut ctx.commands;
    let mut spawned = if is_active {
        commands.spawn_layout_strip(strip, origin, display_entity, is_global_active)
    } else {
        commands.spawn_parked_strip(strip, origin, display_entity)
    };
    spawned.insert(desktop_focus);
    if is_global_active {
        spawned.insert(RestoredActivation);
    } else if is_active {
        spawned.insert(SelectedVirtualMarker);
    } else {
        spawned.insert(previous);
    }
    Some(spawned.id())
}

#[instrument(level = Level::DEBUG, skip_all)]
pub(super) fn restore_window_state(
    _: On<RestoreWindowState>,
    mut workspaces: RestoreWorkspaces,
    mut env: RestoreEnv,
    mut ctx: WindowCtx,
) {
    let mut initial_session = None;
    let active_session = if let Some(session) = env.session.as_deref_mut() {
        if !session.has_pending_windows() {
            return;
        }
        session
    } else {
        let Some(restoration) = env.restoration.as_deref() else {
            return;
        };
        if !ctx.config.restore_enabled() {
            info!("Session restore disabled by configuration");
            ctx.commands.remove_resource::<PaneruState>();
            return;
        }
        match ctx.config.restore_missing_windows() {
            MissingWindowBehavior::Ignore => {}
        }
        initial_session.insert(SessionRestore::new(
            restoration.clone(),
            ctx.config.restore_startup_grace(),
        ))
    };

    let mut current_spaces = workspaces
        .iter()
        .flat_map(|(_, strip, _, _)| {
            let id = strip.id();
            strip.window_iter().map(move |entity| (entity, id))
        })
        .collect::<HashMap<_, _>>();
    add_spaces_of_late_windows(
        &mut current_spaces,
        &workspaces,
        &ctx.windows,
        &env.window_manager,
    );
    let live_tab_groups = collect_live_tab_groups(workspaces.iter().map(|(_, strip, _, _)| strip));
    let planner = RestorePlanner::new(&active_session.state).with_live_tabs(live_tab_groups, true);
    let mut current = current_window_identities(
        &ctx.windows,
        &env.apps,
        active_session,
        &ctx.config,
        &env.overrides,
        &current_spaces,
    );
    leave_out_full_screen(&mut current, &env.window_manager);
    let mut plan = planner.plan(&current);
    let live = LiveSpaces::read(
        &active_session.state,
        &workspaces,
        &env.displays,
        &env.window_manager,
    );
    active_session.desktops.place(
        &mut plan,
        &live,
        &active_session.rows,
        &active_session.activated_workspaces,
    );

    if plan.strips.is_empty() {
        info!(
            "Session restore matched 0 windows; missing={}, ambiguous={}",
            plan.ignored_missing_windows, plan.skipped_ambiguous_matches
        );
        if let Some(new_session) = initial_session {
            ctx.commands.insert_resource(new_session);
        }
        return;
    }

    let activated_workspaces = active_session.activated_workspaces.clone();
    let entity_ranks = active_session.entity_ranks_with(&plan);
    let mut state = prepare_restore_strips(
        &plan,
        activated_workspaces,
        entity_ranks,
        &mut workspaces,
        &mut ctx.commands,
    );
    let mut strips = Vec::new();
    for planned in &plan.strips {
        let strip =
            restore_planned_strip(planned, &plan, &mut state, &mut workspaces, &env, &mut ctx);
        strips.extend(strip.map(|strip| (planned, strip)));
    }

    if let Some(session) = env.session.as_deref_mut() {
        session.record_applied(&plan, &strips);
        ask_late_app_for_focus(session, &plan, &env.apps, &ctx.windows, &mut ctx.commands);
    } else if let Some(mut new_session) = initial_session {
        ctx.commands.queue(keep_keyboard_in_view);
        new_session.record_applied(&plan, &strips);
        ctx.commands.insert_resource(new_session);
    }

    info!(
        "Session restore applied: matched={}, strips={}, missing={}, ambiguous={}",
        plan.consumed_entities.len(),
        strips.len(),
        plan.ignored_missing_windows,
        plan.skipped_ambiguous_matches
    );
}

/// Asks the app in front for its focus, now that `plan` has its late windows. One
/// can have got the keyboard before the engine had it, and with several desktops
/// its own can be a hidden one.
fn ask_late_app_for_focus(
    session: &SessionRestore,
    plan: &RestorePlan,
    apps: &Query<&Application>,
    windows: &Windows,
    commands: &mut Commands,
) {
    if !session.desktops.has_several() {
        return;
    }
    let late = plan
        .consumed_entities
        .iter()
        .filter_map(|window| windows.get(*window)?.pid().ok())
        .collect::<HashSet<_>>();
    let mut apps = apps.iter().filter(|app| late.contains(&app.pid()));
    if let Some(app) = apps.find(|app| app.is_frontmost()) {
        let psn = app.psn();
        commands.trigger(SendMessageTrigger(Event::ApplicationFrontSwitched { psn }));
    }
}

/// macOS, and not the session, says which windows are in full screen now.
fn leave_out_full_screen(current: &mut Vec<CurrentWindowIdentity>, window_manager: &WindowManager) {
    let mut fullscreen = HashMap::new();
    current.retain(|window| {
        window.workspace_id.is_none_or(|space| {
            !*fullscreen
                .entry(space)
                .or_insert_with(|| window_manager.space_is_fullscreen(space))
        })
    });
}

/// Adds the Space of each window that is in no strip yet, as the window server
/// has it. A window of an app that answered late is restored before it is
/// placed, and without this its saved Space would pass for the one it is in.
/// A window that shows on several Spaces is in no particular one.
fn add_spaces_of_late_windows(
    current_spaces: &mut HashMap<Entity, WorkspaceId>,
    workspaces: &RestoreWorkspaces,
    windows: &Windows,
    window_manager: &WindowManager,
) {
    let late: HashMap<WinID, Entity> = windows
        .managed_iter()
        .filter(|(_, entity, _)| !current_spaces.contains_key(entity))
        .map(|(window, entity, _)| (window.id(), entity))
        .collect();
    if late.is_empty() {
        return;
    }
    let live: HashSet<WorkspaceId> = workspaces
        .iter()
        .map(|(_, strip, _, _)| strip.id())
        .collect();
    let mut on_several = HashSet::new();
    for space in live {
        for window_id in window_manager
            .windows_in_workspace(space)
            .unwrap_or_default()
        {
            if let Some(&entity) = late.get(&window_id)
                && current_spaces
                    .insert(entity, space)
                    .is_some_and(|other| other != space)
            {
                on_several.insert(entity);
            }
        }
    }
    current_spaces.retain(|entity, _| !on_several.contains(entity));
}

fn was_fullscreen(strip: &SavedStrip) -> bool {
    strip
        .columns
        .iter()
        .any(|column| matches!(column, SavedColumn::Fullscreen(_)))
}

fn layout_strip_from_plan(planned: &PlannedStrip, matched: &HashMap<WinID, Entity>) -> LayoutStrip {
    let mut strip = LayoutStrip::new(planned.workspace_id, planned.virtual_index);
    apply_planned_columns(&mut strip, &planned.columns, matched);
    // Rebuilding saved columns is not a stack membership change, so the
    // windows keep the heights they have.
    strip.take_even_splits();
    strip
}

fn current_window_identities(
    windows: &Windows,
    apps: &Query<&Application>,
    session: &SessionRestore,
    config: &Config,
    overrides: &TileOverrides,
    window_workspaces: &HashMap<Entity, WorkspaceId>,
) -> Vec<CurrentWindowIdentity> {
    let mut current = windows
        .managed_iter()
        .filter(|(_, entity, app)| {
            let settled = &session.settled_apps;
            !session.restored_entities.contains(entity)
                && !(settled.as_ref()).is_some_and(|settled| settled.contains(&app.parent()))
        })
        .filter_map(|(window, entity, child)| {
            let app = apps.get(child.parent()).ok()?;
            // Windows that float by rule or manual override are never restored
            // into a strip, unless the user tiled the window against a floating
            // rule.
            if overrides.resolves_floating(
                window,
                app,
                WindowProperties::new(app, window, config).floating(),
            ) {
                return None;
            }
            Some(CurrentWindowIdentity {
                entity,
                window_id: window.id(),
                pid: window.pid().ok()?,
                bundle_id: app.bundle_id().unwrap_or_default(),
                title: String::new(),
                identifier: String::new(),
                role: String::new(),
                subrole: String::new(),
                workspace_id: window_workspaces.get(&entity).copied(),
            })
        })
        .collect::<Vec<_>>();

    if has_saved_fallback_windows(&session.state) {
        hydrate_fallback_identities(&mut current, windows, &session.saved_hard_keys);
    }

    current
}

fn hydrate_fallback_identities(
    current: &mut [CurrentWindowIdentity],
    windows: &Windows,
    saved_hard_keys: &HashSet<WindowHardMatchKey>,
) {
    for identity in current {
        if saved_hard_keys.contains(&identity.hard_key()) {
            continue;
        }
        let Some(window) = windows.get(identity.entity) else {
            continue;
        };
        identity.title = window.title().unwrap_or_default();
        if identity.title.is_empty() {
            continue;
        }
        identity.identifier = window.identifier().unwrap_or_default();
        identity.role = window.role().unwrap_or_default();
        identity.subrole = window.subrole().unwrap_or_default();
    }
}

fn select_display<'a>(
    workspace_id: WorkspaceId,
    planned_display_id: Option<CGDirectDisplayID>,
    existing_workspace_parents: &HashMap<WorkspaceId, Entity>,
    displays: &'a RestoreDisplays,
) -> Option<(Entity, &'a Display, Option<&'a DockPosition>)> {
    if let Some(display_entity) = existing_workspace_parents.get(&workspace_id)
        && let Ok((entity, display, dock, _)) = displays.get(*display_entity)
    {
        let current_display_id = display.id();
        if planned_display_id.is_some_and(|display_id| display_id != current_display_id) {
            info!(
                "Session restore remapping workspace {} from saved display {:?} to current display {}",
                workspace_id, planned_display_id, current_display_id
            );
            return Some((entity, display, dock));
        }
    }

    if let Some(display_id) = planned_display_id {
        if let Some((entity, display, dock, _)) = displays
            .iter()
            .find(|(_, display, _, _)| display.id() == display_id)
        {
            return Some((entity, display, dock));
        }
        info!(
            "Session restore remapping workspace {} from missing display {}",
            workspace_id, display_id
        );
    }

    if let Some(display_entity) = existing_workspace_parents.get(&workspace_id)
        && let Ok((entity, display, dock, _)) = displays.get(*display_entity)
    {
        return Some((entity, display, dock));
    }

    displays
        .iter()
        .find(|(_, _, _, active)| *active)
        .or_else(|| {
            displays
                .iter()
                .min_by_key(|(_, display, _, _)| display.id())
        })
        .map(|(entity, display, dock, _)| (entity, display, dock))
}

/// Appends `columns` to `strip`. A maximized column's stack mates are the
/// windows their saved ids `matched`, and one that matched none is dropped.
fn apply_planned_columns(
    strip: &mut LayoutStrip,
    columns: &[PlannedColumn],
    matched: &HashMap<WinID, Entity>,
) {
    for column in columns {
        match column {
            PlannedColumn::Single(entity) => {
                strip.append(*entity);
            }
            PlannedColumn::Tabs(entities) => {
                append_tabs(strip, entities);
            }
            PlannedColumn::Stack(items) => {
                append_stack(strip, items);
            }
            PlannedColumn::Maximized(item, maximize) => {
                if let Some(top) = append_stack_item(strip, item) {
                    strip.adopt_maximized(top, maximize.before(|id| matched.get(&id).copied()));
                }
            }
        }
    }
}

fn collect_live_tab_groups<'a>(
    strips: impl IntoIterator<Item = &'a LayoutStrip>,
) -> EntityHashMap<Vec<Entity>> {
    let mut groups = EntityHashMap::default();
    let mut record = |tabs: &[Entity]| {
        if tabs.len() > 1 {
            let members = tabs.to_vec();
            for &entity in tabs {
                groups.insert(entity, members.clone());
            }
        }
    };
    for strip in strips {
        for column in strip.columns() {
            match column {
                Column::Tabs(tabs) => record(tabs),
                Column::Maximized(maximized) => {
                    if let StackItem::Tabs(tabs) = maximized.item() {
                        record(tabs);
                    }
                }
                Column::Stack(items) => {
                    for item in items {
                        if let StackItem::Tabs(tabs) = item {
                            record(tabs);
                        }
                    }
                }
                Column::Single(_) | Column::Fullscreen(_) => {}
            }
        }
    }
    groups
}

fn append_tabs(strip: &mut LayoutStrip, entities: &[Entity]) -> Option<Entity> {
    let leader = *entities.first()?;
    strip.append_tab_group(entities);
    Some(leader)
}

fn append_stack(strip: &mut LayoutStrip, items: &[PlannedStackItem]) {
    let mut first = true;
    for item in items {
        let Some(leader) = append_stack_item(strip, item) else {
            continue;
        };
        if first {
            first = false;
        } else {
            _ = strip.stack(leader, Side::West);
        }
    }
}

fn append_stack_item(strip: &mut LayoutStrip, item: &PlannedStackItem) -> Option<Entity> {
    match item {
        PlannedStackItem::Single(entity) => {
            strip.append(*entity);
            Some(*entity)
        }
        PlannedStackItem::Tabs(entities) => append_tabs(strip, entities),
    }
}

fn planned_column(item: PlannedStackItem, maximized: Option<&SavedMaximize>) -> PlannedColumn {
    match (item, maximized) {
        (item, Some(maximized)) => PlannedColumn::Maximized(item, maximized.clone()),
        (PlannedStackItem::Single(entity), None) => PlannedColumn::Single(entity),
        (PlannedStackItem::Tabs(entities), None) => PlannedColumn::Tabs(entities),
    }
}

fn compact_stack_tabs(entities: Vec<Entity>) -> Option<PlannedStackItem> {
    match entities.as_slice() {
        [] => None,
        [entity] => Some(PlannedStackItem::Single(*entity)),
        _ => Some(PlannedStackItem::Tabs(entities)),
    }
}

fn compact_stack_items(items: Vec<PlannedStackItem>) -> Option<PlannedColumn> {
    match items.as_slice() {
        [] => None,
        [PlannedStackItem::Single(entity)] => Some(PlannedColumn::Single(*entity)),
        [PlannedStackItem::Tabs(entities)] => Some(PlannedColumn::Tabs(entities.clone())),
        _ => Some(PlannedColumn::Stack(items)),
    }
}
