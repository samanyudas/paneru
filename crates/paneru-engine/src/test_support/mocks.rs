use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock, PoisonError, RwLock, Weak};
use std::task::Poll;
use std::time::Duration;

use bevy::prelude::*;
use bevy::tasks::Task;
use notify::Watcher;
use objc2_core_foundation::{CFNumber, CFRetained, CGPoint};
use objc2_core_graphics::CGDirectDisplayID;
use stdext::prelude::RwLockExt;

use crate::config::Config;
use crate::errors::{Error, Result};
use crate::events::{DestroySource, Event, MouseButton};
use crate::manager::app::{ApplicationApi, WindowList};
use crate::manager::window_writer::{Answer, FrameWrites, WindowWriters, WriteSink};
use crate::manager::{
    Application, Display, DockFrame, ExistingApplicationWindows, Margins, Origin, ProcessApi, Size,
    Window, WindowApi, WindowManagerApi, WindowPadding, origin_from, origin_to,
};
use crate::platform::slice_tap::SlicePress;
use crate::platform::{ConnID, Modifiers, Pid, ProcessSerialNumber, WinID, WorkspaceId};
use crate::util::AXUIWrapper;

use super::*;

/// Queued-write behavior for a mocked application.
#[derive(Default)]
pub struct MockAppWrites {
    /// The app's window writes go through the engine's per-app writers,
    /// like `WindowOS`'s, instead of landing before each call returns.
    /// Takes effect for windows created after it is set.
    pub queued: bool,
    /// The app's windows remember the frame the engine last asked for, like
    /// `WindowOS`'s, but writes still land before each call returns, so a
    /// run repeats exactly. Takes effect for windows created after it is set.
    pub tracked: bool,
    /// Reads of the app's window frames and focused window wait while its
    /// writes are held, as a busy app answers neither. A read that would
    /// wait on the engine's thread fails the test.
    pub reads_wait_on_hold: bool,
}

/// Accessibility responsiveness of a mocked application.
#[derive(Default)]
pub struct MockAppAx {
    /// The app does not answer Accessibility in time, like an app whose main
    /// thread is blocked restoring tabs. Registration and window reads time out.
    pub busy: bool,
    /// While `busy`, the app still answers the engine's one-question probe,
    /// like an app whose main thread is free only briefly between long blocks.
    pub answers_probes: bool,
    /// Observer registration returns `Err` instead of `Ok(false)`.
    pub observe_error: bool,
}

/// Data for a mocked application.
pub struct MockAppData {
    pub psn: ProcessSerialNumber,
    pub bundle_id: String,
    pub name: String,
    pub focused_window_id: Option<WinID>,
    pub is_frontmost: bool,
    /// The user hid the app, as with Command-H.
    pub is_hidden: bool,
    pub connection: Option<crate::platform::ConnID>,
    pub writes: MockAppWrites,
    /// How long each queued position or size write takes, like a busy app.
    pub write_delay: std::time::Duration,
    /// How long `sink.finish()` takes for this app, e.g. restoring
    /// `AXEnhancedUserInterface`.
    pub finish_delay: std::time::Duration,
    /// macOS reports a regular activation policy, as for an app with a Dock
    /// icon. A menu-bar-only app reports another policy.
    pub regular: bool,
    pub ax: MockAppAx,
}

/// Static capability/auto-float traits of a mocked window.
#[derive(Default)]
pub struct MockWindowTraits {
    /// The window has no full-screen button, as a Picture-in-Picture window.
    pub no_full_screen_button: bool,
    /// The app does not let the window's size change.
    pub fixed_size: bool,
    /// The app keeps the window above ordinary windows.
    pub above_ordinary: bool,
}

/// Space and macOS-specific quirks of a mocked window.
#[derive(Default)]
pub struct MockWindowQuirks {
    /// Listed in every space, like a window assigned to all desktops.
    pub on_all_spaces: bool,
    /// Finder is showing a mounted disk image without a toolbar.
    pub mounted_disk_image: bool,
    /// Models Accessibility failing to read the window, such as while its
    /// app is busy.
    pub top_bar_unreadable: bool,
}

/// Accessibility fault-injection flags for a mocked window.
#[derive(Default)]
pub struct MockWindowAx {
    /// The app has not put the window's current AX element in its window
    /// list yet.
    pub unlisted: bool,
    /// The engine rejects the window as not real when it lists the app's
    /// windows, as when a hidden app's window reads as `AXDialog`.
    pub listed_as_dialog: bool,
    /// The app lists the window but does not answer reads of its details in
    /// time, like a window asked while its app's main thread is blocked.
    pub unanswered: bool,
}

/// Data for a mocked window.
pub struct MockWindowData {
    pub id: WinID,
    pub pid: Pid,
    pub frame: IRect,
    pub maximum_size: Option<Size>,
    /// The smallest size the app accepts, like an app with a minimum height.
    pub minimum_size: Option<Size>,
    /// Extra width the app adds when a resize asks for a height below
    /// `minimum_size.y`, as Helium does when a stacked window refuses a
    /// too-short height.
    pub widen_on_short_height: i32,
    pub resize_bottom_limit: Option<i32>,
    /// The screen's bottom edge, which holds on to the window's bottom edge
    /// as macOS does: a shrink that leaves the bottom within
    /// [`STICKY_ZONE`] of the edge, from a bottom already there, is ignored.
    pub sticky_bottom: Option<i32>,
    /// Size writes the app drops before it applies one, like an app that
    /// applies a size only after the call returns.
    pub dropped_resizes: u8,
    /// The size writes the app dropped, which [`MockState::os_apply_late_resizes`]
    /// applies in order, like an app busy when the calls returned.
    pub late_resizes: Vec<Size>,
    /// A height whose next size write the app applies late, as one of
    /// [`Self::late_resizes`].
    pub late_height: Option<i32>,
    /// The app applies the engine's writes only when
    /// [`MockState::os_apply_late_writes`] runs, in the order they came,
    /// like an app busy for a while after the calls returned.
    pub late_writes: Option<Vec<LateWrite>>,
    /// How long a frame read takes, like an app slow to answer.
    pub frame_read_delay: std::time::Duration,
    pub resize_writes: usize,
    pub position_writes: usize,
    pub poll_frame_calls: usize,
    pub place_calls: usize,
    pub size_constraint: Option<Box<dyn Fn(IRect, Size) -> Size + Send + Sync>>,
    pub dropped_positions: u16,
    pub frame_read_failures: u8,
    pub title: String,
    pub minimized: bool,
    /// How many more `AXMinimized` reads fail, like a busy app. A failed
    /// read makes `is_minimized` return `false` whatever the window's state.
    pub minimized_read_failures: u8,
    pub workspace_id: WorkspaceId,
    pub visible: bool,
    pub role: String,
    pub subrole: String,
    pub identifier: String,
    pub is_full_screen: bool,
    pub traits: MockWindowTraits,
    pub quirks: MockWindowQuirks,
    pub border_radius: Option<f64>,
    /// What Accessibility reports as the window's top bar height. `None`
    /// models a window whose top bar cannot be measured.
    pub top_bar_height: Option<i32>,
    pub top_bar_reads: usize,
    /// Screen areas where a press lands on a control, such as a toolbar button.
    pub controls: Vec<IRect>,
    pub horizontal_padding: i32,
    pub vertical_padding: i32,
    /// The last horizontal and vertical padding the engine set, which the
    /// mock does not apply to its frames.
    pub padding_set: (Option<i32>, Option<i32>),
    /// The edge padding the engine has the window fill. Unlike the padding,
    /// the mock applies it to its frames, as `WindowOS` does.
    pub fill: Option<Margins>,
    /// Bumped when the app replaces the window's AX element. A `Window`
    /// handle created before the bump is stale and its `role()` fails.
    pub ax_generation: u32,
    pub ax: MockWindowAx,
}

/// A write that [`MockWindowData::late_writes`] holds back.
#[derive(Clone, Copy, Debug)]
pub enum LateWrite {
    Position(Origin),
    Size(Size),
}

/// How far above the screen's bottom edge [`MockWindowData::sticky_bottom`]
/// holds a window's bottom edge. On a native rig the zone reached between 22
/// and 42 points.
const STICKY_ZONE: i32 = 32;

impl MockWindowData {
    /// The size the app applies when asked for `size`, within its limits.
    fn accepted_size(&self, size: Size) -> Size {
        let short_height = self.minimum_size.is_some_and(|minimum| size.y < minimum.y);
        let mut size = self.maximum_size.map_or(size, |maximum| size.min(maximum));
        size = self.minimum_size.map_or(size, |minimum| size.max(minimum));
        if short_height && self.widen_on_short_height != 0 {
            size.x += self.widen_on_short_height;
        }
        if let Some(bottom) = self.resize_bottom_limit
            && size.y > 0
        {
            size.y = size.y.min((bottom - self.frame.min.y).max(0));
        }
        if let Some(edge) = self.sticky_bottom
            && self.frame.max.y >= edge - STICKY_ZONE
            && self.frame.min.y + size.y >= edge - STICKY_ZONE
            && size.y < self.frame.height()
        {
            size.y = self.frame.height();
        }
        if let Some(constrain) = &self.size_constraint {
            size = constrain(self.frame, size);
        }
        size
    }
}

impl Default for MockWindowData {
    fn default() -> Self {
        Self {
            id: 0,
            pid: 0,
            frame: IRect::default(),
            maximum_size: None,
            minimum_size: None,
            widen_on_short_height: 0,
            resize_bottom_limit: None,
            sticky_bottom: None,
            dropped_resizes: 0,
            late_resizes: Vec::new(),
            late_height: None,
            late_writes: None,
            frame_read_delay: std::time::Duration::ZERO,
            resize_writes: 0,
            position_writes: 0,
            poll_frame_calls: 0,
            place_calls: 0,
            size_constraint: None,
            dropped_positions: 0,
            frame_read_failures: 0,
            title: String::new(),
            minimized: false,
            minimized_read_failures: 0,
            workspace_id: 0,
            visible: true,
            role: "AXWindow".to_string(),
            subrole: "AXStandardWindow".to_string(),
            identifier: "testid".to_string(),
            is_full_screen: false,
            traits: MockWindowTraits::default(),
            quirks: MockWindowQuirks::default(),
            border_radius: None,
            top_bar_height: None,
            top_bar_reads: 0,
            controls: Vec::new(),
            horizontal_padding: 0,
            vertical_padding: 0,
            padding_set: (None, None),
            fill: None,
            ax_generation: 0,
            ax: MockWindowAx::default(),
        }
    }
}

/// Data for a mocked display.
struct MockDisplayData {
    id: u32,
    bounds: IRect,
    workspaces: Vec<WorkspaceId>,
    backing_scale: f64,
}

/// What macOS reports about a physical display, which stays the same while
/// it is unplugged.
#[derive(Clone)]
struct MockDisplayIdentity {
    uuid: Option<String>,
    name: Option<String>,
    is_builtin: bool,
    backing_scale: f64,
}

impl Default for MockDisplayIdentity {
    fn default() -> Self {
        Self {
            uuid: None,
            name: None,
            is_builtin: false,
            backing_scale: 1.0,
        }
    }
}

/// OS-level state toggles for the virtual macOS environment.
struct MockOsState {
    /// While locked, every AX read from another process fails as an invalid
    /// element and every app's window list is empty, as on a real lock screen.
    screen_locked: bool,
    /// Optional override for `screen_locked_fresh()` so tests can simulate a
    /// stale cached `screen_locked()` after sleep/wake.
    screen_locked_fresh: Option<bool>,
    accessibility_trusted: bool,
    /// Whether the window server sees the left mouse button down.
    left_button_down: bool,
}

/// Counts of selected [`WindowManagerApi`] calls observed by [`FakeWindowManager`].
#[derive(Default, Clone, Copy, Debug)]
pub struct MockWmCalls {
    pub screen_locked_fresh: usize,
    pub displays_unsettled: usize,
    pub present_displays: usize,
    pub windows_on_screen: usize,
    pub new_application: usize,
}

/// Simulated macOS window-server behavior toggles.
#[derive(Default)]
struct MockBehaviorFlags {
    /// Whether macOS ignores a desktop focus, as it does for a desktop window
    /// whose owner is already the front app.
    ignores_desktop_focus: bool,
    /// Whether raising a window also makes it its app's focused window, as
    /// `AXRaise` does for a window of the frontmost app.
    raise_takes_focus: bool,
    /// Whether apps answer a moment late, as on macOS: focusing a window
    /// activates its app only when the engine next reads platform events, and
    /// an app in the background reorders a window it was asked to raise only
    /// after `AXRaise` has returned.
    lags: bool,
}

/// See [`MockState::set_finder`].
struct MockFinder {
    pid: Pid,
    input_helper: Pid,
    /// The window that the input helper has open.
    window: Option<WinID>,
    next_window: WinID,
    /// Finder came to the front, and the window for that is not open yet.
    due: bool,
}

/// Chronological trace entry of OS focus calls made on mocked windows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MockFocusOp {
    Deactivate(WinID),
    FocusWithoutRaise { id: WinID, activate: bool },
    FocusWithRaise(WinID),
    ActivateApp(Pid),
}

