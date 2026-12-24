//! macOS reports space membership late, in batches, and sometimes stale. This
//! module replays those reports and owns every strip change inferred from
//! them.
//!
//! A report that a window is in space S moves the window only when the window
//! is not on a display other than the one that shows S. One rule decides
//! which display a window is on:
//!
//! 1. A window at an origin the engine wrote is on the display of the strip
//!    that holds it, wherever that frame is and whatever size the app kept.
//!    That is the origin the engine placed it at, or, while an animation
//!    moves the window there, the last origin the animation wrote. Any other
//!    origin, even while the engine is moving the window, is a native move
//!    and falls to rule 3. The engine
//!    parks off-screen columns as slivers that hang past the display's edge,
//!    onto a neighboring display or onto no display at all, and an animation
//!    passes through such frames. A window whose write the app has yet to
//!    apply counts as at the frame the engine wrote.
//! 2. A window of a parked virtual workspace is the exception. The engine
//!    tucks the whole strip into a corner, so its frame is no evidence.
//! 3. Any other frame is on the display that holds its center.
//! 4. A frame with its center and the middle of its top edge on no display
//!    is stranded. An app or macOS can leave a window there, as System
//!    Settings does after you rearrange the displays in it. A stranded
//!    window is on the display of the strip that holds it, and the engine
//!    puts it back at its place in that strip. It does so as soon as the app
//!    reports the move, unless a person is dragging, and otherwise at the
//!    next report that names the window. Any other frame with its center on no display, and a stranded
//!    window of a parked virtual workspace or of a strip with no display, is
//!    no evidence.
//!
//! A display change suspends the rule between displays that were present
//! before the change began. When the arrangement moves, macOS moves the
//! parked slivers too, and files each one in the Space of whichever display
//! now holds its center. Neither its frame nor that report says where the
//! window belongs, so the report never moves a window from a strip on one such
//! display to a Space on another. A display that appeared during the change
//! gets the windows macOS files on it.
//!
//! A report with no evidence against it moves the window. A stale report for
//! another display, such as after a refused drop returned the window,
//! therefore changes nothing, however long macOS keeps it, while macOS's
//! own moves change the frame and pass. macOS can report the Space before the
//! frame, as it does for a Mission Control drop on another display, so a
//! native move that carries a window onto another display reads every Space
//! again.
//!
//! Two trades follow from the rule:
//!
//! - A failed AX frame read is no evidence, so a stale report wins for a
//!   window whose app stops responding.
//! - If macOS moves a window into another display's space without changing
//!   its frame, the report is refused. A Mission Control drag of a parked
//!   sliver into the neighboring display's space is such a move.
//!
//! The engine's own placements win while they are in progress: a held drag
//! group, and an explicit placement until the engine has finished moving its
//! windows. A space whose report names such a window waits and is read again
//! once the hold ends. A drop of a window that macOS had carried off the
//! drop's display also sends the window back when its app moves it away
//! again, and ends only once the window has stayed in place for a moment.

use std::collections::{HashMap, HashSet};
use std::time::Duration;

use bevy::ecs::entity::{Entity, EntityHashMap, EntityHashSet};
use bevy::prelude::*;
use objc2_core_foundation::CFRetained;
use tracing::{debug, warn};

use super::display::{apply_width_ratios, migrate_windows_to_space, take_migrating_widths};
use super::drag::DragState;
use super::layout::{Before, DetachedColumn, LayoutStrip};
use super::pacing::ShownFrames;
use super::workspace::PreviousStripPosition;
use super::{
    AboveOrdinaryCheck, ActiveWorkspaceMarker, AwaitingHandle, Bounds, Initializing,
    NativeFullscreenMarker, Position, PresentedOrigin, RepositionMarker, ResizeMarker,
    SelectedVirtualMarker, SpawnWindowTrigger, Unmanaged, VerifyWindowPosition, VerifyWindowSize,
};
use crate::config::Config;
use crate::manager::{Application, Display, Window, WindowManager};
use crate::platform::{WinID, WorkspaceId};
use crate::util::AXUIWrapper;

const QUERY_ATTEMPTS: u8 = 4;
/// Rounding allowed between a window's AX frame and the frame the engine
/// placed it at.
const FRAME_TOLERANCE: i32 = 2;
/// How long a window ID stays ignored after it closed or could not be
/// resolved. After that, a native list that still reports it is checked
/// again.
const IGNORE_FOR: Duration = Duration::from_secs(30);
/// How long the windows of a scattered column rejoin each other where macOS
/// lists them. After that, a window that lands beside the others was moved
/// on its own.
const REJOIN_FOR: Duration = Duration::from_secs(30);
/// How long a [`Carried`] placement sends back a window that its app moves
/// away again. T3 Code put such a window back on the display macOS had
/// carried it to after each of the engine's writes, for over a second. Past
/// this, the app's frame is its own.
const CARRIED_LIMIT: Duration = Duration::from_secs(5);
/// How long the windows of a [`Carried`] placement stay at the origins the
/// engine wrote, with no move notified, before the placement is done. In
/// recorded drops, T3 Code moved the window away again up to 0.23 s after it
/// reached its place on an idle Mac, and first did so 0.68 s after it at a
/// load average of 6 to 8. About 1.5 s leaves room for a busier app.
const CARRIED_QUIET: Duration = Duration::from_millis(1500);

