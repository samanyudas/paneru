//! Random sequences in which apps and displays misbehave.
//!
//! The drivers in `property_invariants.rs` press Miri's own commands in a world
//! that answers at once: one app, the second display on the right, and time to
//! settle after every action. Most bugs that people report need the opposite.
//! Here two apps stop answering, land moves late, move, resize and hide their
//! windows, and enter full screen, while displays, the Dock and the lock screen
//! change, often before the engine has handled the last action.
//!
//! In between, the layout only has to hold together. Once every app answers
//! again, each window must be tracked once, on the display macOS has it on, at
//! the frame the engine thinks it has, and within reach.

use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use bevy::ecs::system::RunSystemOnce as _;
use bevy::math::{IRect, IVec2};
use bevy::prelude::{ChildOf, Entity, Has, Or, With, Without, World};
use objc2_core_foundation::CGPoint;

use super::*;
use crate::commands::{Command, Direction, MoveFocus, Operation, ResizeDirection, Side};
use crate::config::{
    Config, DisplayLayoutPolicy, DisplayTarget, InitialWindowWidth, MainOptions, WindowParams,
};
use crate::ecs::conflict::{
    CONFLICT_WINDOW, MULTI_WINDOW_MIN_WINDOWS, MULTI_WINDOW_REVERSALS_EACH,
    SINGLE_WINDOW_REVERSALS, WindowConflictGuard,
};
use crate::ecs::layout::{Column, LayoutStrip};
use crate::ecs::overview::bar::{Name, Tab};
use crate::ecs::overview::{
    Input, Motion, Overview, OverviewScreen, OverviewScreenHandle, RowScene, Scene,
};
use crate::ecs::slice_photos::Photo;
use crate::ecs::state::{PaneruState, SaveSession, StateFile, periodic_state_save};
use crate::ecs::workspace::row::Row;
use crate::ecs::{
    ActiveDisplayMarker, ActiveWorkspaceMarker, DockPosition, FocusedMarker,
    NativeFullscreenMarker, Position, RepositionMarker, Scrolling, SelectedVirtualMarker,
    SpawnWindowTrigger, Unmanaged, WidthLimits, WidthRatio,
};
use crate::events::{Event, MouseButton};
use crate::manager::{Display, DockFrame, Size, Window};
use crate::platform::{Modifiers, Pid, WinID, WorkspaceId};

const BUILTIN: u32 = TEST_DISPLAY_ID;
const EXTERNAL: u32 = EXT_DISPLAY_ID;
const SECOND_APP: Pid = 7;
const APPS: [Pid; 2] = [TEST_PROCESS_ID, SECOND_APP];
const MAX_WINDOWS: usize = 9;

/// Longer than the engine's longest rest between questions to a busy app.
const RECOVERY: u64 = 35_000;

/// Where the second display sits, seen from the built-in one.
#[derive(Clone, Copy, Debug)]
enum Place {
    Left,
    Right,
    Above,
    Below,
}

impl Place {
    fn bounds(self) -> IRect {
        let (x, y) = match self {
            Self::Left => (-EXT_DISPLAY_WIDTH, 0),
            Self::Right => (TEST_DISPLAY_WIDTH, 0),
            Self::Above => (0, -EXT_DISPLAY_HEIGHT),
            Self::Below => (0, TEST_DISPLAY_HEIGHT),
        };
        IRect::new(x, y, x + EXT_DISPLAY_WIDTH, y + EXT_DISPLAY_HEIGHT)
    }
}

fn builtin_bounds() -> IRect {
    IRect::new(0, 0, TEST_DISPLAY_WIDTH, TEST_DISPLAY_HEIGHT)
}

/// How the world is when Miri starts.
#[derive(Clone, Copy, Debug)]
struct Start {
    place: Place,
    /// The second app already runs but does not answer yet.
    second_app_busy: bool,
}

/// What macOS does with the desktops when the second display goes away. All
/// three were recorded on a real Mac: see `reconnect.rs`.
#[derive(Clone, Copy, Debug)]
enum Merge {
    Keeps,
    DropsBuiltin,
    DropsExternal,
}

#[derive(Clone, Copy, Debug)]
enum Dock {
    Hidden,
    Bottom,
    Left,
    Right,
}

/// One thing that happens. A `usize` picks among the windows or apps it can
/// happen to at that moment. An action that can happen to none is skipped.
#[derive(Clone, Debug)]
enum Act {
    Press(Operation),
    Click(usize),
    Open(usize),
    Close(usize),
    Minimize(usize),
    Restore(usize),
    /// The app stops answering. Moves sent to it wait until it recovers.
    StopAnswering(usize),
    Recover(usize),
    /// The app answers, but moves its window only at `LandMoves`.
    DelayMoves(usize),
    LandMoves(usize),
    /// The window moves without Miri asking, to this share of a display.
    MoveItself(usize, bool, i32, i32),
    ResizeItself(usize, i32, i32),
    RefuseNarrow(usize, i32),
    Hide(usize),
    Show(usize),
    ChangeDock(Dock),
    Lock,
    Unlock,
    EnterFullScreen(usize),
    LeaveFullScreen(usize),
    Unplug {
        merge: Merge,
        early_space_change: bool,
    },
    Replug,
    /// The engine saves its session, as it does every five minutes.
    SaveSession,
    /// The engine dies on the spot, and Miri starts a new one.
    Crash,
}

/// Every kind of misbehavior the sequences must contain.
const FAULTS: [&str; 20] = [
    "display left",
    "display right",
    "display above",
    "display below",
    "app busy at start",
    "app stops answering",
    "app recovers",
    "moves delayed",
    "moves land late",
    "window moves itself",
    "window resizes itself",
    "window refuses narrow",
    "app hides",
    "app shows",
    "dock changes",
    "screen locks",
    "unplug",
    "unplug with full screen",
    "replug",
    "action before the last one settled",
];

type Counts = BTreeMap<&'static str, usize>;

/// An action and how long the world waits after it, in milliseconds.
type Step = (Act, u64);

const PAUSES: [u64; 6] = [0, 0, 40, 160, 600, SETTLED];
const SETTLED: u64 = 3000;
/// macOS animates a window into and out of full screen and the Dock, and takes
/// no other action on it meanwhile.
const ANIMATED: u64 = 600;
/// macOS blanks every screen while a display comes or goes, so nobody clicks
/// or presses anything meanwhile, and no other display comes or goes. Apps
/// carry on.
const SCREENS_DARK: u64 = 1000;
/// Points of a window that macOS keeps above the bottom of its display.
const BOTTOM_KEEP: i32 = 32;
/// How long an app that answers takes to move its window, at the most.
const MOVES_LAND: u64 = 1000;
/// How long the engine takes to read where an app moved its window.
const MOVE_READ: u64 = 100;
/// How long the engine takes to accept a size that an app gave its window.
const SIZE_READ: u64 = 1000;
/// How long macOS takes to notice that a cable came out or went in.
const CABLE_NOTICED: u64 = 100;

/// How long Miri waits before it starts a crashed engine again
/// (`EngineSupervisor.restartDelay`).
const RESTART: u64 = 1000;

/// What keeps an app from answering the engine.
const LATE: [&str; 3] = ["app busy at start", "app stops answering", "screen locks"];
/// The engine asks such an app for a frame once. It can miss the last frame,
/// and then only knows it when the app reports its windows again. That is a
/// known gap, so a run that ends well after such a report is counted here.
const CAUGHT_UP: &str = "engine caught up at the next report";

#[expect(
    clippy::struct_excessive_bools,
    reason = "each one is a fact about the Mac"
)]
struct Mac {
    harness: TestHarness,
    place: Place,
    plugged: bool,
    /// The built-in display is there.
    lid_open: bool,
    /// No engine runs, so nothing that macOS does reaches one.
    engine_off: bool,
    locked: bool,
    windows: Vec<WinID>,
    /// The Space each window was in when the engine last heard about it.
    reported_spaces: HashMap<WinID, WorkspaceId>,
    /// The desktop each full-screen window left.
    left_desktop: HashMap<WinID, WorkspaceId>,
    /// Whether macOS removes a full-screen Space only after it has shown the
    /// desktop again.
    late_space_removal: bool,
    /// Full-screen Spaces that belong on the second display.
    external_full_screen: Vec<WorkspaceId>,
    last_merge: Merge,
    /// Windows that moved while their app could not say so.
    unreported_moves: Vec<WinID>,
    /// Windows that delay their next moves, and since when they hold one.
    late: Vec<(WinID, Option<u64>)>,
    /// When each app moved one of its windows by itself.
    own_moves: Vec<(u64, WinID)>,
    next_window: WinID,
    next_space: WorkspaceId,
    /// Time since the start, in milliseconds.
    now: u64,
    /// When the screens show a picture again after a display change.
    screens_back: u64,
    /// When the engine has read the frame an app last gave its window.
    frame_read: u64,
    /// The app that hid before the engine had read such a frame. The engine
    /// reads it once the app shows.
    unread_frame: Option<Pid>,
    session: SessionFile,
    /// What the next engine starts with.
    config: Config,
    counts: Counts,
}

/// Where the engine saves its session, for the next one to restore.
struct SessionFile(PathBuf);

impl SessionFile {
    fn new() -> Self {
        static RUNS: AtomicUsize = AtomicUsize::new(0);
        Self(std::env::temp_dir().join(format!(
            "paneru-faults-{}-{}.json",
            std::process::id(),
            RUNS.fetch_add(1, Ordering::Relaxed)
        )))
    }
}

impl Drop for SessionFile {
    fn drop(&mut self) {
        _ = std::fs::remove_file(&self.0);
    }
}

fn config() -> Config {
    (
        MainOptions {
            animation_speed: Some(1000.0),
            focus_follows_mouse: Some(false),
            ..MainOptions::default()
        },
        vec![],
    )
        .into()
}

impl Mac {
    fn start(start: Start) -> Self {
        let session = SessionFile::new();
        let mut harness = TestHarness::new()
            .with_display(EXTERNAL, start.place.bounds(), vec![EXT_WORKSPACE_ID])
            .with_config(config())
            .with_app(SECOND_APP, "com.example.second", "SecondApp", |app| {
                app.ax.busy = start.second_app_busy;
            })
            .with_finder();
        let state = harness.mock_state.clone();
        state.set_display_metadata(BUILTIN, Some("FAULT-BUILTIN"), Some("Built-in"), true);
        state.set_display_metadata(EXTERNAL, Some("FAULT-EXTERNAL"), Some("External"), false);
        state.set_spaces_follow_frames(true);
        state.set_spaces_follow_focus(true);
        state.set_writes_are_reported(true);
        state.lag_like_macos(TEST_PROCESS_ID);
        for pid in APPS {
            state.track_writes(pid);
        }

        let windows: Vec<WinID> = (0..6).collect();
        for &id in &windows {
            let app = APPS[usize::from(id % 2 == 1)];
            let (space, bounds) = if id < 3 {
                (TEST_WORKSPACE_ID, builtin_bounds())
            } else {
                (EXT_WORKSPACE_ID, start.place.bounds())
            };
            let min = bounds.min + IVec2::new(id % 3 * 200, TEST_MENUBAR_HEIGHT);
            state.spawn_window(
                app,
                space,
                id,
                IRect::from_corners(min, min + IVec2::new(400, 600)),
            );
        }
        harness.existed_at_launch(windows.iter().copied());
        harness
            .world()
            .insert_resource(StateFile(session.0.clone()));

        let mut mac = Self {
            harness,
            place: start.place,
            plugged: true,
            lid_open: true,
            engine_off: false,
            locked: false,
            reported_spaces: HashMap::new(),
            windows,
            left_desktop: HashMap::new(),
            late_space_removal: false,
            external_full_screen: Vec::new(),
            last_merge: Merge::Keeps,
            unreported_moves: Vec::new(),
            late: Vec::new(),
            own_moves: Vec::new(),
            next_window: 6,
            next_space: 100,
            now: 0,
            screens_back: 0,
            frame_read: 0,
            unread_frame: None,
            session,
            config: config(),
            counts: Counts::new(),
        };
        for &id in &mac.windows {
            mac.reported_spaces.insert(id, state.space_of(id));
        }
        mac.count(match start.place {
            Place::Left => "display left",
            Place::Right => "display right",
            Place::Above => "display above",
            Place::Below => "display below",
        });
        if start.second_app_busy {
            mac.count("app busy at start");
        }
        mac.wait(2000);
        state.focus_window(0);
        mac.wait(1000);
        mac
    }

    fn count(&mut self, what: &'static str) {
        *self.counts.entry(what).or_default() += 1;
    }

    fn window<T>(&self, id: WinID, read: impl FnOnce(&mut MockWindowData) -> T) -> T {
        let mut value = None;
        self.harness
            .mock_state
            .update_window(id, |window| value = Some(read(window)));
        value.expect("a window macOS has")
    }

    fn app<T>(&self, pid: Pid, read: impl FnOnce(&mut MockAppData) -> T) -> T {
        let mut value = None;
        self.harness
            .mock_state
            .update_app(pid, |app| value = Some(read(app)));
        value.expect("a running app")
    }

    fn owner(&self, id: WinID) -> Pid {
        self.window(id, |window| window.pid)
    }

    fn busy(&self, pid: Pid) -> bool {
        self.app(pid, |app| app.ax.busy)
    }

    fn hidden(&self, pid: Pid) -> bool {
        self.app(pid, |app| app.is_hidden)
    }

    fn full_screen(&self, id: WinID) -> bool {
        self.window(id, |window| window.is_full_screen)
    }

    fn displays(&self) -> Vec<(u32, IRect)> {
        let builtin = self.lid_open.then(|| (BUILTIN, builtin_bounds()));
        let external = self.plugged.then(|| (EXTERNAL, self.place.bounds()));
        builtin.into_iter().chain(external).collect()
    }

    /// The display whose Spaces hold window `id`.
    fn display_of(&self, id: WinID) -> Option<(u32, IRect)> {
        let space = self.harness.mock_state.space_of(id);
        self.displays()
            .into_iter()
            .find(|(display, _)| self.harness.mock_state.spaces_on(*display).contains(&space))
    }

    fn is_full_screen_space(&self, space: WorkspaceId) -> bool {
        self.windows
            .iter()
            .any(|&id| self.full_screen(id) && self.harness.mock_state.space_of(id) == space)
    }

    fn desktop_of(&self, display: u32) -> WorkspaceId {
        self.harness
            .mock_state
            .spaces_on(display)
            .into_iter()
            .find(|&space| !self.is_full_screen_space(space))
            .expect("every display has a desktop")
    }

    /// The `pick`th window that `fits`.
    fn choose(&self, pick: usize, fits: impl Fn(&Self, WinID) -> bool) -> Option<WinID> {
        let fitting: Vec<WinID> = self
            .windows
            .iter()
            .copied()
            .filter(|&id| fits(self, id))
            .collect();
        (!fitting.is_empty()).then(|| fitting[pick % fitting.len()])
    }

    /// Enough of `frame` is on a display to grab it.
    fn within_reach(&self, frame: IRect) -> bool {
        self.displays().iter().any(|(_, bounds)| {
            let shown = bounds.intersect(frame).size();
            shown.x >= 32 && shown.y >= 32
        })
    }

    /// The user can see the window, though maybe not in full.
    fn on_screen(&self, id: WinID) -> bool {
        !self.hidden(self.owner(id))
            && !self.window(id, |window| window.minimized)
            && self.display_of(id).is_some_and(|(display, _)| {
                self.harness.mock_state.shown_space(display) == self.harness.mock_state.space_of(id)
            })
    }

    /// The windows whose place in the layout is scrolled out of view, even if
    /// their app has not moved them there yet.
    fn parked(&mut self) -> HashSet<WinID> {
        let displays = self.displays();
        let world = self.harness.world();
        world
            .query::<(&Window, &Position)>()
            .iter(world)
            .filter(|(window, position)| {
                let middle = position.0 + window.frame().size() / 2;
                !displays.iter().any(|(_, bounds)| bounds.contains(middle))
            })
            .map(|(window, _)| window.id())
            .collect()
    }

    fn send(&mut self, event: Event) {
        if !self.engine_off {
            self.harness.world().write_message(event);
        }
    }

    /// Lets `ms` pass, telling the engine about windows that left a Space, as
    /// the window server does even when their app does not answer.
    fn wait(&mut self, ms: u64) {
        let end = self.now + ms;
        if self.engine_off {
            self.now = end;
            return;
        }
        let first = self.now + ms.min(100);
        while self.now < end {
            let mut stop = if self.now < first { first } else { end };
            if !self.late.is_empty() {
                stop = stop.min(self.now + 100);
            }
            self.harness.advance(Duration::from_millis(stop - self.now));
            self.now = stop;
            self.report_left_spaces();
            self.land_due_moves();
            self.lift_hanging_windows();
        }
    }

    /// Lifts each window that hangs below its display to where macOS holds it,
    /// and reports the move. macOS does so after the write, so the engine
    /// first believes that the window is where it asked for.
    fn lift_hanging_windows(&mut self) {
        for id in self.windows.clone() {
            let Some((_, bounds)) = self.display_of(id) else {
                continue;
            };
            let frame = self.window(id, |window| window.frame);
            let lowest = bounds.max.y - BOTTOM_KEEP;
            if frame.min.y > lowest
                && !self.full_screen(id)
                && !self.busy(self.owner(id))
                && !self.window(id, |window| window.minimized)
            {
                self.count("macOS lifts a window");
                self.harness
                    .mock_state
                    .os_move_window(id, frame.min.with_y(lowest));
            }
        }
    }

    /// Lands the moves of each window whose app held them long enough. An app
    /// that hung meanwhile lands them once it answers.
    fn land_due_moves(&mut self) {
        for (id, held_since) in std::mem::take(&mut self.late) {
            if !self.windows.contains(&id) {
                continue;
            }
            let held_since = held_since.or_else(|| self.moves_wait(id).then_some(self.now));
            let due = held_since.is_some_and(|since| self.now >= since + MOVES_LAND);
            if due && !self.busy(self.owner(id)) {
                self.count("moves land late");
                self.land_moves(id);
            } else {
                self.late.push((id, held_since));
            }
        }
    }

    /// Lets the engine read the size an app last gave its window. A size it
    /// could not read, because the app hung or the screen locked at that very
    /// moment, stays unknown to it until the window changes again. That is a
    /// known gap.
    fn wait_for_read(&mut self) {
        self.wait(self.frame_read.saturating_sub(self.now));
    }

    fn report_left_spaces(&mut self) {
        for &id in &self.windows {
            let space = self.harness.mock_state.space_of(id);
            if self.reported_spaces.insert(id, space) != Some(space) {
                self.harness.mock_state.os_repeat_space_destroy(id);
            }
        }
    }

    /// Puts window `id` in the Space of the display it now sits on.
    fn follow_frame(&self, id: WinID) {
        if self.full_screen(id) {
            return;
        }
        let frame = self.window(id, |window| window.frame);
        let space = self.harness.mock_state.space_of(id);
        let most = self
            .displays()
            .into_iter()
            .map(|(display, bounds)| {
                let shown = bounds.intersect(frame).size();
                (i64::from(shown.x) * i64::from(shown.y), display)
            })
            .max();
        if let Some((1.., display)) = most
            && !self.harness.mock_state.spaces_on(display).contains(&space)
        {
            let desktop = self.desktop_of(display);
            self.window(id, |window| window.workspace_id = desktop);
        }
    }

    /// Whether the engine moved window `id` and its app has yet to do so.
    fn moves_wait(&self, id: WinID) -> bool {
        self.window(id, |window| {
            window
                .late_writes
                .as_ref()
                .is_some_and(|writes| !writes.is_empty())
        })
    }

    fn land_moves(&mut self, id: WinID) {
        self.harness.mock_state.os_apply_late_writes(id);
        self.late.retain(|(late, _)| *late != id);
        self.follow_frame(id);
    }

    fn recover(&mut self, pid: Pid) {
        self.app(pid, |app| app.ax.busy = false);
        for id in self.windows.clone() {
            if self.owner(id) == pid {
                self.land_moves(id);
                if self.unreported_moves.contains(&id) {
                    self.send(Event::WindowMoved { window_id: id });
                }
            }
        }
        let moved = std::mem::take(&mut self.unreported_moves);
        self.unreported_moves = moved
            .into_iter()
            .filter(|&id| self.windows.contains(&id) && self.owner(id) != pid)
            .collect();
    }

    fn show(&mut self, pid: Pid) {
        if self.unread_frame == Some(pid) {
            self.unread_frame = None;
            self.frame_read = self.now + SIZE_READ;
        }
        self.app(pid, |app| app.is_hidden = false);
        self.send(Event::ApplicationVisible { pid });
    }

    /// Moves every window of `spaces` along with its Space to another display.
    /// Its app reports that once it answers.
    fn carry(&mut self, spaces: &[WorkspaceId], from: IRect, to: IRect) {
        for id in self.windows.clone() {
            if !spaces.contains(&self.harness.mock_state.space_of(id)) {
                continue;
            }
            self.window(id, |window| {
                if window.is_full_screen {
                    window.frame = to;
                    return;
                }
                let size = window.frame.size();
                let usable =
                    IRect::from_corners(to.min + IVec2::new(0, TEST_MENUBAR_HEIGHT), to.max);
                let min = (window.frame.min + to.min - from.min)
                    .clamp(usable.min, (usable.max - size).max(usable.min));
                window.frame = IRect::from_corners(min, min + size);
            });
            if self.busy(self.owner(id)) {
                self.unreported_moves.push(id);
            } else {
                self.send(Event::WindowMoved { window_id: id });
            }
        }
    }

    fn enter_full_screen(&mut self, id: WinID) {
        let Some((display, bounds)) = self.focus_for_full_screen(id) else {
            return;
        };
        let space = self.new_space();
        self.left_desktop
            .insert(id, self.harness.mock_state.space_of(id));
        self.window(id, |window| {
            window.workspace_id = space;
            window.is_full_screen = true;
            window.frame = bounds;
            window.late_writes = None;
        });
        if display == EXTERNAL {
            self.external_full_screen.push(space);
        }
        self.harness
            .mock_state
            .activate_workspace(display, space, true);
        self.send(Event::SpaceChanged);
        self.report_frame(id);
        self.wait(ANIMATED);
    }

    fn leave_full_screen(&mut self, id: WinID) {
        let Some((display, bounds)) = self.focus_for_full_screen(id) else {
            return;
        };
        let space = self.harness.mock_state.space_of(id);
        // The window goes back to the desktop it left, if that is still there.
        let mut spaces = self.harness.mock_state.spaces_on(display);
        let desktop = self
            .left_desktop
            .remove(&id)
            .filter(|left| spaces.contains(left))
            .unwrap_or_else(|| self.desktop_of(display));
        self.window(id, |window| {
            window.workspace_id = desktop;
            window.is_full_screen = false;
            let min = bounds.min + IVec2::new(0, TEST_MENUBAR_HEIGHT);
            window.frame = IRect::from_corners(min, min + IVec2::new(400, 600));
        });
        spaces.retain(|&other| other != space && other != desktop);
        spaces.insert(0, desktop);
        self.harness.mock_state.add_display(display, bounds, spaces);
        self.external_full_screen.retain(|&other| other != space);
        if self.late_space_removal {
            self.send(Event::SpaceChanged);
            self.report_frame(id);
            self.wait(ANIMATED);
            self.send(Event::SpaceDestroyed { space_id: space });
        } else {
            self.send(Event::SpaceDestroyed { space_id: space });
            self.send(Event::SpaceChanged);
            self.report_frame(id);
        }
        self.wait(ANIMATED);
    }

    /// Window `id` leaves full screen by itself, or closes there, whether or not
    /// its display shows it.
    fn end_full_screen(&mut self, id: WinID, closes: bool) {
        let Some((display, bounds)) = self.display_of(id) else {
            return;
        };
        let mut state = self.harness.mock_state.clone();
        let (space, desktop) = (state.space_of(id), self.desktop_of(display));
        let was_shown = state.shown_space(display) == space;
        self.left_desktop.remove(&id);
        self.external_full_screen.retain(|&other| other != space);
        if closes {
            self.close_window(id);
        } else {
            self.window(id, |window| {
                window.workspace_id = desktop;
                window.is_full_screen = false;
                let min = bounds.min + IVec2::new(0, TEST_MENUBAR_HEIGHT);
                window.frame = IRect::from_corners(min, min + IVec2::new(400, 600));
            });
            self.report_frame(id);
        }
        let mut spaces = state.spaces_on(display);
        spaces.retain(|&other| other != space);
        if was_shown {
            spaces.retain(|&other| other != desktop);
            spaces.insert(0, desktop);
        }
        state.add_display(display, bounds, spaces);
        if self.late_space_removal {
            if was_shown {
                self.send(Event::SpaceChanged);
            }
            self.wait(ANIMATED);
            self.send(Event::SpaceDestroyed { space_id: space });
        } else {
            self.send(Event::SpaceDestroyed { space_id: space });
            if was_shown {
                self.send(Event::SpaceChanged);
            }
        }
    }

    /// Brings window `id` to the front, as a person does before pressing its
    /// full-screen button, unless something else took focus meanwhile.
    fn focus_for_full_screen(&mut self, id: WinID) -> Option<(u32, IRect)> {
        // macOS shows the Space of a window that comes to the front. The
        // sequences in `CAUGHT` have one desktop, and do without this.
        let space = self.harness.mock_state.space_of(id);
        if self.slots().values().any(|&(.., shown, _)| !shown)
            && let Some((display, _)) = self.display_of(id)
            && self.harness.mock_state.shown_space(display) != space
        {
            self.show_space(display, space);
        }
        self.harness.mock_state.focus_window(id);
        self.wait(ANIMATED);
        let front = self.app(self.owner(id), |app| {
            app.is_frontmost && app.focused_window_id == Some(id)
        });
        front.then(|| self.display_of(id)).flatten()
    }

    fn show_space(&mut self, display: u32, space: WorkspaceId) {
        let full_screen = self.is_full_screen_space(space);
        self.harness
            .mock_state
            .activate_workspace(display, space, full_screen);
        self.send(Event::SpaceChanged);
        self.wait(ANIMATED);
    }

    fn report_frame(&mut self, id: WinID) {
        self.send(Event::WindowMoved { window_id: id });
        self.send(Event::WindowResized { window_id: id });
    }

