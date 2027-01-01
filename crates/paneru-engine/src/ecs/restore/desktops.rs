//! Which desktops a restored session gets. Each Space gets its saved desktops
//! back, the empty ones too, in their order. The desktops of a saved Space that
//! is gone follow those of the Space that took its windows.

use std::collections::{HashMap, HashSet};
use std::mem;

use bevy::ecs::entity::Entity;
use objc2_core_graphics::CGDirectDisplayID;

use super::rows::SavedRows;
use super::{PlannedStrip, RestoreDisplays, RestorePlan, RestoreWorkspaces, was_fullscreen};
use crate::ecs::state::{PaneruState, SavedDisplay, SavedStripKey};
use crate::manager::{Display, WindowManager};
use crate::platform::WorkspaceId;

/// The desktops of a saved session, and the strip that each of them is now.
#[derive(Debug, Default)]
pub(super) struct SavedDesktops {
    spaces: Vec<SavedSpace>,
    pub(super) strips: HashMap<SavedStripKey, Entity>,
}

#[derive(Debug)]
struct SavedSpace {
    id: WorkspaceId,
    display: Option<CGDirectDisplayID>,
    /// The numbers of its desktops, in order.
    numbers: Vec<u32>,
    shown: Option<u32>,
    /// Its desktops have their strips.
    placed: bool,
}

/// The ordinary Spaces that there are now.
pub(super) struct LiveSpaces {
    /// The strips of each Space, with their numbers.
    strips: Vec<(WorkspaceId, u32, Entity)>,
    /// The Spaces of each display, the one that it shows first.
    displays: HashMap<CGDirectDisplayID, Vec<WorkspaceId>>,
    /// The display that each saved one is now.
    saved_displays: HashMap<CGDirectDisplayID, CGDirectDisplayID>,
    /// The display that the user is on.
    active: Option<CGDirectDisplayID>,
}

impl LiveSpaces {
    pub(super) fn read(
        state: &PaneruState,
        workspaces: &RestoreWorkspaces,
        displays: &RestoreDisplays,
        window_manager: &WindowManager,
    ) -> Self {
        let mut strips = Vec::new();
        let mut spaces: HashMap<CGDirectDisplayID, Vec<WorkspaceId>> = HashMap::new();
        for (entity, strip, display, _) in workspaces {
            if strip.is_fullscreen() || window_manager.space_is_fullscreen(strip.id()) {
                continue;
            }
            strips.push((strip.id(), strip.virtual_index, entity));
            if let Some((_, display, ..)) =
                display.and_then(|display| displays.get(display.parent()).ok())
            {
                let here = spaces.entry(display.id()).or_default();
                if !here.contains(&strip.id()) {
                    here.push(strip.id());
                }
            }
        }
        strips.sort_unstable();
        for (display, here) in &mut spaces {
            let shown = window_manager.active_display_space(*display).ok();
            here.sort_by_key(|&space| (Some(space) != shown, space));
        }
        let saved_displays = state
            .displays
            .iter()
            .filter_map(|saved| {
                let (_, now, ..) = displays.iter().find(|(_, now, ..)| is_same(saved, now))?;
                Some((saved.display_id, now.id()))
            })
            .collect();
        Self {
            strips,
            displays: spaces,
            saved_displays,
            active: displays
                .iter()
                .find(|(.., active)| *active)
                .map(|(_, display, ..)| display.id()),
        }
    }

    fn is_live(&self, space: WorkspaceId) -> bool {
        self.strips.iter().any(|(live, ..)| *live == space)
    }

    fn strips_of(&self, space: WorkspaceId) -> impl Iterator<Item = Entity> {
        self.strips
            .iter()
            .filter(move |(live, ..)| *live == space)
            .map(|(.., strip)| *strip)
    }

    /// Whether windows in `space` can go to `strip`: it is in the same Space, or on
    /// another display.
    fn can_take(&self, strip: Entity, space: WorkspaceId) -> bool {
        let Some((own, ..)) = self.strips.iter().find(|(.., other)| *other == strip) else {
            return false;
        };
        *own == space
            || !self
                .displays
                .values()
                .any(|spaces| spaces.contains(own) && spaces.contains(&space))
    }