pub enum NativeScope {
    ActivatedSpace(WorkspaceId),
    /// Every live space. Mission Control lets a person drop a window on any
    /// desktop of any display, and a window that a native move carried onto
    /// another display can be in a Space whose report was refused before
    /// its frame moved.
    EverySpace,
    DisplayTopology,
}

#[derive(Default)]
struct DirtySpace {
    /// The read follows a display topology change, so it moves windows
    /// grouped by their source strip, as display reconciliation always has.
    topology: bool,
    retry: QueryRetry,
}

#[derive(Default)]
enum QueryRetry {
    #[default]
    Ready,
    Backoff {
        failures: u8,
        at: Duration,
    },
    /// The report names a window the engine is placing. The space is read
    /// again when that placement ends.
    Held,
    /// The read kept failing. The space is read again on a fresh signal.
    Suspended,
}

impl QueryRetry {
    fn due(&self, now: Duration) -> bool {
        match self {
            Self::Ready => true,
            Self::Backoff { at, .. } => now >= *at,
            Self::Held | Self::Suspended => false,
        }
    }

    fn failed(&mut self, now: Duration, space: WorkspaceId) {
        let failures = match self {
            Self::Backoff { failures, .. } => *failures + 1,
            _ => 1,
        };
        if failures >= QUERY_ATTEMPTS {
            warn!(
                space,
                "Native membership query suspended until a fresh signal"
            );
            *self = Self::Suspended;
        } else {
            *self = Self::Backoff {
                failures,
                at: now + Duration::from_millis(100 << (failures - 1)),
            };
        }
    }
}

struct HeldDragGroup {
    window: Entity,
    members: Vec<Entity>,
}

/// An explicit placement the engine is still moving into place.
struct Placing {
    members: Vec<Entity>,
    /// The layout frames seen on the last pass. A placement is done once its
    /// windows stop moving and these stay the same for a pass.
    targets: Vec<(Entity, IRect)>,
    maximized: Option<Before>,
    carried: Option<Carried>,
}

/// A drop of a window that macOS had moved off the drop's display, as it
/// does during a drag with "Displays have separate Spaces" on. Its app can
/// keep putting the window back there after each of the engine's writes, and
/// macOS lists it in that display's Space meanwhile.
#[derive(Default)]
struct Carried {
    /// The members that were at the origin the engine wrote on some pass. One
    /// that its app then moves away goes back. A member that never got there,
    /// because its app ignores the engine's writes, holds nothing.
    reached: EntityHashSet,
    /// [`CARRIED_LIMIT`] after the first pass.
    until: Option<Duration>,
    /// Since when every member that reached its place stayed there, and no
    /// member's move was notified.
    quiet_since: Option<Duration>,
}

impl Carried {
    /// Whether the placement still holds `members`: one is still moving, one
    /// that reached its place is away from it, which sends it back, or they
    /// have been still at their places for less than [`CARRIED_QUIET`].
    fn holds(
        &mut self,
        world: &mut World,
        members: &[Entity],
        moving: &mut QueryState<(), Moving>,
        now: Duration,
    ) -> bool {
        if now >= *self.until.get_or_insert(now + CARRIED_LIMIT) {
            return false;
        }
        let mut unsettled = false;
        for &member in members {
            let Some(frame) = world.get::<Window>(member).map(|window| window.frame()) else {
                continue;
            };
            let still = moving.get(world, member).is_err();
            if at_written_origin(world, member, frame) {
                self.reached.insert(member);
            } else if self.reached.contains(&member) {
                unsettled = true;
                if still {
                    return_to_strip(world, member);
                }
            }
            unsettled |= !still;
        }
        if unsettled {
            self.quiet_since = None;
            return true;
        }
        if now < *self.quiet_since.get_or_insert(now) + CARRIED_QUIET {
            return true;
        }
        // The frames above are what the app reported. A busy app reports a
        // move late, so the window server, which shows the window without
        // waiting on the app, has the last word before the hold ends.
        if self.shown_away(world, members, moving) {
            self.quiet_since = None;
            return true;
        }
        false
    }

    /// Whether the window server shows a member that reached its place away
    /// from it. Sends each such member back.
    fn shown_away(
        &self,
        world: &mut World,
        members: &[Entity],
        moving: &mut QueryState<(), Moving>,
    ) -> bool {
        let reached: Vec<_> = members
            .iter()
            .filter(|member| self.reached.contains(*member))
            .filter_map(|&member| Some((world.get::<Window>(member)?.id(), member)))
            .collect();
        if reached.is_empty() {
            return false;
        }
        let ids: Vec<_> = reached.iter().map(|&(id, _)| id).collect();
        let Some(shown) = world
            .get_resource::<ShownFrames>()
            .map(|frames| frames.now(&ids))
        else {
            return false;
        };
        let mut away = false;
        for (id, frame) in shown {
            let Some(&(_, member)) = reached.iter().find(|&&(reached, _)| reached == id) else {
                continue;
            };
            let Some(margins) = world.get::<Window>(member).map(|window| window.margins()) else {
                continue;
            };
            if at_written_origin(world, member, margins.tracked(frame)) {
                continue;
            }
            away = true;
            if moving.get(world, member).is_err() {
                return_to_strip(world, member);
            }
        }
        away
    }
}