    fn new_space(&mut self) -> WorkspaceId {
        self.next_space += 1;
        self.next_space
    }

    fn move_windows(&self, from: WorkspaceId, to: WorkspaceId) {
        for &id in &self.windows {
            self.window(id, |window| {
                if window.workspace_id == from {
                    window.workspace_id = to;
                }
            });
        }
    }

    fn unplug(&mut self, merge: Merge, early_space_change: bool) {
        self.wait(CABLE_NOTICED);
        let state = self.harness.mock_state.clone();
        let external = state.spaces_on(EXTERNAL);
        let builtin = state.spaces_on(BUILTIN);
        let external_desktop = self.desktop_of(EXTERNAL);
        let builtin_desktop = self.desktop_of(BUILTIN);
        self.send(Event::DisplayConfigured {
            display_id: EXTERNAL,
        });
        self.wait(20);
        state.remove_display(EXTERNAL);
        self.plugged = false;
        self.last_merge = merge;
        self.carry(&external, self.place.bounds(), builtin_bounds());
        let (shown, dropped) = match merge {
            Merge::Keeps => (external_desktop, None),
            Merge::DropsBuiltin => (external_desktop, Some(builtin_desktop)),
            Merge::DropsExternal => (builtin_desktop, Some(external_desktop)),
        };
        if let Some(dropped) = dropped {
            self.move_windows(dropped, shown);
            self.send(Event::SpaceDestroyed { space_id: dropped });
        }
        let mut spaces = vec![shown];
        spaces.extend(
            external
                .into_iter()
                .chain(builtin)
                .filter(|&space| space != shown && Some(space) != dropped),
        );
        self.harness
            .mock_state
            .add_display(BUILTIN, builtin_bounds(), spaces);
        if early_space_change {
            self.send(Event::SpaceChanged);
        }
        self.send(Event::DisplayRemoved {
            display_id: EXTERNAL,
        });
        self.focus_shown();
    }

    /// Moves focus to a window on screen, as macOS does when the focused one
    /// ends up in a Space that is not shown.
    fn focus_shown(&self) {
        let focused = APPS.into_iter().find_map(|pid| {
            self.app(pid, |app| app.is_frontmost.then_some(app.focused_window_id))
                .flatten()
        });
        if focused.is_none_or(|id| !self.windows.contains(&id) || !self.on_screen(id))
            && let Some(id) = self.choose(0, Self::on_screen)
        {
            self.harness.mock_state.focus_window(id);
        }
    }

    /// The external display comes back. With `activates`, it gets the keyboard.
    fn replug(&mut self, activates: bool) {
        self.wait(CABLE_NOTICED);
        let state = self.harness.mock_state.clone();
        let all = state.spaces_on(BUILTIN);
        self.send(Event::DisplayConfigured {
            display_id: EXTERNAL,
        });
        self.wait(20);
        let new = self.new_space();
        let (external, builtin) = match self.last_merge {
            // The second display gets every Space that is left, and the
            // built-in one a new empty Space.
            Merge::Keeps | Merge::DropsBuiltin => (all, vec![new]),
            // The second display gets its full-screen Spaces back, in front
            // of a new empty Space.
            Merge::DropsExternal => {
                let (mut back, stay): (Vec<_>, Vec<_>) = all
                    .into_iter()
                    .partition(|space| self.external_full_screen.contains(space));
                back.push(new);
                (back, stay)
            }
        };
        self.carry(&external, builtin_bounds(), self.place.bounds());
        self.plugged = true;
        self.harness
            .mock_state
            .add_display(EXTERNAL, self.place.bounds(), external);
        self.harness
            .mock_state
            .add_display(BUILTIN, builtin_bounds(), builtin);
        self.send(Event::SpaceCreated { space_id: new });
        self.send(Event::DisplayAdded {
            display_id: EXTERNAL,
        });
        self.wait(100);
        if activates {
            self.harness.mock_state.os_activate_display(EXTERNAL);
        }
    }

    /// The lid closes beside the external display. That one keeps what it shows,
    /// and macOS keeps the Spaces of the built-in display or destroys them.
    fn close_lid(&mut self, keeps: bool) {
        self.wait(CABLE_NOTICED);
        let mut state = self.harness.mock_state.clone();
        self.send(Event::DisplayConfigured {
            display_id: BUILTIN,
        });
        self.wait(20);
        let left = state.spaces_on(BUILTIN);
        let mut spaces = state.spaces_on(EXTERNAL);
        let desktop = self.desktop_of(EXTERNAL);
        self.carry(&left, builtin_bounds(), self.place.bounds());
        state.remove_display(BUILTIN);
        self.lid_open = false;
        if keeps {
            spaces.extend(left);
        } else {
            self.destroy_spaces(&left, desktop);
        }
        state.add_display(EXTERNAL, self.place.bounds(), spaces);
        self.send(Event::DisplayRemoved {
            display_id: BUILTIN,
        });
        self.focus_shown();
    }

    /// The lid opens beside the external display. The built-in one gets a new
    /// empty Space.
    fn open_lid(&mut self) {
        self.wait(CABLE_NOTICED);
        self.send(Event::DisplayConfigured {
            display_id: BUILTIN,
        });
        self.wait(20);
        let new = self.new_space();
        self.harness
            .mock_state
            .add_display(BUILTIN, builtin_bounds(), vec![new]);
        self.lid_open = true;
        self.send(Event::SpaceCreated { space_id: new });
        self.send(Event::DisplayAdded {
            display_id: BUILTIN,
        });
    }

    /// The user takes the Mac from the desk and opens it, or brings it back with
    /// the lid closed. One display goes as the other one comes.
    fn swap_displays(&mut self, keeps: bool) {
        self.wait(CABLE_NOTICED);
        let mut state = self.harness.mock_state.clone();
        let both = [(BUILTIN, builtin_bounds()), (EXTERNAL, self.place.bounds())];
        let [(from, from_bounds), (to, to_bounds)] = if self.lid_open {
            both
        } else {
            [both[1], both[0]]
        };
        self.send(Event::DisplayConfigured { display_id: from });
        self.wait(20);
        let left = state.spaces_on(from);
        self.carry(&left, from_bounds, to_bounds);
        if keeps {
            state.add_display(to, to_bounds, left);
            self.last_merge = Merge::Keeps;
        } else {
            let new = self.new_space();
            state.add_display(to, to_bounds, vec![new]);
            self.destroy_spaces(&left, new);
            self.send(Event::SpaceCreated { space_id: new });
            self.last_merge = Merge::DropsExternal;
        }
        state.remove_display(from);
        (self.lid_open, self.plugged) = (to == BUILTIN, to == EXTERNAL);
        self.send(Event::DisplayRemoved { display_id: from });
        self.send(Event::DisplayAdded { display_id: to });
        self.focus_shown();
    }

    /// macOS destroys `spaces`, and puts their windows in Space `to`.
    fn destroy_spaces(&mut self, spaces: &[WorkspaceId], to: WorkspaceId) {
        for &space_id in spaces {
            self.move_windows(space_id, to);
            self.send(Event::SpaceDestroyed { space_id });
        }
    }

    fn act(&mut self, act: &Act) {
        if matches!(
            act,
            Act::Press(_)
                | Act::Click(_)
                | Act::EnterFullScreen(_)
                | Act::LeaveFullScreen(_)
                | Act::Unplug { .. }
                | Act::Replug
        ) {
            self.wait(self.screens_back.saturating_sub(self.now));
        }
        match *act {
            Act::Press(ref operation) => self.press(operation),
            Act::Click(pick) => self.click(pick),
            Act::Open(pick) => self.open(pick),
            Act::Close(pick) => self.close(pick),
            Act::Minimize(pick) => self.minimize(pick),
            Act::Restore(pick) => self.restore(pick),
            Act::StopAnswering(pick) => self.stop_answering(pick),
            Act::Recover(pick) => self.recover_app(pick),
            Act::DelayMoves(pick) => self.delay_moves(pick),
            Act::LandMoves(pick) => self.land_late_moves(pick),
            Act::MoveItself(pick, other_display, x, y) => {
                self.move_itself(pick, other_display, x, y);
            }
            Act::ResizeItself(pick, width, height) => self.resize_itself(pick, width, height),
            Act::RefuseNarrow(pick, width) => self.refuse_narrow(pick, width),
            Act::Hide(pick) => self.hide(pick),
            Act::Show(pick) => self.show_app(pick),
            Act::ChangeDock(dock) => self.change_dock(dock),
            Act::Lock => self.lock(),
            Act::Unlock => self.unlock(),
            Act::EnterFullScreen(pick) => self.press_full_screen(pick),
            Act::LeaveFullScreen(pick) => self.press_leave_full_screen(pick),
            Act::Unplug {
                merge,
                early_space_change,
            } => self.pull_cable(merge, early_space_change),
            Act::Replug => self.push_cable(true),
            Act::SaveSession => {
                self.harness.world().write_message(SaveSession);
            }
            Act::Crash => self.crash(),
        }
    }

    fn press(&mut self, operation: &Operation) {
        if self.locked {
            return;
        }
        // The engine takes a desktop command in a frame of its own (`split_batch`).
        let alone = matches!(
            operation,
            Operation::VirtualAdd
                | Operation::VirtualClose
                | Operation::Virtual(_)
                | Operation::VirtualNumber(_)
                | Operation::VirtualMoveNumber(..)
        );
        if alone {
            self.harness.app.update();
        }
        self.send(window_command(operation.clone()));
        if alone {
            self.harness.app.update();
        }
    }

    fn click(&mut self, pick: usize) {
        let state = self.harness.mock_state.clone();
        if !self.locked
            && let Some(id) = self.choose(pick, Self::on_screen)
        {
            state.focus_window(id);
        }
    }

    fn open(&mut self, pick: usize) {
        let state = self.harness.mock_state.clone();
        let pid = APPS[pick % APPS.len()];
        if self.locked || self.busy(pid) || self.hidden(pid) || self.windows.len() >= MAX_WINDOWS {
            return;
        }
        let displays = self.displays();
        let active = state.active_display();
        let (display, bounds) = displays
            .into_iter()
            .find(|(display, _)| *display == active)
            .expect("the active display is plugged in");
        let id = self.next_window;
        self.next_window += 1;
        let min = bounds.min + IVec2::new(60, 60);
        let space = self.desktop_of(display);
        if state.shown_space(display) != space {
            return;
        }
        let window = state.spawn_window(
            pid,
            space,
            id,
            IRect::from_corners(min, min + IVec2::new(500, 500)),
        );
        self.windows.push(id);
        self.reported_spaces.insert(id, space);
        self.harness
            .world()
            .trigger(SpawnWindowTrigger(vec![window]));
        state.focus_window(id);
    }

    fn close(&mut self, pick: usize) {
        if self.locked || self.windows.len() < 3 {
            return;
        }
        if let Some(id) = self.choose(pick, |mac, id| {
            mac.on_screen(id) && !mac.busy(mac.owner(id)) && !mac.full_screen(id)
        }) {
            self.close_window(id);
        }
    }

    fn close_window(&mut self, id: WinID) {
        self.windows.retain(|&other| other != id);
        self.reported_spaces.remove(&id);
        self.unreported_moves.retain(|&other| other != id);
        self.harness.mock_state.os_close_window(id);
    }

    fn minimize(&mut self, pick: usize) {
        let state = self.harness.mock_state.clone();
        if let Some(id) = self.choose(pick, |mac, id| {
            mac.on_screen(id) && !mac.busy(mac.owner(id)) && !mac.full_screen(id)
        }) && !self.locked
        {
            state.os_minimize_window(id, true);
            self.wait(ANIMATED);
        }
    }

    fn restore(&mut self, pick: usize) {
        let state = self.harness.mock_state.clone();
        if let Some(id) = self.choose(pick, |mac, id| {
            mac.window(id, |window| window.minimized)
                && !mac.busy(mac.owner(id))
                && !mac.hidden(mac.owner(id))
        }) && !self.locked
        {
            state.os_minimize_window(id, false);
            self.wait(ANIMATED);
        }
    }

    fn stop_answering(&mut self, pick: usize) {
        let pid = APPS[pick % APPS.len()];
        if self.busy(pid) || self.locked || self.unread_frame == Some(pid) {
            return;
        }
        self.count("app stops answering");
        // The engine reads what the app reported before the hang.
        self.wait(MOVE_READ);
        self.wait_for_read();
        self.app(pid, |app| app.ax.busy = true);
        for &id in &self.windows {
            self.window(id, |window| {
                if window.pid == pid && !window.is_full_screen {
                    window.late_writes.get_or_insert_default();
                }
            });
        }
    }

    fn recover_app(&mut self, pick: usize) {
        let pid = APPS[pick % APPS.len()];
        if self.busy(pid) {
            self.count("app recovers");
            self.recover(pid);
        }
    }

    fn delay_moves(&mut self, pick: usize) {
        if let Some(id) = self.choose(pick, |mac, id| {
            !mac.full_screen(id) && mac.window(id, |window| window.late_writes.is_none())
        }) {
            self.count("moves delayed");
            self.window(id, |window| window.late_writes = Some(Vec::new()));
            self.late.push((id, None));
        }
    }

    fn land_late_moves(&mut self, pick: usize) {
        if let Some(id) = self.choose(pick, |mac, id| {
            !mac.busy(mac.owner(id)) && mac.moves_wait(id)
        }) {
            self.count("moves land late");
            self.land_moves(id);
        }
    }

    fn move_itself(&mut self, pick: usize, other_display: bool, x: i32, y: i32) {
        let state = self.harness.mock_state.clone();
        // A window parked past the edge stays where its app puts it
        // (miri#489), so only one the user can see moves here.
        self.wait(20);
        let parked = self.parked();
        let Some(id) = self.choose(pick, |mac, id| {
            mac.on_screen(id) && !mac.full_screen(id) && !parked.contains(&id)
        }) else {
            return;
        };
        let displays = self.displays();
        let here = self.display_of(id).map(|(display, _)| display);
        let (display, bounds) = displays
            .iter()
            .copied()
            .find(|(display, _)| (Some(*display) != here) == other_display)
            .unwrap_or(displays[0]);
        if state.shown_space(display) != self.desktop_of(display) {
            return;
        }
        self.count("window moves itself");
        self.own_moves.push((self.now, id));
        // An app keeps the middle of its window on the display.
        let size = self.window(id, |window| window.frame.size());
        let origin =
            bounds.min + IVec2::new(bounds.width() * x / 100, bounds.height() * y / 100) - size / 2;
        let origin = origin.with_y(origin.y.max(bounds.min.y + TEST_MENUBAR_HEIGHT));
        if self.busy(self.owner(id)) {
            // The window server still drags the window, but its app
            // reports the move only once it answers again.
            self.window(id, |window| {
                let size = window.frame.size();
                window.frame = IRect::from_corners(origin, origin + size);
            });
            self.unreported_moves.push(id);
        } else {
            state.os_move_window(id, origin);
            self.frame_read = self.frame_read.max(self.now + MOVE_READ);
        }
        self.follow_frame(id);
        // The active display is the one with the window in front.
        if other_display
            && state.active_display() != display
            && self.app(self.owner(id), |app| {
                app.is_frontmost && app.focused_window_id == Some(id)
            })
        {
            state.os_activate_display(display);
        }
    }

    fn resize_itself(&mut self, pick: usize, width: i32, height: i32) {
        let state = self.harness.mock_state.clone();
        if let Some(id) = self.choose(pick, |mac, id| {
            mac.on_screen(id) && !mac.busy(mac.owner(id)) && !mac.full_screen(id)
        }) {
            let min = self.window(id, |window| window.minimum_size);
            let size = Size::new(width, height);
            let size = min.map_or(size, |min| size.max(min));
            // An app keeps its own window within reach.
            let min = state.ax_frame(id).min;
            if !self.within_reach(IRect::from_corners(min, min + size)) {
                return;
            }
            self.count("window resizes itself");
            self.frame_read = self.now + SIZE_READ;
            state.os_resize_window(id, size);
        }
    }

    fn refuse_narrow(&mut self, pick: usize, width: i32) {
        let state = self.harness.mock_state.clone();
        if let Some(id) = self.choose(pick, |mac, id| {
            mac.on_screen(id) && !mac.busy(mac.owner(id)) && !mac.full_screen(id)
        }) {
            self.count("window refuses narrow");
            let size = self.window(id, |window| {
                window.minimum_size = Some(Size::new(width, 0));
                window.frame.size()
            });
            if size.x < width {
                self.frame_read = self.now + SIZE_READ;
                state.os_resize_window(id, size.with_x(width));
            }
        }
    }

    fn hide(&mut self, pick: usize) {
        let state = self.harness.mock_state.clone();
        let pid = APPS[pick % APPS.len()];
        let has_full_screen = self
            .windows
            .iter()
            .any(|&id| self.owner(id) == pid && self.full_screen(id));
        if self.locked || self.hidden(pid) || has_full_screen {
            return;
        }
        self.count("app hides");
        if self.frame_read > self.now {
            self.unread_frame = Some(pid);
        }
        self.app(pid, |app| app.is_hidden = true);
        self.send(Event::ApplicationHidden { pid });
        if let Some(&next) = APPS.iter().find(|&&pid| !self.hidden(pid)) {
            state.activate_app(next);
        }
    }

    fn show_app(&mut self, pick: usize) {
        let pid = APPS[pick % APPS.len()];
        if !self.locked && self.hidden(pid) {
            self.count("app shows");
            self.show(pid);
        }
    }

    fn change_dock(&mut self, dock: Dock) {
        let state = self.harness.mock_state.clone();
        self.count("dock changes");
        let screen = builtin_bounds();
        let (middle, depth) = (screen.center(), 70);
        state.os_set_dock_frame(Some(match dock {
            Dock::Hidden => DockFrame::AutoHidden,
            Dock::Bottom => DockFrame::Shown(IRect::new(
                middle.x - 250,
                screen.max.y - depth,
                middle.x + 250,
                screen.max.y,
            )),
            Dock::Left => DockFrame::Shown(IRect::new(
                screen.min.x,
                middle.y - 250,
                screen.min.x + depth,
                middle.y + 250,
            )),
            Dock::Right => DockFrame::Shown(IRect::new(
                screen.max.x - depth,
                middle.y - 250,
                screen.max.x,
                middle.y + 250,
            )),
        }));
        self.send(Event::DockDidChangePref { msg: String::new() });
    }

    fn lock(&mut self) {
        let state = self.harness.mock_state.clone();
        if !self.locked {
            self.wait_for_read();
            self.count("screen locks");
            self.locked = true;
            state.os_lock_screen(true);
        }
    }

    fn unlock(&mut self) {
        let state = self.harness.mock_state.clone();
        self.locked = false;
        state.os_lock_screen(false);
    }

    fn press_full_screen(&mut self, pick: usize) {
        if let Some(id) = self.choose(pick, |mac, id| {
            mac.on_screen(id) && !mac.busy(mac.owner(id)) && !mac.full_screen(id)
        }) && !self.locked
        {
            self.enter_full_screen(id);
        }
    }

    fn press_leave_full_screen(&mut self, pick: usize) {
        if let Some(id) = self.choose(pick, |mac, id| {
            mac.full_screen(id) && !mac.busy(mac.owner(id))
        }) && !self.locked
        {
            self.leave_full_screen(id);
        }
    }

    fn pull_cable(&mut self, merge: Merge, early_space_change: bool) {
        if self.plugged {
            self.count("unplug");
            if self.windows.iter().any(|&id| self.full_screen(id)) {
                self.count("unplug with full screen");
            }
            self.unplug(merge, early_space_change);
            self.screens_back = self.now + SCREENS_DARK;
        }
    }

    fn push_cable(&mut self, activates: bool) {
        if !self.plugged {
            self.count("replug");
            self.replug(activates);
            self.screens_back = self.now + SCREENS_DARK;
        }
    }

    /// Kills the engine wherever it is in its work, and starts a new one.
    fn crash(&mut self) {
        self.stop_engine();
        self.start_engine();
    }

    /// Miri brings back the windows that are out of view after this.
    fn stop_engine(&mut self) {
        self.count("engine crashes");
        if self.locked {
            // Miri cannot read a window now, and the new engine waits for the
            // unlock (`wait_for_unlock`).
            self.count("engine crashes behind the lock screen");
            self.unlock();
        } else {
            self.bring_back_windows();
        }
        self.engine_off = true;
    }

    /// The new engine has only the session that the old one last saved.
    fn start_engine(&mut self) {
        self.engine_off = false;
        self.now += RESTART;
        let session = PaneruState::load_from_file(&self.session.0);
        if session.is_some() {
            self.count("engine crashes with a saved session");
        }
        let pids = [APPS[0], APPS[1], FINDER, INPUT_HELPER];
        self.harness
            .restart_engine(&pids, self.config.clone(), session);
        self.harness
            .world()
            .insert_resource(StateFile(self.session.0.clone()));
    }

    /// Accessibility does not list the windows that macOS does not show.
    fn is_behind_full_screen(&self, id: WinID) -> bool {
        self.display_of(id).is_some_and(|(display, _)| {
            self.is_full_screen_space(self.harness.mock_state.shown_space(display))
        })
    }

    /// Miri's `WindowRestorer`, which needs no engine. An app that does not
    /// answer keeps its windows where they are.
    fn bring_back_windows(&mut self) {
        const TITLE_BAR: i32 = 28;
        let area = |rect: IRect| i64::from(rect.width()) * i64::from(rect.height());
        let whole: Vec<IRect> = self.displays().into_iter().map(|(_, all)| all).collect();
        let screens: Vec<IRect> = whole
            .iter()
            .map(|all| IRect::from_corners(all.min + IVec2::new(0, TEST_MENUBAR_HEIGHT), all.max))
            .collect();
        for id in self.windows.clone() {
            if self.busy(self.owner(id))
                || self.full_screen(id)
                || self.is_behind_full_screen(id)
                || self.window(id, |window| {
                    window.minimized || window.late_writes.is_some()
                })
            {
                continue;
            }
            let frame = self.window(id, |window| window.frame);
            let title = IRect::from_corners(frame.min, frame.max.with_y(frame.min.y + TITLE_BAR));
            let shown = |rect: IRect| -> i64 {
                screens
                    .iter()
                    .map(|screen| area(screen.intersect(rect)))
                    .sum()
            };
            if shown(frame) * 2 >= area(frame) && shown(title) > 0 {
                continue;
            }
            let on = |index: &usize| area(whole[*index].intersect(frame));
            let own = (0..whole.len())
                .filter(|index| on(index) > 0)
                .max_by_key(on);
            let screen = screens[own.unwrap_or(0)];
            let size = frame.size().min(screen.size() * 9 / 10);
            let min = screen.center() - size / 2;
            self.count("Miri brings a window back");
            self.window(id, |window| {
                window.frame = IRect::from_corners(min, min + size);
            });
            self.follow_frame(id);
        }
    }

    /// Ends every fault, so that nothing excuses a wrong layout any more.
    fn calm(&mut self) {
        self.act(&Act::Unlock);
        for pid in APPS {
            if self.busy(pid) {
                self.count("app recovers");
            }
            self.recover(pid);
            if self.hidden(pid) {
                self.show(pid);
            }
        }
        self.wait(RECOVERY);
        self.wait(SETTLED);
    }

    /// Whether apps moved their own windows as often as the guard takes for a
    /// fight. Nothing else an app or macOS does may stop the engine: a window
    /// that takes another size, or moves late, is no rival.
    fn apps_fought(&self) -> bool {
        self.own_moves.iter().any(|&(start, _)| {
            let mut changes: HashMap<WinID, usize> = HashMap::new();
            for &(at, id) in &self.own_moves {
                if at >= start && Duration::from_millis(at - start) <= CONFLICT_WINDOW {
                    *changes.entry(id).or_default() += 1;
                }
            }
            let repeated = changes
                .values()
                .filter(|count| **count >= MULTI_WINDOW_REVERSALS_EACH)
                .count();
            repeated >= MULTI_WINDOW_MIN_WINDOWS
                || changes
                    .values()
                    .any(|count| *count >= SINGLE_WINDOW_REVERSALS)
        })
    }

    /// Whether the engine gave the windows up to another app that fights for
    /// them. Nothing more happens then. An error when no app touched a window
    /// that the engine places.
    fn stopped(&mut self) -> Result<bool, String> {
        let world = self.harness.world();
        let stopped = world.resource::<WindowConflictGuard>().is_tripped();
        if stopped && !self.apps_fought() {
            return Err("the engine stopped for a fight over windows that no app started".into());
        }
        Ok(stopped)
    }

    /// What must hold once every fault ended.
    fn check_end(&mut self) -> Result<(), String> {
        if self.stopped()? {
            return Ok(());
        }
        self.check_calm()?;
        self.check_reach()
    }

    fn report_every_frame(&mut self) {
        for id in self.windows.clone() {
            self.report_frame(id);
        }
        self.wait(SETTLED);
    }

    /// What must hold whenever the engine has had time to settle, even while
    /// an app is not answering.
    fn check_structure(&mut self) -> Result<(), String> {
        check_world_strip_structure(self.harness.world())?;
        for &id in &self.windows {
            if self.full_screen(id)
                && let Some((_, bounds)) = self.display_of(id)
            {
                let frame = self.harness.mock_state.ax_frame(id);
                if frame != bounds {
                    return Err(format!(
                        "full-screen window {id} was moved to {frame:?} on {bounds:?}"
                    ));
                }
            }
        }
        Ok(())
    }

    /// Where the engine has each tiled window.
    fn slots(&mut self) -> HashMap<Entity, Slot> {
        let world = self.harness.world();
        let displays: HashMap<Entity, (u32, IRect)> = world
            .query::<(Entity, &Display, Option<&DockPosition>)>()
            .iter(world)
            .map(|(entity, display, dock)| (entity, (display.id(), display.visible_bounds(dock))))
            .collect();
        let mut slots = HashMap::new();
        for (strip, parent, shown) in world
            .query::<(&LayoutStrip, Option<&ChildOf>, Has<SelectedVirtualMarker>)>()
            .iter(world)
        {
            let display = parent.and_then(|parent| displays.get(&parent.parent()));
            for (index, column) in strip.columns().enumerate() {
                for entity in column.window_iter() {
                    slots.insert(entity, (strip.id(), display.copied(), shown, index));
                }
            }
        }
        slots
    }

