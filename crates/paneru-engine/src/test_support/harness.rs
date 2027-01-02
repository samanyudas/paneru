use std::sync::OnceLock;
use std::time::Duration;

use bevy::ecs::system::SystemState;
use bevy::prelude::*;
use bevy::tasks::{AsyncComputeTaskPool, TaskPoolBuilder};
use bevy::time::TimeUpdateStrategy;
use tracing_subscriber::{EnvFilter, fmt, prelude::*};

use crate::commands::register_commands;
use crate::config::Config;
use crate::ecs::display::DisplayEventsPlugin;
use crate::ecs::drag::DragEventsPlugin;
use crate::ecs::focus::FocusEventsPlugin;
use crate::ecs::layout::{LayoutEventsPlugin, LayoutStrip};
use crate::ecs::mouse::MouseEventsPlugin;
use crate::ecs::pacing::ShownFrames;
use crate::ecs::params::FrameActivity;
use crate::ecs::scroll::ScrollEventsPlugin;
use crate::ecs::state::PaneruState;
use crate::ecs::workspace::WorkspaceEventsPlugin;
use crate::ecs::{
    BProcess, ExistingMarker, FocusFollowsMouse, Initializing, LaunchWindows, MissionControlActive,
    SkipReshuffle, SpawnWindowTrigger, register_systems, register_triggers,
};
use crate::events::Event;
use crate::manager::{Display, Window, WindowManager, WindowManagerApi};
use crate::platform::{Pid, WinID, WorkspaceId};

use super::*;

/// Simulated frame length, chosen to sit just under
/// `LOOP_MAX_TIMEOUT_FRAME_ACTIVE_MS` — the interval `pump_events` actually
/// paces to once a frame is active, which is when the scroll integrator runs.
/// A coarser tick would land above that integrator's step cap and exercise
/// clamped physics production never sees.
const FRAME: Duration = Duration::from_millis(20);

/// Coarser tick used while the engine is idle (`!FrameActivity::mid_frame()` and
/// no pending mock events), staying under Bevy's default 250 ms `max_delta`
/// while avoiding dozens of no-op frames during multi-second settle windows.
const IDLE_FRAME: Duration = Duration::from_millis(200);

/// How much simulated time each command in [`TestHarness::run`] is given to
/// play out.
const COMMAND_WINDOW: Duration = Duration::from_millis(500);

pub struct TestHarness {
    pub app: App,
    pub mock_state: MockState,
    activity: SystemState<FrameActivity<'static, 'static>>,
}

impl TestHarness {
    pub fn new() -> Self {
        Self::with_writer_timing(Duration::from_millis(200), Duration::ZERO)
    }

    pub fn with_writer_timing(idle: Duration, settle: Duration) -> Self {
        let pid = TEST_PROCESS_ID;
        let mut mock_state = MockState::new_with_writer_timing(idle, settle);

        // Setup default display
        mock_state.add_display(
            TEST_DISPLAY_ID,
            IRect::new(0, 0, TEST_DISPLAY_WIDTH, TEST_DISPLAY_HEIGHT),
            vec![TEST_WORKSPACE_ID],
        );

        mock_state.spawn_app(pid, "test", "TestApp");
        Self::start_engine(mock_state, &[pid])
    }

    /// An engine that starts while the apps `pids` already run on `mock_state`.
    fn start_engine(mock_state: MockState, pids: &[Pid]) -> Self {
        let mut app = setup_world();
        let world = app.world_mut();
        for &pid in pids {
            spawn_existing_app(world, &mock_state, pid);
        }
        world.insert_resource(WindowManager(Box::new(mock_state.create_window_manager())));
        world.insert_resource(ShownFrames::inline(mock_state.shown_frames()));
        let activity = SystemState::new(world);

        Self {
            app,
            mock_state,
            activity,
        }
    }