/// A group a placement left in no strip, because the destination display
/// showed none. A later native report adds it as one item, maximized again
/// when it was.
struct Stripless {
    members: Vec<Entity>,
    maximized: Option<Before>,
}

struct IgnoredWindow {
    /// What the window had when it closed. `None` for a window no app could
    /// resolve, or a closed window without an element or an app.
    closed: Option<ClosedWindow>,
    until: Duration,
}

/// Native and AX lists can replay a closed window's element for a moment
/// after the close. Only its own app can list a different element for it,
/// which is a live window again.
struct ClosedWindow {
    app: Entity,
    element: CFRetained<AXUIWrapper>,
}

#[derive(Default, Resource)]
pub struct NativeMembership {
    dirty: HashMap<WorkspaceId, DirtySpace>,
    /// Every live space is to be read.
    all_spaces: bool,
    /// The next read of every space follows a display topology change.
    topology: bool,
    held: Option<HeldDragGroup>,
    placing: Vec<Placing>,
    stripless: Vec<Stripless>,
    scattered: Vec<ScatteredColumn>,
    ignored: HashMap<WinID, IgnoredWindow>,
}

/// A column whose windows macOS is moving to another Space: the columns of a
/// destroyed Space, and a column a read moved only part of while a display
/// change is in progress. macOS can list the windows in their new Space over
/// several reads, so each read joins the ones that landed in one strip back
/// into one column.
struct ScatteredColumn {
    column: DetachedColumn,
    until: Duration,
}

impl NativeMembership {
    pub fn request(&mut self, scope: NativeScope) {
        match scope {
            NativeScope::ActivatedSpace(space) => {
                self.dirty.entry(space).or_default().retry = QueryRetry::Ready;
            }
            NativeScope::EverySpace => self.all_spaces = true,
            NativeScope::DisplayTopology => {
                self.all_spaces = true;
                self.topology = true;
            }
        }
    }

    /// Holds `members`, which the engine just placed explicitly, against
    /// native reports until the engine has moved them into place.
    /// `maximized` is what they return to when they are a maximized window
    /// that joined no strip yet. `carried` says that macOS had moved them off
    /// the display the engine places them on.
    pub fn placed(&mut self, members: Vec<Entity>, maximized: Option<Before>, carried: bool) {
        debug!(?members, "Explicit placement holds native membership");
        self.placing.retain(|placing| {
            !placing
                .members
                .iter()
                .any(|member| members.contains(member))
        });
        self.placing.push(Placing {
            members,
            targets: Vec::new(),
            maximized,
            carried: carried.then(Carried::default),
        });
    }

    /// Restarts the quiet time of each carried placement of `member`, whose
    /// move macOS notified. The engine can run no frame for a few hundred
    /// milliseconds while an app is busy, and in that time the app can move
    /// the window away and the engine's write can put it back, so no pass sees
    /// it away. The notification still arrives.
    pub fn moved(&mut self, member: Entity) {
        for placing in &mut self.placing {
            if placing.members.contains(&member)
                && let Some(carried) = &mut placing.carried
            {
                carried.quiet_since = None;
            }
        }
    }

    /// Remembers the columns of `strip`, whose Space macOS destroyed, so its
    /// windows form the same columns where macOS lists them next.
    pub fn space_destroyed(&mut self, strip: &LayoutStrip, now: Duration) {
        let columns = (0..strip.len()).filter_map(|index| strip.copy_column(index));
        self.scatter(columns, now);
    }

    fn scatter(&mut self, columns: impl IntoIterator<Item = DetachedColumn>, now: Duration) {
        self.scattered.retain(|scattered| now <= scattered.until);
        for column in columns {
            let windows = column.windows();
            // The rest of a column macOS is already moving stays part of it.
            let known = self.scattered.iter().any(|scattered| {
                let remembered = scattered.column.windows();
                windows.iter().all(|window| remembered.contains(window))
            });
            if windows.len() < 2 || known {
                continue;
            }
            self.scattered.retain(|scattered| {
                !scattered
                    .column
                    .windows()
                    .iter()
                    .any(|window| windows.contains(window))
            });
            self.scattered.push(ScatteredColumn {
                column,
                until: now + REJOIN_FOR,
            });
        }
    }

    /// After a display pass placed windows: forgets each scattered column
    /// whose windows that pass put back in one column, so a person can split
    /// them again, and reads every Space as a topology read.
    pub fn display_pass(world: &mut World) {
        world.resource_scope(|world, mut native: Mut<NativeMembership>| {
            native.request(NativeScope::DisplayTopology);
            native.scattered.retain(|scattered| {
                let Some(column) = scattered
                    .column
                    .clone()
                    .retain(|window| world.get::<Window>(window).is_some())
                else {
                    return false;
                };
                let first = column.windows()[0];
                !world.query::<&LayoutStrip>().iter(world).any(|strip| {
                    strip
                        .index_of(first)
                        .is_ok_and(|index| strip.column_is(index, &column))
                })
            });
        });
    }