    /// What must hold once every fault is over.
    fn check_calm(&mut self) -> Result<(), String> {
        self.check_structure()?;
        let slots = self.slots();
        let world = self.harness.world();
        let stuck = world
            .query_filtered::<Entity, Or<(With<Scrolling>, With<RepositionMarker>)>>()
            .iter(world)
            .count();
        if stuck > 0 {
            return Err(format!("{stuck} moves never finished"));
        }
        let mut tracked: HashMap<WinID, (Entity, IRect, Option<String>)> = HashMap::new();
        for (entity, window, unmanaged) in world
            .query::<(Entity, &Window, Option<&Unmanaged>)>()
            .iter(world)
        {
            let entry = (
                entity,
                window.frame(),
                unmanaged.map(|unmanaged| format!("{unmanaged:?}")),
            );
            if tracked.insert(window.id(), entry).is_some() {
                return Err(format!("window {} is tracked twice", window.id()));
            }
        }

        let mut shown_columns: Vec<ShownColumn> = Vec::new();
        for &id in &self.windows {
            let Some((entity, frame, unmanaged)) = tracked.remove(&id) else {
                return Err(format!("window {id} is open but not tracked"));
            };
            let real = self.harness.mock_state.ax_frame(id);
            if self.window(id, |window| window.minimized) {
                if unmanaged.as_deref() != Some("Minimized") {
                    return Err(format!("minimized window {id} is {unmanaged:?}"));
                }
                continue;
            }
            let space = self.harness.mock_state.space_of(id);
            let Some((display, bounds)) = self.display_of(id) else {
                return Err(format!("window {id} is in Space {space}, on no display"));
            };
            match unmanaged.as_deref() {
                None => {}
                Some("Floating") => {
                    if !self.within_reach(real) {
                        return Err(format!("floating window {id} is out of reach at {real:?}"));
                    }
                    continue;
                }
                Some(other) => return Err(format!("visible window {id} is {other}")),
            }
            let Some(&(strip, on, shown, column)) = slots.get(&entity) else {
                return Err(format!("window {id} is managed but in no column"));
            };
            let Some((on, on_bounds)) = on else {
                return Err(format!("window {id} is tiled on no display"));
            };
            // A window whose app keeps it taller than its display can show
            // mostly on the display below, and macOS then has it there.
            if (strip, on) != (space, display) && on_bounds.height() < real.height() {
                continue;
            }
            if (strip, on) != (space, display) {
                return Err(format!(
                    "window {id} is tiled in Space {strip} on display {on}, \
                     but macOS has it in Space {space} on display {display}"
                ));
            }
            // The engine looks at the hidden windows behind a full-screen window
            // only once the desktops come into view.
            if self.full_screen(id) || (!shown && self.is_behind_full_screen(id)) {
                continue;
            }
            // macOS lifts a window in the corner, which changes nothing there. A
            // window that refused a short move stays where it was.
            let near = (frame.min - real.min).abs().max_element() <= BOTTOM_KEEP;
            let refused = self.counts.contains_key("refused a move");
            if frame != real && !(near && (!shown || refused)) {
                return Err(format!(
                    "window {id} is at {real:?}, but the engine thinks {frame:?}"
                ));
            }
            if shown
                && self.harness.mock_state.shown_space(display) == space
                && real.min.x >= bounds.min.x
                && real.max.x <= bounds.max.x
            {
                shown_columns.push((id, display, column, real));
            }
        }
        let helper = self.harness.mock_state.input_helper_window();
        if let Some(id) = tracked.keys().find(|&&id| Some(id) != helper) {
            return Err(format!("window {id} is closed but still tracked"));
        }
        check_overlaps(&shown_columns)?;
        self.check_hidden()
    }

    /// Only an edge of each window of a hidden desktop shows, and the keyboard
    /// is on a desktop in view.
    fn check_hidden(&mut self) -> Result<(), String> {
        let slots = self.slots();
        let displays = self.displays();
        let front = self.harness.mock_state.front_window();
        for id in self.windows.clone() {
            let entity = find_window_entity(id, self.harness.world());
            if !self.on_screen(id) || slots.get(&entity).is_none_or(|&(.., shown, _)| shown) {
                continue;
            }
            if front == Some(id) {
                return Err(format!("window {id} has the keyboard on a hidden desktop"));
            }
            let real = self.harness.mock_state.ax_frame(id);
            let seen = |bounds: &IRect| {
                let shown = bounds.intersect(real).size();
                shown.x > BOTTOM_KEEP && shown.y > BOTTOM_KEEP
            };
            if displays.iter().any(|(_, bounds)| seen(bounds)) {
                return Err(format!("window {id} of a hidden desktop shows at {real:?}"));
            }
        }
        Ok(())
    }

    /// The user sees one of `windows`, if there is one: those of a desktop in view.
    fn check_shows_one_of(&self, windows: &[WinID]) -> Result<(), String> {
        let frame = |id: &WinID| self.harness.mock_state.ax_frame(*id);
        let shows = |id: &WinID| {
            self.display_of(*id).is_some_and(|(_, bounds)| {
                let shown = bounds.intersect(frame(id)).size();
                shown.x > BOTTOM_KEEP && shown.y > BOTTOM_KEEP
            })
        };
        if windows.is_empty() || windows.iter().any(shows) {
            return Ok(());
        }
        let frames = windows.iter().map(frame).collect::<Vec<_>>();
        Err(format!(
            "windows {windows:?} of a desktop in view are out of sight at {frames:?}"
        ))
    }

    fn floating(&mut self, id: WinID) -> bool {
        let world = self.harness.world();
        world
            .query_filtered::<&Window, With<Unmanaged>>()
            .iter(world)
            .any(|window| window.id() == id)
    }

    /// Asks for each tiled window in turn, which must bring it into view.
    fn check_reach(&mut self) -> Result<(), String> {
        for id in self.windows.clone() {
            if self.window(id, |window| window.minimized)
                || self.full_screen(id)
                || self.floating(id)
            {
                continue;
            }
            self.send(window_command(Operation::FocusId(id)));
            self.wait(1000);
            let world = self.harness.world();
            let shown: Vec<IRect> = world
                .query::<(&Display, Option<&DockPosition>)>()
                .iter(world)
                .map(|(display, dock)| display.visible_bounds(dock))
                .collect();
            let real = self.harness.mock_state.ax_frame(id);
            if !shown.iter().any(|shown| shown.contains(real.center())) {
                return Err(format!(
                    "window {id} stays out of view at {real:?} when it gets focus"
                ));
            }
        }
        Ok(())
    }
}

/// The Space of a tiled window's strip, that strip's display with its visible
/// bounds, whether the strip is shown, and the window's column.
type Slot = (WorkspaceId, Option<(u32, IRect)>, bool, usize);

/// A tiled window on a shown strip: its id, display, column and frame.
type ShownColumn = (WinID, u32, usize, IRect);

/// Windows of different columns stand side by side.
fn check_overlaps(shown_columns: &[ShownColumn]) -> Result<(), String> {
    for (index, (a, display, column, frame)) in shown_columns.iter().enumerate() {
        for (b, other_display, other_column, other) in &shown_columns[index + 1..] {
            if display == other_display
                && column != other_column
                && frame.intersect(*other).width() > 1
            {
                return Err(format!(
                    "windows {a} at {frame:?} and {b} at {other:?} overlap"
                ));
            }
        }
    }
    Ok(())
}

fn run(start: Start, steps: &[Step]) -> (Option<String>, Counts) {
    let mut mac = Mac::start(start);
    for (index, (act, pause)) in steps.iter().enumerate() {
        mac.act(act);
        if *pause < SETTLED {
            mac.count("action before the last one settled");
        }
        mac.wait(*pause);
        let checked = match mac.stopped() {
            Ok(true) => return (None, mac.counts),
            Ok(false) if *pause == SETTLED => mac.check_structure(),
            Ok(false) => Ok(()),
            Err(err) => Err(err),
        };
        if let Err(err) = checked {
            let failure = format!("after step {index} ({act:?}): {err}");
            return (Some(failure), mac.counts);
        }
    }
    mac.calm();
    let mut checked = mac.check_end();
    if checked.is_err() && LATE.iter().any(|what| mac.counts.contains_key(what)) {
        mac.report_every_frame();
        checked = mac.check_end();
        if checked.is_ok() {
            mac.count(CAUGHT_UP);
        }
    }
    let failure = checked
        .err()
        .map(|err| format!("after every fault ended: {err}"));
    (failure, mac.counts)
}

fn random_act(rng: &mut SplitMix64) -> Act {
    const DIRECTIONS: [Direction; 4] = [
        Direction::North,
        Direction::South,
        Direction::West,
        Direction::East,
    ];
    const SIDES: [Side; 2] = [Side::West, Side::East];
    let pick = rng.usize(12);
    match rng.usize(40) {
        0 | 1 => Act::Press(Operation::Focus(rng.pick(&DIRECTIONS).clone())),
        2 => Act::Press(Operation::Swap(rng.pick(&DIRECTIONS).clone())),
        3 => Act::Press(Operation::Maximize),
        4 => Act::Press(Operation::Stack(*rng.pick(&SIDES))),
        5 => Act::Press(Operation::Unstack(*rng.pick(&SIDES))),
        6 => Act::Press(Operation::Resize(if rng.bool() {
            ResizeDirection::Grow
        } else {
            ResizeDirection::Shrink
        })),
        7 | 8 => Act::Press(Operation::ToNextDisplay(MoveFocus::Follow)),
        9 => Act::Press(Operation::FocusDisplay(rng.pick(&DIRECTIONS).clone())),
        10 => Act::Press(Operation::Manage),
        11 | 12 => Act::Click(pick),
        13 => Act::Open(pick),
        14 => Act::Close(pick),
        15 => Act::Minimize(pick),
        16 => Act::Restore(pick),
        17 | 18 => Act::StopAnswering(pick),
        19 | 20 => Act::Recover(pick),
        21 => Act::DelayMoves(pick),
        22 | 23 => Act::LandMoves(pick),
        24 | 25 => Act::MoveItself(pick, rng.bool(), rng.range_i32(5, 95), rng.range_i32(5, 95)),
        26 => Act::ResizeItself(pick, rng.range_i32(200, 900), rng.range_i32(200, 700)),
        27 => Act::RefuseNarrow(pick, rng.range_i32(300, 700)),
        28 => Act::Hide(pick),
        29 | 30 => Act::Show(pick),
        31 => Act::ChangeDock(*rng.pick(&[Dock::Hidden, Dock::Bottom, Dock::Left, Dock::Right])),
        32 => Act::Lock,
        33 | 34 => Act::Unlock,
        35 => Act::EnterFullScreen(pick),
        36 => Act::LeaveFullScreen(pick),
        37 | 38 => Act::Unplug {
            merge: *rng.pick(&[Merge::Keeps, Merge::DropsBuiltin, Merge::DropsExternal]),
            early_space_change: rng.bool(),
        },
        _ => Act::Replug,
    }
}

/// The sequence that `seed` stands for.
fn sequence(seed: u64) -> (Start, Vec<Step>) {
    let mut rng = SplitMix64::new(0x4641_554C_5453 ^ seed);
    let start = Start {
        place: *rng.pick(&[Place::Left, Place::Right, Place::Above, Place::Below]),
        second_app_busy: rng.usize(4) == 0,
    };
    let steps = (0..24)
        .map(|_| (random_act(&mut rng), *rng.pick(&PAUSES)))
        .collect();
    (start, steps)
}

#[test]
fn prop_ecs_misbehaving_apps_and_displays_leave_every_window_in_reach() {
    let mut counts = Counts::new();
    for seed in prop_seeds(24) {
        let (start, steps) = sequence(seed);
        let (failure, run_counts) = run(start, &steps);
        if failure.is_some() {
            let (minimal, reason) = shrink_sequence(&steps, |steps| run(start, steps).0);
            panic!("seed {seed}: {reason}\nstart: {start:?}\nshortened steps: {minimal:#?}");
        }
        for (what, count) in run_counts {
            *counts.entry(what).or_default() += count;
        }
    }
    println!("faults: {counts:#?}");
    let missing: Vec<_> = FAULTS
        .into_iter()
        .filter(|fault| !counts.contains_key(fault))
        .collect();
    assert!(missing.is_empty(), "no sequence contained {missing:?}");
}

/// The sequence that `seed` stands for, with an engine crash after a random step
/// and, in half of them, a session saved at some point before it.
fn sequence_with_crash(seed: u64) -> (Start, Vec<Step>) {
    let (start, mut steps) = sequence(0x4352_4153_4800 ^ seed);
    let mut rng = SplitMix64::new(0x4352_4153_4801 ^ seed);
    let crash = rng.usize(steps.len() + 1);
    steps.insert(crash, (Act::Crash, *rng.pick(&PAUSES)));
    if rng.bool() {
        let saved = rng.usize(crash + 1);
        steps.insert(saved, (Act::SaveSession, *rng.pick(&PAUSES)));
    }
    (start, steps)
}

#[test]
fn prop_ecs_an_engine_crash_at_any_moment_leaves_every_window_in_reach() {
    let mut counts = Counts::new();
    for seed in prop_seeds(24) {
        let (start, steps) = sequence_with_crash(seed);
        let (failure, run_counts) = run(start, &steps);
        if failure.is_some() {
            let (minimal, reason) = shrink_sequence(&steps, |steps| run(start, steps).0);
            panic!("seed {seed}: {reason}\nstart: {start:?}\nshortened steps: {minimal:#?}");
        }
        for (what, count) in run_counts {
            *counts.entry(what).or_default() += count;
        }
    }
    println!("faults: {counts:#?}");
    for what in [
        "engine crashes",
        "engine crashes with a saved session",
        "Miri brings a window back",
    ] {
        assert!(counts.contains_key(what), "no sequence contained {what:?}");
    }
}

/// The sequence that `seed` stands for, with desktop commands after half of the
/// steps.
fn sequence_with_desktops(seed: u64) -> (Start, Vec<Step>) {
    let (start, steps) = sequence_with_crash(0x4445_534B_0000 ^ seed);
    let mut rng = SplitMix64::new(0x4445_534B_0001 ^ seed);
    let mut mixed = vec![(Act::Press(Operation::VirtualAdd), SETTLED)];
    for step in steps {
        mixed.push(step);
        if rng.bool() {
            mixed.push((Act::Press(desktop_command(&mut rng)), *rng.pick(&PAUSES)));
        }
    }
    (start, mixed)
}

fn desktop_command(rng: &mut SplitMix64) -> Operation {
    let number = *rng.pick(&[0, 1, 2]);
    match rng.usize(8) {
        0 => Operation::VirtualAdd,
        1 => Operation::VirtualClose,
        2 => Operation::VirtualMoveNumber(number, MoveFocus::Stay),
        3 => Operation::VirtualMoveNumber(number, MoveFocus::Follow),
        4 => Operation::Virtual(rng.pick(&[Direction::West, Direction::East]).clone()),
        _ => Operation::VirtualNumber(number),
    }
}

#[test]
fn prop_ecs_hidden_desktops_survive_misbehaving_apps_displays_and_a_crash() {
    for seed in prop_seeds(24) {
        let (start, steps) = sequence_with_desktops(seed);
        if run(start, &steps).0.is_some() {
            let (minimal, reason) = shrink_sequence(&steps, |steps| run(start, steps).0);
            panic!("seed {seed}: {reason}\nstart: {start:?}\nshortened steps: {minimal:#?}");
        }
    }
}

/// How a desktop looks. `focus` is the window with its focus, also while
/// another desktop has the keyboard, or `None` when that is not known. `frames`
/// has only what nothing has changed since the last look.
#[derive(Clone, Debug, Default)]
struct Left {
    focus: Option<WinID>,
    /// That window has the focus because another one left, and has not had the
    /// keyboard since.
    inherited: bool,
    frames: Vec<(WinID, IRect)>,
}

impl Left {
    fn comes_into_view(&mut self) {
        if self.focus.is_none() || self.inherited {
            // The engine picks a window, and scrolls to it.
            self.frames.clear();
        }
    }
}

#[derive(Clone, Debug, Default)]
struct Desktop {
    windows: Vec<WinID>,
    /// Windows in the Dock that come back to this desktop.
    minimized: Vec<WinID>,
    /// Its windows from left to right, with those in full screen at their places.
    /// `None` after one came or went in another way than by closing.
    order: Option<Vec<WinID>>,
    /// Windows in full screen that come back to this desktop.
    videos: Vec<WinID>,
    /// The engine has started again with one of them.
    restarted: bool,
    left: Left,
}

/// The bar of each display in the overview, as it is drawn.
struct Bars(Rc<RefCell<Vec<RowScene>>>);

impl OverviewScreen for Bars {
    fn may_photograph(&self) -> bool {
        false
    }

    fn reduces_motion(&self) -> bool {
        false
    }

    fn take_keyboard(&mut self) {}

    fn show(&mut self, scene: &Scene, _motion: Motion) {
        self.0.borrow_mut().clone_from(&scene.rows);
    }

    fn hide(&mut self, _scene: &Scene, _motion: Motion) {
        self.0.borrow_mut().clear();
    }

    fn has_panel(&self, _display: u32, _space: WorkspaceId) -> bool {
        true
    }

    fn photograph(&mut self, _window: WinID, _size: IVec2, _display: u32, _generation: u32) {}

    fn photograph_wallpaper(&mut self, _display: u32, _size: IVec2, _generation: u32) {}

    fn set_wallpaper(&mut self, _display: u32, _photo: &Photo) {}

    fn set_photo(&mut self, _window: WinID, _photo: &Photo) {}

    fn set_live(&mut self, _windows: &[WinID]) {}

    fn clear_photos(&mut self) {}

    fn ready(&mut self) {}
}

/// One part of a journey, or what the engine does meanwhile.
#[derive(Clone, Copy, Debug)]
enum Leg {
    Unplug(Merge),
    Replug,
    CloseLid { keeps: bool },
    OpenLid,
    Swap { keeps: bool },
    EngineStops,
    EngineStarts,
}

/// A journey that ends with both displays and an engine.
fn random_legs(rng: &mut SplitMix64) -> Vec<Leg> {
    let (mut lid_open, mut plugged, mut engine_on) = (true, true, true);
    let mut legs = Vec::new();
    for changes in 1.. {
        if engine_on && rng.usize(3) == 0 {
            legs.push(Leg::EngineStops);
            engine_on = false;
        }
        let keeps = rng.bool();
        let leg = match (lid_open, plugged) {
            (true, true) if rng.usize(3) == 0 => Leg::CloseLid { keeps },
            (true, true) => {
                Leg::Unplug(*rng.pick(&[Merge::Keeps, Merge::DropsBuiltin, Merge::DropsExternal]))
            }
            _ if changes == 2 && rng.usize(3) == 0 => Leg::Swap { keeps },
            (true, false) => Leg::Replug,
            (false, _) => Leg::OpenLid,
        };
        legs.push(leg);
        (lid_open, plugged) = match leg {
            Leg::CloseLid { .. } => (false, true),
            Leg::Unplug(_) => (true, false),
            Leg::Swap { .. } => (plugged, lid_open),
            _ => (true, true),
        };
        let home = lid_open && plugged;
        if !engine_on && (home || rng.bool()) {
            legs.push(Leg::EngineStarts);
            engine_on = true;
        }
        if home {
            break;
        }
    }
    legs
}

/// The desktops as the user knows them, on each display, and which one is in
/// view there. Each [`Left`] says how its desktop has to look when it is in
/// view.
/// A Space switch held open in the overview bar while the user keeps acting.
struct BarSlide {
    display: usize,
    before_shown: usize,
    before_watching: Option<WinID>,
    visited: Vec<WinID>,
    picked_before: Option<(usize, usize, Left)>,
    elapsed_ms: u64,
    duration_ms: u64,
    outcome: BarSlideOutcome,
}

enum BarSlideOutcome {
    Arrives,
    Never,
    LateAfterTimeout,
    ThirdSpace(WinID),
}

struct User {
    mac: Mac,
    /// The native Space with the desktops of each display.
    spaces: [WorkspaceId; 2],
    desktops: [Vec<Desktop>; 2],
    shown: [usize; 2],
    /// The full-screen window that each display shows instead.
    watching: [Option<WinID>; 2],
    /// The row of each display: a full-screen window, or the next desktop.
    rows: [Vec<Option<WinID>>; 2],
    display: usize,
    floating: Vec<WinID>,
    /// The floating window with the keyboard, if one has it.
    keyboard: Option<WinID>,
    /// The last window left the desktop in view, so a floating one can have the
    /// keyboard now.
    emptied: bool,
    /// Nothing has moved since the last check, and every app answers.
    settled: bool,
    /// First invariant violation noticed while the overview was open or just closed.
    overview_err: Option<String>,
    /// The last engine saved the titles of the windows as it ended.
    quit: bool,
    counts: Counts,
}

impl User {
    fn start(place: Place) -> Self {
        let mut user = Self {
            mac: Mac::start(Start {
                place,
                second_app_busy: false,
            }),
            spaces: [TEST_WORKSPACE_ID, EXT_WORKSPACE_ID],
            desktops: [vec![], vec![]],
            shown: [0, 0],
            watching: [None, None],
            rows: [vec![], vec![]],
            display: 0,
            floating: vec![],
            keyboard: None,
            emptied: false,
            settled: false,
            overview_err: None,
            quit: false,
            counts: Counts::new(),
        };
        let mut rule = WindowParams::new(".*", Some("com.example.second".into()));
        rule.virtual_workspace = Some(2);
        let options = user.mac.config.options();
        user.mac.config = (options, vec![rule]).into();
        let config = user.mac.config.clone();
        user.mac.harness.world().insert_resource(config);
        user.know_one_desktop_each();
        user
    }

    /// Leaves room for one window in view, so the others are beside the display.
    fn maximize_every_window(&mut self) {
        for id in self.mac.windows.clone() {
            self.pick(id);
            self.mac.wait(SETTLED);
            self.mac.press(&Operation::Maximize);
            self.mac.wait(SETTLED);
        }
    }

    /// A new engine has all windows of a display on one desktop.
    fn know_one_desktop_each(&mut self) {
        for (desktops, space) in self.desktops.iter_mut().zip(self.spaces) {
            let state = &self.mac.harness.mock_state;
            let windows = self.mac.windows.iter().copied();
            let windows = windows.filter(|&id| state.space_of(id) == space).collect();
            // A full-screen window belongs to the first desktop then.
            let videos = desktops
                .iter_mut()
                .flat_map(|d| std::mem::take(&mut d.videos));
            *desktops = vec![Desktop {
                videos: videos.collect(),
                windows,
                ..Default::default()
            }];
        }
        self.shown = [0, 0];
        self.rows = [0, 1].map(|display| {
            let videos = self.desktops[display][0].videos.iter();
            std::iter::once(None)
                .chain(videos.copied().map(Some))
                .collect()
        });
        self.floating.clear();
        self.keyboard = None;
    }

    /// The engine crashes. The next one has every desktop as it was. The floating
    /// windows are not in the session, so they come to the first desktop.
    fn crash(&mut self) {
        self.count(if self.watching[self.display].is_some() {
            "crash in full screen"
        } else {
            "crash"
        });
        // The engine saves one quiet second after a change. In this driver a
        // wait is only a few frames long.
        for _ in 0..3 {
            self.mac.wait(600);
        }
        // A window in view that only inherited the focus is not in the session. Nor
        // is the order of the last focus changes, which decides on the way to the
        // other display.
        let front = self.front();
        for display in 0..2 {
            let left = &mut self.desktops[display][self.shown[display]].left;
            let counts = display == self.display && !left.inherited;
            left.focus.take_if(|id| !counts && front != Some(*id));
        }
        self.mac.crash();
        // A known limit: after two starts, a window in full screen has lost its
        // place on its desktop.
        for desktop in self.desktops.iter_mut().flatten() {
            if !desktop.videos.is_empty() && std::mem::replace(&mut desktop.restarted, true) {
                desktop.order = None;
            }
        }
        for id in std::mem::take(&mut self.floating) {
            let display = usize::from(self.mac.harness.mock_state.space_of(id) == self.spaces[1]);
            let first = &mut self.desktops[display][0];
            first.windows.push(id);
            first.order = None;
            first.left.frames.clear();
            if first.windows.len() == 1 || (self.keyboard == Some(id) && self.shown[display] == 0) {
                first.left.focus = Some(id);
            }
        }
        self.keyboard = None;
        self.emptied = false;
        self.mac.wait(SETTLED);
        self.click_if_no_window_has_the_keyboard();
    }

    /// No window had the keyboard before a start, and none gets it. The user
    /// clicks one.
    fn click_if_no_window_has_the_keyboard(&mut self) {
        let windows = self.in_view().windows.clone();
        let in_sight = windows.into_iter().find(|&id| self.is_in_sight(id));
        if let Some(id) = in_sight.filter(|_| self.front().is_none()) {
            let state = self.mac.harness.mock_state.clone();
            state.simulate_click(state.ax_frame(id).center());
            self.pick(id);
        }
    }

    /// Whether every window is on a desktop, in view or not, or in full screen on
    /// the external display. With one desktop on each display, the windows join
    /// instead.
    fn can_travel(&self) -> bool {
        let mut desktops = self.desktops.iter().flatten();
        let several = self.desktops.iter().any(|desktops| desktops.len() > 1);
        let videos = self.desktops[0].iter().any(|d| !d.videos.is_empty());
        several
            && self.settled
            && !videos
            && self.floating.is_empty()
            && desktops.all(|desktop| desktop.minimized.is_empty())
    }

    /// The user goes away with the Mac and comes back. `trace` gets what happened.
    fn travel(
        &mut self,
        rng: &mut SplitMix64,
        trace: &mut Vec<(String, u64)>,
    ) -> Result<(), String> {
        self.count("travel");
        let showed = [0, 1].map(|display| {
            let windows = &self.desktops[display][self.shown[display]].windows;
            self.watching[display].is_none() && self.mac.check_shows_one_of(windows).is_ok()
        });
        let legs = if self.videos().is_empty() {
            random_legs(rng)
        } else {
            vec![Leg::Unplug(Merge::DropsExternal), Leg::Replug]
        };
        for leg in legs {
            trace.push((format!("{leg:?}"), 0));
            self.go(leg, rng);
            if self.mac.engine_off {
                continue;
            }
            self.mac.wait(SETTLED);
            if self.mac.displays().len() == 1 {
                self.check_away(showed)?;
                if rng.bool() && self.open_with_rule_while_away() {
                    self.check_away(showed)?;
                }
            } else {
                self.comes_back(rng, matches!(leg, Leg::EngineStarts), showed)?;
            }
        }
        if rng.bool() {
            self.look_at_every_desktop()?;
        }
        Ok(())
    }