/// The internal state of our "Virtual macOS".
struct MockStateInner {
    apps: HashMap<Pid, MockAppData>,
    windows: HashMap<WinID, MockWindowData>,
    /// Ordered by id, so the engine meets the displays in the same order
    /// every run.
    displays: BTreeMap<u32, MockDisplayData>,
    /// By display id, kept across `remove_display` and `add_display`.
    display_identities: HashMap<u32, MockDisplayIdentity>,
    fullscreen_spaces: HashSet<WorkspaceId>,
    membership_failures: HashMap<WorkspaceId, u16>,
    membership_reads: HashMap<WorkspaceId, usize>,
    window_list_reads: HashMap<Pid, usize>,
    focused_window_reads: HashMap<Pid, usize>,
    focused_window_id_reads: HashMap<Pid, usize>,
    observe_calls: HashMap<Pid, usize>,
    active_display_id: u32,
    cursor_position: Origin,
    /// The display bounds whose desktop the engine last focused.
    focused_desktop: Option<IRect>,
    finder: Option<MockFinder>,
    os: MockOsState,
    behavior: MockBehaviorFlags,
    /// The presses the engine posted, oldest first, each where it posted it.
    posted_presses: Vec<(SlicePress, CGPoint)>,
    cancelled_presses: Vec<u32>,
    /// Windows raised above the rest, bottom to top. Windows not in it sit
    /// below, the lowest ID on top, so overlapping windows resolve the same
    /// way on every run.
    raised: Vec<WinID>,
    focus_ops: Vec<MockFocusOp>,
    event_queue: VecDeque<Event>,
    /// Windows that are gone but which the app's AX window list still reports,
    /// modelling the lag real apps show right after a window closes.
    stale_window_ids: HashMap<WinID, Pid>,
    unordered_windows: HashSet<WinID>,
    /// How many more role reads of each window go unanswered, like an app
    /// still waking up that answers the next read as an invalid element.
    unanswered_role_reads: HashMap<WinID, u32>,
    dock_frame: Option<crate::manager::DockFrame>,
    display_menubar_heights: HashMap<u32, i32>,
    /// Windows the app keeps out of its accessibility window list while the
    /// window server still reports them on screen: a background native tab.
    background_tabs: HashSet<WinID>,
    /// Windows whose app accepts `AXMinimized = false` but restores the window
    /// only when the test calls [`MockState::os_minimize_window`], like the
    /// Dock's restore animation.
    held_deminimize: HashSet<WinID>,
    /// How many times any window was raised.
    raise_count: usize,
    /// Windows focused and waiting for their app to activate.
    pending_activations: Vec<WinID>,
    /// Windows whose app activated, shown in front at the next drain.
    activated: Vec<WinID>,
    /// Raises sent to apps in the background and not yet shown, oldest first.
    pending_raises: Vec<WinID>,
    /// Whether a position write that puts a window's center on another display
    /// moves it into that display's current Space, as macOS does.
    spaces_follow_frames: bool,
    /// Whether focusing a window makes its display the active display and
    /// shows the window's Space there, as macOS does when an app activates
    /// with a window in a hidden Space.
    spaces_follow_focus: bool,
    /// The Spaces that macOS was asked for and has not shown yet, oldest first,
    /// each with its display. See [`MockState::hold_space_switches`].
    held_spaces: Option<VecDeque<(u32, WorkspaceId)>>,
    /// Every write that changes a frame is followed by the app's own report
    /// of the change, as Accessibility sends it. Off, writes are silent.
    writes_are_reported: bool,
    /// macOS lifts a window that is moved below this many points above the
    /// bottom edge of its display back up to there, and its app reports the move.
    bottom_keep: Option<i32>,
    /// Windows the window server still shows at these frames, whatever their
    /// apps have taken since.
    shown_late: HashMap<WinID, IRect>,
    sink_finishes: HashMap<Pid, usize>,
    wm_calls: MockWmCalls,
    dim_calls: Vec<Vec<(WinID, f32)>>,
    floating_overlay_ids: Vec<WinID>,
    on_wait_writes_landed: Option<WaitWritesLandedHook>,
}

type WaitWritesLandedHook = Box<dyn FnOnce(&MockState, Duration) + Send + Sync>;

impl MockStateInner {
    /// Finder comes to the front without a window, as on an empty desktop.
    fn bring_finder_to_front(&mut self) {
        let finder = self.finder.as_mut().map(|finder| {
            finder.due = true;
            finder.pid
        });
        for (pid, app) in &mut self.apps {
            app.is_frontmost = Some(*pid) == finder;
            if app.is_frontmost {
                app.focused_window_id = None;
                self.event_queue
                    .push_back(Event::ApplicationFrontSwitched { psn: app.psn });
            }
        }
    }

    /// Where macOS puts window `id` when it is moved to `origin`. A window that
    /// would leave every display stops with 40 points of its width and 32 of
    /// its height still showing, as measured on macOS 27.0.
    fn kept_on_a_display(&self, id: WinID, origin: Origin) -> Origin {
        let Some(size) = self.windows.get(&id).map(|w| w.frame.size()) else {
            return origin;
        };
        let frame = IRect::from_corners(origin, origin + size);
        if !self.spaces_follow_frames || self.display_showing_most_of(frame).is_some() {
            return origin;
        }
        let show = Size::new(40, 32);
        self.displays
            .values()
            .map(|display| {
                let bounds = display.bounds;
                origin.clamp(bounds.min - size + show, bounds.max - show)
            })
            .min_by_key(|kept| kept.distance_squared(origin))
            .unwrap_or(origin)
    }

    /// Where macOS lifts window `id` when it is moved to `origin`.
    /// See [`Self::bottom_keep`].
    fn lifted(&self, id: WinID, origin: Origin) -> Origin {
        let lowest = self.bottom_keep.and_then(|keep| {
            let size = self.windows.get(&id)?.frame.size();
            let frame = IRect::from_corners(origin, origin + size);
            let display = self.display_showing_most_of(frame)?;
            Some(self.displays.get(&display)?.bounds.max.y - keep)
        });
        origin.with_y(lowest.map_or(origin.y, |lowest| origin.y.min(lowest)))
    }

    /// The display that shows the largest part of `frame`, which is the one
    /// macOS files a window under, even when only an edge of it shows.
    fn display_showing_most_of(&self, frame: IRect) -> Option<u32> {
        // A window that opened without a size still lies on a display.
        let frame = IRect::from_corners(frame.min, frame.max.max(frame.min + 1));
        self.displays
            .iter()
            .map(|(id, display)| {
                let shown = display.bounds.intersect(frame).size();
                (i64::from(shown.x) * i64::from(shown.y), *id)
            })
            .filter(|(area, _)| *area > 0)
            .max()
            .map(|(_, id)| id)
    }

    /// Shows window `id`'s Space on its display and makes that display active,
    /// as macOS does when an app activates. See [`Self::spaces_follow_focus`].
    fn show_focused_space(&mut self, id: WinID) {
        if self.spaces_follow_focus
            && let Some(space) = self.windows.get(&id).map(|win| win.workspace_id)
            && let Some(display) = self
                .displays
                .values_mut()
                .find(|display| display.workspaces.contains(&space))
        {
            let id = display.id;
            let moved = self.active_display_id != id;
            self.active_display_id = id;
            if moved {
                self.event_queue.push_back(Event::DisplayChanged);
            }
            self.go_to_space(id, space);
        }
    }

    /// Makes display `id` show `space`, or only notes it while
    /// [`MockState::hold_space_switches`] asks for that. A Space that is gone
    /// does not show.
    fn go_to_space(&mut self, id: u32, space: WorkspaceId) {
        let Some(display) = self.displays.get_mut(&id) else {
            return;
        };
        if !display.workspaces.contains(&space) {
            return;
        }
        let shown = display.workspaces.first() == Some(&space);
        if let Some(held) = &mut self.held_spaces {
            if !shown || !held.is_empty() {
                held.push_back((id, space));
            }
        } else if !shown {
            display.workspaces.retain(|&other| other != space);
            display.workspaces.insert(0, space);
            self.event_queue.push_back(Event::SpaceChanged);
        }
    }
}

/// The window on top at `point`: raised windows first, then the lowest ID.
fn top_window_at(inner: &MockStateInner, point: Origin) -> Option<WinID> {
    inner
        .windows
        .iter()
        .filter(|(_, window)| window.frame.contains(point))
        .map(|(id, _)| *id)
        .max_by_key(|id| {
            let raised = inner.raised.iter().position(|raised| raised == id);
            (raised, std::cmp::Reverse(*id))
        })
}

#[derive(Clone)]
pub struct MockState {
    inner: Arc<RwLock<MockStateInner>>,
    /// Carries the window writes of apps with `queued_writes`.
    writers: Arc<WindowWriters<MockApp>>,
    holds: Arc<WriteHolds>,
    /// See [`Self::engine_waits`].
    engine_waits: Arc<AtomicUsize>,
}

/// Apps whose writer hangs inside its next write until released, like an
/// app busy on its main thread.
#[derive(Default)]
struct WriteHolds {
    /// Each held app, and whether a call to it is waiting for the release.
    held: Mutex<HashMap<Pid, bool>>,
    stuck: Condvar,
    released: Condvar,
}

impl WriteHolds {
    /// Longer than any test runs, so a hold lasts until the test releases it
    /// however slowly frames run on a loaded machine. A one-second limit
    /// ended holds mid-test there, and the stuck app's writes landed.
    const LIMIT: std::time::Duration = std::time::Duration::from_secs(60);

    fn wait_while_held(&self, pid: Pid) {
        let mut held = self.held.lock().unwrap_or_else(PoisonError::into_inner);
        // Writer threads are named in `WindowWriters::push`. A held write
        // anywhere else would stall the engine frame, so it fails the test.
        assert!(
            !held.contains_key(&pid)
                || std::thread::current()
                    .name()
                    .is_some_and(|name| name.starts_with("window-writer-")),
            "an Accessibility call for held app {pid} ran on the engine's thread"
        );
        if let Some(stuck) = held.get_mut(&pid) {
            *stuck = true;
            self.stuck.notify_all();
        }
        let _ = self
            .released
            .wait_timeout_while(held, Self::LIMIT, |held| held.contains_key(&pid))
            .unwrap_or_else(PoisonError::into_inner);
    }
}

/// A mock app as the engine's window writer for it sees it.
pub struct MockApp {
    pid: Pid,
    inner: Weak<RwLock<MockStateInner>>,
    holds: Arc<WriteHolds>,
}

impl MockApp {
    /// Waits while the app is held, then for the app's write delay.
    fn busy(&self, inner: &RwLock<MockStateInner>) {
        self.holds.wait_while_held(self.pid);
        let delay = inner
            .force_read()
            .apps
            .get(&self.pid)
            .map_or(std::time::Duration::ZERO, |app| app.write_delay);
        std::thread::sleep(delay);
    }
}

impl WriteSink for MockApp {
    /// The window and the fill margins it had when the write was asked for.
    type Window = (WinID, u32, Margins);

    fn set_position(&mut self, &(id, ax_generation, margins): &Self::Window, origin: Origin) {
        if let Some(inner) = self.inner.upgrade() {
            self.busy(&inner);
            mock_reposition(&inner, id, ax_generation, origin + margins.min);
        }
    }

    fn set_size(&mut self, &(id, ax_generation, margins): &Self::Window, size: Size) {
        if let Some(inner) = self.inner.upgrade() {
            self.busy(&inner);
            mock_resize(&inner, id, ax_generation, size - margins.min - margins.max);
        }
    }

    fn read_frame(&mut self, &(id, ax_generation, margins): &Self::Window) -> Option<IRect> {
        let inner = self.inner.upgrade()?;
        mock_read_frame(&inner, id, ax_generation)
            .ok()
            .map(|frame| margins.tracked(frame))
    }

    fn raise(&mut self, &(id, _, _): &Self::Window) {
        if let Some(inner) = self.inner.upgrade() {
            self.busy(&inner);
            mock_raise(&inner, id);
        }
    }