    pub fn needs_frame(&self, now: Duration) -> bool {
        !self.placing.is_empty()
            || self.all_spaces
            || self.dirty.values().any(|dirty| dirty.retry.due(now))
    }

    fn owned(&self, member: Entity) -> bool {
        self.held
            .as_ref()
            .is_some_and(|held| held.members.contains(&member))
            || self
                .placing
                .iter()
                .any(|placing| placing.members.contains(&member))
    }

    /// Reads every live space again when some report waited for a placement
    /// to end. Reading only the spaces that waited would miss a window that
    /// macOS moved on to a third space during the hold. A hold that no report
    /// waited for reads nothing.
    fn release(&mut self) {
        if self
            .dirty
            .values()
            .any(|dirty| matches!(dirty.retry, QueryRetry::Held))
        {
            self.all_spaces = true;
        }
    }

    /// `member` and the windows that move with it: its native tabs, or the
    /// rest of its stripless group.
    fn group(&self, world: &mut World, member: Entity) -> Vec<Entity> {
        world
            .query::<&LayoutStrip>()
            .iter(world)
            .find_map(|strip| strip.tab_group(member))
            .or_else(|| {
                self.stripless
                    .iter()
                    .find(|group| group.members.contains(&member))
                    .map(|group| group.members.clone())
            })
            .unwrap_or_else(|| vec![member])
    }
}

pub(super) fn register(app: &mut App) {
    app.init_resource::<NativeMembership>()
        .add_observer(forget_removed_window)
        .add_observer(accept_created_window)
        .add_systems(
            Update,
            (capture_activations, reconcile.run_if(membership_work))
                .chain()
                .after(super::drag::drag_watchdog)
                .after(super::drag::drag_events)
                .in_set(super::UpdateSet::Focus)
                .run_if(not_initializing),
        )
        .add_systems(
            PostUpdate,
            observe_placements
                .after(super::systems::verify_window_position)
                .after(super::triggers::window_resize_verifier)
                .after(super::triggers::settle_width_requests)
                .in_set(super::PostUpdateSet::Animate)
                .run_if(not_initializing)
                .run_if(|native: Res<NativeMembership>| !native.placing.is_empty()),
        );
}

fn forget_removed_window(
    removed: On<Remove<Window>>,
    windows: Query<(&Window, Option<&ChildOf>)>,
    time: Res<Time>,
    mut native: ResMut<NativeMembership>,
) {
    if let Ok((window, app)) = windows.get(removed.entity) {
        let closed = app
            .zip(window.element())
            .map(|(app, element)| ClosedWindow {
                app: app.parent(),
                element,
            });
        native.ignored.insert(
            window.id(),
            IgnoredWindow {
                closed,
                until: time.elapsed() + IGNORE_FOR,
            },
        );
    }
}

fn accept_created_window(
    created: On<Insert<Window>>,
    windows: Query<&Window>,
    mut native: ResMut<NativeMembership>,
) {
    if let Ok(window) = windows.get(created.entity) {
        native.ignored.remove(&window.id());
    }
}

fn not_initializing(initializing: Option<Res<Initializing>>) -> bool {
    initializing.is_none()
}

fn membership_work(native: Res<NativeMembership>, drag: Res<DragState>, time: Res<Time>) -> bool {
    native.all_spaces
        || native
            .dirty
            .values()
            .any(|dirty| dirty.retry.due(time.elapsed()))
        || native.held.as_ref().map(|held| held.window) != drag.held_window()
}

fn capture_activations(
    activated: Populated<
        &LayoutStrip,
        (
            Added<ActiveWorkspaceMarker>,
            Without<NativeFullscreenMarker>,
        ),
    >,
    mut native: ResMut<NativeMembership>,
) {
    for strip in &activated {
        native.request(NativeScope::ActivatedSpace(strip.id()));
    }
}

/// The windows the engine is moving or waiting to move.
type Moving = Or<(
    With<RepositionMarker>,
    With<ResizeMarker>,
    With<VerifyWindowPosition>,
    With<VerifyWindowSize>,
    With<AwaitingHandle>,
)>;

fn live_spaces(world: &mut World) -> Vec<(WorkspaceId, Entity)> {
    let mut seen = HashSet::new();
    world
        .query::<(&LayoutStrip, &ChildOf, Has<NativeFullscreenMarker>)>()
        .iter(world)
        .filter_map(|(strip, child, fullscreen)| {
            (!fullscreen && seen.insert(strip.id())).then_some((strip.id(), child.parent()))
        })
        .collect()
}