    /// Ends the engine without any cleanup, as a crash does, and starts a new
    /// one on the same apps `pids` and the windows as they are now. Nothing
    /// that the old engine knew carries over, including its config.
    pub fn restart_engine(&mut self, pids: &[Pid], config: Config, session: Option<PaneruState>) {
        let mock_state = self.mock_state.clone();
        // The new engine never hears what macOS told the old one.
        mock_state.drain_events();
        *self = Self::start_engine(mock_state, pids).with_config(config);
        let open = WindowManagerApi::all_window_ids(&self.mock_state.create_window_manager());
        self.existed_at_launch(open);
        if let Some(session) = session {
            self.app.world_mut().insert_resource(session);
        }
    }

    pub fn world(&mut self) -> &mut World {
        self.app.world_mut()
    }

    pub fn with_windows(mut self, count: i32) -> Self {
        let pid = TEST_PROCESS_ID;

        let windows = (0..count)
            .map(|i| {
                let win_id = i as WinID;
                let frame = IRect::new(0, 0, TEST_WINDOW_WIDTH, TEST_WINDOW_HEIGHT);
                self.mock_state
                    .spawn_window(pid, TEST_WORKSPACE_ID, win_id, frame)
            })
            .collect::<Vec<_>>();
        self.existed_at_launch(0..count);
        self.app.world_mut().trigger(SpawnWindowTrigger(windows));

        self
    }

    pub fn with_window<F>(mut self, id: WinID, f: F) -> Self
    where
        F: FnOnce(&mut MockWindowData),
    {
        let pid = TEST_PROCESS_ID;
        let frame = IRect::new(0, 0, TEST_WINDOW_WIDTH, TEST_WINDOW_HEIGHT);
        let window = self
            .mock_state
            .spawn_window(pid, TEST_WORKSPACE_ID, id, frame);
        self.mock_state.update_window(id, f);
        self.existed_at_launch([id]);
        self.app
            .world_mut()
            .trigger(SpawnWindowTrigger(vec![window]));
        self
    }

    /// Marks windows as already open when the engine started, which is what
    /// the `with_*window*` builders model.
    pub fn existed_at_launch(&mut self, ids: impl IntoIterator<Item = WinID>) {
        if let Some(mut launch) = self.app.world_mut().get_resource_mut::<LaunchWindows>() {
            launch.windows.extend(ids);
        }
    }

    pub fn with_workspace_window<F>(mut self, id: WinID, workspace_id: WorkspaceId, f: F) -> Self
    where
        F: FnOnce(&mut MockWindowData),
    {
        let pid = TEST_PROCESS_ID;
        // On the display its workspace is on, as a window of it would be.
        let size = IVec2::new(TEST_WINDOW_WIDTH, TEST_WINDOW_HEIGHT);
        let frame = self
            .mock_state
            .display_bounds_of(workspace_id)
            .map_or(IRect::from_corners(IVec2::ZERO, size), |display| {
                IRect::from_corners(display.min, display.min + size.min(display.size()))
            });
        let window = self.mock_state.spawn_window(pid, workspace_id, id, frame);
        self.mock_state.update_window(id, f);
        self.existed_at_launch([id]);
        self.app
            .world_mut()
            .trigger(SpawnWindowTrigger(vec![window]));
        self
    }

    pub fn with_focused_window(self, id: WinID) -> Self {
        self.mock_state.focus_window(id);
        self
    }

    pub fn with_display(mut self, id: u32, bounds: IRect, workspaces: Vec<WorkspaceId>) -> Self {
        self.mock_state.add_display(id, bounds, workspaces);
        self
    }

    pub fn with_display_scale(self, id: u32, backing_scale: f64) -> Self {
        self.mock_state.set_display_scale(id, backing_scale);
        self
    }

    pub fn with_app<F>(mut self, pid: Pid, bundle_id: &str, name: &str, f: F) -> Self
    where
        F: FnOnce(&mut MockAppData),
    {
        self.add_app(pid, bundle_id, name, f);
        self
    }