    /// The Space for the desktops of `saved`, none of whose windows is there.
    /// macOS can have given the Space a new ID, and then it is one of its display
    /// that is not `taken`. Without that display, the desktops go to the Space in
    /// view.
    fn space_for(&self, saved: &SavedSpace, taken: &HashSet<WorkspaceId>) -> Option<WorkspaceId> {
        if self.is_live(saved.id) {
            return Some(saved.id);
        }
        let home = saved
            .display
            .and_then(|display| self.saved_displays.get(&display))
            .and_then(|display| self.displays.get(display));
        let free = |spaces: &&Vec<WorkspaceId>| {
            spaces.iter().copied().find(|space| !taken.contains(space))
        };
        home.as_ref().and_then(free).or_else(|| {
            let in_view = self.active.and_then(|display| self.displays.get(&display));
            home.or(in_view)?.first().copied()
        })
    }
}

/// Whether `saved` is the display `now`: the same UUID, when both have one, and
/// otherwise the same ID.
pub(super) fn is_same(saved: &SavedDisplay, now: &Display) -> bool {
    match (&saved.display_uuid, now.uuid()) {
        (Some(saved), Some(now)) => saved.eq_ignore_ascii_case(now),
        _ => saved.display_id == now.id(),
    }
}

impl SavedDesktops {
    pub(super) fn of(state: &PaneruState) -> Self {
        let mut spaces = state
            .workspaces
            .iter()
            .map(|space| {
                let mut numbers = space
                    .strips
                    .iter()
                    .filter(|strip| !was_fullscreen(strip))
                    .map(|strip| strip.virtual_index)
                    .collect::<Vec<_>>();
                numbers.sort_unstable();
                SavedSpace {
                    id: space.workspace_id,
                    display: space.display_id,
                    numbers,
                    shown: space.active_virtual_index,
                    placed: false,
                }
            })
            .collect::<Vec<_>>();
        spaces.sort_by_key(|space| space.id);
        Self {
            spaces,
            strips: HashMap::new(),
        }
    }

    /// Whether a Space has more than one.
    pub(super) fn has_several(&self) -> bool {
        self.spaces.iter().any(|space| space.numbers.len() > 1)
    }

    /// Whether saved strip `key` is the only desktop of its Space.
    pub(super) fn is_lone(&self, key: SavedStripKey) -> bool {
        let mut spaces = self.spaces.iter();
        let space = spaces.find(|space| space.id == key.workspace_id);
        space.is_some_and(|space| space.numbers == [key.virtual_index])
    }

    /// The strip that saved strip `key` is now.
    pub(super) fn strip(&self, key: SavedStripKey) -> Option<Entity> {
        self.strips.get(&key).copied()
    }

    /// Records the strip that `planned` became.
    pub(super) fn record(&mut self, planned: &PlannedStrip, strip: Entity) {
        for key in &planned.saved {
            self.strips.insert(*key, strip);
            for space in &mut self.spaces {
                space.placed |= space.id == key.workspace_id;
            }
        }
    }