fn reconcile(world: &mut World) {
    let mut found: Vec<Window> = Vec::new();
    world.resource_scope(|world, mut native: Mut<NativeMembership>| {
        let held = world.resource::<DragState>().held_window();
        if native.held.as_ref().map(|held| held.window) != held {
            if native.held.is_some() {
                native.release();
            }
            native.held = held.map(|window| HeldDragGroup {
                window,
                members: native.group(world, window),
            });
        }
        for group in &mut native.stripless {
            group
                .members
                .retain(|member| world.get::<Window>(*member).is_some());
        }
        native.stripless.retain(|group| {
            !group.members.is_empty()
                && group.members.iter().all(|member| stripless(world, *member))
        });
        let spaces = live_spaces(world);
        let live = |space: &WorkspaceId| spaces.iter().any(|(live, _)| live == space);
        if native.dirty.keys().any(|space| !live(space)) {
            native.all_spaces = true;
            native.topology = true;
        }
        if std::mem::take(&mut native.all_spaces) {
            let topology = std::mem::take(&mut native.topology);
            for (space, _) in &spaces {
                let dirty = native.dirty.entry(*space).or_default();
                dirty.topology |= topology;
                dirty.retry = QueryRetry::Ready;
            }
        }
        native.dirty.retain(|space, _| live(space));
        if world
            .get_resource::<super::display::DisplayReconcileState>()
            .is_some_and(super::display::DisplayReconcileState::is_settling)
        {
            return;
        }
        let now = world.resource::<Time>().elapsed();
        native.ignored.retain(|_, ignored| ignored.until > now);
        for (space, display) in spaces {
            let Some(mut dirty) = native.dirty.remove(&space) else {
                continue;
            };
            if !dirty.retry.due(now) {
                native.dirty.insert(space, dirty);
                continue;
            }
            match world
                .resource::<WindowManager>()
                .windows_in_workspace(space)
            {
                Ok(ids) => {
                    let fresh = discover_unresolved(world, &ids, &mut native.ignored, now);
                    let unresolved = !fresh.is_empty();
                    // A window on every Space is listed for each of them.
                    for window in fresh {
                        if !found.iter().any(|known| known.id() == window.id()) {
                            found.push(window);
                        }
                    }
                    let held =
                        reconcile_space(world, &mut native, space, display, &ids, dirty.topology);
                    if unresolved {
                        dirty.retry.failed(now, space);
                    } else if held {
                        dirty.retry = QueryRetry::Held;
                    } else {
                        continue;
                    }
                }
                Err(error) => {
                    debug!(space, %error, "Native membership query failed");
                    dirty.retry.failed(now, space);
                }
            }
            native.dirty.insert(space, dirty);
        }
    });
    // A window's own observers use `NativeMembership`, which the world does
    // not hold inside the scope.
    if !found.is_empty() {
        world.trigger(SpawnWindowTrigger(found));
    }
}

/// Asks the apps for the listed windows the engine does not know, and returns
/// the ones they resolve. A closed window can come back only through its own
/// app, so when every unknown window closed, only their apps are asked.
fn discover_unresolved(
    world: &mut World,
    ids: &[WinID],
    ignored: &mut HashMap<WinID, IgnoredWindow>,
    now: Duration,
) -> Vec<Window> {
    let known: HashSet<_> = world
        .query::<&Window>()
        .iter(world)
        .map(|window| window.id())
        .collect();
    let unresolved: HashSet<_> = ids
        .iter()
        .copied()
        .filter(|id| {
            !known.contains(id)
                && ignored
                    .get(id)
                    .is_none_or(|ignored| ignored.closed.is_some())
        })
        .collect();
    if unresolved.is_empty() {
        return Vec::new();
    }
    let closed_apps: Option<HashSet<Entity>> = unresolved
        .iter()
        .map(|id| ignored.get(id)?.closed.as_ref().map(|closed| closed.app))
        .collect();
    let config = world.resource::<Config>().clone();
    let listed: Vec<_> = world
        .query::<(
            Entity,
            &Application,
            Option<&crate::ecs::AwaitingAccessibility>,
        )>()
        .iter(world)
        .filter(|(app, _, awaiting)| {
            awaiting.is_none_or(crate::ecs::AwaitingAccessibility::is_answered)
                && closed_apps.as_ref().is_none_or(|apps| apps.contains(app))
        })
        .flat_map(|(_, app, _)| app.window_list(&config).windows)
        .filter(|window| unresolved.contains(&window.id()))
        .collect();
    for id in &unresolved {
        if !listed.iter().any(|window| window.id() == *id) {
            ignored.insert(
                *id,
                IgnoredWindow {
                    closed: None,
                    until: now + IGNORE_FOR,
                },
            );
        }
    }
    let fresh: Vec<_> = listed
        .into_iter()
        .filter(|window| {
            ignored
                .get(&window.id())
                .and_then(|ignored| ignored.closed.as_ref())
                .is_none_or(|closed| !window.is_current_element(&closed.element))
        })
        .collect();
    for window in &fresh {
        ignored.remove(&window.id());
    }
    fresh
}

fn stripless(world: &mut World, member: Entity) -> bool {
    world.get::<Window>(member).is_some()
        && !world
            .query::<&LayoutStrip>()
            .iter(world)
            .any(|strip| strip.contains(member))
}