    fn go(&mut self, leg: Leg, rng: &mut SplitMix64) {
        if self.mac.engine_off && !matches!(leg, Leg::EngineStarts) {
            self.count("the displays change without an engine");
        }
        match leg {
            Leg::Unplug(merge) => self.mac.pull_cable(merge, false),
            Leg::Replug => {
                // When macOS moves all Spaces to the external display, that
                // display holds the frontmost window and becomes active.
                let keeps = matches!(self.mac.last_merge, Merge::Keeps | Merge::DropsBuiltin);
                self.mac.push_cable(keeps || rng.bool());
            }
            Leg::CloseLid { keeps } => {
                self.count("close the lid");
                self.mac.close_lid(keeps);
            }
            Leg::OpenLid => self.mac.open_lid(),
            Leg::Swap { keeps } => {
                self.count("one display goes as the other one comes");
                self.mac.swap_displays(keeps);
            }
            Leg::EngineStops => {
                for _ in 0..3 {
                    self.mac.wait(600);
                }
                self.quit = rng.bool();
                if self.quit {
                    // Only a quit and a save after some minutes ask the apps for
                    // the titles, which say which window is which after a start
                    // of the Mac.
                    let world = self.mac.harness.world();
                    world
                        .run_system_once(periodic_state_save)
                        .expect("saving the session");
                }
                self.mac.stop_engine();
            }
            Leg::EngineStarts => {
                self.count("a start on the way");
                // What macOS said without an engine is lost.
                for id in self.mac.windows.clone() {
                    let space = self.mac.harness.mock_state.space_of(id);
                    self.mac.reported_spaces.insert(id, space);
                }
                let can_restart = self.quit && self.answers() && self.videos().is_empty();
                if can_restart && !APPS.into_iter().any(|pid| self.mac.hidden(pid)) && rng.bool() {
                    self.restart_the_mac(rng);
                } else {
                    self.mac.start_engine();
                }
            }
        }
    }

    /// The whole Mac starts again. The engine is there before the apps open
    /// their windows, which have new IDs. Each opens on its own display if that is
    /// there.
    fn restart_the_mac(&mut self, rng: &mut SplitMix64) {
        self.count(if self.mac.displays().len() == 1 {
            "a start of the Mac with a display away"
        } else {
            "a start of the Mac"
        });
        let state = self.mac.harness.mock_state.clone();
        let mut closed = Vec::new();
        for id in self.mac.windows.clone() {
            let home = self.desktop_of(id).map_or(0, |(display, _)| display);
            let title = self.mac.window(id, |window| window.title.clone());
            closed.push((id, self.mac.owner(id), home, title));
            self.mac.close_window(id);
        }
        // macOS has one new Space for each display now.
        for (display, bounds) in self.mac.displays() {
            let space = self.mac.new_space();
            let mac = &mut self.mac;
            mac.harness
                .mock_state
                .add_display(display, bounds, vec![space]);
        }
        self.mac.last_merge = Merge::DropsExternal;
        self.mac.start_engine();
        self.mac.wait(SETTLED);
        while !closed.is_empty() {
            let (old, app, home, title) = closed.swap_remove(rng.usize(closed.len()));
            let displays = self.mac.displays();
            let own = displays
                .iter()
                .find(|(id, _)| *id == [BUILTIN, EXTERNAL][home]);
            let (display, bounds) = *own.unwrap_or(&displays[0]);
            let space = self.mac.desktop_of(display);
            let min = bounds.min + IVec2::new(60, TEST_MENUBAR_HEIGHT);
            let frame = IRect::from_corners(min, min + IVec2::new(500, 500));
            let id = self.mac.next_window;
            self.mac.next_window += 1;
            let window = state.spawn_window(app, space, id, frame);
            state.update_window(id, |window| window.title = title);
            self.mac.windows.push(id);
            self.mac.reported_spaces.insert(id, space);
            let world = self.mac.harness.world();
            world.trigger(SpawnWindowTrigger(vec![window]));
            for desktop in self.desktops.iter_mut().flatten() {
                let order = desktop.order.iter_mut().flatten();
                for known in desktop.windows.iter_mut().chain(order) {
                    if *known == old {
                        *known = id;
                    }
                }
            }
            if rng.bool() {
                self.mac.wait(SETTLED);
            }
        }
    }

    /// Both displays are there again. Each has its desktops, once it shows them.
    fn comes_back(
        &mut self,
        rng: &mut SplitMix64,
        started: bool,
        showed: [bool; 2],
    ) -> Result<(), String> {
        let state = self.mac.harness.mock_state.clone();
        self.watching = [None, None];
        self.spaces = [BUILTIN, EXTERNAL].map(|id| self.mac.desktop_of(id));
        for desktop in self.desktops.iter_mut().flatten() {
            desktop.left = Left::default();
        }
        let in_view = state.shown_space(EXTERNAL);
        let videos = self.videos();
        let video = videos.into_iter().find(|&id| state.space_of(id) == in_view);
        if let Some(id) = video {
            self.count("the display comes back in full screen");
            // A known limit: a window that ends its full screen here is out of
            // view when the display showed another desktop last.
            let is_home = self.home_of(id) == Some((1, self.shown[1]));
            if !is_home || rng.bool() {
                self.mac.show_space(EXTERNAL, self.spaces[1]);
            } else {
                self.watching[1] = Some(id);
                self.end_full_screen(id, false);
                self.desktops[1][self.shown[1]].left = Left::default();
            }
            self.mac.wait(SETTLED);
        }
        self.emptied = false;
        self.keyboard = None;
        let front = self.front().and_then(|id| self.desktop_of(id));
        let active = usize::from(state.active_display() == EXTERNAL);
        self.display = front.map_or(active, |(display, _)| display);
        if front.is_some_and(|(display, _)| display != active) {
            state.os_activate_display([BUILTIN, EXTERNAL][self.display]);
            self.mac.wait(SETTLED);
        }
        if started {
            self.click_if_no_window_has_the_keyboard();
            if self.in_view().windows.is_empty()
                && let Some(id) = self.front()
            {
                // A known limit: macOS can keep the keyboard on a hidden window.
                // The user goes to its desktop then.
                let (display, number) = self.desktop_of(id).ok_or("a lost window")?;
                self.display = display;
                let number = u32::try_from(number).expect("a small number");
                self.press(&Operation::VirtualNumber(number));
            }
            self.mac.wait(SETTLED);
        }
        self.check_journey(showed)
    }

    /// Each display that showed a window before the journey shows one again. One
    /// without the keyboard can show none: a window in view that goes leaves a gap.
    fn check_journey(&mut self, showed: [bool; 2]) -> Result<(), String> {
        self.check()?;
        for (display, showed) in showed.into_iter().enumerate() {
            if showed && self.answers() && self.watching[display].is_none() {
                let windows = &self.desktops[display][self.shown[display]].windows;
                self.mac.check_shows_one_of(windows)?;
            }
        }
        Ok(())
    }

    /// The user goes to each desktop of both displays.
    fn look_at_every_desktop(&mut self) -> Result<(), String> {
        self.count("look at every desktop");
        for _ in 0..2 {
            for number in 0..self.desktops[self.display].len() {
                let number = u32::try_from(number).expect("a small number");
                self.press(&Operation::VirtualNumber(number));
                self.mac.wait(SETTLED);
                self.check()
                    .map_err(|err| format!("on desktop {number}, {err}"))?;
            }
            self.go_to_the_other_display();
            self.mac.wait(SETTLED);
            self.check()?;
        }
        Ok(())
    }

    /// One display has the desktops of both, its own ones first.
    fn check_away(&mut self, showed: [bool; 2]) -> Result<(), String> {
        let here = usize::from(!self.mac.lid_open);
        let id = [BUILTIN, EXTERNAL][here];
        let sorted = |windows: &[WinID]| {
            let mut windows = windows.to_vec();
            windows.sort_unstable();
            windows
        };
        let desktops = self.desktops[here].iter().chain(&self.desktops[1 - here]);
        let expected = desktops.map(|d| sorted(&d.windows)).collect::<Vec<_>>();
        let space = self.mac.harness.mock_state.shown_space(id);
        let seen = desktops_in_row(self.mac.harness.world(), id, space);
        let windows = seen.0.iter().map(|windows| sorted(windows));
        let seen = (windows.collect::<Vec<_>>(), seen.1);
        let shown = self.shown[here];
        if seen != (expected.clone(), Some(shown)) {
            return Err(format!(
                "with one display, expected {expected:?}, {shown} shown, got {seen:?}"
            ));
        }
        self.mac.check_calm()?;
        if showed[here] {
            self.mac.check_shows_one_of(&expected[shown])?;
        }
        Ok(())
    }

    fn in_view(&mut self) -> &mut Desktop {
        &mut self.desktops[self.display][self.shown[self.display]]
    }

    fn answers(&self) -> bool {
        self.mac.late.is_empty() && !APPS.into_iter().any(|pid| self.mac.busy(pid))
    }

    /// The window with the keyboard. With one desktop, macOS can name one that
    /// is gone or in the Dock.
    fn front(&self) -> Option<WinID> {
        let front = self.mac.harness.mock_state.front_window();
        front.filter(|id| {
            self.mac.windows.contains(id) && !self.mac.window(*id, |window| window.minimized)
        })
    }

    /// The display and the number of the desktop that has window `id`.
    fn desktop_of(&self, id: WinID) -> Option<(usize, usize)> {
        (0..2).find_map(|display| {
            let desktops = &self.desktops[display];
            let number = desktops.iter().position(|desktop| {
                desktop.windows.contains(&id) || desktop.minimized.contains(&id)
            });
            Some((display, number?))
        })
    }

    fn is_hidden(&self, id: WinID) -> bool {
        self.is_on_a_hidden_desktop(id) || self.mac.is_behind_full_screen(id)
    }

    fn is_on_a_hidden_desktop(&self, id: WinID) -> bool {
        self.desktop_of(id)
            .is_some_and(|(display, number)| self.shown[display] != number)
    }

    /// The user goes to desktop `number` of the display with the keyboard.
    fn go_to(&mut self, number: usize) {
        self.shown[self.display] = number;
        self.watching[self.display] = None;
        self.keyboard = None;
        self.emptied = false;
        self.in_view().left.comes_into_view();
    }

    /// The user goes to full-screen window `id` of the display with the
    /// keyboard.
    fn watch(&mut self, id: WinID) {
        self.watching[self.display] = Some(id);
        self.keyboard = None;
        self.emptied = false;
    }

    /// Window `id` leaves its desktop. When it had the focus there, the window
    /// on its left has it then, or else the one on its right.
    fn takes_leave(&mut self, id: WinID) {
        self.keyboard.take_if(|floating| *floating == id);
        self.floating.retain(|&other| other != id);
        let Some((display, number)) = self.desktop_of(id) else {
            return;
        };
        let heir = self.neighbour(id);
        let (here, shown) = (self.display, self.shown);
        let desktop = &mut self.desktops[display][number];
        desktop.windows.retain(|&other| other != id);
        desktop.minimized.retain(|&other| other != id);
        desktop.order = None;
        desktop.left.frames.clear();
        if desktop.left.focus == Some(id) {
            // macOS and the engine pick a window in view on a display without
            // the keyboard, once it gets that.
            desktop.left.focus = heir.filter(|_| display == here || shown[display] != number);
            desktop.left.inherited = true;
        }
        self.emptied |= display == here && shown[display] == number && desktop.windows.is_empty();
    }

    /// Window `id` closes, or goes to full screen for a while. The others keep
    /// their order.
    fn leaves_the_others(&mut self, id: WinID, closes: bool) {
        let Some((display, number)) = self.desktop_of(id) else {
            return;
        };
        let mut order = self.desktops[display][number].order.take();
        self.takes_leave(id);
        if closes && let Some(order) = &mut order {
            order.retain(|&other| other != id);
        }
        self.desktops[display][number].order = order;
    }

    fn neighbour(&mut self, id: WinID) -> Option<WinID> {
        let world = self.mac.harness.world();
        let mut strips = world.query::<&LayoutStrip>();
        let columns = strips
            .iter(world)
            .map(|strip| strip.columns().filter_map(Column::top).collect::<Vec<_>>())
            .map(|tops| {
                let tops = tops.into_iter().filter_map(|top| world.get::<Window>(top));
                tops.map(|window| window.id()).collect::<Vec<_>>()
            })
            .find(|ids| ids.contains(&id))?;
        let index = columns.iter().position(|&other| other == id)?;
        let left = index.checked_sub(1).map(|left| columns[left]);
        left.or_else(|| columns.get(index + 1).copied())
    }

    fn press(&mut self, operation: &Operation) {
        let (here, count) = (self.shown[self.display], self.desktops[self.display].len());
        let watching = self.watching[self.display];
        match *operation {
            Operation::VirtualNumber(number) if (number as usize) < count => {
                if watching.is_some() || number as usize != here {
                    self.go_to(number as usize);
                }
            }
            Operation::Virtual(ref direction) => self.go_through_the_row(direction),
            Operation::VirtualAdd => {
                self.desktops[self.display].push(Desktop::default());
                self.rows[self.display].push(None);
                self.go_to(count);
            }
            // These do nothing to a full-screen window.
            Operation::VirtualClose | Operation::VirtualMoveNumber(..) if watching.is_some() => {}
            Operation::Maximize if watching.is_some() => return,
            Operation::VirtualClose if count > 1 => self.close_desktop(self.display, here),
            Operation::VirtualMoveNumber(number, follow)
                if (number as usize) < count && number as usize != here && self.settled =>
            {
                let number = number as usize;
                let front = self.front();
                if let Some(id) = front.filter(|id| self.in_view().windows.contains(id)) {
                    self.takes_leave(id);
                    let desktop = &mut self.desktops[self.display][number];
                    desktop.windows.push(id);
                    desktop.order = None;
                    if follow == MoveFocus::Follow {
                        desktop.left.focus = Some(id);
                        desktop.left.frames.clear();
                        self.go_to(number);
                    } else if desktop.windows.len() == 1 {
                        desktop.left.focus = Some(id);
                    }
                }
            }
            Operation::Maximize if self.settled => self.in_view().left.frames.clear(),
            Operation::FloatId(id) if self.settled => {
                let in_front = self.front() == Some(id);
                self.takes_leave(id);
                if in_front {
                    // The floating window keeps the keyboard, so none of the
                    // desktop gets it.
                    self.in_view().left.focus = None;
                }
                self.floating.push(id);
                self.keyboard = self.keyboard.or(in_front.then_some(id));
            }
            _ => return,
        }
        self.mac.press(operation);
    }

    /// Desktop `number` of a display with several closes, in view or not.
    fn close_desktop(&mut self, display: usize, number: usize) {
        let place = self.place_in_row(display, number);
        self.rows[display].remove(place);
        let mut closed = self.desktops[display].remove(number);
        let goes_to = number.saturating_sub(1);
        let shown = self.shown[display];
        let was_shown = shown == number;
        if was_shown || shown > number {
            self.shown[display] = shown.saturating_sub(1);
        }
        let heir = &mut self.desktops[display][goes_to];
        heir.order = None;
        heir.minimized.append(&mut closed.minimized);
        heir.videos.append(&mut closed.videos);
        if heir.windows.is_empty() {
            heir.windows = closed.windows;
            heir.left = closed.left;
        } else {
            heir.windows.append(&mut closed.windows);
            if was_shown {
                heir.left.comes_into_view();
                if display == self.display {
                    self.keyboard = None;
                }
            }
        }
    }

    /// The user opens the overview, clicks in the bar of a display up to six
    /// times, and closes it. They click what they see.
    fn use_the_bar(&mut self, rng: &mut SplitMix64) -> String {
        self.count("use the bar of the overview");
        let bars = Rc::new(RefCell::new(Vec::new()));
        let screen = OverviewScreenHandle(Box::new(Bars(bars.clone())));
        self.mac.harness.world().insert_non_send(screen);
        self.mac.send(Event::Command {
            command: Command::Overview,
        });
        self.mac.wait(40);
        if !self.mac.harness.world().resource::<Overview>().is_open() {
            return "overview did not open".into();
        }
        let mut did = Vec::new();
        let mut slide: Option<BarSlide> = None;
        let mut highlight = self.expected_stop_focus(self.display);
        let mut closed = false;
        let steps = 1 + rng.usize(6);
        for step in 0..steps {
            if self.step_in_bar(&bars, &mut slide, &mut highlight, rng, &mut did) {
                closed = true;
                break;
            }
            if slide.is_none() {
                let res = self.check_overview_open(&bars, highlight);
                self.record_overview_err(res, &did);
            } else {
                let res = self.check_overview_place_during_slide(highlight);
                self.record_overview_err(res, &did);
            }
            if rng.usize(3) == 0
                && self.open_in_overview(slide.as_ref(), &mut highlight, rng, &mut did)
            {
                if let Some(active) = slide.as_mut() {
                    active.elapsed_ms += 60;
                    if active.elapsed_ms >= active.duration_ms {
                        let done = slide.take().expect("active slide");
                        self.finish_bar_slide(done, false, &mut highlight, &mut did);
                    }
                }
                if slide.is_none() {
                    let res = self.check_overview_open(&bars, highlight);
                    self.record_overview_err(res, &did);
                } else {
                    let res = self.check_overview_place_during_slide(highlight);
                    self.record_overview_err(res, &did);
                }
            }
            if rng.usize(3) == 0
                && let Some(stray) = self.choose_stray_focus(rng)
            {
                self.count("an app gets the keyboard behind the overview");
                if slide.is_some() {
                    self.count("an app gets the keyboard while a display slides");
                }
                let pause = if slide.is_some() {
                    60
                } else {
                    *rng.pick(&[40, SETTLED])
                };
                self.send_stray_focus(stray, pause);
                did.push(format!("{stray} comes to the front"));
                if let Some(active) = slide.as_mut() {
                    active.elapsed_ms += pause;
                    if active.elapsed_ms >= active.duration_ms {
                        let done = slide.take().expect("active slide");
                        self.finish_bar_slide(done, false, &mut highlight, &mut did);
                    }
                }
                if slide.is_none() {
                    let res = self.check_overview_open(&bars, highlight);
                    self.record_overview_err(res, &did);
                } else {
                    let res = self.check_overview_place_during_slide(highlight);
                    self.record_overview_err(res, &did);
                }
            }
            if slide.is_some() && step + 1 < steps && rng.usize(3) == 0 {
                // Close with Return or Escape while the slide is still in flight.
                self.close_bar_by_key(rng, &mut slide, highlight, &mut did);
                closed = true;
                break;
            }
        }
        if !closed {
            // Either let the slide end before closing, or close during it.
            let close_during_slide = slide.is_some() && rng.bool();
            if !close_during_slide && let Some(done) = slide.take() {
                self.finish_bar_slide(done, false, &mut highlight, &mut did);
            }
            if slide.is_none() {
                self.mac.wait(SETTLED);
                let res = self.check_overview_open(&bars, highlight);
                self.record_overview_err(res, &did);
            }
            self.close_bar_by_key(rng, &mut slide, highlight, &mut did);
        }
        if let Some(done) = slide.take() {
            self.finish_bar_slide(done, true, &mut highlight, &mut did);
        }
        self.mac.wait(SETTLED);
        let res = self.check_overview_closed();
        self.record_overview_err(res, &did);
        format!("in the bar: {did:?}")
    }

    fn expected_stop_focus(&self, display: usize) -> Option<WinID> {
        if let Some(video) = self.watching[display] {
            return Some(video);
        }
        if display == self.display
            && let Some(float) = self.keyboard
        {
            return Some(float);
        }
        let desktop = &self.desktops[display][self.shown[display]];
        desktop.left.focus
    }

    fn close_bar_by_key(
        &mut self,
        rng: &mut SplitMix64,
        slide: &mut Option<BarSlide>,
        highlight: Option<WinID>,
        did: &mut Vec<String>,
    ) {
        let during_slide = slide.is_some();
        let use_pick = rng.bool()
            && (self.watching[self.display].is_some()
                || !self.in_view().windows.is_empty()
                || self.floating_on(self.display).is_empty());
        if use_pick {
            self.count("pick with Return in the overview");
            if during_slide {
                self.count("close with Return during a slide");
            }
            if let Some(picked) = highlight
                && self.watching[self.display].is_none()
            {
                if self.floating.contains(&picked) {
                    self.keyboard = Some(picked);
                } else if self.in_view().windows.contains(&picked) {
                    if let Some(active) = slide.as_mut().filter(|s| s.display == self.display) {
                        let shown = self.shown[self.display];
                        active.picked_before = Some((
                            self.display,
                            shown,
                            self.desktops[self.display][shown].left.clone(),
                        ));
                    }
                    self.keyboard = None;
                    let changed = self.in_view().left.focus != Some(picked);
                    if changed {
                        self.count("pick a stepped card with Return");
                        self.in_view().left.frames.clear();
                    }
                    let desktop = self.in_view();
                    desktop.left.focus = Some(picked);
                    desktop.left.inherited = false;
                }
            }
            did.push("Return".into());
            self.mac.send(Event::Overview(Input::Pick));
        } else {
            if during_slide {
                self.count("close with Escape during a slide");
            }
            if highlight.is_some() && highlight != self.expected_stop_focus(self.display) {
                self.count("close with Escape without picking the highlight");
            }
            did.push("Escape".into());
            self.mac.send(Event::Overview(Input::Close));
        }
    }

    fn record_overview_err(&mut self, res: Result<(), String>, did: &[String]) {
        if self.overview_err.is_none()
            && let Err(err) = res
        {
            self.overview_err = Some(format!("{err} during {did:?}"));
        }
    }

    /// Opens a new window while the overview is open: on the stop in view, on a
    /// hidden desktop (behind full screen), or on the other display.
    fn open_in_overview(
        &mut self,
        slide: Option<&BarSlide>,
        highlight: &mut Option<WinID>,
        rng: &mut SplitMix64,
        did: &mut Vec<String>,
    ) -> bool {
        if self.mac.locked || self.mac.windows.len() >= MAX_WINDOWS {
            return false;
        }
        let pids = APPS
            .into_iter()
            .filter(|&pid| !self.mac.busy(pid) && !self.mac.hidden(pid))
            .collect::<Vec<_>>();
        if pids.is_empty() {
            return false;
        }
        let pid = *rng.pick(&pids);
        let other = 1 - self.display;
        let sliding = slide.map(|s| s.display);
        let mut choices = Vec::new();
        if self.watching[self.display].is_none() && sliding != Some(self.display) {
            choices.push(0); // stop in view
        }
        if self.watching[self.display].is_some() && sliding != Some(self.display) {
            choices.push(1); // hidden desktop behind full screen on active display
        } else if self.watching[other].is_some() && sliding != Some(other) {
            choices.push(2); // hidden desktop behind full screen on other display
        }
        if self.watching[other].is_none() && sliding != Some(other) {
            choices.push(3); // other display
        }
        if choices.is_empty() {
            return false;
        }
        let kind = *rng.pick(&choices);
        let target_display = match kind {
            0 | 1 => self.display,
            _ => other,
        };
        let display_id = [BUILTIN, EXTERNAL][target_display];
        let Some((_, bounds)) = self
            .mac
            .displays()
            .into_iter()
            .find(|(id, _)| *id == display_id)
        else {
            return false;
        };
        let id = self.mac.next_window;
        self.mac.next_window += 1;
        let min = bounds.min + IVec2::new(60, 60);
        let space = self.spaces[target_display];
        let state = self.mac.harness.mock_state.clone();
        let window = state.spawn_window(
            pid,
            space,
            id,
            IRect::from_corners(min, min + IVec2::new(500, 500)),
        );
        self.mac.windows.push(id);
        self.mac.reported_spaces.insert(id, space);
        self.mac
            .harness
            .world()
            .trigger(SpawnWindowTrigger(vec![window]));
        let behind_full_screen = self.watching[target_display].is_some();
        if behind_full_screen {
            state.set_spaces_follow_focus(false);
        }
        state.focus_window(id);
        self.mac.wait(60);
        if behind_full_screen {
            state.set_spaces_follow_focus(true);
        }
        self.record_opened_in_overview(
            (id, pid == SECOND_APP, kind),
            (target_display, display_id),
            highlight,
            did,
        );
        true
    }

    fn record_opened_in_overview(
        &mut self,
        (id, has_rule, kind): (WinID, bool, usize),
        (target_display, display_id): (usize, u32),
        highlight: &mut Option<WinID>,
        did: &mut Vec<String>,
    ) {
        if has_rule {
            self.count("a window opens with a rule");
        }
        let goes_to = if has_rule {
            1
        } else {
            self.shown[target_display]
        };
        if self.desktops[target_display].len() <= goes_to {
            self.count("a rule adds a desktop");
            self.desktops[target_display].push(Desktop::default());
            self.rows[target_display].push(None);
        }
        let on_stop_in_view = kind == 0 && goes_to == self.shown[target_display];
        {
            let desktop = &mut self.desktops[target_display][goes_to];
            desktop.windows.push(id);
            desktop.order = None;
            desktop.left.frames.clear();
            if on_stop_in_view || desktop.windows.len() == 1 {
                desktop.left.focus = Some(id);
                desktop.left.inherited = true;
            }
        }
        if on_stop_in_view {
            self.count("open a window on the stop in view in the overview");
            if has_rule {
                self.count("open a window with a rule on the stop in view in the overview");
            }
            self.keyboard = None;
            self.emptied = false;
            *highlight = Some(id);
            did.push(format!("open {id} on stop in view ({display_id})"));
        } else if has_rule && kind == 0 {
            self.count("open a window with a rule out of view in the overview");
            did.push(format!("open {id} with rule out of view ({display_id})"));
        } else if matches!(kind, 1 | 2) {
            self.count("open a window on a hidden desktop in the overview");
            did.push(format!("open {id} on hidden desktop ({display_id})"));
        } else {
            self.count("open a window on the other display in the overview");
            did.push(format!("open {id} on other display ({display_id})"));
        }
    }

