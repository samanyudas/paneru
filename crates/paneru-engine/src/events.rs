use crate::types::wire::Response;
#[cfg(feature = "lua")]
use crate::types::wire::ScriptStateRequest;
use bevy::ecs::message::Message;
use objc2::rc::Retained;
use objc2_core_foundation::{CFRetained, CGPoint};
use objc2_core_graphics::CGDirectDisplayID;
use std::sync::Arc;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::Instant;

use crate::commands::Command;
use crate::ecs::state::StateQueryKind;
use crate::errors::Result;
#[cfg(feature = "lua")]
use crate::platform::Pid;
use crate::platform::{
    EventLoopWaker, Modifiers, ProcessSerialNumber, WinID, WorkspaceId, WorkspaceObserver,
};
use crate::util::AXUIWrapper;

/// The mouse button behind a press, release, or drag. The event tap reports
/// both buttons on the same [`Event`] variants, and only the left one can
/// drag a window by its title bar.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MouseButton {
    Left,
    Right,
}

/// Where a [`Event::WindowDestroyed`] came from, which decides how far it can be
/// trusted. macOS reports a closing window through two unrelated channels, and
/// only one of them actually means "this window is gone".
#[derive(Clone, Debug)]
pub enum DestroySource {
    /// `kAXUIElementDestroyedNotification` on the window's own AX element. The
    /// element itself has been torn down, so the window is definitively gone,
    /// unless the app already replaced `element` with a fresh one for the same
    /// window. `None` when paneru itself concluded the window is gone.
    Accessibility {
        element: Option<CFRetained<AXUIWrapper>>,
    },
    /// SLS `SpaceWindowDestroyed`. Despite the name this also fires when a
    /// window merely leaves a space, so it has to be confirmed before acting.
    SpaceNotification,
}

/// Where a client's answer goes.
///
/// Bounded to one: exactly one answer is ever sent, and the ECS side answers
/// with `try_send` so it never blocks the main thread.
pub type Reply = async_channel::Sender<Response>;

/// The pointer and gesture subset of [`Event`], republished on its own stream
/// by [`demux_input_events`](crate::ecs::systems::demux_input_events) so
/// input-heavy systems don't have to scan the full event stream. Events still
/// appear on [`Event`] too, for the Lua bridge and IPC subscribers.
#[derive(Clone, Debug, Message)]
pub struct InputEvent(pub Event);

/// An uncoalesced pointer motion sample (`MouseMoved` or `MouseDragged`)
/// published in arrival order before `pump_events` coalesces `Event::MouseMoved`
/// for focus-follows-mouse and mouse-resize.
#[derive(Clone, Copy, Debug, Message)]
pub struct PointerMotion {
    pub point: CGPoint,
    pub delta_y: i64,
    pub timestamp: Instant,
}

impl Event {
    /// Constructs a synthetic `ConfigRefresh` modification event for tests.
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub fn test_config_refresh() -> Self {
        Self::ConfigRefresh(notify::Event::new(notify::EventKind::Modify(
            notify::event::ModifyKind::Data(notify::event::DataChange::Content),
        )))
    }
}

#[derive(Clone, Debug, Message)]
pub enum Event {
    /// Signals the application to exit.
    Exit,
    /// Another window manager has started. The application exits, and moves only
    /// the windows of hidden desktops.
    Yield,
    /// Indicates that the initial set of processes has been loaded.
    ProcessesLoaded,

    /// Signals that the configuration should be reloaded.
    ConfigRefresh(notify::Event),

    /// An application has been launched.
    ApplicationLaunched {
        psn: ProcessSerialNumber,
        observer: Retained<WorkspaceObserver>,
    },

    /// An application has terminated.
    ApplicationTerminated { psn: ProcessSerialNumber },
    /// The frontmost application has switched.
    ApplicationFrontSwitched { psn: ProcessSerialNumber },
    /// An application has become the active (frontmost) application. Carries
    /// the pid for subscribers; Paneru's own focus handling uses
    /// [`Event::ApplicationFrontSwitched`] instead.
    #[cfg(feature = "lua")]
    ApplicationActivated { pid: i32 },
    /// An application has stopped being the active application.
    #[cfg(feature = "lua")]
    ApplicationDeactivated { pid: i32 },
    /// An application has become visible.
    ApplicationVisible { pid: i32 },
    /// An application has become hidden.
    ApplicationHidden { pid: i32 },