    pub fn add_app<F>(&mut self, pid: Pid, bundle_id: &str, name: &str, f: F)
    where
        F: FnOnce(&mut MockAppData),
    {
        self.mock_state.spawn_app(pid, bundle_id, name);
        self.mock_state.update_app(pid, f);

        spawn_existing_app(self.app.world_mut(), &self.mock_state, pid);
    }

    /// Runs Finder, and the process of macOS that shows the input language. See
    /// [`MockState::set_finder`].
    pub fn with_finder(self) -> Self {
        let harness = self
            .with_app(FINDER, "com.apple.finder", "Finder", |app| {
                app.is_frontmost = false;
            })
            .with_app(
                INPUT_HELPER,
                "com.apple.TextInputUI.xpc.CursorUIViewService",
                "CursorUIViewService",
                |app| app.is_frontmost = false,
            );
        harness.mock_state.set_finder(FINDER, INPUT_HELPER);
        harness
    }

    pub fn with_config(mut self, config: Config) -> Self {
        self.app.world_mut().insert_resource(config);
        self
    }

    pub fn with_workspace_popup(self) -> Self {
        self.with_config(
            Config::try_from("[decorations]\nworkspace_popup_status = true\n[bindings]\n")
                .expect("config should parse"),
        )
    }

    pub fn with_state(mut self, state: PaneruState) -> Self {
        self.app.world_mut().insert_resource(state);
        self
    }

    fn is_mid_frame(&mut self) -> bool {
        self.activity
            .get(self.app.world())
            .expect("frame activity")
            .mid_frame()
    }

    /// Tells the engine what the mock platform did. Returns whether it did
    /// anything.
    fn deliver_events(&mut self) -> bool {
        let opened = self.mock_state.open_input_helper();
        let events = self.mock_state.drain_events();
        let any = opened.is_some() || !events.is_empty();
        let world = self.app.world_mut();
        for event in events {
            world.write_message::<Event>(event);
        }
        if let Some(window) = opened {
            world.trigger(SpawnWindowTrigger(vec![window]));
        }
        any
    }

    /// Runs the app for `duration` of simulated time, draining the mock
    /// platform's events each frame just as [`Self::run`] does.
    ///
    /// Waits on a deadline — a grace timer expiring, an animation reaching its
    /// target — have to be expressed in time, not in a frame count: a frame is
    /// [`FRAME`] long, so a bare `for _ in 0..10 { app.update() }` silently
    /// changes how long it waits whenever that constant is retuned.
    ///
    /// While the engine has active frame work or mock events arriving, each
    /// step uses [`FRAME`] so animations and physics match production. Once two
    /// consecutive frames finish idle, remaining time steps in [`IDLE_FRAME`]
    /// chunks (still under Bevy's 250 ms `max_delta`), mirroring how production
    /// `pump_events` backs off when `!FrameActivity::mid_frame()`.
    pub fn advance(&mut self, duration: Duration) {
        const TAIL_FRAMES: u32 = 3;

        let frames = duration.as_millis().div_ceil(FRAME.as_millis());
        let base_step = match *self.app.world().resource::<TimeUpdateStrategy>() {
            TimeUpdateStrategy::ManualDuration(d) => Some(d),
            _ => None,
        };
        // Tests that explicitly override `TimeUpdateStrategy` expect every
        // frame to advance with their configured delta untouched.
        if base_step != Some(FRAME) {
            for _ in 0..frames {
                self.app.update();
                self.deliver_events();
            }
            return;
        }

        let tail = FRAME * TAIL_FRAMES;
        let total_ms = u64::try_from(frames * FRAME.as_millis()).expect("duration fits in u64 ms");
        let mut remaining = Duration::from_millis(total_ms);
        let mut current_step = FRAME;
        let mut idle_streak: u8 = 0;

        while remaining > Duration::ZERO {
            let step = if idle_streak >= 2 {
                remaining
                    .checked_sub(tail)
                    .filter(|excess| !excess.is_zero())
                    .map_or_else(|| remaining.min(FRAME), |excess| excess.min(IDLE_FRAME))
            } else {
                remaining.min(FRAME)
            };
            if current_step != step {
                *self.app.world_mut().resource_mut::<TimeUpdateStrategy>() =
                    TimeUpdateStrategy::ManualDuration(step);
                current_step = step;
            }

            self.app.update();

            let had_events = self.deliver_events();

            remaining = remaining.saturating_sub(step);
            if had_events || self.is_mid_frame() {
                idle_streak = 0;
            } else {
                idle_streak = idle_streak.saturating_add(1);
            }
        }

        if current_step != FRAME {
            *self.app.world_mut().resource_mut::<TimeUpdateStrategy>() =
                TimeUpdateStrategy::ManualDuration(FRAME);
        }
    }