    /// Clicks any hittable card (tiled, full-screen, or floating) on rows
    /// matching `display_filter` (never on a sliding display).
    fn click_any_card(
        &mut self,
        rows: &[RowScene],
        display_filter: Option<u32>,
        sliding_display: Option<usize>,
        rng: &mut SplitMix64,
        did: &mut Vec<String>,
    ) -> bool {
        let floating = &self.floating;
        let candidates = rows
            .iter()
            .filter(|r| {
                let d = usize::from(r.display == EXTERNAL);
                sliding_display != Some(d) && display_filter.is_none_or(|want| r.display == want)
            })
            .flat_map(|r| {
                let map_top = r
                    .map
                    .as_ref()
                    .map_or(f64::from(r.bounds.height()), |m| m.frame.min.y);
                let bar_bottom = r.bar.frame.max.y;
                r.cards.iter().filter_map(move |c| {
                    let pan = if c.floating { 0.0 } else { r.pan };
                    let local = c.frame.center() - bevy::math::DVec2::new(pan, 0.0);
                    let in_x = local.x > 8.0 && local.x < f64::from(r.bounds.width()) - 8.0;
                    let in_y = local.y > bar_bottom + 8.0 && local.y < map_top - 8.0;
                    if !in_x || !in_y {
                        return None;
                    }
                    if c.floating && !floating.contains(&c.window) {
                        return None;
                    }
                    Some((r.clone(), c.clone(), local + r.bounds.min.as_dvec2()))
                })
            })
            .collect::<Vec<_>>();
        if candidates.is_empty() {
            return false;
        }
        let (card_row, card, at) = rng.pick(&candidates).clone();
        let d = usize::from(card_row.display == EXTERNAL);
        if card.floating {
            self.count("click a floating card in the overview");
        } else {
            self.count("click a card in the overview");
        }
        if sliding_display.is_some() {
            self.count("click a card while a display slides");
        }
        self.mac
            .send(Event::Overview(Input::Click(CGPoint::new(at.x, at.y))));
        self.display = d;
        self.emptied = false;
        if card.floating {
            self.keyboard = Some(card.window);
        } else if self.watching[d] == Some(card.window) {
            self.keyboard = None;
        } else {
            self.keyboard = None;
            let desktop = &mut self.desktops[d][self.shown[d]];
            desktop.left.focus = Some(card.window);
            desktop.left.inherited = false;
            desktop.left.frames.clear();
        }
        did.push(format!(
            "click {} card {} on {}",
            if card.floating { "floating" } else { "tiled" },
            card.window,
            card_row.display
        ));
        true
    }

    /// Steps to another card on the active display with arrow keys (also while
    /// it slides). Returns whether a step was performed.
    fn step_card_in_bar(
        &mut self,
        slide: &mut Option<BarSlide>,
        highlight: &mut Option<WinID>,
        did: &mut Vec<String>,
    ) -> bool {
        if self.watching[self.display].is_some() {
            return false;
        }
        let space = self.spaces[self.display];
        let shown = self.shown[self.display];
        let order = order_of(self.mac.harness.world(), space, shown);
        if order.len() < 2 {
            return false;
        }
        let current = self.mac.harness.world().resource::<Overview>().selected();
        let (dir, next) = if current == order.first().copied() {
            (Direction::Last, *order.last().expect("at least two"))
        } else {
            (Direction::First, order[0])
        };
        self.count("step cards in the overview");
        if slide.as_ref().map(|s| s.display) == Some(self.display) {
            self.count("step cards while waiting for a Space");
        }
        self.mac.send(Event::Overview(Input::Step(dir.clone())));
        *highlight = Some(next);
        did.push(format!("step {dir:?} to {next}"));
        let step_wait = if slide.is_some() { 60 } else { 40 };
        self.advance_bar_wait(step_wait, slide, highlight, did);
        true
    }

    fn advance_bar_wait(
        &mut self,
        wait_ms: u64,
        slide: &mut Option<BarSlide>,
        highlight: &mut Option<WinID>,
        did: &mut Vec<String>,
    ) {
        self.mac.wait(wait_ms);
        if let Some(active) = slide.as_mut() {
            active.elapsed_ms += wait_ms;
            if active.elapsed_ms >= active.duration_ms {
                let done = slide.take().expect("active slide");
                self.finish_bar_slide(done, false, highlight, did);
            }
        }
    }

    fn click_stop_in_bar(
        &mut self,
        (display, row, tab): (usize, &RowScene, Tab),
        slide: &mut Option<BarSlide>,
        highlight: &mut Option<WinID>,
        rng: &mut SplitMix64,
        did: &mut Vec<String>,
    ) -> bevy::math::DVec2 {
        let id = [BUILTIN, EXTERNAL][display];
        let sliding = slide.as_ref().map(|s| s.display);
        let crosses_space = tab.picture.stop.full_screen != self.watching[display];
        // Only one SpaceSwitch is tracked at a time: on the other display while
        // one slides, pick a non-Space-crossing stop (including the stop
        // already in view!).
        let tab = if sliding.is_some_and(|s| s != display) && crosses_space {
            row.bar
                .tabs
                .iter()
                .find(|t| t.in_view)
                .cloned()
                .unwrap_or(tab)
        } else {
            tab
        };
        let number = match tab.picture.name {
            Name::Desktop(number) => number as usize - 1,
            Name::FullScreen(_) => 0,
        };
        let crosses = tab.picture.stop.full_screen != self.watching[display];
        let before = (self.display, self.shown[display], self.watching[display]);
        if crosses && slide.is_none() {
            *slide = self.start_bar_slide(display, rng);
        }
        if slide.is_some() && sliding != Some(display) {
            self.count("click a stop on the other display during a slide");
        }
        self.click_a_stop(display, number, &tab);
        if let Some(active) = slide.as_mut().filter(|s| s.display == display)
            && let Some(v) = self.watching[display]
            && !active.visited.contains(&v)
        {
            active.visited.push(v);
        }
        if (self.display, self.shown[display], self.watching[display]) != before {
            *highlight = self.expected_stop_focus(self.display);
        }
        did.push(format!("go to {:?} on {id}", tab.picture.name));
        tab.thumb.center()
    }

    fn choose_bar_action(
        &mut self,
        display: usize,
        row: &RowScene,
        slide: &mut Option<BarSlide>,
        highlight: &mut Option<WinID>,
        rng: &mut SplitMix64,
        did: &mut Vec<String>,
    ) -> Option<bevy::math::DVec2> {
        let id = [BUILTIN, EXTERNAL][display];
        let sliding = slide.as_ref().map(|s| s.display);
        let tab = rng.pick(&row.bar.tabs).clone();
        let number = match tab.picture.name {
            Name::Desktop(number) => number as usize - 1,
            Name::FullScreen(_) => 0,
        };
        match rng.usize(6) {
            0 => {
                self.count("add a desktop in the bar");
                if slide.is_some() {
                    self.count("add a desktop during a slide");
                }
                self.desktops[display].push(Desktop::default());
                self.rows[display].push(None);
                did.push(format!("add on {id}"));
                Some(row.bar.add.center())
            }
            1 if let Some(close) = tab.close
                && slide.as_ref().is_none_or(|s| {
                    s.display != display
                        || (self.watching[display].is_none() && self.shown[display] != number)
                }) =>
            {
                self.count(if tab.in_view {
                    "close the desktop in view in the bar"
                } else {
                    "close another desktop in the bar"
                });
                if slide.is_some() {
                    self.count("close a desktop during a slide");
                }
                if let Some(active) = slide.as_mut().filter(|s| s.display == display)
                    && active.before_shown >= number
                    && self.desktops[display].len() > 1
                {
                    active.before_shown = active.before_shown.saturating_sub(1);
                }
                let heir = if number == 0 { 1 } else { number - 1 };
                let was_here = display == self.display
                    && self.watching[display].is_none()
                    && (self.shown[display] == number || highlight.is_none());
                let merged_into_here = display == self.display
                    && self.watching[display].is_none()
                    && self.shown[display] == heir;
                self.close_desktop(display, number);
                if was_here || merged_into_here {
                    self.keyboard = None;
                }
                if was_here {
                    *highlight = self.expected_stop_focus(self.display);
                }
                did.push(format!("close {number} on {id}"));
                Some(close.center())
            }
            2 if self.rows[self.display].len() > 1 => {
                let dir = if rng.bool() {
                    Direction::East
                } else {
                    Direction::West
                };
                let target_crosses = self.shortcut_crosses_space(&dir);
                if sliding.is_some_and(|s| s != self.display) && target_crosses {
                    // Only one SpaceSwitch is tracked at a time.
                    return None;
                }
                let before = (self.shown[self.display], self.watching[self.display]);
                if target_crosses && slide.is_none() {
                    *slide = self.start_bar_slide(self.display, rng);
                }
                self.count("use a desktop shortcut in the overview");
                if slide.is_some() {
                    self.count("use a desktop shortcut during a slide");
                }
                self.go_through_the_row(&dir);
                if let Some(active) = slide.as_mut().filter(|s| s.display == self.display)
                    && let Some(v) = self.watching[self.display]
                    && !active.visited.contains(&v)
                {
                    active.visited.push(v);
                }
                if (self.shown[self.display], self.watching[self.display]) != before {
                    *highlight = self.expected_stop_focus(self.display);
                }
                self.mac
                    .send(Event::Overview(Input::Desktop(Operation::Virtual(
                        dir.clone(),
                    ))));
                did.push(format!("shortcut {dir:?}"));
                None
            }
            _ => Some(self.click_stop_in_bar((display, row, tab), slide, highlight, rng, did)),
        }
    }

    /// Runs one step inside the open overview. Returns whether a card click
    /// closed the overview.
    fn step_in_bar(
        &mut self,
        bars: &Rc<RefCell<Vec<RowScene>>>,
        slide: &mut Option<BarSlide>,
        highlight: &mut Option<WinID>,
        rng: &mut SplitMix64,
        did: &mut Vec<String>,
    ) -> bool {
        let sliding = slide.as_ref().map(|s| s.display);
        let display = if rng.usize(3) == 0 {
            1 - self.display
        } else {
            self.display
        };
        let id = [BUILTIN, EXTERNAL][display];
        let rows_now = bars.borrow().clone();
        let Some(row) = rows_now.iter().find(|row| row.display == id).cloned() else {
            did.push(format!("no bar on display {id}"));
            return false;
        };
        if rng.usize(4) == 0 {
            let filter = sliding.map(|s| [BUILTIN, EXTERNAL][1 - s]);
            if self.click_any_card(&rows_now, filter, sliding, rng, did) {
                return true;
            }
        }
        if rng.usize(4) == 0 && self.step_card_in_bar(slide, highlight, did) {
            return false;
        }
        if slide.is_none() && rng.usize(4) == 0 && self.control_arrow_in_bar(highlight, rng, did) {
            return false;
        }
        if let Some(center) = self.choose_bar_action(display, &row, slide, highlight, rng, did) {
            let at = center + row.bounds.min.as_dvec2();
            self.mac
                .send(Event::Overview(Input::Click(CGPoint::new(at.x, at.y))));
        }
        let step_wait = if slide.is_some() {
            *rng.pick(&[60, 200, 350])
        } else {
            *rng.pick(&[40, 160, SETTLED])
        };
        self.advance_bar_wait(step_wait, slide, highlight, did);
        false
    }

    /// Simulates macOS Control-Arrow on a display while the overview is open
    /// and no slide is pending, moving the overview selection to that display.
    fn control_arrow_in_bar(
        &mut self,
        highlight: &mut Option<WinID>,
        rng: &mut SplitMix64,
        did: &mut Vec<String>,
    ) -> bool {
        let mut candidates = Vec::new();
        for d in [0, 1] {
            if self.watching[d].is_some() {
                candidates.push((d, None, self.spaces[d]));
            } else {
                for desktop in &self.desktops[d] {
                    for &video in &desktop.videos {
                        if !self.mac.busy(self.mac.owner(video)) {
                            let space = self.mac.harness.mock_state.space_of(video);
                            candidates.push((d, Some(video), space));
                        }
                    }
                }
            }
        }
        if candidates.is_empty() {
            return false;
        }
        let (d, target_video, target_space) = *rng.pick(&candidates);
        let id = [BUILTIN, EXTERNAL][d];
        let state = self.mac.harness.mock_state.clone();
        if state.shown_space(id) == target_space {
            return false;
        }
        self.count("Control-Arrow in the overview");
        state.activate_workspace(id, target_space, target_video.is_some());
        self.mac.send(Event::SpaceChanged);
        self.mac.wait(SETTLED);
        self.display = d;
        match target_video {
            Some(video) => self.watch(video),
            None => self.go_to(self.shown[d]),
        }
        *highlight = self.expected_stop_focus(d);
        did.push(format!("Control-Arrow on {id} to {target_video:?}"));
        true
    }

    fn shortcut_crosses_space(&self, dir: &Direction) -> bool {
        let row = &self.rows[self.display];
        let at = self.watching[self.display].map_or_else(
            || self.place_in_row(self.display, self.shown[self.display]),
            |video| {
                row.iter()
                    .position(|stop| *stop == Some(video))
                    .expect("video in row")
            },
        );
        let next = match dir {
            Direction::East | Direction::South => at + 1,
            Direction::West | Direction::North => match at.checked_sub(1) {
                Some(index) => index,
                None => return false,
            },
            Direction::First => 0,
            Direction::Last => row.len().saturating_sub(1),
            Direction::Nth(_) => return false,
        };
        let Some(target) = row.get(next) else {
            return false;
        };
        *target != self.watching[self.display]
    }

    fn start_bar_slide(&mut self, display: usize, rng: &mut SplitMix64) -> Option<BarSlide> {
        let duration_ms = *rng.pick(&[0, 60, 350, 1200, 2200, 3500]);
        if duration_ms == 0 {
            return None;
        }
        let state = self.mac.harness.mock_state.clone();
        state.hold_space_switches(true);
        let before_shown = self.shown[display];
        let before_watching = self.watching[display];
        let outcome = if duration_ms >= 3500 {
            if rng.bool() {
                BarSlideOutcome::Never
            } else {
                BarSlideOutcome::LateAfterTimeout
            }
        } else if rng.usize(4) == 0 {
            let third = self.desktops[display]
                .iter()
                .flat_map(|d| d.videos.iter().copied())
                .find(|&v| Some(v) != before_watching && !self.mac.busy(self.mac.owner(v)));
            third.map_or(BarSlideOutcome::Arrives, BarSlideOutcome::ThirdSpace)
        } else {
            BarSlideOutcome::Arrives
        };
        Some(BarSlide {
            display,
            before_shown,
            before_watching,
            visited: before_watching.into_iter().collect(),
            picked_before: None,
            elapsed_ms: 0,
            duration_ms,
            outcome,
        })
    }

    fn click_real_window(&mut self, win: WinID, hold_ms: u64) {
        let state = self.mac.harness.mock_state.clone();
        let center = state.ax_frame(win).center();
        let point = CGPoint::new(f64::from(center.x), f64::from(center.y));
        let (modifiers, button) = (Modifiers::empty(), MouseButton::Left);
        self.mac.harness.world().write_message(Event::MouseDown {
            point,
            modifiers,
            button,
            window_id: Some(win),
            clicks: 1,
            hold: None,
        });
        if hold_ms > 0 {
            state.focus_window(win);
            self.mac.wait(hold_ms);
            self.mac.harness.world().write_message(Event::MouseUp {
                point,
                modifiers,
                button,
            });
        } else {
            self.mac.harness.world().write_message(Event::MouseUp {
                point,
                modifiers,
                button,
            });
            state.focus_window(win);
        }
    }

    fn wait_for_bar_slide(
        &mut self,
        slide: &BarSlide,
        overview_closed: bool,
        did: &mut Vec<String>,
    ) {
        let remaining = slide.duration_ms.saturating_sub(slide.elapsed_ms);
        if overview_closed
            && self.display != slide.display
            && slide.duration_ms >= 1000
            && remaining > 20
            && matches!(slide.outcome, BarSlideOutcome::Arrives)
            && let Some(win) = self.front().filter(|&w| {
                self.mac.display_of(w).map(|(id, _)| id) == Some([BUILTIN, EXTERNAL][self.display])
            })
            && !self.mac.busy(self.mac.owner(win))
        {
            self.count("click the picked window during a slow slide");
            self.click_real_window(win, 20);
            self.mac.wait(remaining.saturating_sub(20));
            did.push(format!("click picked {win} before retry"));
        } else if remaining > 0 {
            self.mac.wait(remaining);
        }
    }

    fn finish_bar_slide(
        &mut self,
        slide: BarSlide,
        overview_closed: bool,
        highlight: &mut Option<WinID>,
        did: &mut Vec<String>,
    ) {
        let state = self.mac.harness.mock_state.clone();
        self.wait_for_bar_slide(&slide, overview_closed, did);
        let d = slide.display;
        let id = [BUILTIN, EXTERNAL][d];
        // A third Space or timeout outcome only applies if the user did not turn
        // back to the Space already shown before the slide.
        let turned_back = self.watching[d] == slide.before_watching;
        let outcome = if turned_back {
            BarSlideOutcome::Arrives
        } else {
            match slide.outcome {
                BarSlideOutcome::ThirdSpace(v)
                    if self.watching[d] == Some(v) || slide.visited.contains(&v) =>
                {
                    BarSlideOutcome::Arrives
                }
                // Only do LateAfterTimeout when the user moved to the other display,
                // so the late Space arrival has an unambiguous expected state.
                BarSlideOutcome::LateAfterTimeout if self.display == d => BarSlideOutcome::Never,
                other => other,
            }
        };
        match outcome {
            BarSlideOutcome::Arrives => {
                if slide.duration_ms >= 1000 {
                    self.count("slide finishes past a 1 s retry");
                }
                // If the user turned back to the Space macOS still shows and
                // waited past `TURN_BACK` (500 ms), `SpaceSwitch` already ended
                // without leaving that Space, so do not replay the stale slide.
                if !(turned_back && slide.duration_ms >= 500) {
                    while state.os_show_asked_space() {
                        self.mac.wait(60);
                    }
                }
                if turned_back && self.watching[d].is_some() {
                    self.shown[d] = slide.before_shown;
                }
                state.hold_space_switches(false);
                self.mac.wait(SETTLED);
                did.push(format!(
                    "slide on {id} arrived after {} ms",
                    slide.duration_ms
                ));
            }
            BarSlideOutcome::Never => {
                self.count("slide never arrives in the overview");
                state.hold_space_switches(false);
                self.mac.wait(SETTLED);
                if let Some((pd, pn, left)) = slide.picked_before
                    && let Some(desktop) = self.desktops[pd].get_mut(pn)
                {
                    desktop.left = left;
                }
                self.shown[d] = slide.before_shown;
                self.watching[d] = slide.before_watching;
                if self.display == d {
                    self.keyboard = None;
                    self.emptied = false;
                    if self.watching[d].is_none() {
                        self.in_view().left.comes_into_view();
                    }
                    *highlight = self.expected_stop_focus(self.display);
                }
                did.push(format!("slide on {id} never arrived"));
            }
            BarSlideOutcome::LateAfterTimeout => {
                self.count("slide arrives after 3 s timeout");
                // Before the late Space arrives, the 3 s timeout must already
                // have given the keyboard back to the user's chosen display.
                if overview_closed {
                    let res = self.check_overview_closed();
                    self.record_overview_err(res, did);
                }
                let target_watching = self.watching[d];
                while state.os_show_asked_space() {
                    self.mac.wait(60);
                }
                state.hold_space_switches(false);
                self.mac.wait(SETTLED);
                // After timeout, a late desktop Space shows whichever desktop
                // had SelectedVirtualMarker before the slide; a late video Space
                // shows that video.
                if target_watching.is_none() {
                    self.shown[d] = slide.before_shown;
                }
                did.push(format!("slide on {id} arrived late after 3 s timeout"));
            }
            BarSlideOutcome::ThirdSpace(v) => {
                self.count("slide ends in a third Space");
                state.hold_space_switches(false);
                state.focus_window(v);
                self.mac.wait(SETTLED);
                self.watching[d] = Some(v);
                if self.display == d {
                    self.keyboard = None;
                    self.emptied = false;
                    *highlight = Some(v);
                } else if overview_closed {
                    // User closed onto the other display; engine must keep it there.
                }
                did.push(format!("slide on {id} ended in third Space f{v}"));
            }
        }
    }

    /// The expected stop entity for `(self.display, shown/watching)` in the ECS.
    fn expected_stop_entity(&mut self) -> Option<Entity> {
        let display_id = [BUILTIN, EXTERNAL][self.display];
        let space = self.spaces[self.display];
        let shown = self.shown[self.display];
        let watching = self.watching[self.display];
        let world = self.mac.harness.world();
        let display = world
            .query::<(Entity, &Display)>()
            .iter(world)
            .find(|(_, d)| d.id() == display_id)
            .map(|(e, _)| e)?;
        if let Some(video) = watching {
            let win = world
                .query::<(Entity, &Window)>()
                .iter(world)
                .find(|(_, w)| w.id() == video)
                .map(|(e, _)| e)?;
            world
                .query_filtered::<(Entity, &LayoutStrip, &ChildOf), With<NativeFullscreenMarker>>()
                .iter(world)
                .find(|(_, s, p)| p.parent() == display && s.contains(win))
                .map(|(e, ..)| e)
        } else {
            world
                .query_filtered::<(Entity, &LayoutStrip, &ChildOf), Without<NativeFullscreenMarker>>()
                .iter(world)
                .find(|(_, s, p)| {
                    p.parent() == display && s.id() == space && s.virtual_index as usize == shown
                })
                .map(|(e, ..)| e)
        }
    }

    /// Checks that `Overview::at()` matches the user's display, stop, and
    /// highlighted card even while a Space slide is still in flight.
    fn check_overview_place_during_slide(
        &mut self,
        highlight: Option<WinID>,
    ) -> Result<(), String> {
        let expected_stop = self.expected_stop_entity();
        let expected_display = [BUILTIN, EXTERNAL][self.display];
        let expected_empty = self.watching[self.display].is_none()
            && self.in_view().windows.is_empty()
            && self.floating_on(self.display).is_empty();
        let world = self.mac.harness.world();
        let overview = world.resource::<Overview>();
        if !overview.is_open() {
            return Err("overview closed unexpectedly during slide".into());
        }
        let Some(at) = overview.at() else {
            return Err("overview open without a Place during slide".into());
        };
        if at.display != expected_display {
            return Err(format!(
                "open overview during slide: at.display={}, expected {expected_display}",
                at.display
            ));
        }
        if let Some(stop) = expected_stop
            && at.stop != stop
        {
            return Err(format!(
                "open overview during slide: at.stop={:?}, expected {stop:?}",
                at.stop
            ));
        }
        if expected_empty {
            if at.window.is_some() {
                return Err(format!(
                    "open overview during slide: selection {:?} on empty stop",
                    at.window
                ));
            }
        } else if let Some(want) = highlight
            && at.window != Some(want)
        {
            return Err(format!(
                "open overview during slide: selection {:?}, expected {want:?}",
                at.window
            ));
        }
        Ok(())
    }

    fn floating_on(&self, display: usize) -> Vec<WinID> {
        let state = &self.mac.harness.mock_state;
        self.floating
            .iter()
            .copied()
            .filter(|&id| state.space_of(id) == self.spaces[display])
            .collect()
    }

    /// Picks a window on any other stop (tiled on a hidden desktop, tiled on a
    /// desktop behind full screen, a full-screen window, a floating window, or a
    /// window on the other display).
    fn choose_stray_focus(&self, rng: &mut SplitMix64) -> Option<WinID> {
        let mut candidates = Vec::new();
        for &id in &self.mac.windows {
            if self.mac.window(id, |window| window.minimized) {
                continue;
            }
            if let Some((display, _)) = self.home_of(id) {
                if self.watching[self.display] != Some(id) && self.watching[display] != Some(id)
                    || display != self.display
                {
                    candidates.push(id);
                }
            } else if self.floating.contains(&id) {
                let display =
                    usize::from(self.mac.harness.mock_state.space_of(id) == self.spaces[1]);
                let is_current = display == self.display
                    && self.watching[display].is_none()
                    && self.keyboard == Some(id);
                if !is_current {
                    candidates.push(id);
                }
            } else if let Some((display, number)) = self.desktop_of(id) {
                let is_current = display == self.display
                    && self.watching[display].is_none()
                    && number == self.shown[display];
                if !is_current {
                    candidates.push(id);
                }
            }
        }
        (!candidates.is_empty()).then(|| *rng.pick(&candidates))
    }

    /// Simulates a background app taking focus on `id` while the overview stays
    /// open, without causing macOS to switch Spaces behind the overview.
    fn send_stray_focus(&mut self, id: WinID, wait_ms: u64) {
        let state = self.mac.harness.mock_state.clone();
        let display = if let Some((d, _)) = self.home_of(id) {
            d
        } else if let Some((d, _)) = self.desktop_of(id) {
            d
        } else {
            usize::from(state.space_of(id) == self.spaces[1])
        };
        let other_space = if self.home_of(id).is_some() {
            self.watching[display] != Some(id)
        } else {
            self.watching[display].is_some()
        };
        if other_space {
            state.set_spaces_follow_focus(false);
        }
        state.focus_window(id);
        self.mac.wait(wait_ms);
        if other_space {
            state.set_spaces_follow_focus(true);
        }
    }

    /// While the overview is open and settled, `Overview::at()`, the drawn row,
    /// and the selection must agree with the user's place.
    fn check_overview_open(
        &mut self,
        bars: &Rc<RefCell<Vec<RowScene>>>,
        highlight: Option<WinID>,
    ) -> Result<(), String> {
        let expected_stop = self.expected_stop_entity();
        let expected_display = [BUILTIN, EXTERNAL][self.display];
        let world = self.mac.harness.world();
        let overview = world.resource::<Overview>();
        if !overview.is_open() {
            return Err("overview closed unexpectedly".into());
        }
        let Some(at) = overview.at() else {
            return Err("overview open without a Place".into());
        };
        let selected = at.window;
        if at.display != expected_display {
            return Err(format!(
                "open overview: at.display={}, expected {expected_display}",
                at.display
            ));
        }
        if let Some(stop) = expected_stop
            && at.stop != stop
        {
            return Err(format!(
                "open overview: at.stop={:?}, expected {stop:?}",
                at.stop
            ));
        }
        let rows = bars.borrow();
        let Some(row) = rows.iter().find(|row| row.display == expected_display) else {
            return Err(format!(
                "open overview: no row drawn for active display {expected_display}"
            ));
        };
        if row.stop != at.stop {
            return Err(format!(
                "open overview: drawn stop {:?} differs from at.stop {:?}",
                row.stop, at.stop
            ));
        }
        if row.cards.is_empty() {
            if selected.is_some() {
                return Err(format!(
                    "open overview: selection {selected:?} on empty stop of display {expected_display}"
                ));
            }
        } else {
            if !selected.is_some_and(|w| row.cards.iter().any(|c| c.window == w)) {
                return Err(format!(
                    "open overview: selection {selected:?} is not on active display {expected_display} (cards: {:?})",
                    row.cards.iter().map(|c| c.window).collect::<Vec<_>>()
                ));
            }
            if let Some(want) = highlight
                && selected != Some(want)
            {
                return Err(format!(
                    "open overview: selection {selected:?}, expected {want:?}"
                ));
            }
        }
        Ok(())
    }