/// Whether macOS filed `member` in a space on `display` only because a
/// display moved: its strip is on another display, and both displays were
/// present before the display change began. macOS moves the off-screen
/// columns the engine parks past a display's edge, so their frames are no
/// evidence either way. A display that appeared since then gets the windows
/// macOS files on it.
fn refiled_by_arrangement(world: &mut World, member: Entity, display: Entity) -> bool {
    let Some(home) = world
        .query::<(&LayoutStrip, &ChildOf)>()
        .iter(world)
        .find(|(strip, _)| strip.contains(member))
        .map(|(_, child)| child.parent())
    else {
        return false;
    };
    world
        .get_resource::<super::display::DisplayReconcileState>()
        .is_some_and(|state| state.both_kept(home, display))
}

/// Where a window is, by the rule in the module docs.
enum Shown {
    On(Entity),
    /// Off every display, and in a strip on this display.
    Stranded(Entity),
}

/// Whether a window of `members` is on a display other than `display`. A
/// window stranded off every display goes back to its strip there.
fn on_another_display(world: &mut World, members: &[Entity], display: Entity) -> bool {
    let mut elsewhere = false;
    for &member in members {
        let shown = match window_display(world, member) {
            Some(Shown::On(shown)) => shown,
            Some(Shown::Stranded(home)) => {
                if home != display {
                    return_to_strip(world, member);
                }
                home
            }
            None => continue,
        };
        elsewhere |= shown != display;
    }
    elsewhere
}

/// Moves `member` back to the origin its strip placed it at, and checks that
/// it lands there.
fn return_to_strip(world: &mut World, member: Entity) {
    let Some(origin) = world.get::<PresentedOrigin>(member).map(|origin| origin.0) else {
        return;
    };
    if let Some(mut position) = world.get_mut::<Position>(member) {
        position.0 = origin;
    }
    world
        .entity_mut(member)
        .insert(VerifyWindowPosition::default());
}

/// The display `member` is on, by the rule in the module docs. `None` is no
/// evidence either way.
fn window_display(world: &mut World, member: Entity) -> Option<Shown> {
    let frame = {
        let mut window = world.get_mut::<Window>(member)?;
        // The engine's own write is still on its way. The OS frame is the one
        // the window is leaving, and reading it would wait on the app, so the
        // frame the engine wrote is the evidence.
        if window.write_pending() {
            window.frame()
        } else {
            window.update_frame().ok()?
        }
    };
    let written = at_written_origin(world, member, frame);
    let strip = world
        .query::<(&LayoutStrip, &ChildOf, Has<PreviousStripPosition>)>()
        .iter(world)
        .find(|(strip, _, _)| strip.contains(member))
        .map(|(_, child, parked)| (child.parent(), parked));
    if written && let Some((display, parked)) = strip {
        return (!parked).then_some(Shown::On(display));
    }
    let displays: Vec<_> = world
        .query::<(Entity, &Display)>()
        .iter(world)
        .map(|(entity, display)| (entity, display.bounds()))
        .collect();
    if let Some(&(shown, _)) = displays
        .iter()
        .find(|(_, bounds)| bounds.contains(frame.center()))
    {
        return Some(Shown::On(shown));
    }
    if !stranded(frame, displays.iter().map(|(_, bounds)| *bounds)) {
        return None;
    }
    match strip {
        Some((home, false)) if world.get::<Display>(home).is_some() => Some(Shown::Stranded(home)),
        _ => None,
    }
}

/// Whether the frame `member` has is on a display other than `display`, at an
/// origin the engine did not write: where its app opened or put it, rather
/// than a column the engine parked past an edge.
pub fn shown_on_another_display(world: &mut World, member: Entity, display: Entity) -> bool {
    let Some(frame) = world.get::<Window>(member).map(|window| window.frame()) else {
        return false;
    };
    if at_written_origin(world, member, frame) {
        return false;
    }
    world
        .query::<(Entity, &Display)>()
        .iter(world)
        .any(|(other, shown)| other != display && shown.bounds().contains(frame.center()))
}

/// Whether `frame` is at an origin the engine wrote for `member`.
/// `PresentedOrigin` is where the engine is taking the window. While a
/// `RepositionMarker` animates it, `Position` is the last frame the engine
/// wrote. Otherwise `Position` can hold a native move the engine adopted.
/// Only the origin counts: an app that refuses to make a window shorter than
/// its minimum allows keeps the origin the engine wrote.
fn at_written_origin(world: &World, member: Entity, frame: IRect) -> bool {
    let near = |a: IVec2, b: IVec2| (a - b).abs().max_element() <= FRAME_TOLERANCE;
    let animated = world.get::<RepositionMarker>(member).is_some();
    [
        world.get::<PresentedOrigin>(member).map(|origin| origin.0),
        world
            .get::<Position>(member)
            .filter(|_| animated)
            .map(|position| position.0),
    ]
    .into_iter()
    .flatten()
    .any(|origin| near(frame.min, origin))
}

/// Whether `frame` is stranded off every display, by rule 4 in the module
/// docs: its center and the middle of its top edge are on no display.
pub fn stranded(frame: IRect, displays: impl IntoIterator<Item = IRect>) -> bool {
    let top = IVec2::new(frame.center().x, frame.min.y);
    !displays
        .into_iter()
        .any(|bounds| bounds.contains(frame.center()) || bounds.contains(top))
}