    /// A window has been created.
    WindowCreated { element: CFRetained<AXUIWrapper> },
    /// A window has been fully spawned and populated in the window manager.
    WindowSpawned {
        window_id: WinID,
        #[cfg(feature = "lua")]
        pid: Pid,
        #[cfg(feature = "lua")]
        app_name: String,
        #[cfg(feature = "lua")]
        bundle_id: String,
        #[cfg(feature = "lua")]
        title: String,
        /// Accessibility role (e.g. `AXWindow`), when the window reports one.
        #[cfg(feature = "lua")]
        role: Option<String>,
        /// Accessibility subrole (e.g. `AXDialog`), when the window reports one.
        #[cfg(feature = "lua")]
        subrole: Option<String>,
        #[cfg(feature = "lua")]
        frame: crate::types::state::Frame,
        #[cfg(feature = "lua")]
        floating: bool,
        #[cfg(feature = "lua")]
        managed: bool,
    },
    /// A window has been destroyed. `source` records which notification
    /// reported it; see [`DestroySource`].
    WindowDestroyed {
        window_id: WinID,
        source: DestroySource,
    },
    /// A window has gained focus.
    WindowFocused { window_id: WinID },
    /// A window has been moved.
    WindowMoved { window_id: WinID },
    /// A window has been resized.
    WindowResized { window_id: WinID },
    /// A window moved or resized, but the window ID behind its element could
    /// not be read. The element still names a window the engine manages.
    WindowChangedUnnamed {
        element: CFRetained<AXUIWrapper>,
        resized: bool,
    },
    /// A window has been minimized.
    WindowMinimized { window_id: WinID },
    /// A window has been de-minimized (restored).
    WindowDeminimized { window_id: WinID },
    /// A window's title has changed.
    WindowTitleChanged { window_id: WinID },

    /// A mouse down event has occurred.
    MouseDown {
        point: CGPoint,
        modifiers: Modifiers,
        button: MouseButton,
        /// The window under the pointer when the window server sent the
        /// press, if it named one. A lookup when the press is handled can
        /// find another window, because the pressed one may have moved.
        window_id: Option<WinID>,
        /// Which click of a rapid series this press is: 1 for a single
        /// click, 2 for the second press of a double-click.
        clicks: i64,
        /// The event tap's token for this press, when the tap holds it
        /// back for the engine to take or replay. See
        /// [`double_click_tap`](crate::platform::double_click_tap).
        hold: Option<u64>,
    },
    /// The tap held back a press on an edge slice panel, for the engine to
    /// post again once the window is in view.
    SlicePress {
        press: crate::platform::slice_tap::SlicePress,
    },
    /// A mouse up event has occurred.
    MouseUp {
        point: CGPoint,
        modifiers: Modifiers,
        button: MouseButton,
    },
    /// A mouse drag event has occurred.
    MouseDragged {
        point: CGPoint,
        delta_y: i64,
        timestamp: Instant,
        modifiers: Modifiers,
        button: MouseButton,
    },
    /// A mouse move event has occurred.
    MouseMoved {
        point: CGPoint,
        delta_y: i64,
        timestamp: Instant,
        modifiers: Modifiers,
    },

    /// A swipe gesture has been detected.
    Swipe {
        delta: f64,
        fingers: usize,
        /// Signed mean horizontal finger travel in centimeters.
        distance_cm: f64,
    },

    /// A vertical trackpad gesture (accumulates delta to threshold before firing).
    VerticalSwipe { delta: f64, fingers: usize },

    /// A single scroll wheel tick for vertical workspace switching (fires immediately).
    VerticalScrollTick { delta: f64 },

    /// A modifier-assisted scroll has been detected, normalized to the same
    /// horizontal sign convention as [`Event::Swipe`] (positive = fingers left /
    /// forward through the strip).
    Scroll { delta: f64 },