    fn finish(&mut self) {
        let Some(inner) = self.inner.upgrade() else {
            return;
        };
        let delay = inner
            .force_read()
            .apps
            .get(&self.pid)
            .map_or(std::time::Duration::ZERO, |app| app.finish_delay);
        if !delay.is_zero() {
            std::thread::sleep(delay);
        }
        *inner
            .force_write()
            .sink_finishes
            .entry(self.pid)
            .or_default() += 1;
    }
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The margins the mock applies to window `id`'s frames: only a fill.
fn fill_margins(inner: &RwLock<MockStateInner>, id: WinID) -> Margins {
    inner
        .force_read()
        .windows
        .get(&id)
        .and_then(|w| w.fill)
        .map(Margins::filling)
        .unwrap_or_default()
}

/// Moves window `id` to the front of the window order, as its app would.
/// See [`MockState::raise_window`].
fn mock_raise(inner: &RwLock<MockStateInner>, id: WinID) {
    let mut inner = inner.force_write();
    inner.raised.retain(|raised| *raised != id);
    let frontmost = |inner: &MockStateInner, id: &WinID| {
        inner
            .windows
            .get(id)
            .and_then(|window| inner.apps.get(&window.pid))
            .is_some_and(|app| app.is_frontmost)
    };
    let index = if frontmost(&inner, &id) {
        inner.raised.len()
    } else {
        inner
            .raised
            .iter()
            .position(|raised| {
                inner.windows.get(raised).is_some_and(|window| {
                    inner.apps.get(&window.pid).is_some_and(|app| {
                        app.is_frontmost && app.focused_window_id == Some(*raised)
                    })
                })
            })
            .unwrap_or(inner.raised.len())
    };
    inner.raised.insert(index, id);
    inner.raise_count += 1;
}

/// Applies a size write to window `id`, as its app would.
fn mock_resize(inner: &RwLock<MockStateInner>, id: WinID, ax_generation: u32, size: Size) {
    let mut inner = inner.force_write();
    if let Some(w) = inner
        .windows
        .get_mut(&id)
        .filter(|w| w.ax_generation == ax_generation)
    {
        w.resize_writes += 1;
        // macOS accepts a size for a full-screen window and changes nothing.
        if w.is_full_screen {
            return;
        }
        if let Some(late) = &mut w.late_writes {
            late.push(LateWrite::Size(size));
            return;
        }
        if w.late_height == Some(size.y) {
            w.late_height = None;
            w.late_resizes.push(size);
            return;
        }
        if w.dropped_resizes > 0 {
            w.dropped_resizes -= 1;
            w.late_resizes.push(size);
            return;
        }
        let before = w.frame;
        w.frame.max = w.frame.min + w.accepted_size(size);
        if w.frame != before && inner.writes_are_reported {
            inner
                .event_queue
                .push_back(Event::WindowResized { window_id: id });
        }
    }
    file_by_frame(&mut inner, id);
}

/// Applies a position write to window `id`, as its app would.
fn mock_reposition(inner: &RwLock<MockStateInner>, id: WinID, ax_generation: u32, origin: Origin) {
    let mut inner = inner.force_write();
    let asked = inner.kept_on_a_display(id, origin);
    let origin = inner.lifted(id, asked);
    if let Some(w) = inner
        .windows
        .get_mut(&id)
        .filter(|w| w.ax_generation == ax_generation)
    {
        w.position_writes += 1;
        // macOS refuses to move a full-screen window.
        if w.is_full_screen {
            return;
        }
        if let Some(late) = &mut w.late_writes {
            late.push(LateWrite::Position(origin));
            return;
        }
        if w.dropped_positions > 0 {
            w.dropped_positions -= 1;
            return;
        }
        let (before, size) = (w.frame, w.frame.size());
        w.frame.min = origin;
        w.frame.max = origin + size;
        if origin != asked || (w.frame != before && inner.writes_are_reported) {
            inner
                .event_queue
                .push_back(Event::WindowMoved { window_id: id });
        }
    }
    file_by_frame(&mut inner, id);
}

/// Puts window `id` in a Space of the display that shows most of it, when
/// [`MockState::set_spaces_follow_frames`] asked for that.
fn file_by_frame(inner: &mut MockStateInner, id: WinID) {
    if !inner.spaces_follow_frames {
        return;
    }
    // A full-screen window is alone in its Space and stays there.
    let Some((frame, space)) = inner
        .windows
        .get(&id)
        .filter(|w| !w.is_full_screen)
        .map(|w| (w.frame, w.workspace_id))
    else {
        return;
    };
    let current = inner
        .display_showing_most_of(frame)
        .and_then(|display| inner.displays.get(&display))
        .filter(|display| !display.workspaces.contains(&space))
        .and_then(|display| {
            // A native full-screen Space takes no other window.
            display.workspaces.iter().copied().find(|space| {
                !inner
                    .windows
                    .values()
                    .any(|w| w.is_full_screen && w.workspace_id == *space)
            })
        });
    if let (Some(current), Some(w)) = (current, inner.windows.get_mut(&id)) {
        w.workspace_id = current;
    }
}

/// Reads window `id`'s frame, as Accessibility would.
fn mock_read_frame(
    inner: &RwLock<MockStateInner>,
    id: WinID,
    ax_generation: u32,
) -> crate::errors::Result<IRect> {
    let mut inner = inner.force_write();
    if inner.os.screen_locked {
        return Err(Error::InvalidWindow);
    }
    let MockStateInner { windows, apps, .. } = &mut *inner;
    let window = windows
        .get_mut(&id)
        .filter(|w| w.ax_generation == ax_generation)
        .ok_or(Error::InvalidWindow)?;
    if apps.get(&window.pid).is_some_and(|app| app.ax.busy) {
        return Err(Error::CannotComplete(format!("window {id} frame")));
    }
    if window.frame_read_failures > 0 {
        window.frame_read_failures -= 1;
        return Err(Error::InvalidWindow);
    }
    std::thread::sleep(window.frame_read_delay);
    Ok(window.frame)
}

impl MockState {
    pub fn new() -> Self {
        Self::new_with_writer_timing(
            std::time::Duration::from_millis(200),
            std::time::Duration::ZERO,
        )
    }

    pub fn new_with_writer_timing(idle: std::time::Duration, settle: std::time::Duration) -> Self {
        let inner = Arc::new(RwLock::new(MockStateInner {
            apps: HashMap::new(),
            windows: HashMap::new(),
            displays: BTreeMap::new(),
            display_identities: HashMap::new(),
            fullscreen_spaces: HashSet::new(),
            membership_failures: HashMap::new(),
            membership_reads: HashMap::new(),
            window_list_reads: HashMap::new(),
            focused_window_reads: HashMap::new(),
            focused_window_id_reads: HashMap::new(),
            observe_calls: HashMap::new(),
            active_display_id: 0,
            cursor_position: Origin::ZERO,
            focused_desktop: None,
            finder: None,
            os: MockOsState {
                screen_locked: false,
                screen_locked_fresh: None,
                accessibility_trusted: true,
                left_button_down: false,
            },
            behavior: MockBehaviorFlags::default(),
            posted_presses: Vec::new(),
            cancelled_presses: Vec::new(),
            raised: Vec::new(),
            focus_ops: Vec::new(),
            event_queue: VecDeque::new(),
            stale_window_ids: HashMap::new(),
            unordered_windows: HashSet::new(),
            unanswered_role_reads: HashMap::new(),
            dock_frame: None,
            display_menubar_heights: HashMap::new(),
            background_tabs: HashSet::new(),
            held_deminimize: HashSet::new(),
            raise_count: 0,
            pending_activations: Vec::new(),
            activated: Vec::new(),
            pending_raises: Vec::new(),
            spaces_follow_frames: false,
            spaces_follow_focus: false,
            held_spaces: None,
            writes_are_reported: false,
            bottom_keep: None,
            shown_late: HashMap::new(),
            sink_finishes: HashMap::new(),
            wm_calls: MockWmCalls::default(),
            dim_calls: Vec::new(),
            floating_overlay_ids: Vec::new(),
            on_wait_writes_landed: None,
        }));
        let holds = Arc::new(WriteHolds::default());
        let writers = {
            let inner = Arc::downgrade(&inner);
            let holds = holds.clone();
            Arc::new(WindowWriters::new(idle, settle, move |pid| MockApp {
                pid: pid.unwrap_or_default(),
                inner: inner.clone(),
                holds: holds.clone(),
            }))
        };
        Self {
            inner,
            writers,
            holds,
            engine_waits: Arc::default(),
        }
    }

    /// The windows raised since this was last called, in the order they were.
    pub fn take_raised(&self) -> Vec<WinID> {
        std::mem::take(&mut self.inner.force_write().raised)
    }

    /// Chronological trace of OS focus calls since this was last called.
    pub fn take_focus_ops(&self) -> Vec<MockFocusOp> {
        std::mem::take(&mut self.inner.force_write().focus_ops)
    }

    pub fn set_window_unordered(&self, window_id: WinID, unordered: bool) {
        let mut inner = self.inner.force_write();
        if unordered {
            inner.unordered_windows.insert(window_id);
        } else {
            inner.unordered_windows.remove(&window_id);
        }
    }

    /// Makes `window_id` a background native tab: on screen as far as the
    /// window server is concerned, absent from the app's accessibility window
    /// list. This is what Ghostty does with every tab but the selected one.
    pub fn set_background_tab(&self, window_id: WinID, background: bool) {
        let mut inner = self.inner.force_write();
        if background {
            inner.background_tabs.insert(window_id);
        } else {
            inner.background_tabs.remove(&window_id);
        }
    }

    /// Makes `window_id`'s app accept `AXMinimized = false` but restore the
    /// window only on `os_minimize_window(window_id, false)`.
    pub fn hold_deminimize(&self, window_id: WinID) {
        self.inner.force_write().held_deminimize.insert(window_id);
    }

    pub fn window_visible(&self, window_id: WinID, visible: bool) {
        let mut state = self.inner.force_write();
        let window = state.windows.get_mut(&window_id).expect("finding window");
        window.visible = visible;
    }

    // --- OS Behavior Methods ---

    pub fn spawn_app(&self, pid: Pid, bundle_id: &str, name: &str) {
        let mut inner = self.inner.force_write();
        inner.apps.insert(
            pid,
            MockAppData {
                psn: ProcessSerialNumber {
                    high: 0,
                    low: pid.cast_unsigned(),
                },
                bundle_id: bundle_id.to_string(),
                name: name.to_string(),
                focused_window_id: None,
                is_frontmost: true,
                is_hidden: false,
                connection: Some(0),
                writes: MockAppWrites::default(),
                write_delay: std::time::Duration::ZERO,
                finish_delay: std::time::Duration::ZERO,
                regular: true,
                ax: MockAppAx::default(),
            },
        );
    }

    pub fn spawn_window(
        &self,
        pid: Pid,
        workspace_id: WorkspaceId,
        id: WinID,
        frame: IRect,
    ) -> Window {
        let mut inner = self.inner.force_write();
        inner.windows.insert(
            id,
            MockWindowData {
                id,
                pid,
                frame,
                title: format!("Window {id}"),
                workspace_id,
                ..default()
            },
        );
        drop(inner);
        self.create_window(id)
    }

    /// Moves the app's focused window without emitting the notifications a
    /// real focus change would produce.
    pub fn set_focused_window(&self, id: WinID) {
        let mut inner = self.inner.force_write();
        let Some(pid) = inner.windows.get(&id).map(|window| window.pid) else {
            return;
        };
        if let Some(app) = inner.apps.get_mut(&pid) {
            app.focused_window_id = Some(id);
        }
    }

    pub fn focused_window_id(&self, pid: Pid) -> Option<WinID> {
        self.inner
            .force_read()
            .apps
            .get(&pid)
            .and_then(|app| app.focused_window_id)
    }

    /// The window that has the keyboard: the focused one of the only frontmost
    /// app. See [`Self::lag_like_macos`].
    pub fn front_window(&self) -> Option<WinID> {
        let inner = self.inner.force_read();
        let mut front = inner.apps.values().filter(|app| app.is_frontmost);
        let app = front.next()?;
        assert!(front.next().is_none(), "one app is in front");
        app.focused_window_id
    }

    pub fn set_cursor_position(&self, position: IVec2) {
        self.inner.force_write().cursor_position = position;
    }

    /// Moves a window to the front of the window order. A window of an app
    /// that is not frontmost goes just below the frontmost app's focused
    /// window, as observed with mixed-app overlapping stacks on macOS.
    pub fn raise_window(&self, id: WinID) {
        mock_raise(&self.inner, id);
    }

    /// Makes `pid` the only frontmost app, and makes apps answer late.
    /// Focusing a window activates its app at the next [`Self::drain_events`],
    /// and shows the window in front at the drain after that.
    /// A raise sent to an app in the background shows once time passes, and
    /// raises sent to several apps at once can reach the window server in any
    /// order: reading the window order shows the latest waiting raise, and
    /// draining events shows the rest, newest first.
    pub fn lag_like_macos(&self, pid: Pid) {
        let mut inner = self.inner.force_write();
        inner.behavior.lags = true;
        for (app_pid, app) in &mut inner.apps {
            app.is_frontmost = *app_pid == pid;
        }
    }

    /// Makes `pid` the only frontmost app and reports the switch, as macOS
    /// does when the user activates it.
    pub fn activate_app(&self, pid: Pid) {
        let mut inner = self.inner.force_write();
        for (app_pid, app) in &mut inner.apps {
            app.is_frontmost = *app_pid == pid;
        }
        if let Some(psn) = inner.apps.get(&pid).map(|app| app.psn) {
            inner
                .event_queue
                .push_back(Event::ApplicationFrontSwitched { psn });
        }
    }

    /// Makes app `pid` Finder, which comes to the front on an empty desktop. It
    /// has no focused window then, so it answers that question with an error.
    ///
    /// App `input_helper` is the process of macOS that shows the input language.
    /// Each time Finder comes to the front, it closes its window and opens
    /// another, which has no size and never comes on screen. The engine takes
    /// the process for the front app while Finder is.
    pub fn set_finder(&self, pid: Pid, input_helper: Pid) {
        self.inner.force_write().finder = Some(MockFinder {
            pid,
            input_helper,
            window: None,
            next_window: 9000,
            due: false,
        });
    }

    /// The user clicks the empty part of the screen, which brings Finder to the
    /// front without a window.
    pub fn os_click_desktop(&self) {
        self.inner.force_write().bring_finder_to_front();
    }

    /// The window that the input helper has open.
    pub fn input_helper_window(&self) -> Option<WinID> {
        let inner = self.inner.force_read();
        inner.finder.as_ref()?.window
    }