    /// After the overview closes, active display/workspace markers, macOS, and
    /// the engine must agree on the user's last place.
    fn check_overview_closed(&mut self) -> Result<(), String> {
        let expected_display = [BUILTIN, EXTERNAL][self.display];
        let expected_stop = self.expected_stop_entity();
        {
            let world = self.mac.harness.world();
            if world.resource::<Overview>().is_open() {
                return Err("overview stayed open after close".into());
            }
            let mut active_displays = world.query_filtered::<&Display, With<ActiveDisplayMarker>>();
            let active_display = active_displays.single(world).map(Display::id).ok();
            let mut active_strips = world
                .query_filtered::<(Entity, &ChildOf), (With<LayoutStrip>, With<ActiveWorkspaceMarker>)>();
            let active_ws = active_strips
                .single(world)
                .ok()
                .and_then(|(strip, parent)| {
                    Some((strip, world.get::<Display>(parent.parent())?.id()))
                });
            if active_display != Some(expected_display)
                || active_ws.map(|(_, d)| d) != Some(expected_display)
            {
                return Err(format!(
                    "after overview close: markers are display={active_display:?} ws={active_ws:?}, expected {expected_display}"
                ));
            }
            if let Some(stop) = expected_stop
                && active_ws.map(|(s, _)| s) != Some(stop)
            {
                return Err(format!(
                    "after overview close: ActiveWorkspaceMarker is {:?}, expected {stop:?}",
                    active_ws.map(|(s, _)| s)
                ));
            }
        }
        if self.answers() {
            self.check_focus()?;
        }
        Ok(())
    }

    fn click_a_stop(&mut self, display: usize, number: usize, tab: &Tab) {
        if tab.in_view && display == self.display {
            return;
        }
        self.count(if display == self.display {
            "click a stop in the bar"
        } else {
            "click a stop of the other display in the bar"
        });
        if tab.in_view {
            self.count("click the stop in view of the other display");
        }
        self.display = display;
        match tab.picture.stop.full_screen {
            Some(id) => self.watch(id),
            None => self.go_to(number),
        }
    }

    /// Window `id` gets the keyboard by a click, by Command-Tab, or from the
    /// Dock, wherever it is.
    fn pick(&mut self, id: WinID) {
        let state = self.mac.harness.mock_state.clone();
        if let Some((display, _)) = self.home_of(id) {
            self.display = display;
            self.watch(id);
        } else if let Some((display, number)) = self.desktop_of(id) {
            self.display = display;
            self.go_to(number);
            self.expose(id);
        } else {
            self.display = usize::from(state.space_of(id) == self.spaces[1]);
            self.keyboard = Some(id);
        }
        state.focus_window(id);
    }

    /// Window `id` of the desktop in view gets its focus. It comes into view
    /// unless all of it shows there already.
    fn expose(&mut self, id: WinID) {
        let (_, bounds) = self.mac.displays()[self.display];
        let left = &mut self.in_view().left;
        let whole = |&(other, frame): &(WinID, IRect)| {
            other == id && bounds.contains(frame.min) && bounds.contains(frame.max)
        };
        if left.focus != Some(id) || !left.frames.iter().any(whole) {
            left.focus = Some(id);
            left.frames.clear();
        }
    }

    /// Windows in view that show enough to click them.
    fn clickable(&self) -> Vec<WinID> {
        let shown = (0..2)
            .filter(|&display| self.watching[display].is_none())
            .flat_map(|display| &self.desktops[display][self.shown[display]].windows);
        shown
            .chain(&self.floating)
            .copied()
            .filter(|&id| self.is_in_sight(id) && !self.mac.is_behind_full_screen(id))
            .collect()
    }

    fn is_in_sight(&self, id: WinID) -> bool {
        let middle = self.mac.harness.mock_state.ax_frame(id).center();
        self.mac
            .display_of(id)
            .is_some_and(|(_, bounds)| bounds.contains(middle))
    }

    /// The `pick`th window on a desktop that `fits`.
    fn choose(&self, pick: usize, fits: impl Fn(&Self, WinID) -> bool) -> Option<WinID> {
        let windows = self.desktops.iter().flatten();
        let fitting = windows
            .flat_map(|desktop| &desktop.windows)
            .copied()
            .filter(|&id| fits(self, id))
            .collect::<Vec<_>>();
        (!fitting.is_empty()).then(|| fitting[pick % fitting.len()])
    }

    fn count(&mut self, what: &'static str) {
        *self.counts.entry(what).or_default() += 1;
    }

    fn act(&mut self, rng: &mut SplitMix64) -> String {
        let pick = rng.usize(12);
        let videos = !self.videos().is_empty();
        let minimized = self
            .desktops
            .iter()
            .flatten()
            .any(|d| !d.minimized.is_empty());
        let one_in = self.watching[self.display].map_or(8, |_| 3);
        if self.settled && !minimized && rng.usize(one_in) == 0 {
            self.crash();
            return "crash".into();
        }
        let what = if minimized && rng.usize(6) == 0 {
            4
        } else if videos && rng.bool() {
            13 + rng.usize(15)
        } else {
            rng.usize(13)
        };
        if self.settled && videos && rng.usize(3) == 0 {
            return self.use_the_bar(rng);
        }
        if self.settled
            && self.answers()
            && !self.mac.locked
            && rng.usize(10) == 0
            && self.display_change_with_rules()
        {
            return "display change with rules".into();
        }
        if self.settled
            && self.watching[self.display].is_some()
            && rng.usize(6) == 0
            && self.open_with_rule_in_full_screen()
        {
            return format!("open {:?} in full screen", self.mac.windows.last());
        }
        if self.settled
            && self.answers()
            && self.watching[self.display].is_none()
            && self.shown[self.display] != 1
            && rng.usize(8) == 0
            && let Some(act) = self.open_hidden_newcomer(rng)
        {
            return act;
        }
        if self.settled
            && (videos || minimized || rng.bool())
            && let Some(act) = self.act_on_a_window(what, pick)
        {
            return act;
        }
        let act = match rng.usize(20) {
            0 | 1 => {
                let windows = self.clickable();
                if windows.is_empty() {
                    return "nothing to click".into();
                }
                let id = windows[pick % windows.len()];
                let state = self.mac.harness.mock_state.clone();
                state.simulate_click(state.ax_frame(id).center());
                self.pick(id);
                return format!("click {id}");
            }
            2 if self.settled => return self.open_in_act(pick, rng),
            3 if self.settled => return self.use_the_bar(rng),
            4 => Act::StopAnswering(pick),
            5 | 6 => {
                self.mac.act(&Act::Recover(0));
                Act::Recover(1)
            }
            7 => Act::DelayMoves(pick),
            8..=12 if self.desktops[self.display].len() > 1 => {
                let here = self.shown[self.display];
                let others = self.desktops[self.display].len() - 1;
                let away = (here + 1 + pick % others) % (others + 1);
                let pause = *rng.pick(&[40, 160, SETTLED]);
                for number in [away, here] {
                    let number = u32::try_from(number).expect("a small number");
                    self.press(&Operation::VirtualNumber(number));
                    self.settled = false;
                    if number as usize != here {
                        self.mac.wait(pause);
                    }
                }
                return format!("go to {away}, and back after {pause} ms");
            }
            _ => {
                let operation = desktop_command(rng);
                self.press(&operation);
                return format!("{operation:?}");
            }
        };
        self.mac.act(&act);
        format!("{act:?}")
    }

    /// Spawns a `SECOND_APP` window on the active display's ordinary Space.
    fn spawn_ruled_window(&mut self, no_full_screen_button: bool) -> Option<WinID> {
        if self.mac.locked
            || self.mac.busy(SECOND_APP)
            || self.mac.hidden(SECOND_APP)
            || self.mac.windows.len() >= MAX_WINDOWS
        {
            return None;
        }
        let display_id = [BUILTIN, EXTERNAL][self.display];
        let (_, bounds) = self
            .mac
            .displays()
            .into_iter()
            .find(|(id, _)| *id == display_id)?;
        let space = self.spaces[self.display];
        let state = self.mac.harness.mock_state.clone();
        if state.shown_space(display_id) != space {
            return None;
        }
        let id = self.mac.next_window;
        self.mac.next_window += 1;
        let min = bounds.min + IVec2::new(60, 60);
        let window = state.spawn_window(
            SECOND_APP,
            space,
            id,
            IRect::from_corners(min, min + IVec2::new(500, 500)),
        );
        if no_full_screen_button {
            state.update_window(id, |w| w.traits.no_full_screen_button = true);
        }
        self.mac.windows.push(id);
        self.mac.reported_spaces.insert(id, space);
        self.mac
            .harness
            .world()
            .trigger(SpawnWindowTrigger(vec![window]));
        Some(id)
    }

    /// Exercises a ruled window that opens out of view (desktop 2): without a
    /// full-screen button, or followed within 2 s by a user choice.
    fn open_hidden_newcomer(&mut self, rng: &mut SplitMix64) -> Option<String> {
        let state = self.mac.harness.mock_state.clone();
        match rng.usize(4) {
            0 => {
                let id = self.spawn_ruled_window(true)?;
                state.focus_window(id);
                self.mac.wait(SETTLED);
                self.opens(id);
                self.count("open a ruled window without a full-screen button");
                Some(format!("open {id} without full-screen button"))
            }
            1 => {
                let id = self.spawn_ruled_window(false)?;
                self.mac.wait(200);
                // The app activates on its own, bounces back, and the user then
                // Command-Tabs to it well within 2 s.
                state.focus_window(id);
                self.mac.wait(500);
                state.focus_window(id);
                self.mac.wait(SETTLED);
                self.opens(id);
                self.go_to(1);
                self.expose(id);
                self.count("Command-Tab to a hidden newcomer within 2 s");
                Some(format!("open {id} and Command-Tab within 2 s"))
            }
            2 => {
                let current = self.front().filter(|id| self.clickable().contains(id))?;
                let id = self.spawn_ruled_window(false)?;
                self.mac.wait(200);
                self.click_real_window(current, 0);
                self.mac.wait(200);
                state.focus_window(id);
                self.mac.wait(SETTLED);
                self.opens(id);
                if !self.floating.contains(&current) {
                    self.expose(current);
                }
                self.count("click current window before hidden newcomer activates");
                Some(format!(
                    "open {id}, click {current}, refuse late activation"
                ))
            }
            _ => {
                let display_id = [BUILTIN, EXTERNAL][self.display];
                let (_, bounds) = self
                    .mac
                    .displays()
                    .into_iter()
                    .find(|(id, _)| *id == display_id)?;
                let id = self.spawn_ruled_window(false)?;
                self.mac.wait(200);
                let point =
                    CGPoint::new(f64::from(bounds.center().x), f64::from(bounds.max.y - 10));
                let (modifiers, button) = (Modifiers::empty(), MouseButton::Left);
                self.mac.harness.world().write_message(Event::MouseDown {
                    point,
                    modifiers,
                    button,
                    window_id: None,
                    clicks: 1,
                    hold: None,
                });
                self.mac.harness.world().write_message(Event::MouseUp {
                    point,
                    modifiers,
                    button,
                });
                state.focus_window(id);
                self.mac.wait(SETTLED);
                self.opens(id);
                self.go_to(1);
                self.expose(id);
                self.count("click the Dock for a hidden newcomer within 2 s");
                Some(format!("open {id} and click Dock within 2 s"))
            }
        }
    }

    /// Window `id` opens: on the second desktop, as the rule for its app says, or
    /// on the one in view.
    fn open_in_act(&mut self, pick: usize, rng: &mut SplitMix64) -> String {
        if self.watching[self.display].is_some() {
            if self.open_with_rule_in_full_screen() {
                return format!("open {:?} in full screen", self.mac.windows.last());
            }
            return "skip open in full screen".into();
        }
        let count = self.desktops[self.display].len();
        if rng.bool() && self.answers() {
            // The window opens before the next desktop is in its place.
            let number = u32::try_from(pick % count).expect("a small number");
            self.press(&Operation::VirtualNumber(number));
            // Let macOS take the switch's focus request before the new window
            // spawns; `Mac::press` runs `app.update()` without `deliver_events`.
            self.mac.wait(16);
        }
        let known = self.mac.windows.clone();
        self.mac.act(&Act::Open(pick));
        // With any number of desktops, a click while the strip moves to
        // a new window can leave the clicked one out of view.
        self.mac.wait(SETTLED);
        if let Some(&id) = self.mac.windows.iter().find(|id| !known.contains(id)) {
            self.opens(id);
        }
        format!("open {:?}", self.mac.windows.last())
    }

    fn opens(&mut self, id: WinID) {
        let here = self.shown[self.display];
        let has_rule = self.mac.owner(id) == SECOND_APP;
        let goes_to = if has_rule { 1 } else { here };
        if has_rule {
            self.count("a window opens with a rule");
            self.count(if here == 1 {
                "open on the desktop of the rule"
            } else {
                "open out of view"
            });
        }
        if self.desktops[self.display].len() <= goes_to {
            self.count("a rule adds a desktop");
            self.desktops[self.display].push(Desktop::default());
            self.rows[self.display].push(None);
        }
        let desktop = &mut self.desktops[self.display][goes_to];
        desktop.windows.push(id);
        desktop.order = None;
        if goes_to == here {
            desktop.left = Left {
                focus: Some(id),
                ..Left::default()
            };
            self.keyboard = None;
            self.emptied = false;
        } else if desktop.windows.len() == 1 {
            desktop.left.focus = Some(id);
        }
    }

    /// Opens a ruled window of `SECOND_APP` on the ordinary Space behind a
    /// full-screen window. The user stays in full screen.
    fn open_with_rule_in_full_screen(&mut self) -> bool {
        if self.mac.locked
            || self.mac.busy(SECOND_APP)
            || self.mac.hidden(SECOND_APP)
            || self.mac.windows.len() >= MAX_WINDOWS
        {
            return false;
        }
        let display_id = [BUILTIN, EXTERNAL][self.display];
        let Some((_, bounds)) = self
            .mac
            .displays()
            .into_iter()
            .find(|(id, _)| *id == display_id)
        else {
            return false;
        };
        let id = self.mac.next_window;
        self.mac.next_window += 1;
        let min = bounds.min + IVec2::new(60, 60);
        let space = self.spaces[self.display];
        let state = self.mac.harness.mock_state.clone();
        let window = state.spawn_window(
            SECOND_APP,
            space,
            id,
            IRect::from_corners(min, min + IVec2::new(500, 500)),
        );
        self.mac.windows.push(id);
        self.mac.reported_spaces.insert(id, space);
        self.mac
            .harness
            .world()
            .trigger(SpawnWindowTrigger(vec![window]));
        state.set_spaces_follow_focus(false);
        state.focus_window(id);
        self.mac.wait(SETTLED);
        state.set_spaces_follow_focus(true);
        self.count("a window opens with a rule");
        self.count("open a window with a rule while in full screen");
        if self.desktops[self.display].len() <= 1 {
            self.count("a rule adds a desktop");
            self.desktops[self.display].push(Desktop::default());
            self.rows[self.display].push(None);
        }
        let desktop = &mut self.desktops[self.display][1];
        desktop.windows.push(id);
        desktop.order = None;
        desktop.left.frames.clear();
        if desktop.windows.len() == 1 {
            desktop.left.focus = Some(id);
            desktop.left.inherited = true;
        }
        true
    }

    /// Opens a ruled window of `SECOND_APP` while the other display is away.
    fn open_with_rule_while_away(&mut self) -> bool {
        let here = usize::from(!self.mac.lid_open);
        if self.mac.engine_off
            || self.mac.locked
            || self.mac.busy(SECOND_APP)
            || self.mac.hidden(SECOND_APP)
            || self.mac.windows.len() >= MAX_WINDOWS
            || self.watching[here].is_some()
        {
            return false;
        }
        let display_id = [BUILTIN, EXTERNAL][here];
        let Some((_, bounds)) = self
            .mac
            .displays()
            .into_iter()
            .find(|(id, _)| *id == display_id)
        else {
            return false;
        };
        let space = self.mac.harness.mock_state.shown_space(display_id);
        let strips_in_space = {
            let world = self.mac.harness.world();
            world
                .query_filtered::<&LayoutStrip, Without<NativeFullscreenMarker>>()
                .iter(world)
                .filter(|strip| strip.id() == space)
                .count()
        };
        let id = self.mac.next_window;
        self.mac.next_window += 1;
        let min = bounds.min + IVec2::new(60, 60);
        let state = self.mac.harness.mock_state.clone();
        let window = state.spawn_window(
            SECOND_APP,
            space,
            id,
            IRect::from_corners(min, min + IVec2::new(500, 500)),
        );
        self.mac.windows.push(id);
        self.mac.reported_spaces.insert(id, space);
        self.mac
            .harness
            .world()
            .trigger(SpawnWindowTrigger(vec![window]));
        state.focus_window(id);
        self.mac.wait(SETTLED);
        self.count("a window opens with a rule");
        self.count("open a window with a rule while a display is away");
        let (target_display, target_desktop) = if self.desktops[here].len() >= 2 {
            (here, 1)
        } else if strips_in_space >= 2 {
            (1 - here, 0)
        } else {
            (here, 0)
        };
        let desktop = &mut self.desktops[target_display][target_desktop];
        desktop.windows.push(id);
        desktop.order = None;
        desktop.left.frames.clear();
        if (target_display, target_desktop) == (here, self.shown[here]) {
            desktop.left.focus = Some(id);
            desktop.left.inherited = false;
        } else if desktop.windows.len() == 1 {
            desktop.left.focus = Some(id);
            desktop.left.inherited = true;
        }
        true
    }

    /// Triggers a display change with `display_layout_policy = "rules"` so
    /// every tiled `SECOND_APP` window moves to Desktop 2 of its display while
    /// the desktop in view stays and focus moves to a neighbour if needed.
    fn display_change_with_rules(&mut self) -> bool {
        let has_min_second = self.desktops.iter().flatten().any(|d| {
            d.minimized
                .iter()
                .any(|&id| self.mac.owner(id) == SECOND_APP)
        });
        if has_min_second || self.mac.hidden(SECOND_APP) {
            return false;
        }
        self.count("a display change with Apply Window Rules");
        let saved_config = self.mac.config.clone();
        let mut options = saved_config.options();
        options.display_layout_policy = Some(DisplayLayoutPolicy::Rules);
        let mut rule = WindowParams::new(".*", Some("com.example.second".into()));
        rule.virtual_workspace = Some(2);
        let rules_config: Config = (options, vec![rule]).into();
        self.mac.harness.world().insert_resource(rules_config);
        let front_before = self.front();
        self.mac.send(Event::DisplayConfigured {
            display_id: BUILTIN,
        });
        self.mac.wait(SETTLED);
        self.mac.harness.world().insert_resource(saved_config);

        for display in 0..2 {
            let mut moved = Vec::new();
            for index in 0..self.desktops[display].len() {
                if index == 1 {
                    continue;
                }
                let departing: Vec<WinID> = self.desktops[display][index]
                    .windows
                    .iter()
                    .copied()
                    .filter(|&id| self.mac.owner(id) == SECOND_APP)
                    .collect();
                if departing.is_empty() {
                    continue;
                }
                let desktop = &mut self.desktops[display][index];
                desktop.windows.retain(|id| !departing.contains(id));
                desktop.order = None;
                desktop.left.frames.clear();
                let lost_focus = front_before.is_some_and(|id| departing.contains(&id))
                    && display == self.display
                    && index == self.shown[display]
                    && self.watching[display].is_none()
                    && self.keyboard.is_none();
                if lost_focus {
                    desktop.left.focus = None;
                    desktop.left.inherited = true;
                    self.emptied = desktop.windows.is_empty();
                } else if desktop.left.focus.is_some_and(|id| departing.contains(&id)) {
                    desktop.left.focus = None;
                    desktop.left.inherited = true;
                }
                moved.extend(departing);
            }
            if moved.is_empty() {
                continue;
            }
            if self.desktops[display].len() <= 1 {
                self.count("a rule adds a desktop");
                self.desktops[display].push(Desktop::default());
                self.rows[display].push(None);
            }
            let target = &mut self.desktops[display][1];
            let was_empty = target.windows.is_empty();
            target.windows.extend(moved.iter().copied());
            target.order = None;
            target.left.frames.clear();
            if was_empty && moved.len() == 1 {
                target.left.focus = Some(moved[0]);
                target.left.inherited = true;
            } else if was_empty {
                target.left.focus = None;
                target.left.inherited = true;
            }
        }
        // Refresh the in-view left focus if a neighbour took over after focus left.
        if self.watching[self.display].is_none()
            && self.keyboard.is_none()
            && let Some(front) = self.front()
            && self.in_view().windows.contains(&front)
        {
            self.emptied = false;
            let in_view = self.in_view();
            in_view.left.focus = Some(front);
            in_view.left.inherited = false;
        }
        true
    }

    /// The user goes to an empty desktop, if there is one out of view, and stays
    /// there only for a moment.
    fn visit_an_empty_desktop(&mut self, pick: usize) {
        let mut desktops = self.desktops[self.display].iter();
        let empty = desktops.position(|desktop| desktop.windows.is_empty());
        let here = self.shown[self.display];
        let away = self.watching[self.display].is_some();
        if let Some(empty) = empty.filter(|&empty| away || empty != here)
            && self.choose(pick, |_, _| true).is_some()
        {
            let empty = u32::try_from(empty).expect("a small number");
            self.press(&Operation::VirtualNumber(empty));
            self.mac.wait([100, 600, 1200][pick % 3]);
        }
    }

    /// The `what`th thing to do with one window, when a window fits. Everything
    /// has come to rest.
    fn act_on_a_window(&mut self, what: usize, pick: usize) -> Option<String> {
        let many = self.mac.windows.len() > 3;
        match what {
            0 | 8 | 9 => {
                self.visit_an_empty_desktop(pick);
                // macOS says least about a switch between two windows of one app.
                let app = self.front().map(|front| self.mac.owner(front));
                let same_app = self.choose(pick, |user, id| {
                    user.is_hidden(id) && app == Some(user.mac.owner(id))
                });
                let id = same_app.or_else(|| self.choose(pick, Self::is_hidden))?;
                self.count("Command-Tab to a hidden window");
                if app.is_none() && self.in_view().windows.is_empty() {
                    self.count("Command-Tab from an empty desktop");
                }
                let (from, number) = (self.display, self.shown[self.display]);
                self.pick(id);
                if pick.is_multiple_of(2) && self.display == from {
                    self.mac.wait(SETTLED);
                    let number = u32::try_from(number).expect("a small number");
                    self.press(&Operation::VirtualNumber(number));
                    return Some(format!("Command-Tab to {id}, and back"));
                }
                Some(format!("Command-Tab to {id}"))
            }
            1 if many => {
                let hidden = self.choose(pick, Self::is_hidden);
                let id = hidden.or_else(|| self.choose(pick, |_, _| true))?;
                self.count("close a window");
                let beside = self
                    .desktop_of(id)
                    .is_some_and(|(display, _)| display != self.display);
                self.leaves_the_others(id, true);
                self.mac.close_window(id);
                if beside {
                    // With any number of desktops, a click while the strip
                    // closes the gap can leave the clicked one out of view.
                    self.mac.wait(SETTLED);
                }
                Some(format!("close {id}"))
            }
            2 => {
                // With any number of desktops, the strip closes the gap of
                // another one, which can push the focused one out of view.
                let front = self.front();
                let id = self.choose(pick, |user, id| user.is_hidden(id) || front == Some(id))?;
                self.count("float a window");
                self.press(&Operation::FloatId(id));
                Some(format!("float {id}"))
            }
            3 => {
                // One that is scrolled out of view stays at the edge.
                let id = self.choose(pick, |user, id| {
                    user.is_on_a_hidden_desktop(id) || user.is_in_sight(id)
                })?;
                let (display, number) = self.desktop_of(id)?;
                self.count("minimize a window");
                self.takes_leave(id);
                self.desktops[display][number].minimized.push(id);
                self.mac.harness.mock_state.os_minimize_window(id, true);
                Some(format!("minimize {id}"))
            }
            4 => {
                let (display, number) = (0..2).find_map(|display| {
                    let mut desktops = self.desktops[display].iter();
                    Some((display, desktops.position(|d| !d.minimized.is_empty())?))
                })?;
                let id = self.desktops[display][number].minimized.pop()?;
                self.count("restore a window");
                self.desktops[display][number].windows.push(id);
                self.desktops[display][number].order = None;
                let state = self.mac.harness.mock_state.clone();
                // macOS reports the focus first, or the window.
                if pick.is_multiple_of(2) {
                    self.pick(id);
                    self.mac.wait(ANIMATED);
                    state.os_minimize_window(id, false);
                } else {
                    state.os_minimize_window(id, false);
                    self.mac.wait(ANIMATED);
                    self.pick(id);
                }
                Some(format!("restore {id}"))
            }
            5 => Some(self.go_to_the_other_display()),
            6 if self.desktops[self.display].len() > 1 && self.watching[self.display].is_none() => {
                let id = self.choose(pick, |_, _| true)?;
                self.mac.window(id, |window| window.dropped_positions = 1);
                self.mac.count("refused a move");
                self.count("refuse a move as a desktop closes");
                self.press(&Operation::VirtualClose);
                self.in_view().left.frames.clear();
                if !self.videos().is_empty() {
                    // Behind a full-screen window, the engine looks at it only
                    // once the desktop shows again.
                    self.mac.wait(SETTLED);
                }
                Some(format!("{id} refuses a move, VirtualClose"))
            }
            10.. => self.act_on_a_full_screen_window(what, pick),
            7 if self.front().is_some() && self.watching[self.display].is_none() => {
                self.count("maximize");
                self.press(&Operation::Maximize);
                Some("maximize".into())
            }
            _ => None,
        }
    }