    /// Gives each strip of `plan` its desktop, and adds the saved desktops that
    /// have no window. `restored` are the Spaces that an earlier pass restored.
    /// The windows that a Space gets for its first desktops join these. A Space
    /// with one desktop that has lost its own Space joins another one that has one
    /// desktop, as macOS joins their windows.
    pub(super) fn place(
        &self,
        plan: &mut RestorePlan,
        live: &LiveSpaces,
        rows: &SavedRows,
        restored: &HashSet<WorkspaceId>,
    ) {
        let (left_full_screen, mut found): (Vec<_>, Vec<_>) = mem::take(&mut plan.strips)
            .into_iter()
            .partition(|strip| strip.left_full_screen);
        let mut placed: Vec<PlannedStrip> = Vec::new();
        let mut shown = HashMap::new();

        let mut waiting = Vec::new();
        for space in &self.spaces {
            let windows = found
                .extract_if(.., |strip| {
                    strip.saved.iter().any(|key| key.workspace_id == space.id)
                })
                .collect::<Vec<_>>();
            if space.placed {
                placed.extend(windows.into_iter().map(|strip| PlannedStrip {
                    into: self.strip_now(&strip, live),
                    ..strip
                }));
            } else {
                waiting.push((space, windows));
            }
        }

        let mut taken = self
            .spaces
            .iter()
            .map(|space| space.id)
            .filter(|space| live.is_live(*space))
            .collect::<HashSet<_>>();
        let first_now = |space| {
            let restored = restored.contains(&space);
            restored.then(|| live.strips_of(space).next()).flatten()
        };
        let goal = |windows: &[PlannedStrip]| windows.first().map(|strip| strip.workspace_id);
        waiting.sort_by_key(|(space, windows)| goal(windows).is_some_and(|goal| goal != space.id));
        for (space, windows) in waiting {
            let several = space.numbers.len() > 1;
            let Some(target) =
                goal(&windows).or_else(|| several.then(|| live.space_for(space, &taken)).flatten())
            else {
                continue;
            };
            taken.insert(target);
            let here = placed
                .iter()
                .filter(|strip| strip.workspace_id == target && strip.into.is_none())
                .count()
                + if restored.contains(&target) {
                    live.strips_of(target).count()
                } else {
                    0
                };
            if !several && here == 1 {
                for strip in windows {
                    join_first(&mut placed, strip, first_now(target));
                }
                continue;
            }
            let first = u32::try_from(here).unwrap_or(u32::MAX);
            shown
                .entry(target)
                .or_insert_with(|| first + space.shown_place());
            placed.extend(space.desktops(windows, target, first));
        }
        for strip in left_full_screen {
            shown.entry(strip.workspace_id).or_insert(0);
            let home = strip.saved.iter().find_map(|key| rows.desktop_of(*key));
            if let Some(home) = home
                && let Some(desktop) = placed.iter_mut().find(|desktop| {
                    desktop.workspace_id == strip.workspace_id && desktop.saved.contains(&home)
                })
            {
                desktop.take_windows(strip);
                continue;
            }
            let restored = home.and_then(|home| self.strip(home)).filter(|home| {
                live.strips_of(strip.workspace_id)
                    .any(|strip| strip == *home)
            });
            let now = restored.or_else(|| first_now(strip.workspace_id));
            join_first(&mut placed, strip, now);
        }
        plan.strips = placed;
        plan.active_virtual_by_workspace = shown;
    }

    /// The strip that the desktop of `planned` is now, or else the first one of
    /// its Space. No window can go to another Space of its display.
    fn strip_now(&self, planned: &PlannedStrip, live: &LiveSpaces) -> Option<Entity> {
        let own = planned.saved.iter().find_map(|key| self.strips.get(key));
        own.copied()
            .filter(|own| live.can_take(*own, planned.workspace_id))
            .or_else(|| live.strips_of(planned.workspace_id).next())
    }
}

impl SavedSpace {
    /// The place among its desktops of the one that it shows.
    fn shown_place(&self) -> u32 {
        let nearest = (0..)
            .zip(&self.numbers)
            .min_by_key(|(_, number)| number.abs_diff(self.shown.unwrap_or(0)));
        nearest.map_or(0, |(place, _)| place)
    }

    /// Its desktops in `target`, numbered from `first`, with `windows` on them.
    fn desktops(
        &self,
        mut windows: Vec<PlannedStrip>,
        target: WorkspaceId,
        first: u32,
    ) -> Vec<PlannedStrip> {
        (first..)
            .zip(&self.numbers)
            .map(|(virtual_index, &number)| {
                let key = SavedStripKey {
                    workspace_id: self.id,
                    virtual_index: number,
                };
                let found = windows
                    .iter()
                    .position(|strip| strip.saved.contains(&key))
                    .map(|index| windows.swap_remove(index));
                PlannedStrip {
                    virtual_index,
                    ..found.unwrap_or_else(|| PlannedStrip {
                        workspace_id: target,
                        display_id: self.display,
                        virtual_index,
                        columns: Vec::new(),
                        view: None,
                        saved: vec![key],
                        left_full_screen: false,
                        into: None,
                    })
                }
            })
            .collect()
    }
}

impl PlannedStrip {
    /// Puts the windows of `other` at its end.
    fn take_windows(&mut self, mut other: Self) {
        self.columns.append(&mut other.columns);
        self.view = self.view.or(other.view);
        // The place that a full-screen window had in the row is gone.
        if !other.left_full_screen {
            self.saved.append(&mut other.saved);
        }
    }
}

/// Puts the windows of `strip` at the end of the first desktop of its Space,
/// which is `now` if an earlier pass restored it.
fn join_first(placed: &mut Vec<PlannedStrip>, mut strip: PlannedStrip, now: Option<Entity>) {
    if let Some(first) = placed.iter_mut().find(|first| {
        first.workspace_id == strip.workspace_id && first.virtual_index == 0 && first.into.is_none()
    }) {
        first.take_windows(strip);
        return;
    }
    strip.virtual_index = 0;
    strip.into = now;
    placed.push(strip);
}