    /// The window that the input helper opens now, if it opens one. See
    /// [`Self::set_finder`].
    pub fn open_input_helper(&self) -> Option<Window> {
        let (pid, old, id) = {
            let mut inner = self.inner.force_write();
            let finder = inner.finder.as_mut().filter(|finder| finder.due)?;
            finder.due = false;
            let id = finder.next_window;
            finder.next_window += 1;
            (finder.input_helper, finder.window.replace(id), id)
        };
        if let Some(old) = old {
            self.os_close_window(old);
        }
        // The window server lists it in no Space.
        self.spawn_window(pid, 0, id, IRect::default());
        self.set_window_unordered(id, true);
        self.update_window(id, |window| {
            window.title.clear();
            window.visible = false;
            window.traits.fixed_size = true;
        });
        Some(self.create_window(id))
    }

    /// How many position writes every window's app has taken so far.
    pub fn position_writes(&self) -> usize {
        self.inner
            .force_read()
            .windows
            .values()
            .map(|window| window.position_writes)
            .sum()
    }

    /// How many times any window was raised.
    pub fn raise_count(&self) -> usize {
        self.inner.force_read().raise_count
    }

    /// Makes a raised window take its app's focus and report it, as `AXRaise`
    /// does for a window of the frontmost app.
    pub fn set_raise_takes_focus(&self, takes_focus: bool) {
        self.inner.force_write().behavior.raise_takes_focus = takes_focus;
    }

    /// Makes a position write that puts a window's center on another display
    /// move the window into that display's current Space, as macOS does, even
    /// for a window in a hidden Space.
    pub fn set_spaces_follow_frames(&self, follow: bool) {
        self.inner.force_write().spaces_follow_frames = follow;
    }

    /// Makes focusing a window show its Space on its display and make that
    /// display active, as macOS does when an app activates.
    pub fn set_spaces_follow_focus(&self, follow: bool) {
        self.inner.force_write().spaces_follow_focus = follow;
    }

    /// Makes macOS show each Space that it is asked for only at the next
    /// [`Self::os_show_asked_space`].
    pub fn hold_space_switches(&self, hold: bool) {
        self.inner.force_write().held_spaces = hold.then(VecDeque::new);
    }

    /// Shows the oldest Space that macOS was asked for and has not shown.
    /// Returns whether there was one.
    pub fn os_show_asked_space(&self) -> bool {
        let mut inner = self.inner.force_write();
        let Some(mut held) = inner.held_spaces.take() else {
            return false;
        };
        let next = held.pop_front();
        if let Some((id, space)) = next {
            inner.go_to_space(id, space);
        }
        inner.held_spaces = Some(held);
        next.is_some()
    }

    /// Makes apps report the frame changes that writes cause.
    /// See [`MockStateInner::writes_are_reported`].
    pub fn set_writes_are_reported(&self, reported: bool) {
        self.inner.force_write().writes_are_reported = reported;
    }

    /// Makes macOS keep `points` of every window above the bottom edge of its
    /// display. See [`MockStateInner::bottom_keep`].
    pub fn set_bottom_keep(&self, points: i32) {
        self.inner.force_write().bottom_keep = Some(points);
    }

    fn show_latest_raise(&self) {
        let latest = self.inner.force_write().pending_raises.pop();
        if let Some(id) = latest {
            self.raise_window(id);
        }
    }

    fn show_pending_raises(&self) {
        let pending = std::mem::take(&mut self.inner.force_write().pending_raises);
        for id in pending.into_iter().rev() {
            self.raise_window(id);
        }
    }

    /// Raises a window without asking for focus, which can still move its
    /// app's focus to it. See [`Self::set_raise_takes_focus`].
    fn raise_without_focus(&self, id: WinID) {
        {
            let mut inner = self.inner.force_write();
            let background = inner
                .windows
                .get(&id)
                .and_then(|window| inner.apps.get(&window.pid))
                .is_some_and(|app| !app.is_frontmost);
            if inner.behavior.lags && background {
                inner.pending_raises.push(id);
                return;
            }
        }
        self.raise_window(id);
        let mut inner = self.inner.force_write();
        if !inner.behavior.raise_takes_focus {
            return;
        }
        let Some(pid) = inner.windows.get(&id).map(|window| window.pid) else {
            return;
        };
        if let Some(app) = inner.apps.get_mut(&pid) {
            app.focused_window_id = Some(id);
            inner
                .event_queue
                .push_back(Event::WindowFocused { window_id: id });
        }
    }

    /// `ids` back to front, as last raised. A window never raised is left out.
    pub fn window_order(&self, ids: &[WinID]) -> Vec<WinID> {
        self.inner
            .force_read()
            .raised
            .iter()
            .copied()
            .filter(|id| ids.contains(id))
            .collect()
    }

    pub fn focus_window(&self, id: WinID) {
        let mut inner = self.inner.force_write();
        if inner.behavior.lags {
            inner.pending_activations.push(id);
            return;
        }
        inner.show_focused_space(id);
        if let Some(win) = inner.windows.get(&id) {
            let pid = win.pid;
            if let Some(app) = inner.apps.get_mut(&pid) {
                app.focused_window_id = Some(id);
                let psn = app.psn;
                inner
                    .event_queue
                    .push_back(Event::ApplicationFrontSwitched { psn });
                inner
                    .event_queue
                    .push_back(Event::WindowFocused { window_id: id });
            }
        }
    }

    /// Focuses window `id` in its app without reporting it, as when macOS
    /// reported the focus before the engine tracked the window.
    pub fn focus_window_unreported(&self, id: WinID) {
        let mut inner = self.inner.force_write();
        if let Some(pid) = inner.windows.get(&id).map(|win| win.pid)
            && let Some(app) = inner.apps.get_mut(&pid)
        {
            app.focused_window_id = Some(id);
        }
    }

    pub fn add_display(&mut self, id: u32, bounds: IRect, workspaces: Vec<WorkspaceId>) {
        let mut inner = self.inner.force_write();
        if inner.displays.is_empty() {
            inner.active_display_id = id;
        }
        let previous_scale = inner
            .displays
            .get(&id)
            .map(|display| display.backing_scale)
            .or_else(|| {
                inner
                    .display_identities
                    .get(&id)
                    .map(|identity| identity.backing_scale)
            })
            .unwrap_or(1.0);
        inner.displays.insert(
            id,
            MockDisplayData {
                id,
                bounds,
                workspaces,
                backing_scale: previous_scale,
            },
        );
    }

    pub fn set_display_scale(&self, id: u32, backing_scale: f64) {
        let mut inner = self.inner.force_write();
        if let Some(display) = inner.displays.get_mut(&id) {
            display.backing_scale = backing_scale;
        }
        inner
            .display_identities
            .entry(id)
            .or_default()
            .backing_scale = backing_scale;
    }

    /// Gives display `id` the identity macOS reports for a physical monitor:
    /// its UUID, its localized name, and whether it is the built-in screen.
    /// The display keeps it while unplugged.
    pub fn set_display_metadata(
        &self,
        id: u32,
        uuid: Option<&str>,
        name: Option<&str>,
        is_builtin: bool,
    ) {
        let mut inner = self.inner.force_write();
        let entry = inner.display_identities.entry(id).or_default();
        entry.uuid = uuid.map(str::to_owned);
        entry.name = name.map(str::to_owned);
        entry.is_builtin = is_builtin;
    }

    /// Makes display `id` show native Space `workspace`, without telling the
    /// engine, as when it has not yet seen the switch.
    pub fn show_space(&self, id: u32, workspace: WorkspaceId) {
        let mut inner = self.inner.force_write();
        let display = inner.displays.get_mut(&id).expect("finding display");
        display.workspaces.retain(|&shown| shown != workspace);
        display.workspaces.insert(0, workspace);
    }

    /// The bounds of the display that has `workspace_id`, if one does: where a
    /// window of that workspace is.
    pub fn display_bounds_of(&self, workspace_id: WorkspaceId) -> Option<IRect> {
        let inner = self.inner.force_read();
        inner
            .displays
            .values()
            .find(|display| display.workspaces.contains(&workspace_id))
            .map(|display| display.bounds)
    }

    pub fn set_display_bounds(&self, id: u32, bounds: IRect) {
        let mut inner = self.inner.force_write();
        inner.displays.get_mut(&id).expect("finding display").bounds = bounds;
    }

    pub fn remove_display(&self, id: u32) {
        let mut inner = self.inner.force_write();
        inner.displays.remove(&id);
        if inner.active_display_id == id {
            inner.active_display_id = inner.displays.keys().copied().next().unwrap_or(0);
        }
    }

    /// Makes `id` the active display and reports it, as macOS does once the
    /// focused window lands on another display.
    pub fn os_activate_display(&self, id: u32) {
        let mut inner = self.inner.force_write();
        inner.active_display_id = id;
        inner.event_queue.push_back(Event::DisplayChanged);
    }

    pub fn active_display(&self) -> CGDirectDisplayID {
        self.inner.force_read().active_display_id
    }

    pub fn activate_display(&self, id: CGDirectDisplayID) {
        let mut inner = self.inner.force_write();
        assert!(inner.displays.contains_key(&id), "finding display");
        inner.active_display_id = id;
        inner.event_queue.push_back(Event::DisplayChanged);
    }

    pub fn activate_workspace(&self, display_id: u32, workspace_id: WorkspaceId, fullscreen: bool) {
        let mut inner = self.inner.force_write();
        {
            let display = inner
                .displays
                .get_mut(&display_id)
                .expect("finding display");
            display.workspaces.retain(|id| *id != workspace_id);
            display.workspaces.insert(0, workspace_id);
        }
        if fullscreen {
            inner.fullscreen_spaces.insert(workspace_id);
        } else {
            inner.fullscreen_spaces.remove(&workspace_id);
        }
    }

    pub fn drain_events(&self) -> Vec<Event> {
        self.show_pending_raises();
        let activated = std::mem::take(&mut self.inner.force_write().activated);
        for id in activated {
            self.raise_window(id);
        }
        let pending = std::mem::take(&mut self.inner.force_write().pending_activations);
        for id in pending {
            let Some(pid) = self.inner.force_read().windows.get(&id).map(|w| w.pid) else {
                continue;
            };
            self.activate_app(pid);
            let mut inner = self.inner.force_write();
            if let Some(app) = inner.apps.get_mut(&pid) {
                app.focused_window_id = Some(id);
            }
            inner.show_focused_space(id);
            inner.activated.push(id);
            inner
                .event_queue
                .push_back(Event::WindowFocused { window_id: id });
        }
        let mut inner = self.inner.force_write();
        inner.event_queue.drain(..).collect()
    }

    // --- State Mutation Methods ---

    pub fn update_window<F>(&self, id: WinID, f: F)
    where
        F: FnOnce(&mut MockWindowData),
    {
        let mut inner = self.inner.force_write();
        if let Some(w) = inner.windows.get_mut(&id) {
            f(w);
        }
    }

    pub fn update_app(&self, pid: Pid, f: impl FnOnce(&mut MockAppData)) {
        let mut inner = self.inner.force_write();
        if let Some(a) = inner.apps.get_mut(&pid) {
            f(a);
        }
    }

    // --- OS Behavior Methods ---

    pub fn os_move_window(&self, id: WinID, origin: Origin) {
        let mut inner = self.inner.force_write();
        if let Some(w) = inner.windows.get_mut(&id) {
            let size = w.frame.size();
            w.frame.min = origin;
            w.frame.max = origin + size;
            inner
                .event_queue
                .push_back(Event::WindowMoved { window_id: id });
        }
    }

    pub fn os_resize_window(&self, id: WinID, size: Size) {
        let mut inner = self.inner.force_write();
        if let Some(w) = inner.windows.get_mut(&id) {
            w.frame.max = w.frame.min + size;
            inner
                .event_queue
                .push_back(Event::WindowResized { window_id: id });
        }
    }

    /// Applies the oldest write that window `id`'s app held back, as an app
    /// catching up applies one write at a time. Returns whether one was left.
    pub fn os_apply_late_write(&self, id: WinID) -> bool {
        let write = self
            .inner
            .force_write()
            .windows
            .get_mut(&id)
            .and_then(|w| w.late_writes.as_mut())
            .filter(|late| !late.is_empty())
            .map(|late| late.remove(0));
        match write {
            Some(LateWrite::Position(origin)) => {
                let origin = self.inner.force_read().kept_on_a_display(id, origin);
                self.os_move_window(id, origin);
            }
            Some(LateWrite::Size(size)) => {
                let size = self.inner.force_read().windows[&id].accepted_size(size);
                self.os_resize_window(id, size);
            }
            None => return false,
        }
        true
    }

    /// Applies, in order, the writes that window `id`'s app held back, and
    /// applies later writes as they arrive.
    pub fn os_apply_late_writes(&self, id: WinID) {
        while self.os_apply_late_write(id) {}
        self.update_window(id, |w| w.late_writes = None);
    }

    /// Applies, in order, the size writes window `id`'s app dropped, and
    /// applies later writes as they arrive.
    pub fn os_apply_late_resizes(&self, id: WinID) {
        let sizes = self
            .inner
            .force_write()
            .windows
            .get_mut(&id)
            .map(|w| {
                w.dropped_resizes = 0;
                std::mem::take(&mut w.late_resizes)
            })
            .unwrap_or_default();
        for size in sizes {
            let size = self.inner.force_read().windows[&id].accepted_size(size);
            self.os_resize_window(id, size);
        }
    }