    /// Fingers have been placed on the touchpad for a new swipe.
    TouchpadDown,
    /// All fingers are up from the touchpad.
    TouchpadUp,
    /// Another hand is on the touchpad, and macOS did not report when the
    /// fingers of the swipe lifted. That was when they last moved.
    TouchpadLost,
    /// The trackpad lost the fingers of the swipe for a moment and has them
    /// back, so the swipe goes on. Comes soon after [`Event::TouchpadUp`], or
    /// once the fingers move if another contact lies beside them.
    TouchpadRetouch,
    /// The fingers that moved the strip were part of a gesture with more
    /// fingers. The strip goes back to where it was headed before they moved
    /// it. Comes in place of [`Event::TouchpadUp`], or after it.
    SwipeCancel,

    /// A new space (virtual desktop) has been created.
    SpaceCreated { space_id: WorkspaceId },
    /// A space has been destroyed.
    SpaceDestroyed { space_id: WorkspaceId },
    /// The active space on a display changed (`CGS` 1329), carrying the new space ID.
    SpaceCurrentChanged { space_id: WorkspaceId },
    /// The active space has changed.
    SpaceChanged,

    /// A new display has been added.
    DisplayAdded { display_id: CGDirectDisplayID },
    /// A display has been removed.
    DisplayRemoved { display_id: CGDirectDisplayID },
    /// A display has been moved.
    DisplayMoved { display_id: CGDirectDisplayID },
    /// A display has been resized.
    DisplayResized { display_id: CGDirectDisplayID },
    /// A display's configuration has changed.
    DisplayConfigured { display_id: CGDirectDisplayID },
    /// The overall display arrangement has changed.
    DisplayChanged,
    /// A display's usable area may have changed, such as when the Dock
    /// shows, hides, moves, or resizes. macOS posts this once the new
    /// `NSScreen.visibleFrame` is readable; the Dock's own notifications
    /// arrive before it is.
    ScreenParametersChanged,

    /// Mission Control: Show all windows.
    MissionControlShowAllWindows,
    /// Mission Control: Show frontmost application windows.
    MissionControlShowFrontWindows,
    /// Mission Control: Show desktop.
    MissionControlShowDesktop,
    /// Mission Control: Exit.
    MissionControlExit,

    /// Dock preferences have changed.
    DockDidChangePref { msg: String },
    /// The Dock has restarted.
    DockDidRestart { msg: String },

    /// A menu has been opened.
    MenuOpened { window_id: WinID },
    /// A menu has been closed.
    #[cfg(feature = "lua")]
    MenuClosed { window_id: WinID },
    /// The visibility of the menu bar has changed.
    MenuBarHiddenChanged { msg: String },
    /// The system has woken from sleep.
    SystemWoke { msg: String },
    /// The screen unlocked, displays woke, or the console session became active.
    ScreenUnlocked,

    /// The system appearance (Light/Dark mode) has changed.
    ThemeChanged,

    /// A command has been issued to the window manager.
    Command { command: Command },

    /// A structured state query has been issued by a client.
    StateQuery {
        kind: StateQueryKind,
        respond_to: Reply,
    },

    /// A client wants ordered outcomes for a layout batch.
    Apply {
        ops: Vec<crate::types::windowset::LayoutOp>,
        respond_to: Reply,
    },

    /// A client wants to wait for layout motion to settle, up to two seconds.
    AwaitLayout { respond_to: Reply },

    /// A client has asked for the window set: the same layout value a
    /// `paneru.windows` handler is given inside the daemon.
    WindowSetQuery { respond_to: Reply },

    /// A client has subscribed to state events. Carries the channel they are
    /// pushed to, which outlives the request that delivered it.
    StateSubscribe {
        subscriber: Arc<crate::types::wire::Subscriber>,
    },

    /// A photo of a window's slice on a shared display edge arrived, or
    /// failed. `generation` names the ask it answers.
    SlicePhoto {
        window_id: WinID,
        generation: u32,
        result: std::result::Result<
            crate::ecs::slice_photos::Photo,
            crate::ecs::slice_photos::PhotoError,
        >,
    },