/// Moves the managed windows `ids` lists for `space` into its strips. Returns
/// whether a window the engine is placing kept the space from being read in
/// full.
fn reconcile_space(
    world: &mut World,
    native: &mut NativeMembership,
    space: WorkspaceId,
    display: Entity,
    ids: &[WinID],
    topology: bool,
) -> bool {
    // A window that waits for its level check before it tiles joins a strip
    // when the check ends, where its rules place it.
    let managed: HashMap<_, _> = world
        .query::<(Entity, &Window, Has<Unmanaged>, Option<&AboveOrdinaryCheck>)>()
        .iter(world)
        .filter(|(_, _, unmanaged, check)| {
            !unmanaged && check.is_none_or(|check| check.tiled_from.is_some())
        })
        .map(|(entity, window, _, _)| (window.id(), entity))
        .collect();
    let mut held = false;
    let mut admitted = Vec::new();
    let mut seen = EntityHashSet::default();
    for candidate in ids.iter().filter_map(|id| managed.get(id).copied()) {
        if !seen.insert(candidate) {
            continue;
        }
        let members = native.group(world, candidate);
        seen.extend(members.iter().copied());
        let already_here = world
            .query::<(&LayoutStrip, Has<NativeFullscreenMarker>)>()
            .iter(world)
            .any(|(strip, fullscreen)| {
                (strip.id() == space || fullscreen) && strip.contains(candidate)
            });
        if already_here {
            continue;
        }
        if members.iter().any(|member| native.owned(*member)) {
            held = true;
            continue;
        }
        if topology && refiled_by_arrangement(world, candidate, display) {
            debug!(
                ?members,
                space, "Ignoring a native report that only follows the new display arrangement"
            );
            continue;
        }
        if on_another_display(world, &members, display) {
            debug!(
                ?members,
                space, "Ignoring a stale native report for another display"
            );
            continue;
        }
        admitted.push(members);
    }
    if !admitted.is_empty() {
        apply_native_move(world, native, space, display, &admitted, topology);
        for members in &admitted {
            let maximized = native
                .stripless
                .iter()
                .find(|group| group.members == *members)
                .and_then(|group| group.maximized.clone());
            if let Some(before) = maximized
                && let Some(mut strip) = world
                    .query::<&mut LayoutStrip>()
                    .iter_mut(world)
                    .find(|strip| strip.contains(members[0]))
            {
                strip.adopt_maximized(members[0], before);
            }
        }
    }
    held
}

fn apply_native_move(
    world: &mut World,
    native: &mut NativeMembership,
    space: WorkspaceId,
    display: Entity,
    groups: &[Vec<Entity>],
    topology: bool,
) {
    let admitted: EntityHashSet = groups.iter().flatten().copied().collect();
    // When a display returns, macOS can file a stack's windows back in the
    // Space they left, then list them in the new Space one ordinary read at
    // a time.
    let reconciling = topology
        || world
            .get_resource::<super::display::DisplayReconcileState>()
            .is_some_and(super::display::DisplayReconcileState::is_reconciling);
    if reconciling {
        let split = split_columns(world, space, &admitted);
        let now = world.resource::<Time>().elapsed();
        native.scatter(split, now);
    }
    let batch = topology
        || world
            .query::<(&LayoutStrip, Option<&ChildOf>, Has<NativeFullscreenMarker>)>()
            .iter(world)
            .any(|(strip, child, fullscreen)| {
                if fullscreen || strip.id() == space {
                    return false;
                }
                let matches: Vec<_> = strip
                    .all_windows()
                    .into_iter()
                    .filter(|entity| admitted.contains(entity))
                    .collect();
                let Some(first) = matches.first() else {
                    return false;
                };
                let first_group = strip.tab_group(*first).unwrap_or_else(|| vec![*first]);
                child.is_none() || matches.iter().any(|entity| !first_group.contains(entity))
            });
    if batch {
        migrate_windows_to_space(world, display, space, &admitted);
    }
    for members in groups {
        let placed = world
            .query::<&LayoutStrip>()
            .iter(world)
            .any(|strip| strip.contains(members[0]));
        if !batch || !placed {
            append_native_group(world, space, members);
        }
    }
    rejoin_scattered(world, &mut native.scattered, space);
}

/// The columns outside `space` that `admitted` takes only part of.
fn split_columns(
    world: &mut World,
    space: WorkspaceId,
    admitted: &EntityHashSet,
) -> Vec<DetachedColumn> {
    world
        .query::<(&LayoutStrip, Has<NativeFullscreenMarker>)>()
        .iter(world)
        .filter(|(strip, fullscreen)| !fullscreen && strip.id() != space)
        .flat_map(|(strip, _)| (0..strip.len()).filter_map(|index| strip.copy_column(index)))
        .filter(|column| {
            let windows = column.windows();
            let moving = windows
                .iter()
                .filter(|window| admitted.contains(*window))
                .count();
            moving > 0 && moving < windows.len()
        })
        .collect()
}