    pub fn os_minimize_window(&self, id: WinID, minimized: bool) {
        let mut inner = self.inner.force_write();
        if let Some(w) = inner.windows.get_mut(&id) {
            w.minimized = minimized;
            if minimized {
                inner
                    .event_queue
                    .push_back(Event::WindowMinimized { window_id: id });
            } else {
                inner
                    .event_queue
                    .push_back(Event::WindowDeminimized { window_id: id });
            }
        }
    }

    /// Closes a window while its application keeps running, the way macOS
    /// actually reports it: the SLS space notification first, then the AX
    /// element teardown, with the AX element and the app's window list still
    /// reporting the window for a while after, as they do on real apps.
    pub fn os_close_window(&self, id: WinID) {
        let mut inner = self.inner.force_write();
        let Some(window) = inner.windows.remove(&id) else {
            return;
        };
        inner.stale_window_ids.insert(id, window.pid);
        inner.event_queue.push_back(Event::WindowDestroyed {
            window_id: id,
            source: DestroySource::SpaceNotification,
        });
        inner.event_queue.push_back(Event::WindowDestroyed {
            window_id: id,
            source: DestroySource::Accessibility {
                element: Some(mock_element(id, window.ax_generation)),
            },
        });
    }

    pub fn os_settle_window_list(&self) {
        self.inner.force_write().stale_window_ids.clear();
    }

    /// Moves a window to `workspace_id` the way an app that rebuilds its AX
    /// element on a display change reports it. The window server keeps the
    /// window ID ordered in on the new space, but every `Window` handle created
    /// before the move fails `role()`. The app's window list returns a fresh
    /// handle, and only the SLS space notification arrives for the old space.
    pub fn os_transfer_window(&self, id: WinID, workspace_id: WorkspaceId) {
        let mut inner = self.inner.force_write();
        let Some(window) = inner.windows.get_mut(&id) else {
            return;
        };
        window.workspace_id = workspace_id;
        window.ax_generation += 1;
        inner.event_queue.push_back(Event::WindowDestroyed {
            window_id: id,
            source: DestroySource::SpaceNotification,
        });
    }

    /// Like [`Self::os_transfer_window`], but the app lists the fresh element
    /// only once [`Self::os_list_window`] is called.
    pub fn os_transfer_window_late(&self, id: WinID, workspace_id: WorkspaceId) {
        self.os_transfer_window(id, workspace_id);
        if let Some(window) = self.inner.force_write().windows.get_mut(&id) {
            window.ax.unlisted = true;
        }
    }

    pub fn os_list_window(&self, id: WinID) {
        if let Some(window) = self.inner.force_write().windows.get_mut(&id) {
            window.ax.unlisted = false;
        }
    }

    /// Repeats the SLS space notification for a window that left a space.
    pub fn os_repeat_space_destroy(&self, id: WinID) {
        self.inner
            .force_write()
            .event_queue
            .push_back(Event::WindowDestroyed {
                window_id: id,
                source: DestroySource::SpaceNotification,
            });
    }

    /// Tears down the AX element a transferred window had before the app
    /// replaced it.
    pub fn os_tear_down_replaced_element(&self, id: WinID) {
        let mut inner = self.inner.force_write();
        let Some(generation) = inner.windows.get(&id).map(|w| w.ax_generation) else {
            return;
        };
        inner.event_queue.push_back(Event::WindowDestroyed {
            window_id: id,
            source: DestroySource::Accessibility {
                element: Some(mock_element(id, generation - 1)),
            },
        });
    }

    /// Makes a window disappear with no notification at all, modelling a
    /// destroy event that never arrived — a lost notification, or a window
    /// closed while paneru was not running.
    pub fn os_vanish_window(&self, id: WinID) {
        let mut inner = self.inner.force_write();
        inner.windows.remove(&id);
        inner.unordered_windows.insert(id);
    }

    /// Shows the Dock as `frame`, without telling the engine.
    pub fn os_set_dock_frame(&self, frame: Option<crate::manager::DockFrame>) {
        self.inner.force_write().dock_frame = frame;
    }

    /// Sets the live system menu bar height reported for `display_id`, without
    /// telling the engine.
    pub fn os_set_display_menubar_height(&self, display_id: u32, height: i32) {
        self.inner
            .force_write()
            .display_menubar_heights
            .insert(display_id, height);
    }

    /// Leaves the next `reads` role reads of a window unanswered.
    pub fn os_leave_role_reads_unanswered(&self, id: WinID, reads: u32) {
        self.inner
            .force_write()
            .unanswered_role_reads
            .insert(id, reads);
    }

    pub fn os_lock_screen(&self, locked: bool) {
        let mut inner = self.inner.force_write();
        inner.os.screen_locked = locked;
        inner.os.screen_locked_fresh = None;
    }

    /// Overrides only `screen_locked_fresh()` without changing the cached
    /// `screen_locked()` value, modelling a stale cache after sleep/wake.
    pub fn os_set_screen_locked_fresh(&self, locked: bool) {
        self.inner.force_write().os.screen_locked_fresh = Some(locked);
    }

    pub fn os_set_accessibility_trusted(&self, trusted: bool) {
        self.inner.force_write().os.accessibility_trusted = trusted;
    }

    pub fn wm_calls(&self) -> MockWmCalls {
        self.inner.force_read().wm_calls
    }

    pub fn reset_wm_calls(&self) {
        self.inner.force_write().wm_calls = MockWmCalls::default();
    }

    pub fn take_dim_calls(&self) -> Vec<Vec<(WinID, f32)>> {
        std::mem::take(&mut self.inner.force_write().dim_calls)
    }

    pub fn clear_dim_calls(&self) {
        self.inner.force_write().dim_calls.clear();
    }

    pub fn set_floating_overlay_window_ids(&self, ids: Vec<WinID>) {
        self.inner.force_write().floating_overlay_ids = ids;
    }

    pub fn poll_frame_calls(&self, id: WinID) -> usize {
        self.inner
            .force_read()
            .windows
            .get(&id)
            .map_or(0, |w| w.poll_frame_calls)
    }

    pub fn place_calls(&self, id: WinID) -> usize {
        self.inner
            .force_read()
            .windows
            .get(&id)
            .map_or(0, |w| w.place_calls)
    }

    /// Runs `hook` once with the mock state and requested timeout the next time
    /// `wait_window_writes_landed` observes writes still in flight.
    pub fn on_next_wait_writes_landed(
        &self,
        hook: impl FnOnce(&MockState, Duration) + Send + Sync + 'static,
    ) {
        self.inner.force_write().on_wait_writes_landed = Some(Box::new(hook));
    }

    // --- Interaction Helpers ---

    /// The window on top at `point`, as the window server would name it in
    /// a press event.
    pub fn window_at(&self, point: Origin) -> Option<WinID> {
        top_window_at(&self.inner.force_read(), point)
    }

    pub fn simulate_click(&self, point: Origin) {
        let mut inner = self.inner.force_write();
        let point = CGPoint::new(point.x.into(), point.y.into());
        let window_id = top_window_at(&inner, origin_from(point));
        inner.event_queue.push_back(Event::MouseDown {
            point,
            modifiers: Modifiers::empty(),
            button: MouseButton::Left,
            window_id,
            clicks: 1,
            hold: None,
        });
        inner.event_queue.push_back(Event::MouseUp {
            point,
            modifiers: Modifiers::empty(),
            button: MouseButton::Left,
        });
    }

    /// Presses `point` twice in a row, as a double-click does.
    pub fn simulate_double_click(&self, point: Origin) {
        let mut inner = self.inner.force_write();
        let point = CGPoint::new(point.x.into(), point.y.into());
        let window_id = top_window_at(&inner, origin_from(point));
        for clicks in 1..=2 {
            inner.event_queue.push_back(Event::MouseDown {
                point,
                modifiers: Modifiers::empty(),
                button: MouseButton::Left,
                window_id,
                clicks,
                hold: None,
            });
            inner.event_queue.push_back(Event::MouseUp {
                point,
                modifiers: Modifiers::empty(),
                button: MouseButton::Left,
            });
        }
    }

    /// Makes the next `failures` native membership reads of `space` fail.
    pub fn fail_membership_reads(&self, space: WorkspaceId, failures: u16) {
        self.inner
            .force_write()
            .membership_failures
            .insert(space, failures);
    }

    /// How many native membership reads of `space` the engine made.
    pub fn membership_reads(&self, space: WorkspaceId) -> usize {
        self.inner
            .force_read()
            .membership_reads
            .get(&space)
            .copied()
            .unwrap_or(0)
    }

    /// How many times the engine asked app `pid` for its AX window list.
    pub fn window_list_reads(&self, pid: Pid) -> usize {
        self.inner
            .force_read()
            .window_list_reads
            .get(&pid)
            .copied()
            .unwrap_or(0)
    }

    /// How many times the engine asked app `pid` for its focused window.
    pub fn focused_window_reads(&self, pid: Pid) -> usize {
        self.inner
            .force_read()
            .focused_window_reads
            .get(&pid)
            .copied()
            .unwrap_or(0)
    }

    /// How many times the engine asked app `pid` for its focused window ID
    /// (via `focused_window_id` or `ask_focused_window_id`).
    pub fn focused_window_id_reads(&self, pid: Pid) -> usize {
        self.inner
            .force_read()
            .focused_window_id_reads
            .get(&pid)
            .copied()
            .unwrap_or(0)
    }

    /// How many times the engine tried to register app `pid`'s observers.
    pub fn observe_calls(&self, pid: Pid) -> usize {
        self.inner
            .force_read()
            .observe_calls
            .get(&pid)
            .copied()
            .unwrap_or(0)
    }

    /// Sets whether the window server sees the left mouse button down. Only
    /// the button state changes: no mouse event is sent.
    pub fn set_left_button_down(&self, down: bool) {
        self.inner.force_write().os.left_button_down = down;
    }

    pub fn cursor_position(&self) -> IVec2 {
        self.inner.force_read().cursor_position
    }

    /// Takes the presses the engine posted since the last call.
    pub fn take_posted_presses(&self) -> Vec<(SlicePress, CGPoint)> {
        std::mem::take(&mut self.inner.force_write().posted_presses)
    }

    pub fn take_cancelled_presses(&self) -> Vec<u32> {
        std::mem::take(&mut self.inner.force_write().cancelled_presses)
    }

    pub fn focused_desktop(&self) -> Option<IRect> {
        self.inner.force_read().focused_desktop
    }

    /// Makes macOS ignore every later desktop focus: the request still
    /// returns success, but the active display stays where it is.
    pub fn ignore_desktop_focus(&self) {
        self.inner.force_write().behavior.ignores_desktop_focus = true;
    }

    // --- Mock Factory Methods ---

    fn mock_resize(&self, id: WinID, ax_generation: u32, size: Size) {
        mock_resize(&self.inner, id, ax_generation, size);
    }

    fn mock_reposition(&self, id: WinID, ax_generation: u32, origin: Origin) {
        mock_reposition(&self.inner, id, ax_generation, origin);
    }

    /// Sends the window writes of `pid`'s windows created from now on
    /// through the engine's per-app writers.
    pub fn queue_writes(&self, pid: Pid) {
        self.update_app(pid, |app| app.writes.queued = true);
    }

    /// Makes `pid`'s windows created from now on remember the frame they were
    /// asked for. See [`MockAppWrites::tracked`].
    pub fn track_writes(&self, pid: Pid) {
        self.update_app(pid, |app| app.writes.tracked = true);
    }

    /// Makes each queued write to `pid`'s windows take `delay`.
    pub fn set_write_delay(&self, pid: Pid, delay: std::time::Duration) {
        self.update_app(pid, |app| app.write_delay = delay);
    }

    /// Makes each `sink.finish()` for `pid` take `delay`.
    pub fn set_finish_delay(&self, pid: Pid, delay: std::time::Duration) {
        self.update_app(pid, |app| app.finish_delay = delay);
    }

    /// How many times `sink.finish()` completed for `pid`.
    pub fn sink_finish_count(&self, pid: Pid) -> usize {
        self.inner
            .force_read()
            .sink_finishes
            .get(&pid)
            .copied()
            .unwrap_or(0)
    }

    /// Makes reads of `pid`'s window frames and focused window wait while
    /// its writes are held, like an app too busy to answer either.
    pub fn hold_reads_with_writes(&self, pid: Pid) {
        self.update_app(pid, |app| app.writes.reads_wait_on_hold = true);
    }

    /// Waits while `pid` is held, if its reads wait on holds.
    fn read_waits(&self, pid: Pid) {
        let waits = self
            .inner
            .force_read()
            .apps
            .get(&pid)
            .is_some_and(|app| app.writes.reads_wait_on_hold);
        if waits {
            self.holds.wait_while_held(pid);
        }
    }

    /// Makes `pid`'s writer hang inside its next write until released.
    pub fn hold_writes(&self, pid: Pid) {
        self.holds
            .held
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .entry(pid)
            .or_insert(false);
    }

    /// Waits up to `timeout` for a call to held app `pid` to enter its hold.
    pub fn wait_until_stuck(&self, pid: Pid, timeout: Duration) -> bool {
        let held = self
            .holds
            .held
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let (held, _) = self
            .holds
            .stuck
            .wait_timeout_while(held, timeout, |held| {
                held.get(&pid).is_some_and(|stuck| !*stuck)
            })
            .unwrap_or_else(PoisonError::into_inner);
        held.get(&pid).copied().unwrap_or(false)
    }