    /// A picture for the strip cover arrived, or failed. `generation` names
    /// the ask it answers.
    CoverPhoto {
        subject: crate::ecs::strip_cover::CoverSubject,
        generation: u32,
        result: std::result::Result<
            crate::ecs::slice_photos::Photo,
            crate::ecs::slice_photos::PhotoError,
        >,
        excluded: Option<Vec<WinID>>,
    },

    /// A client has read or written the script state store. Answered
    /// from the same store the embedded Lua runtime uses, so the two see each
    /// other's writes.
    #[cfg(feature = "lua")]
    ScriptState {
        request: ScriptStateRequest,
        respond_to: Reply,
    },

    /// Something the user did to the window overview.
    Overview(crate::ecs::overview::Input),

    /// A picture for a card of the window overview arrived, or failed.
    /// `generation` names the ask it answers.
    OverviewPhoto {
        window_id: WinID,
        generation: u32,
        result: std::result::Result<
            crate::ecs::slice_photos::Photo,
            crate::ecs::slice_photos::PhotoError,
        >,
    },

    /// The wallpaper of a display arrived for the desktop bar of the window
    /// overview, or failed. `generation` names the ask it answers.
    OverviewWallpaper {
        display_id: CGDirectDisplayID,
        generation: u32,
        result: std::result::Result<
            crate::ecs::slice_photos::Photo,
            crate::ecs::slice_photos::PhotoError,
        >,
    },

    /// An app icon is ready for the window overview, or its live pictures can
    /// start.
    OverviewReady,

    /// Emitted when holding Control+Option alone past the hold delay shows,
    /// updates extra modifiers for, or hides the shortcut cheat sheet.
    CheatSheetHold {
        visible: bool,
        shift: bool,
        command: bool,
    },
}

/// `EventSender` is a thin wrapper around a `std::sync::mpsc::Sender` for `Event`s.
/// It provides a convenient way to send events to the main event loop from various parts of the application.
#[derive(Clone, Debug)]
pub struct EventSender {
    tx: Sender<Event>,
    /// Ends the Cocoa pump's wait once the event is queued. Shared so a
    /// wake-up from any producer covers every event queued before it.
    waker: Arc<EventLoopWaker>,
}

impl Event {
    /// Whether this is one of the pointer or gesture events republished on
    /// [`InputEvent`].
    pub fn is_input(&self) -> bool {
        matches!(
            self,
            Event::MouseDown { .. }
                | Event::MouseUp { .. }
                | Event::MouseDragged { .. }
                | Event::MouseMoved { .. }
                | Event::Swipe { .. }
                | Event::VerticalSwipe { .. }
                | Event::VerticalScrollTick { .. }
                | Event::Scroll { .. }
                | Event::TouchpadDown
                | Event::TouchpadUp
                | Event::TouchpadLost
                | Event::TouchpadRetouch
                | Event::SwipeCancel
        )
    }
}

impl EventSender {
    /// Creates a new `EventSender` and its corresponding `Receiver`.
    /// This function initializes an MPSC channel.
    ///
    /// # Returns
    ///
    /// A tuple containing the `EventSender` and `Receiver` for the created channel.
    pub fn new() -> (Self, Receiver<Event>) {
        let (tx, rx) = channel::<Event>();
        (
            Self {
                tx,
                waker: Arc::new(EventLoopWaker::new()),
            },
            rx,
        )
    }

    /// The waker shared by every clone of this sender.
    pub fn waker(&self) -> &Arc<EventLoopWaker> {
        &self.waker
    }

    /// Sends an `Event` through the internal channel.
    ///
    /// # Arguments
    ///
    /// * `event` - The `Event` to send.
    ///
    /// # Returns
    ///
    /// `Ok(())` if the event is sent successfully, otherwise `Err(Error)` if the receiver has disconnected.
    pub fn send(&self, event: Event) -> Result<()> {
        self.tx.send(event)?;
        // After the queue push, so the pump cannot wake to an empty channel and
        // go back to sleep past the event that woke it.
        self.waker.wake();
        Ok(())
    }
}