    fn go_to_the_other_display(&mut self) -> String {
        let (there, back) = match self.mac.place {
            Place::Left => (Direction::West, Direction::East),
            Place::Right => (Direction::East, Direction::West),
            Place::Above => (Direction::North, Direction::South),
            Place::Below => (Direction::South, Direction::North),
        };
        let direction = if self.display == 0 { there } else { back };
        self.display = 1 - self.display;
        self.keyboard = None;
        self.emptied = false;
        match (self.watching[self.display], self.in_view().left.focus) {
            (Some(_), _) => {}
            (None, Some(id)) if self.in_view().left.inherited || !self.is_in_sight(id) => {
                // `FocusDisplay` picks a visible window from FocusHistory, not
                // an unseen or off-screen DesktopFocus.
                self.in_view().left.focus = None;
                self.in_view().left.frames.clear();
            }
            (None, Some(id)) => self.expose(id),
            (None, None) => self.in_view().left.frames.clear(),
        }
        self.count("go to the other display");
        let operation = Operation::FocusDisplay(direction);
        self.mac.press(&operation);
        format!("{operation:?}")
    }

    fn act_on_a_full_screen_window(&mut self, what: usize, pick: usize) -> Option<String> {
        match what {
            10..=12 => {
                let id = self.front()?;
                if !self.in_view().windows.contains(&id) || self.watching[self.display].is_some() {
                    return None;
                }
                self.count("enter full screen");
                self.enter_full_screen(id);
                Some(format!("{id} enters full screen"))
            }
            13..=18 => {
                let closes = pick % 4 < 2 && self.mac.windows.len() > 3;
                let id = self.choose_video(pick)?;
                self.mac.late_space_removal = pick.is_multiple_of(2);
                self.end_full_screen(id, closes);
                Some(format!("{id} leaves full screen, closes: {closes}"))
            }
            19 => self.go_on_as_a_video_ends(pick),
            _ => {
                let (direction, late) = [
                    (Direction::West, true),
                    (Direction::East, true),
                    (Direction::First, true),
                    (Direction::Last, true),
                    (Direction::West, false),
                    (Direction::East, false),
                ][pick % 6]
                    .clone();
                Some(self.switch_slowly(&direction, late, pick))
            }
        }
    }

    /// The user goes from the video in view to another window, and then the video
    /// ends. When it closes, macOS picks a window itself, so this one does not.
    fn go_on_as_a_video_ends(&mut self, pick: usize) -> Option<String> {
        let id = self.watching[self.display]?;
        // With one desktop, a window that returns scrolls it to itself.
        if self.mac.busy(self.mac.owner(id)) || self.desktops[self.display].len() == 1 {
            return None;
        }
        let other = self.choose(pick, |_, _| true)?;
        self.count("Command-Tab from a video that ends");
        self.pick(other);
        let wait = [100, 300, 600][pick % 3];
        self.mac.wait(wait);
        self.mac.late_space_removal = pick.is_multiple_of(2);
        self.end_full_screen(id, false);
        Some(format!(
            "Command-Tab from {id} to {other}, {id} leaves full screen after {wait} ms"
        ))
    }

    /// Two things that the steps alone seldom lead to. The user goes on as a
    /// video ends beside several desktops. Or two windows of one desktop are in
    /// full screen, and the left one closes before the right one returns.
    fn begin_with_videos(&mut self, goes_on: bool, pick: usize) -> Result<(), String> {
        if goes_on {
            let id = self.front().ok_or("no window has the keyboard")?;
            self.press(&Operation::VirtualAdd);
            self.mac.wait(SETTLED);
            self.pick(id);
            self.mac.wait(SETTLED);
            self.go_on_as_a_video_ends(pick).ok_or("no video ended")?;
            self.mac.wait(SETTLED);
            return self.check();
        }
        self.press(&Operation::VirtualNumber(0));
        self.mac.wait(SETTLED);
        self.check()?;
        let desktop = self.in_view();
        let mut windows = desktop.order.clone().unwrap_or_default();
        windows.retain(|id| desktop.windows.contains(id));
        let (Some(&left), Some(&right)) = (windows.first(), windows.get(1)) else {
            return Ok(());
        };
        for id in [left, right] {
            self.pick(id);
            self.mac.wait(SETTLED);
            self.enter_full_screen(id);
            self.mac.wait(SETTLED);
        }
        for (id, closes) in [(left, true), (right, false)] {
            self.end_full_screen(id, closes);
            self.mac.wait(SETTLED);
            self.check()?;
        }
        Ok(())
    }

    /// The display and the number of the desktop that full-screen window `id`
    /// comes back to.
    fn home_of(&self, id: WinID) -> Option<(usize, usize)> {
        (0..2).find_map(|display| {
            let mut desktops = self.desktops[display].iter();
            let number = desktops.position(|desktop| desktop.videos.contains(&id))?;
            Some((display, number))
        })
    }

    fn videos(&self) -> Vec<WinID> {
        let desktops = self.desktops.iter().flatten();
        desktops.flat_map(|d| d.videos.iter().copied()).collect()
    }

    /// The `pick`th full-screen window, those in view more often.
    fn choose_video(&self, pick: usize) -> Option<WinID> {
        let in_view = self.watching.into_iter().flatten();
        // One that comes back to the desktop in view scrolls that to itself,
        // also with one desktop.
        let scrolls = |id| {
            self.home_of(id).is_some_and(|(display, number)| {
                self.watching[display].is_none() && self.shown[display] == number
            })
        };
        let videos = in_view
            .chain(self.videos())
            .filter(|&id| !self.mac.busy(self.mac.owner(id)) && !scrolls(id))
            .collect::<Vec<_>>();
        (!videos.is_empty()).then(|| videos[pick % videos.len()])
    }

    /// Where desktop `number` is in the row of a display.
    fn place_in_row(&self, display: usize, number: usize) -> usize {
        let places = self.rows[display].iter().enumerate();
        let mut desktops = places.filter(|(_, stop)| stop.is_none());
        desktops.nth(number).expect("a desktop").0
    }

    fn go_through_the_row(&mut self, direction: &Direction) {
        self.count("go through the row");
        let row = self.rows[self.display].clone();
        let here = match self.watching[self.display] {
            Some(id) => row.iter().position(|&stop| stop == Some(id)),
            None => Some(self.place_in_row(self.display, self.shown[self.display])),
        }
        .expect("the display shows a stop");
        let there = match direction {
            Direction::First => 0,
            Direction::Last => row.len() - 1,
            Direction::West | Direction::North => here.saturating_sub(1),
            _ => (here + 1).min(row.len() - 1),
        };
        if there == here {
            return;
        }
        match row[there] {
            Some(id) => self.watch(id),
            None => self.go_to(row[..there].iter().filter(|stop| stop.is_none()).count()),
        }
    }

    /// The window with the keyboard enters full screen.
    fn enter_full_screen(&mut self, id: WinID) {
        let number = self.shown[self.display];
        let place = self.place_in_row(self.display, number);
        self.leaves_the_others(id, false);
        self.desktops[self.display][number].videos.push(id);
        self.rows[self.display].insert(place + 1, Some(id));
        self.watch(id);
        self.mac.enter_full_screen(id);
    }

    /// Full-screen window `id` leaves full screen, or closes there. If the user
    /// watches it, they see its desktop. If not, nothing changes for them.
    fn end_full_screen(&mut self, id: WinID, closes: bool) {
        self.count(match (closes, self.watching.contains(&Some(id))) {
            (false, true) => "leave full screen",
            (false, false) => "leave full screen out of view",
            (true, true) => "close in full screen",
            (true, false) => "close in full screen out of view",
        });
        let (display, number) = self.home_of(id).expect("a desktop");
        self.rows[display].retain(|&stop| stop != Some(id));
        let home = &mut self.desktops[display][number];
        home.videos.retain(|&other| other != id);
        if closes && let Some(order) = &mut home.order {
            order.retain(|&other| other != id);
        } else if !closes {
            home.windows.push(id);
            home.left.frames.clear();
            if home.windows.len() == 1 {
                home.left.focus = Some(id);
            }
        }
        if self.watching[display] == Some(id) {
            self.watching[display] = None;
            self.shown[display] = number;
            let only = self.desktops[display].len() == 1;
            let left = &mut self.desktops[display][number].left;
            if !closes {
                left.focus = Some(id);
                if display != self.display {
                    left.inherited = true;
                }
            }
            if only && (closes || display != self.display) {
                // macOS picks the window then.
                left.focus = None;
            }
            left.comes_into_view();
            if display == self.display {
                self.keyboard = None;
                self.emptied = self.desktops[display][number].windows.is_empty();
            }
        }
        self.mac.end_full_screen(id, closes);
    }

    fn click_other_during_slow_slide(&mut self, direction: &Direction) -> Option<String> {
        let other = 1 - self.display;
        let clicked = if let Some(video) = self.watching[other] {
            (!self.mac.busy(self.mac.owner(video))).then_some(video)
        } else {
            self.desktops[other][self.shown[other]]
                .windows
                .iter()
                .copied()
                .find(|&id| !self.mac.busy(self.mac.owner(id)) && self.is_in_sight(id))
        }?;
        let state = self.mac.harness.mock_state.clone();
        self.count("click a window on the other display during a slow slide");
        self.mac.wait(50);
        self.click_real_window(clicked, 0);
        self.mac.wait(1200);
        while state.os_show_asked_space() {
            self.mac.wait(40);
        }
        state.hold_space_switches(false);
        self.display = other;
        self.keyboard = self.floating.contains(&clicked).then_some(clicked);
        self.emptied = false;
        if self.watching[other].is_none() && !self.floating.contains(&clicked) {
            self.expose(clicked);
        }
        Some(format!(
            "{direction:?}, clicked window {clicked} on other display during slow slide"
        ))
    }

    /// The user goes through the row, and macOS answers late or never.
    /// Meanwhile a full-screen window can end, and macOS can make the other
    /// display active until it shows the Space.
    fn switch_slowly(&mut self, direction: &Direction, answers: bool, pick: usize) -> String {
        let before = (self.desktops.clone(), self.shown, self.watching);
        let state = self.mac.harness.mock_state.clone();
        state.hold_space_switches(true);
        self.press(&Operation::Virtual(direction.clone()));
        let crosses = before.2 != self.watching;
        self.count(match (crosses, answers) {
            (false, _) => "a switch that macOS has no part in",
            (true, true) => "macOS answers late",
            (true, false) => "macOS does not answer",
        });
        let mut ended = None;
        if crosses
            && answers
            && pick.is_multiple_of(2)
            && let Some(step) = self.click_other_during_slow_slide(direction)
        {
            return step;
        }
        let passes = crosses && answers && pick % 4 >= 1;
        if passes {
            self.count("the other display is active on the way");
            self.mac.wait(40);
            state.os_activate_display([EXTERNAL, BUILTIN][self.display]);
        }
        if answers {
            self.mac.wait([40, 300, 1200][pick % 3]);
            if pick >= 6
                && let Some(id) = self.choose_video(pick)
            {
                self.end_full_screen(id, false);
                self.mac.wait(40);
                ended = Some(id);
            }
            while state.os_show_asked_space() {
                self.mac.wait(40);
            }
            if passes {
                state.os_activate_display([BUILTIN, EXTERNAL][self.display]);
            }
        } else {
            self.mac.wait(4000);
            if crosses {
                (self.desktops, self.shown, self.watching) = before;
                self.in_view().left.comes_into_view();
            }
        }
        state.hold_space_switches(false);
        format!(
            "{direction:?}, macOS answers: {answers}, by the other display: {passes}, {ended:?} leaves full screen meanwhile"
        )
    }

    /// The desktops come into view after a full-screen window, and apps put
    /// their hidden windows back without a word, as Chromium does.
    fn apps_put_windows_back(&mut self) {
        self.mac.wait(40);
        for id in self.mac.windows.clone() {
            if self.is_hidden(id)
                && !self.mac.is_behind_full_screen(id)
                && !self.mac.window(id, |window| window.minimized)
                && !self.mac.busy(self.mac.owner(id))
                && let Some((_, bounds)) = self.mac.display_of(id)
            {
                self.count("an app puts a hidden window back");
                self.mac.window(id, |window| {
                    let min = bounds.min + IVec2::new(100, 100);
                    window.frame = IRect::from_corners(min, min + window.frame.size());
                });
            }
        }
    }

    /// The user looks at a desktop again on each display that shows a full-screen
    /// window, so that nothing stays wrong behind it.
    fn leave_full_screen_windows(&mut self) {
        for _ in 0..2 {
            if self.watching[self.display].is_some() {
                self.press(&Operation::VirtualNumber(0));
                self.mac.wait(SETTLED);
            }
            if self.watching[1 - self.display].is_some() {
                self.go_to_the_other_display();
                self.mac.wait(SETTLED);
            }
        }
    }

    /// The row of each display has each stop where the user knows it.
    fn check_rows(&mut self) -> Result<(), String> {
        for display in 0..2 {
            let id = [BUILTIN, EXTERNAL][display];
            let row = row_of(self.mac.harness.world(), id, self.spaces[display]);
            let expected = &self.rows[display];
            if &row != expected {
                return Err(format!("the row is {row:?} instead of {expected:?}"));
            }
            let space = self.mac.harness.mock_state.shown_space(id);
            let expected = self.watching[display].map_or(self.spaces[display], |id| {
                self.mac.harness.mock_state.space_of(id)
            });
            if space != expected {
                return Err(format!("macOS shows Space {space} instead of {expected}"));
            }
        }
        Ok(())
    }

    /// The windows of each desktop are in the order that the user knows, with no
    /// gap for one that closed.
    fn check_orders(&mut self) -> Result<(), String> {
        for (display, space) in self.spaces.into_iter().enumerate() {
            for number in 0..self.desktops[display].len() {
                let seen = order_of(self.mac.harness.world(), space, number);
                let desktop = &mut self.desktops[display][number];
                let Some(order) = &desktop.order else {
                    desktop.order = desktop.videos.is_empty().then_some(seen);
                    continue;
                };
                let here = order.iter().copied();
                let here = here.filter(|id| !desktop.videos.contains(id));
                if here.clone().ne(seen.iter().copied()) {
                    let here = here.collect::<Vec<_>>();
                    return Err(format!("desktop {number} has {seen:?}, not {here:?}"));
                }
                if order.len() > seen.len() + 1 {
                    self.count("compare the places of windows in full screen");
                }
            }
        }
        Ok(())
    }

    /// What the user sees once everything has come to rest.
    fn check(&mut self) -> Result<(), String> {
        for (display, space) in self.spaces.into_iter().enumerate() {
            let seen = strips_of(self.mac.harness.world(), space);
            let desktops = self.desktops[display].iter();
            let expected: Vec<_> = desktops
                .map(|desktop| {
                    let mut windows = desktop.windows.clone();
                    windows.sort_unstable();
                    windows
                })
                .collect();
            if seen != (expected.clone(), self.shown[display]) {
                let shown = self.shown[display];
                return Err(format!(
                    "expected {expected:?}, {shown} shown, got {seen:?}"
                ));
            }
        }
        if let Some(err) = self.overview_err.take() {
            return Err(err);
        }
        self.check_rows()?;
        self.check_orders()?;
        if !self.answers() {
            return Ok(());
        }
        self.mac.check_calm()?;
        self.check_focus()?;
        self.check_corner()?;
        for display in 0..2 {
            let frames = self.desktops[display][self.shown[display]]
                .left
                .frames
                .clone();
            for (id, before) in frames {
                self.count("compare a place");
                let frame = self.mac.harness.mock_state.ax_frame(id);
                if frame != before {
                    return Err(format!(
                        "window {id} came back at {frame:?}, not {before:?}"
                    ));
                }
            }
        }
        self.look();
        Ok(())
    }

    /// The window that the user left in front has the keyboard and is in view.
    /// On an empty desktop, no window has it, and no command finds one.
    fn check_focus(&mut self) -> Result<(), String> {
        let front = self.front();
        let world = self.mac.harness.world();
        let focused = focused_window_id(world);
        if let Some(id) = self.watching[self.display] {
            self.count("compare the focus in full screen");
            return if (front, focused) == (Some(id), Some(id)) {
                Ok(())
            } else {
                Err(format!(
                    "video {id} is in view, the keyboard is on {front:?}, commands act on {focused:?}"
                ))
            };
        }
        let Desktop { windows, left, .. } = self.in_view().clone();
        let expected = self.keyboard.or(left.focus);
        if windows.is_empty() && self.emptied && front.is_some_and(|id| self.floating.contains(&id))
        {
            return Ok(());
        }
        if expected.is_some() {
            self.count("compare the focus");
            if front != expected {
                return Err(format!(
                    "window {front:?} has the keyboard instead of {expected:?} (focused={focused:?}, display={}, shown={:?}, windows={windows:?}, floating={:?}, keyboard={:?})",
                    self.display, self.shown, self.floating, self.keyboard
                ));
            }
        }
        if expected.is_none()
            && (front.is_some_and(|id| !windows.contains(&id))
                || front.is_none() != windows.is_empty())
        {
            return Err(format!(
                "window {front:?} has the keyboard, in view is {windows:?}"
            ));
        }
        // With one desktop, the engine waits for macOS to name a window.
        if focused != front && (front.is_some() || self.desktops[self.display].len() > 1) {
            return Err(format!(
                "commands act on window {focused:?}, the keyboard is on {front:?}"
            ));
        }
        // A known limit: on a display with another width, the window that the
        // engine picks can show in part only.
        let shows = |id| {
            left.focus.is_none() && self.mac.check_shows_one_of(&[id]).is_ok()
                || self.is_in_sight(id)
        };
        match front {
            Some(id) if !shows(id) => {
                let frame = self.mac.harness.mock_state.ax_frame(id);
                Err(format!("window {id} has the keyboard at {frame:?}"))
            }
            _ => Ok(()),
        }
    }

    /// Only the windows of a hidden desktop, and those that are scrolled out of
    /// view, are in a bottom corner.
    fn check_corner(&mut self) -> Result<(), String> {
        let scrolled = self.mac.parked();
        for &id in &self.mac.windows {
            let frame = self.mac.harness.mock_state.ax_frame(id);
            let minimized = self.mac.window(id, |window| window.minimized);
            if !minimized
                && !self.is_hidden(id)
                && !scrolled.contains(&id)
                && let Some((_, bounds)) = self.mac.display_of(id)
                && frame.min.y >= bounds.max.y - BOTTOM_KEEP - 10
            {
                return Err(format!("window {id} is left in the corner at {frame:?}"));
            }
        }
        Ok(())
    }

    /// Remembers how the desktops in view look.
    fn look(&mut self) {
        let state = self.mac.harness.mock_state.clone();
        let front = self.front();
        let parked = self.mac.parked();
        let engine_frames: HashMap<WinID, IRect> = {
            let world = self.mac.harness.world();
            world
                .query::<&Window>()
                .iter(world)
                .map(|window| (window.id(), window.frame()))
                .collect()
        };
        for display in 0..2 {
            if self.watching[display].is_some() {
                continue;
            }
            let desktop = &mut self.desktops[display][self.shown[display]];
            let windows = desktop.windows.iter();
            desktop.left.frames = windows
                .filter_map(|&id| {
                    let frame = state.ax_frame(id);
                    (!parked.contains(&id) || engine_frames.get(&id) == Some(&frame))
                        .then_some((id, frame))
                })
                .collect();
            if display == self.display && front.is_some_and(|id| desktop.windows.contains(&id)) {
                desktop.left.focus = front;
                desktop.left.inherited = false;
            }
        }
    }

    /// Stops the engine. Every window then shows on its own display, also those
    /// that come out of the Dock later.
    fn stop(&mut self) -> Result<(), String> {
        let world = self.mac.harness.world();
        world.write_message(bevy::app::AppExit::Success);
        bevy::ecs::system::RunSystemOnce::run_system_once(
            world,
            crate::ecs::systems::cleanup_on_exit,
        )
        .expect("running cleanup_on_exit");
        for (display, (_, bounds)) in self.mac.displays().into_iter().enumerate() {
            for desktop in &self.desktops[display] {
                for &id in &desktop.windows {
                    let frame = self.mac.harness.mock_state.ax_frame(id);
                    if !bounds.contains(frame.min) || !bounds.contains(frame.max) {
                        return Err(format!("window {id} stays at {frame:?} after the stop"));
                    }
                }
                for &id in &desktop.minimized {
                    let frame = self.mac.harness.mock_state.ax_frame(id);
                    if frame.min.y >= bounds.max.y - BOTTOM_KEEP - 10 {
                        return Err(format!("minimized window {id} stays at {frame:?}"));
                    }
                }
            }
        }
        for &id in &self.floating {
            let frame = self.mac.harness.mock_state.ax_frame(id);
            if !self.mac.within_reach(frame) {
                return Err(format!("floating window {id} stays at {frame:?}"));
            }
        }
        Ok(())
    }
}

/// The stops in the row of display `id`: a full-screen window, or a desktop.
/// Apart from `home`, an empty Space, which macOS can leave behind, is none.
fn row_of(world: &mut World, id: u32, home: WorkspaceId) -> Vec<Option<WinID>> {
    let mut rows = world.query::<(&Display, &Row)>();
    let row = rows.iter(world).find(|(display, _)| display.id() == id);
    let mut row = row.expect("a display").1.strips().to_vec();
    let space = |strip: Entity| world.get::<LayoutStrip>(strip).map(LayoutStrip::id);
    let all = row.clone();
    row.retain(|&strip| {
        let same = |other: &&Entity| space(**other) == space(strip);
        space(strip) == Some(home)
            || all.iter().filter(same).count() > 1
            || world
                .get::<LayoutStrip>(strip)
                .is_some_and(|strip| !strip.is_empty())
    });
    let window = |strip: Entity| {
        world.get::<NativeFullscreenMarker>(strip)?;
        let window = world.get::<LayoutStrip>(strip)?.first().ok()?.top()?;
        world.get::<Window>(window).map(|window| window.id())
    };
    row.into_iter().map(window).collect()
}

/// The sorted windows of each desktop of `space`, in order of the desktops, and
/// which one is in view.
fn strips_of(world: &mut World, space: WorkspaceId) -> (Vec<Vec<WinID>>, usize) {
    let mut strips = world
        .query::<(&LayoutStrip, Has<SelectedVirtualMarker>)>()
        .iter(world)
        .filter(|(strip, _)| strip.id() == space)
        .map(|(strip, shown)| (strip.virtual_index, strip.all_windows(), shown))
        .collect::<Vec<_>>();
    strips.sort_by_key(|(number, ..)| *number);
    let shown = strips.iter().filter(|(.., shown)| *shown).count();
    assert_eq!(shown, 1, "one desktop is in view");
    let number = strips.iter().position(|(.., shown)| *shown);
    let id = |window| world.get::<Window>(window).expect("a window").id();
    let windows = strips.into_iter().map(|(_, windows, _)| {
        let mut ids: Vec<WinID> = windows.into_iter().map(id).collect();
        ids.sort_unstable();
        ids
    });
    (windows.collect(), number.expect("one is in view"))
}

/// The windows of desktop `number` of `space`, from left to right.
fn order_of(world: &mut World, space: WorkspaceId, number: usize) -> Vec<WinID> {
    let mut strips = world.query::<&LayoutStrip>();
    let strip = strips
        .iter(world)
        .find(|strip| (strip.id(), strip.virtual_index as usize) == (space, number))
        .expect("a desktop");
    let windows = strip.columns().flat_map(Column::window_iter);
    windows
        .map(|window| world.get::<Window>(window).expect("a window").id())
        .collect()
}