    pub fn release_writes(&self, pid: Pid) {
        self.holds
            .held
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&pid);
        self.holds.stuck.notify_all();
        self.holds.released.notify_all();
    }

    fn focused_window_id_of(&self, pid: Pid) -> crate::errors::Result<WinID> {
        let mut inner = self.inner.force_write();
        *inner.focused_window_id_reads.entry(pid).or_default() += 1;
        inner
            .apps
            .get(&pid)
            .and_then(|a| a.focused_window_id)
            .ok_or(Error::InvalidWindow)
    }

    /// How many times the engine started a frame read or a flush while a
    /// queued write had yet to land, each of which waits on an app's writer.
    pub fn engine_waits(&self) -> usize {
        self.engine_waits.load(Ordering::Relaxed)
    }

    /// Asks every writer whose pid is not in `keep_open` to finish its sink
    /// once queued work drains.
    pub fn finish_sinks_except(&self, keep_open: &[Pid]) {
        self.writers.finish_sinks_except(keep_open);
    }

    /// Waits up to `timeout` for every queued and in-flight write to land.
    pub fn wait_writes_landed(&self, timeout: std::time::Duration) -> bool {
        self.writers.wait_writes_landed(timeout)
    }

    /// Waits up to `timeout` for every queued write to land.
    pub fn flush_writes(&self, timeout: std::time::Duration) -> bool {
        self.writers.flush(timeout)
    }

    /// Drops every write that has not reached its app yet.
    pub fn cancel_writes(&self) {
        self.writers.cancel();
    }

    /// Discards queued writes and finishes active writer sinks within `timeout`.
    pub fn abort_writes(&self, timeout: std::time::Duration) -> bool {
        self.writers.abort_and_finish(timeout)
    }

    /// Reads where the window server shows windows, which is where their
    /// apps last put them, unless it shows them late.
    pub fn shown_frames(&self) -> impl Fn(&[WinID]) -> Vec<(WinID, IRect)> + use<> {
        let inner = self.inner.clone();
        move |ids| {
            let inner = inner.force_read();
            ids.iter()
                .filter_map(|id| {
                    let frame = inner
                        .shown_late
                        .get(id)
                        .or(inner.windows.get(id).map(|window| &window.frame))?;
                    Some((*id, *frame))
                })
                .collect()
        }
    }

    /// Makes the window server keep showing window `id` where it is now
    /// until [`Self::show_now`], whatever moves its app takes.
    pub fn show_late(&self, id: WinID) {
        let mut inner = self.inner.force_write();
        let frame = inner.windows[&id].frame;
        inner.shown_late.insert(id, frame);
    }

    /// Makes the window server keep showing window `id` at `frame` until
    /// [`Self::show_now`], whatever frame its app has taken.
    pub fn show_at(&self, id: WinID, frame: IRect) {
        self.inner.force_write().shown_late.insert(id, frame);
    }

    pub fn show_now(&self, id: WinID) {
        self.inner.force_write().shown_late.remove(&id);
    }

    /// The frame window `id` has as far as its app is concerned, which can
    /// lag the frame the engine asked for.
    pub fn ax_frame(&self, id: WinID) -> IRect {
        self.inner.force_read().windows[&id].frame
    }

    /// The native Space display `id` shows.
    pub fn shown_space(&self, id: u32) -> WorkspaceId {
        self.inner.force_read().displays[&id].workspaces[0]
    }

    /// Every native Space of display `id`, the shown one first.
    pub fn spaces_on(&self, id: u32) -> Vec<WorkspaceId> {
        self.inner.force_read().displays[&id].workspaces.clone()
    }

    /// The Space the window server has window `id` in.
    pub fn space_of(&self, id: WinID) -> WorkspaceId {
        self.inner.force_read().windows[&id].workspace_id
    }

    /// Upper bound on how long a held writer blocks before releasing.
    pub const fn write_hold_limit() -> Duration {
        WriteHolds::LIMIT
    }

    pub fn create_window(&self, id: WinID) -> Window {
        let (ax_generation, engine_writes) = {
            let inner = self.inner.force_read();
            let ax_generation = inner.windows.get(&id).map_or(0, |w| w.ax_generation);
            let engine_writes = inner.windows.get(&id).and_then(|w| {
                let writes = &inner.apps.get(&w.pid)?.writes;
                (writes.queued || writes.tracked).then(|| (w.pid, writes.queued.then_some(w.pid)))
            });
            (ax_generation, engine_writes)
        };
        let writes = match engine_writes {
            Some((pid, queue)) => FakeWindowWrites::Engine {
                pid,
                queue,
                writes: Mutex::new(
                    FrameWrites::new(self.writers.clone()).starting_at(self.ax_frame(id)),
                ),
            },
            None => FakeWindowWrites::Inline,
        };
        Window::new(Box::new(FakeWindow {
            state: self.clone(),
            id,
            ax_generation,
            writes,
            cached_role: OnceLock::new(),
            cached_subrole: OnceLock::new(),
            cached_above: Mutex::new(None),
        }))
    }

    pub fn create_application(&self, pid: Pid) -> Application {
        let name = self
            .inner
            .force_read()
            .apps
            .get(&pid)
            .map(|a| a.name.clone())
            .unwrap();
        Application::new(Box::new(FakeApplication {
            state: self.clone(),
            pid,
            name,
        }))
    }

    pub fn create_window_manager(&self) -> FakeWindowManager {
        FakeWindowManager {
            state: self.clone(),
        }
    }

    pub fn create_process(&self, pid: Pid) -> FakeProcess {
        let (name, bundle_id) = {
            let inner = self.inner.force_read();
            let app = inner.apps.get(&pid).unwrap();
            (app.name.clone(), app.bundle_id.clone())
        };
        FakeProcess {
            state: self.clone(),
            pid,
            name,
            bundle_id,
        }
    }
}

enum FakeWindowWrites {
    Inline,
    Engine {
        pid: Pid,
        queue: Option<Pid>,
        writes: Mutex<FrameWrites<MockApp>>,
    },
}

struct FakeWindow {
    state: MockState,
    id: WinID,
    ax_generation: u32,
    writes: FakeWindowWrites,
    cached_role: OnceLock<String>,
    cached_subrole: OnceLock<String>,
    cached_above: Mutex<Option<bool>>,
}

impl FakeWindow {
    fn write_target(&self) -> (WinID, u32, Margins) {
        (
            self.id,
            self.ax_generation,
            fill_margins(&self.state.inner, self.id),
        )
    }

    fn read_above_ordinary(&self) -> bool {
        self.state
            .inner
            .force_read()
            .windows
            .get(&self.id)
            .is_some_and(|w| w.traits.above_ordinary)
    }
}

impl WindowApi for FakeWindow {
    fn id(&self) -> WinID {
        self.id
    }

    fn frame(&self) -> IRect {
        match &self.writes {
            FakeWindowWrites::Inline => {
                let margins = fill_margins(&self.state.inner, self.id);
                self.state
                    .inner
                    .force_read()
                    .windows
                    .get(&self.id)
                    .map(|w| margins.tracked(w.frame))
                    .unwrap_or_default()
            }
            FakeWindowWrites::Engine { writes, .. } => lock(writes).frame(),
        }
    }

    fn element(&self) -> Option<CFRetained<AXUIWrapper>> {
        Some(mock_element(self.id, self.ax_generation))
    }

    fn title(&self) -> Result<String> {
        Ok(self
            .state
            .inner
            .force_read()
            .windows
            .get(&self.id)
            .map(|w| w.title.clone())
            .unwrap_or_default())
    }

    fn invalidate_title(&self) {}

    fn identifier(&self) -> Result<String> {
        Ok(self
            .state
            .inner
            .force_read()
            .windows
            .get(&self.id)
            .map(|w| w.identifier.clone())
            .unwrap_or_default())
    }

    fn role(&self) -> Result<String> {
        if let Some(role) = self.cached_role.get() {
            return Ok(role.clone());
        }
        let role = self
            .state
            .inner
            .force_read()
            .windows
            .get(&self.id)
            .filter(|w| w.ax_generation == self.ax_generation)
            .map(|w| w.role.clone())
            .ok_or_else(|| Error::Generic(format!("window {} not found", self.id)))?;
        if role != accessibility_sys::kAXUnknownRole {
            let _ = self.cached_role.set(role.clone());
        }
        Ok(role)
    }

    fn subrole(&self) -> Result<String> {
        if let Some(subrole) = self.cached_subrole.get() {
            return Ok(subrole.clone());
        }
        let subrole = self
            .state
            .inner
            .force_read()
            .windows
            .get(&self.id)
            .map(|w| w.subrole.clone())
            .filter(|subrole| !subrole.is_empty())
            .ok_or_else(|| Error::Generic(format!("window {} has no subrole", self.id)))?;
        if subrole != accessibility_sys::kAXUnknownSubrole {
            let _ = self.cached_subrole.set(subrole.clone());
        }
        Ok(subrole)
    }

    fn read_role(&self) -> Result<String> {
        if let Some(left) = self
            .state
            .inner
            .force_write()
            .unanswered_role_reads
            .get_mut(&self.id)
            && *left > 0
        {
            *left -= 1;
            return Err(Error::CannotComplete(format!("window {} role", self.id)));
        }
        let inner = self.state.inner.force_read();
        let busy = inner
            .windows
            .get(&self.id)
            .and_then(|window| inner.apps.get(&window.pid))
            .is_some_and(|app| app.ax.busy);
        if busy {
            return Err(Error::CannotComplete(format!("window {} role", self.id)));
        }
        if inner.os.screen_locked {
            return Err(Error::InvalidUIElement(format!(
                "window {} role: invalid element while locked",
                self.id
            )));
        }
        inner
            .windows
            .get(&self.id)
            .filter(|window| window.ax_generation == self.ax_generation)
            .map(|window| window.role.clone())
            .ok_or_else(|| Error::InvalidUIElement(format!("window {} not found", self.id)))
    }

    fn is_minimized(&self) -> bool {
        self.state
            .inner
            .force_write()
            .windows
            .get_mut(&self.id)
            .is_some_and(|w| {
                if w.minimized_read_failures > 0 {
                    w.minimized_read_failures -= 1;
                    return false;
                }
                w.minimized
            })
    }

    fn unminimize(&self) -> Result<()> {
        let held = self
            .state
            .inner
            .force_read()
            .held_deminimize
            .contains(&self.id);
        if !held {
            self.state.os_minimize_window(self.id, false);
        }
        Ok(())
    }

    fn is_full_screen(&self) -> bool {
        self.state
            .inner
            .force_read()
            .windows
            .get(&self.id)
            .is_some_and(|w| w.is_full_screen)
    }

    fn has_full_screen_button(&self) -> bool {
        !self
            .state
            .inner
            .force_read()
            .windows
            .get(&self.id)
            .is_some_and(|w| w.traits.no_full_screen_button)
    }

    fn is_resizable(&self) -> bool {
        !self
            .state
            .inner
            .force_read()
            .windows
            .get(&self.id)
            .is_some_and(|w| w.traits.fixed_size && !w.is_full_screen)
    }

    fn is_mounted_disk_image(&self) -> bool {
        self.state
            .inner
            .force_read()
            .windows
            .get(&self.id)
            .is_some_and(|w| w.quirks.mounted_disk_image)
    }

    fn is_above_ordinary_windows(&self) -> bool {
        *self
            .cached_above
            .lock()
            .unwrap()
            .get_or_insert_with(|| self.read_above_ordinary())
    }

    fn refresh_above_ordinary_windows(&self) -> bool {
        let above = self.read_above_ordinary();
        *self.cached_above.lock().unwrap() = Some(above);
        above
    }

    fn reposition(&mut self, origin: Origin) {
        match &self.writes {
            FakeWindowWrites::Inline => {
                let margins = fill_margins(&self.state.inner, self.id);
                self.state
                    .mock_reposition(self.id, self.ax_generation, origin + margins.min);
            }
            FakeWindowWrites::Engine { queue, writes, .. } => {
                lock(writes).reposition(*queue, || self.write_target(), origin);
            }
        }
    }

    fn resize(&mut self, size: Size) {
        match &self.writes {
            FakeWindowWrites::Inline => {
                let margins = fill_margins(&self.state.inner, self.id);
                self.state.mock_resize(
                    self.id,
                    self.ax_generation,
                    size - margins.min - margins.max,
                );
            }
            FakeWindowWrites::Engine { queue, writes, .. } => {
                lock(writes).resize(*queue, || self.write_target(), size);
            }
        }
    }

    fn place(&mut self, frame: IRect) {
        if let Some(w) = self.state.inner.force_write().windows.get_mut(&self.id) {
            w.place_calls += 1;
        }
        match &self.writes {
            FakeWindowWrites::Inline => {
                let frame = fill_margins(&self.state.inner, self.id).shown(frame);
                self.state
                    .mock_resize(self.id, self.ax_generation, frame.size());
                self.state
                    .mock_reposition(self.id, self.ax_generation, frame.min);
                self.state
                    .mock_resize(self.id, self.ax_generation, frame.size());
            }
            FakeWindowWrites::Engine { queue, writes, .. } => {
                lock(writes).place(*queue, || self.write_target(), frame);
            }
        }
    }