    /// Advances one command window without injecting a synthetic event,
    /// letting initial layout or prior commands settle.
    pub fn settle(&mut self) {
        self.advance(COMMAND_WINDOW);
    }

    /// Runs a single window [`Operation`] command and lets it settle.
    pub fn run_cmd(&mut self, operation: crate::commands::Operation) {
        self.run(vec![window_command(operation)]);
    }

    /// Runs a single [`Event`] and lets it settle for one command window.
    pub fn run_event(&mut self, event: Event) {
        self.run(vec![event]);
    }

    /// Returns the ECS entity for window `id`, panicking if absent.
    pub fn window_entity(&mut self, id: WinID) -> Entity {
        find_window_entity(id, self.world())
    }

    pub fn run(&mut self, commands: Vec<Event>) {
        for command in commands {
            let world = self.app.world_mut();
            let open = world.resource::<crate::ecs::overview::Overview>().is_open();
            // As the event pump does before the engine sees the event.
            for event in crate::ecs::overview::redirect(open, vec![command]) {
                world.write_message::<Event>(event);
            }
            self.advance(COMMAND_WINDOW);
        }
    }
}

fn spawn_existing_app(world: &mut World, mock_state: &MockState, pid: Pid) {
    let process = mock_state.create_process(pid);
    let process_entity = world.spawn(BProcess(Box::new(process))).id();
    let application = mock_state.create_application(pid);
    world.spawn((ExistingMarker, ChildOf(process_entity), application));
}