/// The user switches, sends, opens, closes, minimizes, floats and clicks while
/// apps hang or move late and the engine crashes. Each desktop keeps its
/// windows, its place and its focus, and a stop brings every window back.
#[test]
fn prop_ecs_desktops_stay_as_the_user_left_them() {
    let mut counts = Counts::new();
    let mut failures = Vec::new();
    for seed in prop_seeds(24) {
        if let Err(err) = use_desktops(seed, &mut counts) {
            failures.push(format!("seed {seed}: {err}"));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
    println!("steps: {counts:#?}");
    // Other seeds can lack a rare step.
    let is_default = prop_seeds(24) == (0..24);
    assert!(
        counts.len() >= 63 || !is_default,
        "a step is missing: {counts:#?}"
    );
}

fn use_desktops(seed: u64, counts: &mut Counts) -> Result<(), String> {
    let mut rng = SplitMix64::new(0x5553_4552_0000 ^ seed);
    let place = *rng.pick(&[Place::Left, Place::Right, Place::Above, Place::Below]);
    let mut user = User::start(place);
    if seed % 2 == 1 {
        user.maximize_every_window();
    }
    if seed % 4 >= 2 {
        user.check_orders()?;
        for id in [1, 4] {
            user.pick(id);
            user.mac.wait(SETTLED);
            user.enter_full_screen(id);
            user.mac.wait(SETTLED);
        }
    }
    let mut trace = Vec::new();
    if seed % 4 >= 2 {
        let act = user.begin_with_videos(seed % 4 == 3, rng.usize(12));
        act.map_err(|err| format!("with two videos, {err}\n{place:?}"))?;
        if seed % 8 == 7 {
            user.mac.wait(SETTLED);
            user.settled = true;
            if let Some(id) = user.choose(0, |u, id| {
                u.desktop_of(id)
                    .is_some_and(|(d, n)| d == 1 && n == u.shown[1])
            }) {
                user.pick(id);
                user.mac.wait(SETTLED);
                user.press(&Operation::FloatId(id));
                user.mac.wait(SETTLED);
            }
        }
    }
    for _ in 0..30 {
        if user.can_travel() && rng.usize(8) == 0 {
            user.travel(&mut rng, &mut trace)
                .map_err(|err| format!("{err}\n{place:?}: {trace:?}"))?;
            user.settled = user.answers();
            continue;
        }
        let watching = user.watching;
        let act = user.act(&mut rng);
        if let Some(err) = user.overview_err.take() {
            trace.push((act, 0));
            return Err(format!("{err}\n{place:?}: {trace:?}"));
        }
        if (0..2).any(|display| watching[display].is_some() && user.watching[display].is_none()) {
            user.apps_put_windows_back();
        }
        // The engine handles a command in the frame after it arrives.
        let pause = *rng.pick(&[40, 160, SETTLED, SETTLED]);
        let pause = if act == "crash" { SETTLED } else { pause };
        user.mac.wait(pause);
        trace.push((act, pause));
        for &id in &user.mac.windows {
            user.mac.window(id, |window| window.dropped_positions = 0);
        }
        user.settled = false;
        if pause == SETTLED {
            user.check()
                .map_err(|err| format!("{err}\n{place:?}: {trace:?}"))?;
            user.settled = user.answers();
        }
    }
    user.mac.calm();
    user.leave_full_screen_windows();
    user.check()
        .map_err(|err| format!("at the end, {err}\n{place:?}: {trace:?}"))?;
    user.settled = true;
    if user.can_travel() {
        user.travel(&mut rng, &mut trace)
            .map_err(|err| format!("{err}\n{place:?}: {trace:?}"))?;
    }
    user.check()
        .and_then(|()| user.stop())
        .map_err(|err| format!("at the end, {err}\n{place:?}: {trace:?}"))?;
    for (what, count) in user.counts {
        *counts.entry(what).or_default() += count;
    }
    Ok(())
}

/// The shortest sequences that broke the layout while one fix was turned off,
/// each with what went wrong. The numbers mean something only to this driver:
/// after a change to it, turn the fix off again and look for a new sequence.
const CAUGHT: &[(&str, Start, &[Step])] = {
    use Act::{
        ChangeDock, Click, Crash, DelayMoves, EnterFullScreen, Hide, LandMoves, LeaveFullScreen,
        Lock, Minimize, MoveItself, Open, Press, Recover, RefuseNarrow, Replug, ResizeItself, Show,
        StopAnswering, Unplug,
    };
    &[
        (
            "miri#754: an app that is busy at the start is never listed",
            Start {
                place: Place::Below,
                second_app_busy: true,
            },
            &[(ResizeItself(6, 746, 606), 0)],
        ),
        (
            "miri#657: a window that leaves full screen after an unplug is in no column",
            Start {
                place: Place::Below,
                second_app_busy: false,
            },
            &[
                (EnterFullScreen(11), 40),
                (
                    Unplug {
                        merge: Merge::DropsExternal,
                        early_space_change: false,
                    },
                    40,
                ),
                (LeaveFullScreen(6), 600),
            ],
        ),
        (
            "miri#377: a busy app loses a window that macOS moves to another Space",
            Start {
                place: Place::Above,
                second_app_busy: false,
            },
            &[
                (StopAnswering(0), 600),
                (
                    Unplug {
                        merge: Merge::DropsBuiltin,
                        early_space_change: true,
                    },
                    0,
                ),
                (Replug, 40),
                (Press(Operation::Unstack(Side::West)), 40),
            ],
        ),
        (
            "miri#769: a floating window that was maximized covers its neighbours once tiled",
            Start {
                place: Place::Right,
                second_app_busy: false,
            },
            &[
                (Press(Operation::Manage), 0),
                (Press(Operation::Maximize), 600),
                (Press(Operation::Manage), 0),
            ],
        ),
        (
            "miri#770: a window that moves itself mostly off its display stays there",
            Start {
                place: Place::Below,
                second_app_busy: false,
            },
            &[(Open(5), 160), (MoveItself(7, true, 94, 95), 3000)],
        ),
        (
            "miri#771: the float shortcut tiles a full-screen window on the desktop",
            Start {
                place: Place::Right,
                second_app_busy: false,
            },
            &[
                (EnterFullScreen(4), 0),
                (Press(Operation::Manage), 0),
                (Click(8), 40),
                (Press(Operation::ToNextDisplay(MoveFocus::Follow)), 0),
            ],
        ),
        (
            "miri#780: a full-screen window moves to the other display",
            Start {
                place: Place::Above,
                second_app_busy: false,
            },
            &[
                (EnterFullScreen(2), 3000),
                (Press(Operation::ToNextDisplay(MoveFocus::Follow)), 0),
            ],
        ),
        (
            "a shown window joins a full-screen Space",
            Start {
                place: Place::Right,
                second_app_busy: false,
            },
            &[
                (Hide(1), 0),
                (
                    Unplug {
                        merge: Merge::DropsBuiltin,
                        early_space_change: true,
                    },
                    0,
                ),
                (EnterFullScreen(0), 40),
            ],
        ),
        (
            "the engine crashes when it finds a window while a display goes away",
            Start {
                place: Place::Above,
                second_app_busy: true,
            },
            &[
                (RefuseNarrow(5, 522), 600),
                (
                    Unplug {
                        merge: Merge::DropsExternal,
                        early_space_change: false,
                    },
                    0,
                ),
            ],
        ),
        (
            "the engine misses the windows of an app that answers while the screen is locked",
            Start {
                place: Place::Right,
                second_app_busy: true,
            },
            &[
                (Lock, 600),
                (Recover(3), 3000),
                (MoveItself(2, true, 72, 62), 3000),
                (LandMoves(11), 3000),
                (Lock, 3000),
            ],
        ),
        (
            "a window that shows as the screen locks is in no column",
            Start {
                place: Place::Above,
                second_app_busy: false,
            },
            &[(Hide(9), 160), (Show(9), 0), (Lock, 600)],
        ),
        (
            "a move while the screen is locked is never read",
            Start {
                place: Place::Below,
                second_app_busy: false,
            },
            &[(Lock, 40), (MoveItself(9, false, 43, 49), 40)],
        ),
        (
            "a window that refuses the width it had before maximizing covers its neighbour",
            Start {
                place: Place::Right,
                second_app_busy: true,
            },
            &[
                (Press(Operation::Maximize), 40),
                (Press(Operation::Maximize), 40),
                (RefuseNarrow(0, 467), 160),
                (Hide(6), 40),
                (Press(Operation::Maximize), 600),
            ],
        ),
        (
            "a window that macOS moved while it was hidden goes back to its old Space",
            Start {
                place: Place::Above,
                second_app_busy: true,
            },
            &[
                (Hide(9), 160),
                (Recover(5), 0),
                (
                    Unplug {
                        merge: Merge::Keeps,
                        early_space_change: true,
                    },
                    0,
                ),
                (Press(Operation::Swap(Direction::North)), 3000),
            ],
        ),
        (
            "a full-screen window of another display takes the wrong window out of its column",
            Start {
                place: Place::Below,
                second_app_busy: false,
            },
            &[
                (Press(Operation::ToNextDisplay(MoveFocus::Follow)), 600),
                (Press(Operation::Manage), 0),
                (EnterFullScreen(0), 3000),
                (Click(7), 3000),
                (Click(6), 160),
            ],
        ),
        (
            "a window that macOS moved to another Space late stays in the old one",
            Start {
                place: Place::Left,
                second_app_busy: false,
            },
            &[
                (StopAnswering(11), 40),
                (Press(Operation::Stack(Side::East)), 40),
                (Hide(1), 0),
                (
                    Unplug {
                        merge: Merge::Keeps,
                        early_space_change: true,
                    },
                    0,
                ),
                (Replug, 3000),
            ],
        ),
        (
            "a window that grew before an unplug keeps a column that is too narrow",
            Start {
                place: Place::Below,
                second_app_busy: false,
            },
            &[
                (RefuseNarrow(6, 487), 40),
                (
                    Unplug {
                        merge: Merge::DropsBuiltin,
                        early_space_change: false,
                    },
                    600,
                ),
            ],
        ),
        (
            "the engine gives up on a size it could not check while the screen was locked",
            Start {
                place: Place::Right,
                second_app_busy: false,
            },
            &[
                (RefuseNarrow(9, 331), 160),
                (
                    Unplug {
                        merge: Merge::Keeps,
                        early_space_change: false,
                    },
                    600,
                ),
                (Lock, 600),
            ],
        ),
        (
            "a move while the engine still checks the size is ignored",
            Start {
                place: Place::Below,
                second_app_busy: false,
            },
            &[
                (Lock, 160),
                (
                    Unplug {
                        merge: Merge::DropsExternal,
                        early_space_change: false,
                    },
                    0,
                ),
                (ChangeDock(Dock::Bottom), 3000),
                (MoveItself(3, false, 68, 34), 0),
                (Press(Operation::FocusDisplay(Direction::South)), 3000),
            ],
        ),
        (
            "the engine misses windows that it finds while no display is active",
            Start {
                place: Place::Above,
                second_app_busy: true,
            },
            &[
                (StopAnswering(4), 40),
                (Recover(9), 600),
                (
                    Unplug {
                        merge: Merge::DropsBuiltin,
                        early_space_change: false,
                    },
                    3000,
                ),
            ],
        ),
        (
            "the shown Space moves twice when a display comes back",
            Start {
                place: Place::Below,
                second_app_busy: false,
            },
            &[
                (
                    Unplug {
                        merge: Merge::Keeps,
                        early_space_change: false,
                    },
                    160,
                ),
                (Hide(7), 40),
                (Replug, 0),
                (
                    Unplug {
                        merge: Merge::DropsExternal,
                        early_space_change: true,
                    },
                    3000,
                ),
                (Replug, 0),
            ],
        ),
        (
            "a window that joins another strip at the same place stays parked",
            Start {
                place: Place::Below,
                second_app_busy: true,
            },
            &[
                (Press(Operation::Focus(Direction::East)), 40),
                (Press(Operation::Maximize), 0),
                (Lock, 0),
                (Press(Operation::Resize(ResizeDirection::Grow)), 3000),
                (MoveItself(1, false, 93, 89), 3000),
            ],
        ),
        (
            "a window that floats on the way to its place stays out of reach",
            Start {
                place: Place::Left,
                second_app_busy: false,
            },
            &[
                (StopAnswering(8), 3000),
                (
                    Unplug {
                        merge: Merge::DropsBuiltin,
                        early_space_change: false,
                    },
                    3000,
                ),
                (Open(11), 0),
                (Replug, 40),
                (Press(Operation::Manage), 40),
            ],
        ),
        (
            "a window minimized while it gets focus floats",
            Start {
                place: Place::Right,
                second_app_busy: false,
            },
            &[
                (Press(Operation::ToNextDisplay(MoveFocus::Follow)), 40),
                (Press(Operation::Focus(Direction::West)), 0),
                (LandMoves(8), 40),
                (Click(0), 0),
                (ResizeItself(2, 477, 212), 40),
                (Minimize(2), 160),
                (Click(5), 0),
            ],
        ),
        (
            "macOS lifts a tucked window, and the engine stops for a rival",
            Start {
                place: Place::Right,
                second_app_busy: false,
            },
            &[(Open(8), 160), (Press(Operation::Maximize), 40)],
        ),
        (
            "miri#779: a window refuses a width twice, and the engine stops for a rival",
            Start {
                place: Place::Above,
                second_app_busy: false,
            },
            &[
                (RefuseNarrow(11, 552), 40),
                (Press(Operation::ToNextDisplay(MoveFocus::Follow)), 600),
                (MoveItself(5, false, 43, 15), 160),
            ],
        ),
        (
            "miri#819: a window whose delayed write was read back stale is not reverted when its layout returns",
            Start {
                place: Place::Below,
                second_app_busy: false,
            },
            &[
                (ChangeDock(Dock::Right), 40),
                (
                    Unplug {
                        merge: Merge::DropsExternal,
                        early_space_change: true,
                    },
                    0,
                ),
                (Click(5), 0),
                (ChangeDock(Dock::Right), 600),
                (Open(9), 3000),
                (Hide(4), 40),
                (DelayMoves(1), 0),
                (Click(5), 160),
                (Press(Operation::Stack(Side::West)), 0),
                (Show(2), 600),
                (Lock, 0),
                (Replug, 3000),
            ],
        ),
        (
            "an engine that starts just before the screen locks never finds a window",
            Start {
                place: Place::Right,
                second_app_busy: false,
            },
            &[(Crash, 0), (Lock, 3000)],
        ),
        (
            "a window that a restarted engine finds late is restored to a Space that is gone",
            Start {
                place: Place::Left,
                second_app_busy: false,
            },
            &[
                (Press(Operation::Maximize), 0),
                (StopAnswering(0), 40),
                (
                    Unplug {
                        merge: Merge::DropsExternal,
                        early_space_change: true,
                    },
                    0,
                ),
                (Crash, 0),
                (LandMoves(0), 160),
            ],
        ),
        (
            "an engine that starts takes another window for the one in full screen",
            Start {
                place: Place::Right,
                second_app_busy: true,
            },
            &[
                (Hide(7), 0),
                (Recover(7), 160),
                (EnterFullScreen(5), 3000),
                (StopAnswering(4), 0),
                (Crash, 40),
            ],
        ),
        (
            "the windows of a late app replace a desktop that has gone to another Space",
            Start {
                place: Place::Left,
                second_app_busy: false,
            },
            &[
                (
                    Unplug {
                        merge: Merge::DropsExternal,
                        early_space_change: true,
                    },
                    0,
                ),
                (Press(Operation::VirtualAdd), 160),
                (
                    Press(Operation::VirtualMoveNumber(0, MoveFocus::Stay)),
                    3000,
                ),
                (StopAnswering(11), 0),
                (Crash, 160),
                (Replug, 0),
                (
                    Unplug {
                        merge: Merge::DropsBuiltin,
                        early_space_change: false,
                    },
                    600,
                ),
                (RefuseNarrow(5, 387), 3000),
            ],
        ),
    ]
};

#[test]
fn sequences_that_once_broke_the_layout_stay_fixed() {
    for &(what, start, steps) in CAUGHT {
        let (failure, counts) = run(start, steps);
        assert_eq!(failure, None, "{what}");
        assert!(!counts.contains_key(CAUGHT_UP), "{what}");
    }
}

/// The session can be minutes old when the engine crashes. A window that has
/// changed desktop since then stays where it is, also when its app is slow and
/// the new engine finds it only after the others are restored.
#[test]
fn a_late_window_is_not_restored_to_the_desktop_it_has_left() {
    let mut mac = Mac::start(Start {
        place: Place::Right,
        second_app_busy: false,
    });
    mac.act(&Act::Click(0));
    mac.wait(SETTLED);
    mac.act(&Act::SaveSession);
    mac.wait(SETTLED);
    let id = mac.windows[0];
    let saved_in = mac.harness.mock_state.space_of(id);
    mac.act(&Act::Press(Operation::ToNextDisplay(MoveFocus::Follow)));
    mac.wait(SETTLED);
    let moved_to = mac.harness.mock_state.space_of(id);
    assert_ne!(moved_to, saved_in, "the window changed desktop");

    mac.act(&Act::StopAnswering(0));
    mac.crash();
    mac.wait(600);
    mac.act(&Act::Recover(0));
    mac.wait(SETTLED);
    mac.calm();

    assert_eq!(mac.harness.mock_state.space_of(id), moved_to);
    assert_eq!(mac.check_end(), Ok(()));
}

/// Where the engine has window `id`: its Space, its display, and whether it
/// knows that the window is in full screen.
fn engine_has(mac: &mut Mac, id: WinID) -> Vec<(WorkspaceId, u32, bool)> {
    let entity = find_window_entity(id, mac.harness.world());
    let world = mac.harness.world();
    world
        .query::<(&LayoutStrip, &ChildOf, Has<NativeFullscreenMarker>)>()
        .iter(world)
        .filter(|(strip, _, _)| strip.contains(entity))
        .map(|(strip, parent, marker)| {
            let display = world.get::<Display>(parent.parent()).unwrap().id();
            (strip.id(), display, marker && strip.is_fullscreen())
        })
        .collect()
}

/// A Mac with window 1 in full screen, whose engine has just started again.
fn started_in_full_screen(saved: bool, slow_app: bool) -> (Mac, WinID) {
    let mut mac = Mac::start(Start {
        place: Place::Right,
        second_app_busy: false,
    });
    mac.wait(SETTLED);
    let id = mac.windows[1];
    mac.enter_full_screen(id);
    // macOS can put the full-screen Space beside another desktop than the one
    // the window left.
    let mut spaces = mac.harness.mock_state.spaces_on(BUILTIN);
    let other = mac.new_space();
    spaces.insert(1, other);
    mac.harness
        .mock_state
        .add_display(BUILTIN, builtin_bounds(), spaces);
    mac.send(Event::SpaceCreated { space_id: other });
    mac.wait(SETTLED);
    if saved {
        mac.act(&Act::SaveSession);
        mac.wait(SETTLED);
    }
    let pick = mac.windows.iter().position(|&other| other == id).unwrap();
    if slow_app {
        mac.act(&Act::StopAnswering(pick));
    }
    mac.crash();
    mac.wait(600);
    if slow_app {
        mac.act(&Act::Recover(pick));
    }
    mac.wait(SETTLED);
    mac.wait(SETTLED);
    (mac, id)
}

#[test]
fn an_engine_that_starts_with_a_full_screen_window_leaves_it_in_full_screen() {
    for case in 0..8 {
        let [saved, slow_app, late_space_removal] = [1, 2, 4].map(|bit| case & bit != 0);
        let what = format!(
            "saved session: {saved}, slow app: {slow_app}, late Space removal: {late_space_removal}"
        );
        let (mut mac, id) = started_in_full_screen(saved, slow_app);
        mac.late_space_removal = late_space_removal;
        let space = mac.harness.mock_state.space_of(id);
        assert_eq!(engine_has(&mut mac, id), [(space, BUILTIN, true)], "{what}");

        mac.harness.mock_state.focus_window(id);
        mac.wait(SETTLED);
        mac.act(&Act::Press(Operation::ToNextDisplay(MoveFocus::Follow)));
        mac.wait(SETTLED);
        assert_eq!(engine_has(&mut mac, id), [(space, BUILTIN, true)], "{what}");
        assert_eq!(mac.check_structure(), Ok(()), "{what}");

        mac.act(&Act::Press(Operation::Focus(Direction::West)));
        mac.wait(SETTLED);
        let world = mac.harness.world();
        let focused = world
            .query_filtered::<&Window, With<FocusedMarker>>()
            .single(world)
            .unwrap()
            .id();
        assert_eq!(
            mac.harness.mock_state.space_of(focused),
            mac.left_desktop[&id],
            "{what}: west of full screen is the nearest desktop with a window"
        );

        mac.leave_full_screen(id);
        mac.wait(SETTLED);
        let desktop = mac.harness.mock_state.space_of(id);
        assert_eq!(
            engine_has(&mut mac, id),
            [(desktop, BUILTIN, false)],
            "{what}"
        );
        let frame = mac.harness.mock_state.ax_frame(id);
        let shown = frame.intersect(builtin_bounds());
        assert!(
            shown.width() * 2 >= frame.width(),
            "{what}: the window the person just used is out of view at {frame:?}"
        );
        assert_eq!(mac.check_end(), Ok(()), "{what}");
    }
}

/// The session says full screen, but macOS decides what is.
#[test]
fn a_window_that_left_full_screen_while_the_engine_was_down_is_tiled() {
    let mut mac = Mac::start(Start {
        place: Place::Right,
        second_app_busy: false,
    });
    mac.wait(SETTLED);
    let id = mac.windows[1];
    mac.enter_full_screen(id);
    mac.wait(SETTLED);
    mac.act(&Act::SaveSession);
    mac.wait(SETTLED);
    mac.leave_full_screen(id);
    mac.crash();
    mac.wait(SETTLED);
    mac.wait(SETTLED);
    let desktop = mac.harness.mock_state.space_of(id);
    assert_eq!(engine_has(&mut mac, id), [(desktop, BUILTIN, false)]);
    let world = mac.harness.world();
    let lone: Vec<WorkspaceId> = world
        .query_filtered::<&LayoutStrip, Without<NativeFullscreenMarker>>()
        .iter(world)
        .filter(|strip| strip.is_fullscreen())
        .map(LayoutStrip::id)
        .collect();
    assert!(
        lone.is_empty(),
        "full-screen strips that nothing marks: {lone:?}"
    );
    assert_eq!(mac.check_end(), Ok(()));
}

/// A rule that names another display does not take a window out of full screen
/// when its app is slow, so that the new engine finds the window late.
#[test]
fn a_display_rule_leaves_a_late_full_screen_window_alone() {
    let mut mac = Mac::start(Start {
        place: Place::Right,
        second_app_busy: false,
    });
    mac.wait(SETTLED);
    let id = mac.windows[1];
    mac.enter_full_screen(id);
    mac.wait(SETTLED);
    let mut rule = WindowParams::new("^Window 1$", None);
    rule.display = Some(DisplayTarget::External);
    mac.config = (MainOptions::default(), vec![rule]).into();
    mac.act(&Act::StopAnswering(1));
    mac.crash();
    mac.wait(600);
    mac.act(&Act::Recover(1));
    mac.wait(SETTLED);
    mac.wait(SETTLED);
    let space = mac.harness.mock_state.space_of(id);
    assert_eq!(engine_has(&mut mac, id), [(space, BUILTIN, true)]);
}

/// The user leaves a full-screen window for another desktop, goes back to it,
/// and ends full screen. The window comes back to its own desktop, and the user
/// sees it there with the keyboard.
#[test]
fn a_window_that_leaves_full_screen_shows_its_desktop() {
    for (empty, late_space_removal) in [(true, false), (true, true), (false, false), (false, true)]
    {
        let what = format!("empty: {empty}, late Space removal: {late_space_removal}");
        let mut mac = Mac::start(Start {
            place: Place::Left,
            second_app_busy: false,
        });
        mac.late_space_removal = late_space_removal;
        mac.wait(SETTLED);
        mac.press(&Operation::VirtualAdd);
        mac.wait(SETTLED);
        mac.press(&Operation::VirtualNumber(0));
        mac.wait(SETTLED);
        let [video, other] = [0, 1];
        if !empty {
            mac.harness.mock_state.focus_window(other);
            mac.wait(SETTLED);
            mac.press(&Operation::VirtualMoveNumber(1, MoveFocus::Stay));
            mac.wait(SETTLED);
        }
        mac.enter_full_screen(video);
        mac.wait(SETTLED);
        mac.show_space(BUILTIN, TEST_WORKSPACE_ID);
        mac.wait(SETTLED);
        mac.press(&Operation::VirtualNumber(1));
        mac.wait(SETTLED);
        let (_, shown) = strips_of(mac.harness.world(), TEST_WORKSPACE_ID);
        assert_eq!(shown, 1, "{what}: test setup");

        mac.leave_full_screen(video);
        mac.wait(SETTLED);
        let (windows, shown) = strips_of(mac.harness.world(), TEST_WORKSPACE_ID);
        assert!(windows[0].contains(&video), "{what}: {windows:?}");
        assert_eq!(shown, 0, "{what}: the desktop of the window is in view");
        let front = mac.harness.mock_state.front_window();
        assert_eq!(front, Some(video), "{what}: the keyboard");
        assert_eq!(
            focused_window_id(mac.harness.world()),
            Some(video),
            "{what}"
        );
        assert!(mac.on_screen(video), "{what}");
        mac.check_calm()
            .unwrap_or_else(|err| panic!("{what}: {err}"));
    }
}

/// A window that left full screen while the engine was down joins the end of
/// its desktop, and the place it had before full screen does not scroll that
/// desktop. The session lists its Spaces in any order.
#[test]
fn a_window_that_left_full_screen_does_not_scroll_its_desktop_away() {
    for full_screen_first in [false, true] {
        let mut mac = Mac::start(Start {
            place: Place::Right,
            second_app_busy: false,
        });
        mac.wait(SETTLED);
        let id = mac.windows[2];
        mac.enter_full_screen(id);
        let full_screen = mac.harness.mock_state.space_of(id);
        mac.wait(SETTLED);
        mac.act(&Act::SaveSession);
        mac.wait(SETTLED);
        let mut session = PaneruState::load_from_file(&mac.session.0).unwrap();
        session
            .workspaces
            .sort_by_key(|workspace| (workspace.workspace_id == full_screen) != full_screen_first);
        std::fs::write(&mac.session.0, serde_json::to_string(&session).unwrap()).unwrap();
        mac.leave_full_screen(id);
        // A window on the other display has focus when the new engine starts.
        mac.harness.mock_state.focus_window(mac.windows[4]);
        mac.crash();
        mac.wait(SETTLED);
        mac.wait(SETTLED);

        let desktop = mac.harness.mock_state.space_of(id);
        let entity = find_window_entity(id, mac.harness.world());
        let world = mac.harness.world();
        let (index, x) = world
            .query::<(&LayoutStrip, &Position)>()
            .iter(world)
            .find(|(strip, _)| strip.id() == desktop)
            .map(|(strip, position)| (strip.index_of(entity).ok(), position.0.x))
            .unwrap();
        let what = format!("full-screen Space first: {full_screen_first}");
        assert_eq!(index, Some(2), "{what}");
        // Three windows of 400 are wider than the display, so they fill it.
        let display = builtin_bounds();
        assert!(
            x <= display.min.x && x + 3 * 400 >= display.max.x,
            "{what}: the desktop starts at {x}"
        );
    }
}

/// A new engine that finds a full-screen window late does not size it as a new
/// column. macOS would keep the size, which says nothing about the narrowest
/// the app allows, and the window would lose the width its rule gives it.
#[test]
fn a_late_full_screen_window_is_not_sized_as_a_new_column() {
    let mut mac = Mac::start(Start {
        place: Place::Right,
        second_app_busy: false,
    });
    mac.wait(SETTLED);
    let id = mac.windows[1];
    mac.enter_full_screen(id);
    mac.wait(SETTLED);
    let padded = MainOptions {
        padding_left: Some(40),
        padding_right: Some(40),
        ..MainOptions::default()
    };
    let mut half = WindowParams::new("^Window 1$", None);
    half.width = Some(InitialWindowWidth::Ratio(0.5));
    mac.config = (padded, vec![half]).into();
    mac.act(&Act::StopAnswering(1));
    mac.crash();
    mac.wait(600);
    mac.act(&Act::Recover(1));
    mac.wait(SETTLED);
    mac.wait(SETTLED);
    let entity = find_window_entity(id, mac.harness.world());
    let world = mac.harness.world();
    let limits = world.get::<WidthLimits>(entity);
    assert_eq!(limits.and_then(|limits| limits.min), None);
    let share = world.get::<WidthRatio>(entity).unwrap().0;
    assert!((share - 0.5).abs() < f64::EPSILON, "the share is {share}");
}