    fn place_moved_first(&mut self, frame: IRect) {
        match &self.writes {
            FakeWindowWrites::Inline => {
                let frame = fill_margins(&self.state.inner, self.id).shown(frame);
                self.state
                    .mock_reposition(self.id, self.ax_generation, frame.min);
                self.state
                    .mock_resize(self.id, self.ax_generation, frame.size());
            }
            FakeWindowWrites::Engine { queue, writes, .. } => {
                lock(writes).place_moved_first(*queue, || self.write_target(), frame);
            }
        }
    }

    fn update_frame(&mut self) -> Result<IRect> {
        let margins = fill_margins(&self.state.inner, self.id);
        match &self.writes {
            FakeWindowWrites::Inline => {
                mock_read_frame(&self.state.inner, self.id, self.ax_generation)
                    .map(|frame| margins.tracked(frame))
            }
            FakeWindowWrites::Engine {
                pid, queue, writes, ..
            } => {
                let mut writes = lock(writes);
                if writes.write_pending(*queue) {
                    self.state.engine_waits.fetch_add(1, Ordering::Relaxed);
                }
                writes.update_frame(*queue, || {
                    self.state.read_waits(*pid);
                    mock_read_frame(&self.state.inner, self.id, self.ax_generation)
                        .map(|frame| margins.tracked(frame))
                })
            }
        }
    }

    fn poll_frame(&mut self, fresh: bool) -> Poll<Result<IRect>> {
        if let Some(w) = self.state.inner.force_write().windows.get_mut(&self.id) {
            w.poll_frame_calls += 1;
        }
        let margins = fill_margins(&self.state.inner, self.id);
        match &self.writes {
            FakeWindowWrites::Inline => Poll::Ready(
                mock_read_frame(&self.state.inner, self.id, self.ax_generation)
                    .map(|frame| margins.tracked(frame)),
            ),
            FakeWindowWrites::Engine {
                pid, queue, writes, ..
            } => {
                let s = self.state.clone();
                let id = self.id;
                let pid = *pid;
                let ax_generation = self.ax_generation;
                lock(writes).poll_frame(*queue, fresh, move || {
                    s.read_waits(pid);
                    mock_read_frame(&s.inner, id, ax_generation).map(|frame| margins.tracked(frame))
                })
            }
        }
    }

    fn write_pending(&self) -> bool {
        match &self.writes {
            FakeWindowWrites::Inline => false,
            FakeWindowWrites::Engine { queue, writes, .. } => lock(writes).write_pending(*queue),
        }
    }

    fn adopt_origin(&mut self) {
        if let FakeWindowWrites::Engine { writes, .. } = &self.writes {
            lock(writes).adopt_origin();
        }
    }

    fn adopt_size(&mut self) {
        if let FakeWindowWrites::Engine { writes, .. } = &self.writes {
            lock(writes).adopt_size();
        }
    }

    fn deactivate_window(&self, _psn: ProcessSerialNumber) {
        self.state
            .inner
            .force_write()
            .focus_ops
            .push(MockFocusOp::Deactivate(self.id));
    }

    fn focus_without_raise(&self, _psn: ProcessSerialNumber, activate: bool) {
        self.state
            .inner
            .force_write()
            .focus_ops
            .push(MockFocusOp::FocusWithoutRaise {
                id: self.id,
                activate,
            });
        self.state.set_focused_window(self.id);
    }

    fn focus_with_raise(&self, _psn: ProcessSerialNumber) {
        self.state
            .inner
            .force_write()
            .focus_ops
            .push(MockFocusOp::FocusWithRaise(self.id));
        match &self.writes {
            FakeWindowWrites::Inline => {
                if !self.state.inner.force_read().behavior.lags {
                    self.state.raise_window(self.id);
                }
                self.state.focus_window(self.id);
            }
            FakeWindowWrites::Engine { queue, writes, .. } => {
                self.state.focus_window(self.id);
                if !self.state.inner.force_read().behavior.lags {
                    lock(writes).raise(*queue, self.write_target());
                }
            }
        }
    }

    fn raise_without_focus(&self) {
        self.state.raise_without_focus(self.id);
    }

    fn pid(&self) -> Result<Pid> {
        self.state
            .inner
            .force_read()
            .windows
            .get(&self.id)
            .map(|w| w.pid)
            .ok_or(Error::InvalidWindow)
    }

    fn set_padding(&mut self, padding: WindowPadding) {
        if let Some(window) = self.state.inner.force_write().windows.get_mut(&self.id) {
            match padding {
                WindowPadding::Horizontal(padding) => window.padding_set.0 = Some(padding),
                WindowPadding::Vertical(padding) => window.padding_set.1 = Some(padding),
            }
        }
    }

    fn horizontal_padding(&self) -> i32 {
        self.state
            .inner
            .force_read()
            .windows
            .get(&self.id)
            .map(|w| w.horizontal_padding)
            .unwrap_or_default()
    }

    fn vertical_padding(&self) -> i32 {
        self.state
            .inner
            .force_read()
            .windows
            .get(&self.id)
            .map(|w| w.vertical_padding)
            .unwrap_or_default()
    }

    fn margins(&self) -> Margins {
        self.state
            .inner
            .force_read()
            .windows
            .get(&self.id)
            .map(|w| {
                w.fill.map_or_else(
                    || Margins::padding(IVec2::new(w.horizontal_padding, w.vertical_padding)),
                    Margins::filling,
                )
            })
            .unwrap_or_default()
    }

    fn set_fill(&mut self, fill: Option<Margins>) {
        match &self.writes {
            FakeWindowWrites::Inline => {
                if let Some(window) = self.state.inner.force_write().windows.get_mut(&self.id) {
                    window.fill = fill;
                }
            }
            FakeWindowWrites::Engine { writes, .. } => {
                let old = fill_margins(&self.state.inner, self.id);
                if let Some(window) = self.state.inner.force_write().windows.get_mut(&self.id) {
                    window.fill = fill;
                }
                let new = fill_margins(&self.state.inner, self.id);
                lock(writes).rebase(old.min - new.min, (new.min + new.max) - (old.min + old.max));
            }
        }
    }

    fn fill(&self) -> Option<Margins> {
        self.state
            .inner
            .force_read()
            .windows
            .get(&self.id)
            .and_then(|w| w.fill)
    }

    fn border_radius(&self) -> Option<f64> {
        self.state
            .inner
            .force_read()
            .windows
            .get(&self.id)
            .and_then(|w| w.border_radius)
    }

    fn top_bar_height(&self) -> Result<Option<i32>> {
        let mut inner = self.state.inner.force_write();
        let window = inner
            .windows
            .get_mut(&self.id)
            .ok_or_else(|| Error::NotFound(format!("window {} is gone", self.id)))?;
        window.top_bar_reads += 1;
        if window.quirks.top_bar_unreadable {
            return Err(Error::Generic(format!("window {} is unreadable", self.id)));
        }
        Ok(window.top_bar_height)
    }

    fn control_at(&self, point: Origin) -> Result<bool> {
        Ok(self
            .state
            .inner
            .force_read()
            .windows
            .get(&self.id)
            .is_some_and(|w| w.controls.iter().any(|control| control.contains(point))))
    }
}

struct FakeApplication {
    state: MockState,
    pid: Pid,
    name: String,
}

impl FakeApplication {
    fn window_ids(&self) -> Vec<WinID> {
        let inner = self.state.inner.force_read();
        if inner.os.screen_locked {
            return Vec::new();
        }
        inner
            .windows
            .values()
            .filter(|w| w.pid == self.pid && !w.ax.unlisted)
            .map(|w| w.id)
            .chain(
                inner
                    .stale_window_ids
                    .iter()
                    .filter(|&(_, &owner)| owner == self.pid)
                    .map(|(&id, _)| id),
            )
            .collect()
    }
}

impl ApplicationApi for FakeApplication {
    fn pid(&self) -> Pid {
        self.pid
    }

    fn psn(&self) -> ProcessSerialNumber {
        self.state
            .inner
            .force_read()
            .apps
            .get(&self.pid)
            .map(|a| a.psn)
            .unwrap()
    }

    fn connection(&self) -> Option<ConnID> {
        self.state
            .inner
            .force_read()
            .apps
            .get(&self.pid)
            .and_then(|a| a.connection)
    }

    fn focused_window_id(&self) -> Result<WinID> {
        self.state.read_waits(self.pid);
        self.state.focused_window_id_of(self.pid)
    }

    fn ask_focused_window_id(&self) -> Answer<Result<WinID>> {
        let queued = self
            .state
            .inner
            .force_read()
            .apps
            .get(&self.pid)
            .is_some_and(|app| app.writes.queued);
        if !queued {
            return Answer::ready(self.state.focused_window_id_of(self.pid));
        }
        let asked = self.state.clone();
        let pid = self.pid;
        let answer = self.state.writers.ask(pid, move || {
            asked.read_waits(pid);
            asked.focused_window_id_of(pid)
        });
        self.state.writers.wait_briefly(pid, &answer);
        answer
    }

    fn focused_window(&self, _config: &Config) -> Option<Window> {
        let focused_id = {
            let mut inner = self.state.inner.force_write();
            *inner.focused_window_reads.entry(self.pid).or_default() += 1;
            let focused_id = inner
                .apps
                .get(&self.pid)
                .and_then(|a| a.focused_window_id)?;
            inner
                .windows
                .get(&focused_id)
                .is_some_and(|w| !w.ax.unanswered)
                .then_some(focused_id)
        }?;
        Some(self.state.create_window(focused_id))
    }

    fn window_list(&self, _config: &Config) -> WindowList {
        let busy = {
            let mut inner = self.state.inner.force_write();
            *inner.window_list_reads.entry(self.pid).or_default() += 1;
            inner.apps.get(&self.pid).is_some_and(|a| a.ax.busy)
        };
        if busy {
            return WindowList {
                windows: Vec::new(),
                complete: false,
            };
        }
        let unanswered = |id| {
            self.state
                .inner
                .force_read()
                .windows
                .get(&id)
                .is_some_and(|w| w.ax.unanswered)
        };
        let rejected = |id| {
            self.state
                .inner
                .force_read()
                .windows
                .get(&id)
                .is_some_and(|w| w.ax.listed_as_dialog)
        };
        let ids: Vec<_> = self
            .window_ids()
            .into_iter()
            .filter(|&id| !rejected(id))
            .collect();
        WindowList {
            complete: !ids.iter().any(|&id| unanswered(id)),
            windows: ids
                .into_iter()
                .filter(|&id| !unanswered(id))
                .map(|id| self.state.create_window(id))
                .collect(),
        }
    }

    fn ax_window_ids(&self) -> Vec<WinID> {
        let background = self.state.inner.force_read().background_tabs.clone();
        self.window_ids()
            .into_iter()
            .filter(|id| !background.contains(id))
            .collect()
    }

    fn observe(&mut self) -> Result<bool> {
        let mut inner = self.state.inner.force_write();
        *inner.observe_calls.entry(self.pid).or_default() += 1;
        if inner
            .apps
            .get(&self.pid)
            .is_some_and(|a| a.ax.observe_error)
        {
            return Err(Error::PermissionDenied("observer refused".to_string()));
        }
        Ok(!inner.apps.get(&self.pid).is_some_and(|a| a.ax.busy))
    }

    fn observe_window(&mut self, _window: &Window) -> Result<bool> {
        Ok(true)
    }

    fn unobserve_window(&mut self, _window: &Window) {}

    fn is_frontmost(&self) -> bool {
        let inner = self.state.inner.force_read();
        let finder = inner.finder.as_ref();
        let pid = finder
            .filter(|finder| finder.input_helper == self.pid)
            .map_or(self.pid, |finder| finder.pid);
        inner.apps.get(&pid).is_some_and(|app| app.is_frontmost)
    }

    fn is_hidden(&self) -> bool {
        self.state
            .inner
            .force_read()
            .apps
            .get(&self.pid)
            .is_some_and(|a| a.is_hidden)
    }

    fn bundle_id(&self) -> Option<String> {
        self.state
            .inner
            .force_read()
            .apps
            .get(&self.pid)
            .map(|a| a.bundle_id.clone())
    }

    fn name(&self) -> &str {
        &self.name
    }
}

pub struct FakeWindowManager {
    state: MockState,
}

impl WindowManagerApi for FakeWindowManager {
    fn new_application(&self, process: &dyn ProcessApi) -> Result<Application> {
        let pid = process.pid();
        let exists = {
            let mut inner = self.state.inner.force_write();
            inner.wm_calls.new_application += 1;
            inner.apps.contains_key(&pid)
        };
        if !exists {
            return Err(Error::InvalidInput(format!("process {pid} exited")));
        }
        Ok(self.state.create_application(pid))
    }

    fn probe_accessibility(&self, pid: Pid) -> Task<bool> {
        let answers = !self
            .state
            .inner
            .force_read()
            .apps
            .get(&pid)
            .is_some_and(|a| a.ax.busy && !a.ax.answers_probes);
        let task = bevy::tasks::AsyncComputeTaskPool::get().spawn(async move { answers });
        while !task.is_finished() {
            std::thread::yield_now();
        }
        task
    }