/// Joins the windows of each scattered column that sit in one strip of
/// `space` back into one column, at the leftmost of their columns. A scattered
/// column is forgotten once all its windows are back together, once none of
/// them is managed, or once its time is up.
fn rejoin_scattered(world: &mut World, scattered: &mut Vec<ScatteredColumn>, space: WorkspaceId) {
    let now = world.resource::<Time>().elapsed();
    scattered.retain(|scattered| {
        let windows = scattered.column.windows();
        if now > scattered.until || !windows.iter().any(|w| world.get::<Window>(*w).is_some()) {
            return false;
        }
        let Some(mut strip) = world
            .query::<&mut LayoutStrip>()
            .iter_mut(world)
            .find(|strip| strip.id() == space && windows.iter().any(|w| strip.contains(*w)))
        else {
            return true;
        };
        let present: Vec<_> = windows
            .iter()
            .copied()
            .filter(|window| strip.contains(*window))
            .collect();
        let gap = present
            .iter()
            .filter_map(|window| strip.index_of(*window).ok())
            .min();
        let column = scattered
            .column
            .clone()
            .retain(|window| present.contains(&window));
        if let (Some(gap), Some(column)) = (gap, column)
            && !strip.column_is(gap, &column)
        {
            debug!(?present, space, "Rejoining a column macOS moved apart");
            for window in &present {
                strip.remove(*window);
            }
            strip.insert_column(gap, column);
        }
        present.len() < windows.len()
    });
}

fn append_native_group(world: &mut World, space: WorkspaceId, members: &[Entity]) {
    let target = world
        .query::<(
            Entity,
            &LayoutStrip,
            Has<ActiveWorkspaceMarker>,
            Has<SelectedVirtualMarker>,
        )>()
        .iter(world)
        .filter(|(_, strip, _, _)| strip.id() == space)
        .min_by_key(|(_, strip, active, selected)| (!active, !selected, strip.virtual_index))
        .map(|(entity, _, _, _)| entity);
    let Some(target) = target else {
        return;
    };
    // A group that changes display keeps the share of the display each
    // window had, as a display move by command does.
    let display = world.get::<ChildOf>(target).map(ChildOf::parent);
    let moving: EntityHashSet = members.iter().copied().collect();
    let sources: Vec<Entity> = world
        .query::<(Entity, &LayoutStrip)>()
        .iter(world)
        .filter(|(entity, strip)| {
            *entity != target && members.iter().any(|member| strip.contains(*member))
        })
        .map(|(entity, _)| entity)
        .collect();
    let ratios: EntityHashMap<f64> = display
        .map(|display| {
            sources
                .iter()
                .flat_map(|source| take_migrating_widths(world, *source, display, &moving))
                .collect()
        })
        .unwrap_or_default();
    for (entity, mut strip) in world.query::<(Entity, &mut LayoutStrip)>().iter_mut(world) {
        if entity == target {
            strip.append_tab_group(members);
        } else {
            for member in members {
                strip.remove(*member);
            }
        }
    }
    if let Some(display) = display {
        apply_width_ratios(world, display, ratios);
    }
}

/// Ends each explicit placement once its windows are gone, or have stopped
/// moving with the same layout frames for a pass, and reads again the spaces
/// that waited for it.
fn observe_placements(world: &mut World) {
    world.resource_scope(|world, mut native: Mut<NativeMembership>| {
        let mut moving = world.query_filtered::<(), Moving>();
        let now = world.resource::<Time>().elapsed();
        let mut ended = false;
        for mut placing in std::mem::take(&mut native.placing) {
            placing.members.retain(|member| {
                world.get::<Window>(*member).is_some() && world.get::<Unmanaged>(*member).is_none()
            });
            let gone = placing.members.is_empty();
            let targets = layout_frames(world, &placing.members);
            // A person who takes a member again moves it themselves.
            if world
                .resource::<DragState>()
                .held_window()
                .is_some_and(|held| placing.members.contains(&held))
            {
                placing.carried = None;
            }
            let held = placing
                .carried
                .as_mut()
                .is_some_and(|carried| carried.holds(world, &placing.members, &mut moving, now));
            let settled = targets == placing.targets
                && !held
                && !placing
                    .members
                    .iter()
                    .any(|member| moving.get(world, *member).is_ok());
            if !gone && !settled {
                placing.targets = targets;
                native.placing.push(placing);
                continue;
            }
            debug!(members = ?placing.members, "Explicit placement released");
            ended = true;
            if !gone
                && placing
                    .members
                    .iter()
                    .all(|member| stripless(world, *member))
            {
                native.stripless.push(Stripless {
                    members: placing.members,
                    maximized: placing.maximized,
                });
            }
        }
        if ended {
            native.release();
        }
    });
}

fn layout_frames(world: &World, members: &[Entity]) -> Vec<(Entity, IRect)> {
    members
        .iter()
        .filter_map(|member| {
            let position = world.get::<Position>(*member)?;
            let bounds = world.get::<Bounds>(*member)?;
            Some((
                *member,
                IRect::from_corners(position.0, position.0 + bounds.0),
            ))
        })
        .collect()
}