fn setup_world() -> App {
    static DONE: OnceLock<()> = OnceLock::new();
    DONE.get_or_init(|| {
        _ = tracing_subscriber::registry()
            .with(EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")))
            .with(
                fmt::layer()
                    .with_level(true)
                    .with_line_number(true)
                    .with_file(true)
                    .with_target(true)
                    .with_thread_ids(false)
                    .with_writer(std::io::stderr)
                    .compact(),
            )
            .try_init();

        let _pool = AsyncComputeTaskPool::get_or_init(|| {
            TaskPoolBuilder::new()
                .num_threads(1) // Keep it light for tests
                .build()
        });
        assert!(AsyncComputeTaskPool::try_get().is_some());
    });
    let mut bevy_app = App::new();
    bevy_app
        .add_plugins(MinimalPlugins)
        .add_message::<Event>()
        .insert_resource(SkipReshuffle(false))
        .insert_resource(MissionControlActive(false))
        .insert_resource(FocusFollowsMouse(None))
        .insert_resource(Config::default())
        .insert_resource(Initializing)
        .insert_resource(LaunchWindows::default())
        .add_plugins(MouseEventsPlugin)
        .add_plugins(DragEventsPlugin)
        .add_plugins(crate::ecs::maximize::MaximizePlugin)
        .add_plugins(ScrollEventsPlugin)
        .add_plugins(WorkspaceEventsPlugin)
        .add_plugins(LayoutEventsPlugin)
        .add_plugins(FocusEventsPlugin)
        .add_plugins(DisplayEventsPlugin)
        .add_plugins((register_triggers, register_systems, register_commands));

    bevy_app.insert_resource(TimeUpdateStrategy::ManualDuration(FRAME));

    crate::ecs::run_frame_schedules_inline(&mut bevy_app);

    bevy_app
}

pub fn window_command(operation: crate::commands::Operation) -> Event {
    Event::Command {
        command: crate::commands::Command::Window(operation),
    }
}

pub fn window_frame(world: &mut World, id: WinID) -> IRect {
    world
        .query::<&Window>()
        .iter(world)
        .find(|window| window.id() == id)
        .unwrap_or_else(|| panic!("window {id} not found"))
        .frame()
}

pub fn window_x(world: &mut World, id: WinID) -> i32 {
    window_frame(world, id).min.x
}

pub fn try_find_window_entity(window_id: WinID, world: &mut World) -> Option<Entity> {
    let mut query = world.query::<(&Window, Entity)>();
    query
        .iter(world)
        .find_map(|(w, e)| (w.id() == window_id).then_some(e))
}

pub fn find_window_entity(window_id: WinID, world: &mut World) -> Entity {
    try_find_window_entity(window_id, world)
        .unwrap_or_else(|| panic!("window {window_id} not found"))
}

pub fn focused_window_id(world: &mut World) -> Option<WinID> {
    world
        .query_filtered::<&Window, With<crate::ecs::FocusedMarker>>()
        .iter(world)
        .next()
        .map(|w| w.id())
}

/// The windows of each desktop of display `id`, in the order of its row, and which
/// one is in view while the display shows native Space `shown`. An empty native
/// Space out of view is no desktop.
pub fn desktops_in_row(
    world: &mut World,
    id: u32,
    shown: WorkspaceId,
) -> (Vec<Vec<WinID>>, Option<usize>) {
    use crate::ecs::workspace::row::Row;
    use crate::ecs::{NativeFullscreenMarker, SelectedVirtualMarker};

    let row = world
        .query::<(&Display, &Row)>()
        .iter(world)
        .find(|(display, _)| display.id() == id)
        .map(|(_, row)| row.strips().to_vec())
        .expect("the display has a row");
    let strips = row
        .into_iter()
        .filter(|&strip| world.get::<NativeFullscreenMarker>(strip).is_none())
        .map(|strip| (strip, world.get::<LayoutStrip>(strip).expect("a strip")))
        .collect::<Vec<_>>();
    let is_desktop = |strip: &LayoutStrip| {
        let in_space = strips.iter().filter(|(_, other)| other.id() == strip.id());
        strip.id() == shown || !strip.is_empty() || in_space.count() > 1
    };
    let mut in_view = None;
    let mut desktops = Vec::new();
    for &(entity, strip) in strips.iter().filter(|(_, strip)| is_desktop(strip)) {
        if strip.id() == shown && world.get::<SelectedVirtualMarker>(entity).is_some() {
            let before = in_view.replace(desktops.len());
            assert_eq!(before, None, "one desktop is in view");
        }
        let windows = strip.all_windows().into_iter();
        let id = |window| world.get::<Window>(window).expect("a window").id();
        desktops.push(windows.map(id).collect());
    }
    (desktops, in_view)
}

/// A 1x1 RGBA test image standing in for a captured window photo.
pub fn test_picture() -> crate::ecs::slice_photos::Picture {
    use objc2_core_graphics::{
        CGBitmapContextCreate, CGBitmapContextCreateImage, CGColorSpace, CGImageAlphaInfo,
    };
    let space = CGColorSpace::new_device_rgb();
    // SAFETY: a null buffer asks Core Graphics to allocate its own.
    let context = unsafe {
        CGBitmapContextCreate(
            std::ptr::null_mut(),
            1,
            1,
            8,
            4,
            space.as_deref(),
            CGImageAlphaInfo::PremultipliedLast.0,
        )
    }
    .expect("1x1 bitmap context");
    CGBitmapContextCreateImage(Some(&context))
        .expect("1x1 test CGImage")
        .into()
}

/// A 1x1 test [`Photo`](crate::ecs::slice_photos::Photo) with the given digest.
pub fn test_photo(digest: u64) -> crate::ecs::slice_photos::Photo {
    crate::ecs::slice_photos::Photo {
        digest: crate::ecs::slice_photos::Digest(digest),
        image: test_picture(),
        edge_color: None,
    }
}

/// Verifies core world/strip structural invariants shared across property tests:
/// at most one `FocusedMarker`, no empty columns, no dead or `Unmanaged`
/// entities inside strips, and no entity appearing in more than one column/strip.
///
/// Returns the set of entities present in strips for caller-specific checks.
pub fn check_world_strip_structure(
    world: &mut World,
) -> Result<std::collections::HashSet<Entity>, String> {
    use std::collections::{HashMap, HashSet};

    let live_windows: HashMap<Entity, (WinID, bool)> = world
        .query::<(
            Entity,
            &Window,
            bevy::ecs::query::Has<crate::ecs::Unmanaged>,
        )>()
        .iter(world)
        .map(|(entity, window, unmanaged)| (entity, (window.id(), unmanaged)))
        .collect();
    let focused_count = world
        .query_filtered::<Entity, With<crate::ecs::FocusedMarker>>()
        .iter(world)
        .count();
    if focused_count > 1 {
        return Err(format!("multiple FocusedMarker entities ({focused_count})"));
    }

    let mut seen_across_strips = HashSet::new();
    for strip in world
        .query::<&crate::ecs::layout::LayoutStrip>()
        .iter(world)
    {
        let mut seen_in_strip = HashSet::new();
        for (col_idx, col) in strip.columns().enumerate() {
            let mut empty = true;
            for entity in col.window_iter() {
                empty = false;
                if !seen_in_strip.insert(entity) {
                    return Err(format!(
                        "duplicate entity {entity:?} in strip {}",
                        strip.id()
                    ));
                }
                if !seen_across_strips.insert(entity) {
                    return Err(format!("entity {entity:?} present in multiple strips"));
                }
                let Some((win_id, unmanaged)) = live_windows.get(&entity) else {
                    return Err(format!(
                        "dead entity {entity:?} left in strip {}",
                        strip.id()
                    ));
                };
                if *unmanaged {
                    return Err(format!(
                        "Unmanaged window {win_id} ({entity:?}) still inside strip {}",
                        strip.id()
                    ));
                }
            }
            if empty {
                return Err(format!("empty column {col_idx} in strip {}", strip.id()));
            }
        }
    }
    Ok(seen_across_strips)
}

/// Builds a default `SavedWindow` fixture belonging to `TEST_PROCESS_ID`.
pub fn test_saved_window(window_id: WinID) -> crate::ecs::state::SavedWindow {
    crate::ecs::state::SavedWindow {
        window_id,
        pid: TEST_PROCESS_ID,
        psn: crate::platform::ProcessSerialNumber { high: 1, low: 2 },
        bundle_id: "test".to_string(),
        title: String::new(),
        identifier: String::new(),
        role: "AXWindow".to_string(),
        subrole: "AXStandardWindow".to_string(),
        maximized: None,
        width: None,
    }
}

/// Builds a `SavedWindow` fixture with explicit app identity and title.
pub fn test_saved_window_for(
    window_id: WinID,
    pid: Pid,
    bundle_id: &str,
    title: &str,
) -> crate::ecs::state::SavedWindow {
    crate::ecs::state::SavedWindow {
        window_id,
        pid,
        psn: crate::platform::ProcessSerialNumber { high: 0, low: 1 },
        bundle_id: bundle_id.to_string(),
        title: title.to_string(),
        identifier: "main".to_string(),
        role: "AXWindow".to_string(),
        subrole: "AXStandardWindow".to_string(),
        maximized: None,
        width: None,
    }
}

/// Builds a v2 `PaneruState` fixture with the given displays and workspaces.
pub fn test_saved_state(
    displays: Vec<crate::ecs::state::SavedDisplay>,
    workspaces: Vec<crate::ecs::state::SavedWorkspace>,
) -> PaneruState {
    PaneruState {
        version: 2,
        timestamp: 123_456_789,
        active_display_id: Some(TEST_DISPLAY_ID),
        displays,
        workspaces,
    }
}

/// Runs the exit cleanup directly. Sending `AppExit` through the full
/// schedule also runs the state-saving exit systems, which write the real user
/// state file.
pub fn run_exit_cleanup(world: &mut World) {
    use bevy::app::AppExit;
    use bevy::ecs::system::RunSystemOnce as _;

    world.write_message(AppExit::Success);
    world
        .run_system_once(crate::ecs::systems::cleanup_on_exit)
        .expect("running cleanup_on_exit");
}

/// The share of its display that `window_id` was given.
pub fn width_share(window_id: WinID, world: &mut World) -> f64 {
    let entity = find_window_entity(window_id, world);
    world
        .get::<crate::ecs::WidthRatio>(entity)
        .expect("a share")
        .0
}

#[macro_export]
macro_rules! assert_window_at {
    ($world:expr, $id:expr, $x:expr, $y:expr) => {{
        let mut query = $world.query::<&$crate::manager::Window>();
        let window = query
            .iter($world)
            .find(|w| w.id() == $id)
            .expect("window not found");
        assert_eq!(
            window.frame().min.x,
            $x,
            "window {} x position mismatch",
            $id
        );
        assert_eq!(
            window.frame().min.y,
            $y,
            "window {} y position mismatch",
            $id
        );
    }};
}

#[macro_export]
macro_rules! assert_window_size {
    ($world:expr, $id:expr, $w:expr, $h:expr) => {{
        let mut query = $world.query::<&$crate::manager::Window>();
        let window = query
            .iter($world)
            .find(|w| w.id() == $id)
            .expect("window not found");
        let frame = window.frame();
        assert_eq!(frame.width(), $w, "window {} width mismatch", $id);
        assert_eq!(frame.height(), $h, "window {} height mismatch", $id);
    }};
}

#[macro_export]
macro_rules! assert_focused {
    ($world:expr, $id:expr) => {{
        let mut query = $world.query::<(
            &$crate::manager::Window,
            $crate::bevy::ecs::query::Has<$crate::ecs::FocusedMarker>,
        )>();
        let (_, focused) = query
            .iter($world)
            .find(|(w, _)| w.id() == $id)
            .expect("window not found");
        assert!(focused, "window {} should be focused", $id);
    }};
}

#[macro_export]
macro_rules! assert_on_workspace {
    ($world:expr, $window_id:expr, $workspace_id:expr) => {{
        let entity = $crate::test_support::harness::find_window_entity($window_id, $world);
        let mut query = $world.query::<&$crate::ecs::layout::LayoutStrip>();
        let found = query
            .iter($world)
            .any(|strip| strip.id() == $workspace_id && strip.index_of(entity).is_ok());
        assert!(
            found,
            "window {} should be on workspace {}",
            $window_id, $workspace_id
        );
    }};
}

#[macro_export]
macro_rules! assert_not_on_workspace {
    ($world:expr, $window_id:expr, $workspace_id:expr) => {{
        let entity = $crate::test_support::harness::find_window_entity($window_id, $world);
        let mut query = $world.query::<&$crate::ecs::layout::LayoutStrip>();
        let found = query
            .iter($world)
            .any(|strip| strip.id() == $workspace_id && strip.index_of(entity).is_ok());
        assert!(
            !found,
            "window {} should NOT be on workspace {}",
            $window_id, $workspace_id
        );
    }};
}

/// Creates a bounded-1 reply channel for sending `Event::Apply` in integration
/// tests without requiring `async-channel` as a dev-dependency of the root crate.
pub type ReplyReceiver = async_channel::Receiver<crate::types::wire::Response>;

pub fn apply_reply_channel() -> (crate::events::Reply, ReplyReceiver) {
    async_channel::bounded(1)
}