    fn present_displays(&self) -> Vec<(Display, Vec<WorkspaceId>)> {
        let mut inner = self.state.inner.force_write();
        inner.wm_calls.present_displays += 1;
        inner
            .displays
            .values()
            .map(|d| {
                let identity = inner
                    .display_identities
                    .get(&d.id)
                    .cloned()
                    .unwrap_or_default();
                (
                    Display::new(d.id, d.bounds, TEST_MENUBAR_HEIGHT)
                        .with_uuid(identity.uuid)
                        .with_builtin(identity.is_builtin)
                        .with_name(identity.name)
                        .with_backing_scale(d.backing_scale),
                    d.workspaces.clone(),
                )
            })
            .collect()
    }

    fn active_display_id(&self) -> Result<u32> {
        Ok(self.state.inner.force_read().active_display_id)
    }

    fn active_display_space(&self, id: CGDirectDisplayID) -> Result<WorkspaceId> {
        self.state
            .inner
            .force_read()
            .displays
            .get(&id)
            .and_then(|d| d.workspaces.first().copied())
            .ok_or(Error::InvalidWindow)
    }

    fn is_fullscreen_space(&self, display_id: CGDirectDisplayID) -> bool {
        let inner = self.state.inner.force_read();
        inner
            .displays
            .get(&display_id)
            .and_then(|display| display.workspaces.first())
            .is_some_and(|workspace_id| inner.fullscreen_spaces.contains(workspace_id))
    }

    fn space_is_fullscreen(&self, space_id: WorkspaceId) -> bool {
        self.state
            .inner
            .force_read()
            .fullscreen_spaces
            .contains(&space_id)
    }

    fn warp_mouse(&self, origin: Origin) {
        self.state.inner.force_write().cursor_position = origin;
    }

    fn focus_desktop(&self, bounds: IRect) -> Result<()> {
        let mut inner = self.state.inner.force_write();
        inner.focused_desktop = Some(bounds);
        if inner.behavior.lags {
            // Finder comes to the front, without a window.
            inner.pending_activations.clear();
            inner.bring_finder_to_front();
        }
        let shown = inner
            .displays
            .values()
            .find(|display| display.bounds.contains(bounds.center()))
            .map(|display| display.id);
        if !inner.behavior.ignores_desktop_focus
            && let Some(id) = shown
        {
            inner.active_display_id = id;
            inner.event_queue.push_back(Event::DisplayChanged);
        }
        Ok(())
    }

    fn activate_application(&self, pid: Pid) {
        // The window that the engine focuses next brings its Space.
        self.state
            .inner
            .force_write()
            .focus_ops
            .push(MockFocusOp::ActivateApp(pid));
    }

    fn switch_to_space(&self, space_id: WorkspaceId, bounds: IRect) -> Result<()> {
        let mut inner = self.state.inner.force_write();
        // The engine is in front now, and not one of its apps.
        inner.pending_activations.clear();
        if inner.behavior.lags {
            for app in inner.apps.values_mut() {
                app.is_frontmost = false;
            }
        }
        let display = inner
            .displays
            .values()
            .find(|display| display.bounds.contains(bounds.center()))
            .map(|display| display.id);
        if let Some(id) = display {
            inner.go_to_space(id, space_id);
        }
        Ok(())
    }

    fn finish_space_switch(&self) {}

    fn find_existing_application_windows(
        &self,
        app: &mut Application,
        spaces: &[WorkspaceId],
        config: &Config,
    ) -> Result<ExistingApplicationWindows> {
        let listed = app.window_list(config);
        let inner = self.state.inner.force_read();
        let mut windows = listed
            .windows
            .into_iter()
            .filter(|w| {
                inner
                    .windows
                    .get(&w.id())
                    .is_some_and(|data| spaces.contains(&data.workspace_id))
            })
            .collect::<Vec<_>>();
        windows.sort_unstable_by_key(|w| w.id());
        Ok(ExistingApplicationWindows {
            windows,
            offscreen: vec![],
            complete: listed.complete,
        })
    }

    fn find_window_at_point(&self, at_point: &CGPoint) -> Result<WinID> {
        let point = origin_from(*at_point);
        top_window_at(&self.state.inner.force_read(), point)
            .ok_or(Error::NotFound(format!("no window found at point {point}")))
    }

    fn post_press(&self, press: &SlicePress, point: CGPoint) {
        self.state
            .inner
            .force_write()
            .posted_presses
            .push((*press, point));
    }

    fn cancel_press(&self, press_id: u32) {
        self.state
            .inner
            .force_write()
            .cancelled_presses
            .push(press_id);
    }

    fn windows_in_workspace(&self, workspace_id: WorkspaceId) -> Result<Vec<WinID>> {
        let mut inner = self.state.inner.force_write();
        *inner.membership_reads.entry(workspace_id).or_default() += 1;
        if let Some(failures) = inner.membership_failures.get_mut(&workspace_id)
            && *failures > 0
        {
            *failures -= 1;
            return Err(Error::InvalidWindow);
        }
        let mut windows = inner
            .windows
            .values()
            .filter_map(|w| {
                (w.quirks.on_all_spaces || w.workspace_id == workspace_id).then_some(w.id)
            })
            .collect::<Vec<_>>();
        windows.sort_unstable();
        Ok(windows)
    }

    fn window_ordered_in(&self, window_id: WinID) -> Result<bool> {
        let inner = self.state.inner.force_read();
        Ok(inner.windows.contains_key(&window_id) && !inner.unordered_windows.contains(&window_id))
    }

    fn screen_locked(&self) -> bool {
        self.state.inner.force_read().os.screen_locked
    }

    fn screen_locked_fresh(&self) -> bool {
        let mut inner = self.state.inner.force_write();
        inner.wm_calls.screen_locked_fresh += 1;
        inner
            .os
            .screen_locked_fresh
            .unwrap_or(inner.os.screen_locked)
    }

    fn displays_unsettled(&self) -> bool {
        let mut inner = self.state.inner.force_write();
        inner.wm_calls.displays_unsettled += 1;
        inner.displays.is_empty() || inner.displays.values().any(|d| d.workspaces.is_empty())
    }

    fn accessibility_trusted(&self) -> bool {
        self.state.inner.force_read().os.accessibility_trusted
    }

    fn dock_frame(&self) -> Option<DockFrame> {
        self.state.inner.force_read().dock_frame
    }

    fn display_menubar_height(&self, id: CGDirectDisplayID) -> Option<i32> {
        self.state
            .inner
            .force_read()
            .display_menubar_heights
            .get(&id)
            .copied()
    }

    fn quit(&self) -> Result<()> {
        panic!("FakeWindowManager::quit is not expected in tests")
    }

    fn setup_config_watcher(&self, _path: &Path) -> Result<Box<dyn Watcher>> {
        panic!("FakeWindowManager::setup_config_watcher is not expected in tests")
    }

    fn cursor_position(&self) -> Option<CGPoint> {
        Some(origin_to(self.state.inner.force_read().cursor_position))
    }

    fn left_button_down(&self) -> bool {
        self.state.inner.force_read().os.left_button_down
    }

    fn dim_windows(&self, windows: &[(WinID, f32)]) {
        let mut sorted = windows.to_vec();
        sorted.sort_unstable_by_key(|&(id, _)| id);
        self.state.inner.force_write().dim_calls.push(sorted);
    }

    fn floating_overlay_window_ids(&self) -> Vec<WinID> {
        self.state.inner.force_read().floating_overlay_ids.clone()
    }

    fn windows_on_screen(&self) -> Option<Vec<WinID>> {
        self.state.show_latest_raise();
        let mut inner = self.state.inner.force_write();
        inner.wm_calls.windows_on_screen += 1;
        let mut windows = inner
            .windows
            .iter()
            .filter_map(|(id, window)| window.visible.then_some(id))
            .copied()
            .collect::<Vec<_>>();
        windows.sort_by_key(|id| {
            let raised = inner.raised.iter().position(|raised| raised == id);
            std::cmp::Reverse((raised, std::cmp::Reverse(*id)))
        });
        Some(windows)
    }

    fn all_window_ids(&self) -> Vec<WinID> {
        self.state
            .inner
            .force_read()
            .windows
            .keys()
            .copied()
            .collect()
    }

    fn window_owner(&self, window_id: WinID) -> Option<Pid> {
        let inner = self.state.inner.force_read();
        inner
            .windows
            .get(&window_id)
            .map(|w| w.pid)
            .or_else(|| inner.stale_window_ids.get(&window_id).copied())
    }

    fn finish_window_sinks_except(&self, keep_open: &[Pid]) {
        self.state.finish_sinks_except(keep_open);
    }

    fn wait_window_writes_landed(&self, timeout: Duration) -> bool {
        let hook = if self.state.wait_writes_landed(Duration::ZERO) {
            None
        } else {
            self.state.engine_waits.fetch_add(1, Ordering::Relaxed);
            self.state.inner.force_write().on_wait_writes_landed.take()
        };
        if let Some(hook) = hook {
            hook(&self.state, timeout);
        }
        self.state.wait_writes_landed(timeout)
    }

    fn flush_window_writes(&self, timeout: Duration) -> bool {
        if !self.state.flush_writes(Duration::ZERO) {
            self.state.engine_waits.fetch_add(1, Ordering::Relaxed);
        }
        self.state.flush_writes(timeout)
    }

    fn cancel_window_writes(&self) {
        self.state.cancel_writes();
    }

    fn abort_window_writes(&self, timeout: Duration) -> bool {
        if !timeout.is_zero() && !self.state.abort_writes(Duration::ZERO) {
            self.state.engine_waits.fetch_add(1, Ordering::Relaxed);
        }
        self.state.abort_writes(timeout)
    }
}

pub struct FakeProcess {
    state: MockState,
    pid: Pid,
    name: String,
    bundle_id: String,
}

impl FakeProcess {
    fn is_regular(&self) -> bool {
        self.state
            .inner
            .force_read()
            .apps
            .get(&self.pid)
            .is_some_and(|a| a.regular)
    }
}

impl ProcessApi for FakeProcess {
    fn is_observable(&mut self) -> bool {
        self.is_regular()
    }

    fn name(&self) -> &str {
        &self.name
    }

    fn pid(&self) -> Pid {
        self.pid
    }

    fn psn(&self) -> ProcessSerialNumber {
        self.state
            .inner
            .force_read()
            .apps
            .get(&self.pid)
            .map(|a| a.psn)
            .unwrap()
    }

    fn bundle_id(&self) -> Option<String> {
        Some(self.bundle_id.clone())
    }

    fn ready(&mut self) -> bool {
        self.is_regular()
    }

    fn force_manage(&mut self, _force: bool) {}
}

/// Configurable [`ProcessApi`] test double for launch and adoption tests.
pub struct StubProcess {
    pid: Pid,
    psn: ProcessSerialNumber,
    name: String,
    bundle_id: Box<dyn Fn() -> Option<String> + Send + Sync>,
    is_observable: Box<dyn FnMut() -> bool + Send + Sync>,
    ready: Box<dyn FnMut() -> bool + Send + Sync>,
    force_manage: Box<dyn FnMut(bool) + Send + Sync>,
}

impl StubProcess {
    pub fn new(pid: Pid, name: impl Into<String>) -> Self {
        Self {
            pid,
            psn: ProcessSerialNumber {
                high: 0,
                low: pid.cast_unsigned(),
            },
            name: name.into(),
            bundle_id: Box::new(|| None),
            is_observable: Box::new(|| true),
            ready: Box::new(|| true),
            force_manage: Box::new(|_| {}),
        }
    }

    pub fn with_bundle_id(
        mut self,
        f: impl Fn() -> Option<String> + Send + Sync + 'static,
    ) -> Self {
        self.bundle_id = Box::new(f);
        self
    }

    pub fn with_is_observable(mut self, f: impl FnMut() -> bool + Send + Sync + 'static) -> Self {
        self.is_observable = Box::new(f);
        self
    }

    pub fn with_ready(mut self, f: impl FnMut() -> bool + Send + Sync + 'static) -> Self {
        self.ready = Box::new(f);
        self
    }

    pub fn with_force_manage(mut self, f: impl FnMut(bool) + Send + Sync + 'static) -> Self {
        self.force_manage = Box::new(f);
        self
    }
}

impl ProcessApi for StubProcess {
    fn is_observable(&mut self) -> bool {
        (self.is_observable)()
    }

    fn name(&self) -> &str {
        &self.name
    }

    fn pid(&self) -> Pid {
        self.pid
    }

    fn psn(&self) -> ProcessSerialNumber {
        self.psn
    }

    fn bundle_id(&self) -> Option<String> {
        (self.bundle_id)()
    }

    fn ready(&mut self) -> bool {
        (self.ready)()
    }

    fn force_manage(&mut self, force: bool) {
        (self.force_manage)(force);
    }
}

/// A stand-in AX element: one per window and element generation, equal only
/// to another for the same pair, as `CFEqual` treats real elements.
fn mock_element(id: WinID, generation: u32) -> CFRetained<AXUIWrapper> {
    let number = CFNumber::new_i64(i64::from(id) << 32 | i64::from(generation));
    // SAFETY: `AXUIWrapper` is an opaque `CFType` wrapper, and test code only uses
    // mock elements via `CFEqual` and `CFRetained` ownership (never AX element FFI).
    unsafe { CFRetained::cast_unchecked(number) }
}
