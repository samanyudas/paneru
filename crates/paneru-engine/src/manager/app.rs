use accessibility_sys::{AXObserverRef, AXUIElementRef, kAXRoleAttribute};
use bevy::ecs::component::Component;
use core::ptr::NonNull;
use derive_more::{DerefMut, with_trait::Deref};
#[cfg(any(test, feature = "test-support"))]
use mockall::automock;
use objc2_app_kit::NSRunningApplication;
use objc2_core_foundation::{CFRetained, CFString, kCFRunLoopCommonModes};
use std::collections::VecDeque;
use std::ffi::c_void;
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, LazyLock, Mutex, PoisonError};
use std::thread;
use std::time::Duration;

use stdext::function_name;
use tracing::{debug, error};

use super::skylight::_SLPSGetFrontProcess;
use super::window_writer::Answer;
use super::windows::ask_app;
use super::{ProcessApi, Window, WindowOS, ax_ffi, ax_window_id};
use crate::config::Config;
use crate::errors::{Error, Result};
use crate::events::{DestroySource, Event, EventSender};
use crate::platform::{CFStringRef, ConnID, Pid, ProcessSerialNumber, WinID};
use crate::util::{AXUIAttributes, AXUIWrapper, MacResult, add_run_loop, remove_run_loop};

/// How long any one accessibility call may wait on the app that owns the
/// element before giving up. See [`ApplicationOS::new`] for why this is set at
/// all; the default is six seconds.
const AX_MESSAGING_TIMEOUT_SEC: f32 = 0.25;
pub(crate) const AX_MESSAGING_TIMEOUT: Duration = Duration::from_millis(250);

/// Applies [`AX_MESSAGING_TIMEOUT_SEC`] to the process rather than to one
/// element, and must run before any application is observed.
///
/// The call in [`ApplicationOS::new`] binds the element it is given. Per Apple's
/// `AXUIElement.h` the system-wide element is the one that carries a
/// process-global default, and an element left at zero "uses the current global
/// timeout value". Window elements arrive from `AXUIElementCopyAttributeValue`
/// and are never handed to `AXUIElementSetMessagingTimeout`, so without this
/// they wait out the six second default instead.
pub(crate) fn bound_ax_messaging_timeout() -> Result<()> {
    let system_wide = ax_ffi::create_system_wide()?;
    ax_ffi::set_messaging_timeout(&system_wide, AX_MESSAGING_TIMEOUT_SEC)
        .map_err(|err| ax_ffi::map_error(err, function_name!()))
}

/// Whether the app with `pid` answers an Accessibility question within
/// [`AX_MESSAGING_TIMEOUT_SEC`]. Blocks for up to that long, so it runs on a
/// worker thread, as `bruteforce_windows` does.
pub(crate) fn answers_accessibility(pid: Pid) -> bool {
    objc2::rc::autoreleasepool(|_| {
        let Ok(element) = ax_ffi::create_application(pid) else {
            // Not a busy app, so let the launch path report the real error.
            return true;
        };
        let _ = ax_ffi::set_messaging_timeout(&element, AX_MESSAGING_TIMEOUT_SEC);
        let role = CFString::from_static_str(kAXRoleAttribute);
        !matches!(
            ax_ffi::copy_attribute_value(&element, &role),
            Err(accessibility_sys::kAXErrorCannotComplete)
        )
    })
}

/// A static `LazyLock` that holds a list of `AXNotification` strings to be observed for application-level events.
/// These notifications are general events related to an application's lifecycle and state changes,
/// such as a new window being created, the focused window changing, or a menu being opened/closed.
pub static AX_NOTIFICATIONS: LazyLock<Vec<&str>> = LazyLock::new(|| {
    vec![
        accessibility_sys::kAXCreatedNotification,
        accessibility_sys::kAXFocusedWindowChangedNotification,
        accessibility_sys::kAXFocusedUIElementChangedNotification,
        accessibility_sys::kAXWindowMovedNotification,
        accessibility_sys::kAXWindowResizedNotification,
        accessibility_sys::kAXMenuOpenedNotification,
        #[cfg(feature = "lua")]
        accessibility_sys::kAXMenuClosedNotification,
    ]
});

/// A static `LazyLock` that holds a list of `AXNotification` strings to be observed for window-specific events.
/// These notifications are related to individual window lifecycle events,
/// such as a window being destroyed, miniaturized (minimized), or deminiaturized (restored).
pub static AX_WINDOW_NOTIFICATIONS: LazyLock<Vec<&str>> = LazyLock::new(|| {
    vec![
        accessibility_sys::kAXUIElementDestroyedNotification,
        accessibility_sys::kAXWindowMiniaturizedNotification,
        accessibility_sys::kAXWindowDeminiaturizedNotification,
        // Observed per window, not per application: on the app observer this
        // notification's element carries no resolvable window id, which left
        // `WindowOS::title` caching a title it was never told to invalidate.
        accessibility_sys::kAXTitleChangedNotification,
    ]
});

/// The windows an app listed over Accessibility.
pub struct WindowList {
    pub windows: Vec<Window>,
    /// The app answered for the list and for every window in it. When it did
    /// not, a later list can hold windows that this one missed.
    pub complete: bool,
}

#[cfg_attr(any(test, feature = "test-support"), automock)]
pub trait ApplicationApi: Send + Sync {
    fn pid(&self) -> Pid;
    fn psn(&self) -> ProcessSerialNumber;
    fn connection(&self) -> Option<ConnID>;
    fn focused_window_id(&self) -> Result<WinID>;
    /// Asks for the ID of the app's focused window without waiting on the
    /// app, after the moves, resizes, and raise asked for its windows so
    /// far. A busy app can take the whole Accessibility timeout to answer,
    /// and a frame that waited on it stopped every window.
    fn ask_focused_window_id(&self) -> Answer<Result<WinID>>;
    fn focused_window(&self, config: &Config) -> Option<Window>;
    fn window_list(&self, config: &Config) -> WindowList;
    /// Returns the IDs of the windows the app currently exposes over
    /// accessibility.
    ///
    /// A background native tab is missing from this list while the window
    /// server still reports it on screen, which is what tells the two apart.
    fn ax_window_ids(&self) -> Vec<WinID>;
    /// Starts observing application-level accessibility notifications.
    ///
    /// Returns `Ok(true)` when every notification is registered, `Ok(false)`
    /// when the app did not answer in time so a later call can succeed, and
    /// `Err` when the app refused every registration.
    fn observe(&mut self) -> Result<bool>;
    fn observe_window(&mut self, window: &Window) -> Result<bool>;
    fn unobserve_window(&mut self, window: &Window);
    fn is_frontmost(&self) -> bool;
    /// Checks if the user hid the application, as with Command-H.
    fn is_hidden(&self) -> bool;
    fn bundle_id(&self) -> Option<String>;
    fn name(&self) -> &str;
}

#[derive(Component, Deref, DerefMut)]
pub struct Application(Box<dyn ApplicationApi>);

impl std::fmt::Debug for Application {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "app (pid {})", self.pid())
    }
}

impl std::fmt::Display for Application {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "app (pid {})", self.pid())
    }
}

impl Application {
    pub fn new(app: Box<dyn ApplicationApi>) -> Self {
        Application(app)
    }
}

pub struct ApplicationOS {
    element: CFRetained<AXUIWrapper>,
    psn: ProcessSerialNumber,
    pid: Pid,
    connection: Option<ConnID>,
    handler: AxObserverHandler,
    pending_notifications: &'static [&'static str],
    bundle_id: Option<String>,
    name: String,
}

impl Drop for ApplicationOS {
    fn drop(&mut self) {
        self.handler
            .remove_observer(&ObserverType::Application, &self.element, &AX_NOTIFICATIONS);
    }
}

impl std::fmt::Display for ApplicationOS {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "app '{}' (pid {})", self.name, self.pid)
    }
}

impl ApplicationOS {
    pub fn new(
        connection: Option<ConnID>,
        process: &dyn ProcessApi,
        events: &EventSender,
        resolver: WindowResolverSender,
    ) -> Result<Self> {
        let refer = ax_ffi::create_application(process.pid())?;
        // Without this, a synchronous AX call to an app that stops servicing
        // its accessibility port (beachballing, paused in a debugger) blocks
        // the main thread for the default six-second timeout, per call. This
        // binds the application element; `bound_ax_messaging_timeout` covers
        // the window elements copied out of it. A call that trips either one
        // fails with `kAXErrorCannotComplete`, treated like any other AX error.
        let _ = ax_ffi::set_messaging_timeout(&refer, AX_MESSAGING_TIMEOUT_SEC);
        let bundle_id = process.bundle_id();
        Ok(Self {
            element: refer,
            psn: process.psn(),
            pid: process.pid(),
            connection,
            handler: AxObserverHandler::new(process.pid(), events.clone(), resolver)?,
            pending_notifications: &AX_NOTIFICATIONS,
            bundle_id,
            name: process.name().to_string(),
        })
    }
}

impl ApplicationApi for ApplicationOS {
    fn pid(&self) -> Pid {
        self.pid
    }

    fn psn(&self) -> ProcessSerialNumber {
        self.psn
    }

    fn connection(&self) -> Option<ConnID> {
        self.connection
    }

    fn focused_window_id(&self) -> Result<WinID> {
        self.element.focused_window_id()
    }

    fn ask_focused_window_id(&self) -> Answer<Result<WinID>> {
        let element = self.element.clone();
        ask_app(self.pid, move || element.focused_window_id())
    }

    fn focused_window(&self, config: &Config) -> Option<Window> {
        let bundle_id = self.bundle_id.as_deref();
        self.element
            .focused_window_element()
            .ok()
            .and_then(|element| {
                WindowOS::new_with_config(&element, config, bundle_id)
                    .ok()
                    .map(|window| Window::new(Box::new(window)))
            })
    }

    fn window_list(&self, config: &Config) -> WindowList {
        let bundle_id = self.bundle_id.as_deref();
        let elements = match self.element.windows() {
            Ok(elements) => elements,
            Err(err) => {
                return WindowList {
                    windows: Vec::new(),
                    complete: !matches!(err, Error::CannotComplete(_)),
                };
            }
        };
        let mut complete = true;
        let windows = elements
            .into_iter()
            .filter_map(
                |element| match WindowOS::new_with_config(&element, config, bundle_id) {
                    Ok(window) => Some(Window::new(Box::new(window))),
                    Err(Error::CannotComplete(_)) => {
                        complete = false;
                        None
                    }
                    Err(_) => None,
                },
            )
            .collect();
        WindowList { windows, complete }
    }

    fn ax_window_ids(&self) -> Vec<WinID> {
        self.element
            .windows()
            .map(|windows| {
                windows
                    .iter()
                    .filter_map(|element| ax_window_id(element).ok())
                    .collect()
            })
            .unwrap_or_default()
    }

    fn observe(&mut self) -> Result<bool> {
        let retry = self.handler.add_observer(
            &self.element,
            self.pending_notifications,
            ObserverType::Application,
        )?;
        self.pending_notifications = retry;
        Ok(retry.is_empty())
    }

    fn observe_window(&mut self, window: &Window) -> Result<bool> {
        if let Some(element) = window.element() {
            self.handler
                .add_observer(
                    &element,
                    &AX_WINDOW_NOTIFICATIONS,
                    ObserverType::Window(window.id()),
                )
                .map(<[&str]>::is_empty)
        } else {
            Err(Error::InvalidWindow)
        }
    }

    fn unobserve_window(&mut self, window: &Window) {
        if let Some(element) = window.element() {
            self.handler.remove_observer(
                &ObserverType::Window(window.id()),
                &element,
                &AX_WINDOW_NOTIFICATIONS,
            );
        }
    }

    fn is_frontmost(&self) -> bool {
        let mut psn = ProcessSerialNumber::default();
        // SAFETY: `&mut psn` is a valid initialized `ProcessSerialNumber` out-pointer.
        unsafe { _SLPSGetFrontProcess(&mut psn) }
            .to_result(function_name!())
            .is_ok()
            && self.psn == psn
    }

    fn is_hidden(&self) -> bool {
        NSRunningApplication::runningApplicationWithProcessIdentifier(self.pid)
            .is_some_and(|app| app.isHidden())
    }

    fn bundle_id(&self) -> Option<String> {
        self.bundle_id.clone()
    }

    fn name(&self) -> &str {
        &self.name
    }
}

/// Returns the bundle identifier of the native frontmost macOS application,
/// even if Paneru has not attached an `Application` entity to its process yet.
#[cfg(not(any(test, feature = "test-support")))]
pub(crate) fn native_frontmost_bundle_id() -> Option<String> {
    unsafe extern "C" {
        fn GetProcessPID(
            psn: *const ProcessSerialNumber,
            pid: *mut Pid,
        ) -> crate::platform::OSStatus;
    }
    let mut psn = ProcessSerialNumber::default();
    // SAFETY: `&mut psn` is a valid initialized `ProcessSerialNumber` out-pointer.
    unsafe { _SLPSGetFrontProcess(&mut psn) }
        .to_result(function_name!())
        .ok()?;
    let mut pid: Pid = 0;
    // SAFETY: `&raw const psn` points to a valid `ProcessSerialNumber` and `&raw mut pid` is a
    // valid writable `Pid` out-pointer.
    if unsafe { GetProcessPID(&raw const psn, &raw mut pid) } != 0 || pid <= 0 {
        return None;
    }
    NSRunningApplication::runningApplicationWithProcessIdentifier(pid)
        .and_then(|app| app.bundleIdentifier())
        .map(|id| id.to_string())
}

#[cfg(any(test, feature = "test-support"))]
pub(crate) fn native_frontmost_bundle_id() -> Option<String> {
    None
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum ObserverType {
    Application,
    Window(WinID),
}

/// An application notification whose window is not named yet.
#[derive(Clone, Copy, Debug)]
enum WindowNotification {
    Focused,
    Moved,
    Resized,
    MenuOpened,
    #[cfg(feature = "lua")]
    MenuClosed,
}

impl WindowNotification {
    fn from_name(notification: &str) -> Option<Self> {
        match notification {
            accessibility_sys::kAXFocusedWindowChangedNotification
            | accessibility_sys::kAXFocusedUIElementChangedNotification => Some(Self::Focused),
            accessibility_sys::kAXWindowMovedNotification => Some(Self::Moved),
            accessibility_sys::kAXWindowResizedNotification => Some(Self::Resized),
            accessibility_sys::kAXMenuOpenedNotification => Some(Self::MenuOpened),
            #[cfg(feature = "lua")]
            accessibility_sys::kAXMenuClosedNotification => Some(Self::MenuClosed),
            _ => None,
        }
    }

    fn into_event(self, window_id: WinID) -> Event {
        match self {
            Self::Focused => Event::WindowFocused { window_id },
            Self::Moved => Event::WindowMoved { window_id },
            Self::Resized => Event::WindowResized { window_id },
            Self::MenuOpened => Event::MenuOpened { window_id },
            #[cfg(feature = "lua")]
            Self::MenuClosed => Event::MenuClosed { window_id },
        }
    }
}

pub struct PendingNotification {
    kind: WindowNotification,
    element: CFRetained<AXUIWrapper>,
}

struct NotificationQueueState<T> {
    items: VecDeque<T>,
    closed: bool,
}

struct NotificationQueue<T> {
    state: Mutex<NotificationQueueState<T>>,
    wake: Condvar,
    senders: AtomicUsize,
}

impl<T> NotificationQueue<T> {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(NotificationQueueState {
                items: VecDeque::new(),
                closed: false,
            }),
            wake: Condvar::new(),
            senders: AtomicUsize::new(1),
        })
    }

    fn send(&self, item: T) {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if !state.closed {
            state.items.push_back(item);
            self.wake.notify_one();
        }
    }

    fn close(&self) {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        state.closed = true;
        self.wake.notify_all();
    }

    fn recv(&self) -> Option<T> {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        loop {
            if let Some(item) = state.items.pop_front() {
                return Some(item);
            }
            if state.closed {
                return None;
            }
            state = self
                .wake
                .wait(state)
                .unwrap_or_else(PoisonError::into_inner);
        }
    }
}

/// Cloneable sender into [`WindowResolver`]'s `Mutex + Condvar` queue.
///
/// Using a plain `Condvar` instead of `crossbeam_channel` avoids crossbeam's
/// `Backoff::snooze` / `thread::yield_now` (`swtch_pri`) spin-yielding on every
/// wake during rapid Accessibility notification bursts.
pub struct WindowResolverSender {
    queue: Arc<NotificationQueue<PendingNotification>>,
}

impl WindowResolverSender {
    fn new(queue: Arc<NotificationQueue<PendingNotification>>) -> Self {
        Self { queue }
    }

    pub(crate) fn send(&self, item: PendingNotification) {
        self.queue.send(item);
    }
}

impl Clone for WindowResolverSender {
    fn clone(&self) -> Self {
        self.queue.senders.fetch_add(1, Ordering::Relaxed);
        Self {
            queue: self.queue.clone(),
        }
    }
}

impl Drop for WindowResolverSender {
    fn drop(&mut self) {
        if self.queue.senders.fetch_sub(1, Ordering::AcqRel) == 1 {
            self.queue.close();
        }
    }
}

/// Names the window behind each pending notification, off the run loop and in
/// arrival order.
///
/// `_AXUIElementGetWindow` blocks on a round trip into the app that sent the
/// notification. Called straight from the observer callback it holds the run
/// loop, and the `CGEventTap` callback shares that run loop, so a slow app turns
/// every lookup into keystroke latency.
///
/// One thread rather than a task pool: two focus notifications resolving out of
/// order would leave paneru chasing the wrong window.
#[derive(Clone)]
pub(crate) struct WindowResolver {
    sender: WindowResolverSender,
}

impl WindowResolver {
    pub(crate) fn new(events: EventSender) -> Self {
        let queue = NotificationQueue::<PendingNotification>::new();
        let worker_queue = queue.clone();
        if let Err(err) = thread::Builder::new()
            .name("ax-window-resolver".into())
            .spawn(move || {
                while let Some(pending) = worker_queue.recv() {
                    match ax_window_id(&pending.element) {
                        Ok(window_id) => {
                            _ = events.send(pending.kind.into_event(window_id));
                        }
                        Err(err) => {
                            debug!("naming window for {:?}: {err}", pending.kind);
                            // A move or resize is still matched to its window
                            // by element, so a tile is not missed.
                            let resized = match pending.kind {
                                WindowNotification::Moved => false,
                                WindowNotification::Resized => true,
                                _ => continue,
                            };
                            _ = events.send(Event::WindowChangedUnnamed {
                                element: pending.element,
                                resized,
                            });
                        }
                    }
                }
            })
        {
            error!("spawning AX window resolver thread failed: {err}");
            queue.close();
        }
        Self {
            sender: WindowResolverSender::new(queue),
        }
    }

    pub(crate) fn sender(&self) -> WindowResolverSender {
        self.sender.clone()
    }
}

struct ObserverContext {
    events: EventSender,
    resolver: WindowResolverSender,
    which: ObserverType,
}

impl ObserverContext {
    /// # Safety
    ///
    /// If `element` is non-null, it must point to a live `AXUIElementRef`
    /// borrowed for the duration of the AX observer callback.
    unsafe fn notify(&self, notification: &str, element: AXUIElementRef) {
        match self.which {
            ObserverType::Application => {
                // SAFETY: Caller guarantees `element` is null or a live borrowed `AXUIElementRef`.
                unsafe { self.notify_app(notification, element) };
            }
            ObserverType::Window(id) => {
                // SAFETY: Caller guarantees `element` is null or a live borrowed `AXUIElementRef`.
                unsafe { self.notify_window(notification, id, element) };
            }
        }
    }

    /// # Safety
    ///
    /// If `element` is non-null, it must point to a live `AXUIElementRef`
    /// borrowed for the duration of the AX observer callback.
    unsafe fn notify_app(&self, notification: &str, element: AXUIElementRef) {
        // Handled before the window-id lookup below: a creation notification is
        // the one case whose element is not yet a window paneru knows about.
        if notification == accessibility_sys::kAXCreatedNotification {
            // SAFETY: Caller guarantees `element` is null or a live borrowed `AXUIElementRef`.
            let Ok(element) = (unsafe { AXUIWrapper::retain(element) }).inspect_err(|err| {
                error!("invalid element {element:?}: {err}");
            }) else {
                return;
            };
            _ = self.events.send(Event::WindowCreated { element });
            return;
        }

        let Some(kind) = WindowNotification::from_name(notification) else {
            error!("unhandled application notification: {notification:?}");
            return;
        };
        // SAFETY: Caller guarantees `element` is null or a live borrowed `AXUIElementRef`.
        let Ok(element) = (unsafe { AXUIWrapper::retain(element) }).inspect_err(|err| {
            error!("invalid element {element:?}: {err}");
        }) else {
            return;
        };

        self.resolver.send(PendingNotification { kind, element });
    }

    /// # Safety
    ///
    /// If `element` is non-null, it must point to a live `AXUIElementRef`
    /// borrowed for the duration of the AX observer callback.
    unsafe fn notify_window(&self, notification: &str, window_id: WinID, element: AXUIElementRef) {
        let event = match notification {
            accessibility_sys::kAXWindowMiniaturizedNotification => {
                Event::WindowMinimized { window_id }
            }
            accessibility_sys::kAXWindowDeminiaturizedNotification => {
                Event::WindowDeminimized { window_id }
            }
            accessibility_sys::kAXUIElementDestroyedNotification => Event::WindowDestroyed {
                window_id,
                source: DestroySource::Accessibility {
                    // SAFETY: Caller guarantees `element` is null or a live borrowed `AXUIElementRef`.
                    element: unsafe { AXUIWrapper::retain(element) }.ok(),
                },
            },
            accessibility_sys::kAXTitleChangedNotification => {
                Event::WindowTitleChanged { window_id }
            }

            _ => {
                error!("unhandled window notification: {notification:?}");
                return;
            }
        };
        _ = self.events.send(event);
    }
}

struct AxObserverHandler {
    observer: CFRetained<AXUIWrapper>,
    events: EventSender,
    resolver: WindowResolverSender,
    contexts: Vec<Pin<Box<ObserverContext>>>,
}

impl Drop for AxObserverHandler {
    fn drop(&mut self) {
        remove_run_loop(&self.observer);
    }
}

// AX startup can block each registration until the messaging timeout.
// Stop at the first unresponsive call instead of blocking for the whole
// batch. Keep the successful prefix and retry the unattempted suffix.
fn register_notification_batch<'a>(
    notifications: &'a [&'static str],
    mut add: impl FnMut(&'static str) -> ax_ffi::AxResult<()>,
) -> (usize, &'a [&'static str]) {
    let mut added = 0;
    for (index, name) in notifications.iter().enumerate() {
        match add(name) {
            Ok(()) | Err(accessibility_sys::kAXErrorNotificationAlreadyRegistered) => added += 1,
            Err(accessibility_sys::kAXErrorCannotComplete) => {
                return (added, &notifications[index..]);
            }
            Err(accessibility_sys::kAXErrorAPIDisabled) => {
                return (0, &[]);
            }
            Err(_) => {}
        }
    }
    (added, &[])
}

impl AxObserverHandler {
    fn new(pid: Pid, events: EventSender, resolver: WindowResolverSender) -> Result<Self> {
        let observer = ax_ffi::observer_create(pid, Self::callback)
            .map_err(|_| {
                Error::PermissionDenied(format!("{}: error creating observer.", function_name!()))
            })?
            .ok_or_else(|| {
                Error::InvalidInput(format!(
                    "{}: nullptr returned creating observer.",
                    function_name!()
                ))
            })?;

        // SAFETY: `kCFRunLoopCommonModes` is an immutable CoreFoundation global constant.
        unsafe { add_run_loop(&observer, kCFRunLoopCommonModes)? };
        Ok(Self {
            observer,
            events,
            resolver,
            contexts: Vec::new(),
        })
    }

    /// Returns the suffix of notifications the app did not answer in time so a
    /// later call can retry them, or `Err` when the app refused every notification.
    pub fn add_observer<'a>(
        &mut self,
        element: &AXUIWrapper,
        notifications: &'a [&'static str],
        which: ObserverType,
    ) -> Result<&'a [&'static str]> {
        let context_ptr = self.get_or_insert_context(which).as_ptr();
        let observer = &self.observer;

        let (added, retry) = register_notification_batch(notifications, |name| {
            debug!(
                "adding {name} {element:x?} {:?}",
                observer.as_ptr::<AXObserverRef>()
            );
            let notification = CFString::from_static_str(name);
            // SAFETY: `observer` and `element` are valid retained AX objects,
            // `&notification` is a valid `CFString`, and `context_ptr` points to a heap-pinned
            // `ObserverContext` kept in `self.contexts` until `Drop` invalidates the run loop.
            let result = unsafe {
                ax_ffi::observer_add_notification(
                    observer,
                    element,
                    &notification,
                    context_ptr.cast(),
                )
            };
            if let Err(err) = result
                && !matches!(
                    err,
                    accessibility_sys::kAXErrorNotificationAlreadyRegistered
                        | accessibility_sys::kAXErrorCannotComplete
                )
            {
                error!(
                    "error adding {name} {element:x?} {:?}: {err}",
                    observer.as_ptr::<AXObserverRef>()
                );
            }
            result
        });
        // A transiently busy app is retryable even before any subscription succeeds.
        if added == 0 && retry.is_empty() {
            Err(Error::PermissionDenied(format!(
                "{}: unable to register any observers!",
                function_name!()
            )))
        } else {
            Ok(retry)
        }
    }

    pub fn remove_observer(
        &mut self,
        which: &ObserverType,
        element: &AXUIWrapper,
        notifications: &[&'static str],
    ) {
        if self.get_context(*which).is_none() {
            debug!("{which:?} ({element}) already un-observed, skipping!");
            return;
        }

        for name in notifications {
            let notification = CFString::from_static_str(name);
            debug!(
                "removing {name} {element:x?} {:?}",
                self.observer.as_ptr::<AXObserverRef>()
            );
            if let Err(result) =
                ax_ffi::observer_remove_notification(&self.observer, element, &notification)
            {
                debug!(
                    "error removing {name} {element:x?} {:?}: {result}",
                    self.observer.as_ptr::<AXObserverRef>()
                );
            }
        }
        // AX may already have queued callbacks with this context pointer. Keep
        // every refcon alive until `drop` removes the observer's run-loop source.
    }

    extern "C" fn callback(
        _observer: AXObserverRef,
        element: AXUIElementRef,
        notification: CFStringRef,
        context: *mut c_void,
    ) {
        let notification = NonNull::new(notification.cast_mut())
            .map(|ptr| {
                // SAFETY: `notification` is non-null and macOS guarantees the `CFStringRef`
                // passed to an `AXObserverCallback` stays valid for the duration of the call.
                unsafe { ptr.as_ref() }
            })
            .map(CFString::to_string);
        let context = NonNull::new(context.cast::<ObserverContext>()).map(|ptr| {
            // SAFETY: `context` was registered by `add_observer` as a heap-pinned
            // `ObserverContext` kept alive until `AxObserverHandler::drop` removes the
            // run-loop source, and is only accessed through shared references.
            unsafe { ptr.as_ref() }
        });
        let Some((notification, context)) = notification.zip(context) else {
            return;
        };

        // SAFETY: macOS invokes `callback` with either null or a live borrowed `AXUIElementRef`
        // valid for the duration of this callback.
        unsafe { context.notify(&notification, element) };
    }

    fn get_context(&self, which: ObserverType) -> Option<NonNull<ObserverContext>> {
        self.contexts
            .iter()
            .find(|context| context.which == which)
            .map(|context| NonNull::from_ref(context.as_ref().get_ref()))
    }

    fn get_or_insert_context(&mut self, which: ObserverType) -> NonNull<ObserverContext> {
        if let Some(context) = self.get_context(which) {
            return context;
        }
        let boxed = Box::pin(ObserverContext {
            events: self.events.clone(),
            resolver: self.resolver.clone(),
            which,
        });
        let ptr = NonNull::from_ref(boxed.as_ref().get_ref());
        self.contexts.push(boxed);
        ptr
    }
}

#[cfg(test)]
mod tests {
    use std::{mem::ManuallyDrop, ptr::NonNull, sync::Arc};

    use super::{NotificationQueue, NotificationQueueState, ObserverType, WindowResolverSender};
    use crate::{events::EventSender, manager::app::AxObserverHandler, util::AXUIWrapper};
    use std::collections::VecDeque;
    use std::sync::atomic::AtomicUsize;
    use std::sync::{Condvar, Mutex};

    #[test]
    fn same_observer_type_reuses_stable_context_pointer() {
        let fake_ptr = NonNull::<AXUIWrapper>::dangling().as_ptr();
        // SAFETY: `observer` is wrapped in `ManuallyDrop` below and never dereferenced or
        // passed to CoreFoundation, so `CFRelease` never runs on `fake_ptr`.
        let observer = unsafe { AXUIWrapper::from_retained(fake_ptr) }.unwrap();
        let (events, _receiver) = EventSender::new();
        let resolver = WindowResolverSender::new(Arc::new(NotificationQueue {
            state: Mutex::new(NotificationQueueState {
                items: VecDeque::new(),
                closed: false,
            }),
            wake: Condvar::new(),
            senders: AtomicUsize::new(1),
        }));
        let mut handler = ManuallyDrop::new(AxObserverHandler {
            observer,
            events,
            resolver,
            contexts: Vec::new(),
        });

        let first = handler.get_or_insert_context(ObserverType::Window(42));
        let reused = handler.get_or_insert_context(ObserverType::Window(42));

        assert_eq!(reused, first);
        assert_eq!(handler.contexts.len(), 1);
    }
}

#[cfg(test)]
mod notification_batch_tests {
    use super::register_notification_batch;
    use crate::manager::ax_ffi;
    use accessibility_sys::{
        kAXErrorAPIDisabled, kAXErrorCannotComplete, kAXErrorNotificationAlreadyRegistered,
        kAXErrorNotificationUnsupported, kAXErrorSuccess,
    };

    #[test]
    fn observer_batch_stops_at_first_unresponsive_call() {
        let mut calls = 0;
        let (added, retry) = register_notification_batch(&["A", "B", "C"], |_| {
            calls += 1;
            ax_ffi::check_status(kAXErrorCannotComplete)
        });
        assert_eq!(calls, 1);
        assert_eq!(added, 0);
        assert_eq!(retry, ["A", "B", "C"]);
    }

    #[test]
    fn observer_batch_preserves_registered_prefix_and_unattempted_suffix() {
        for success in [kAXErrorSuccess, kAXErrorNotificationAlreadyRegistered] {
            let mut calls = 0;
            let (added, retry) = register_notification_batch(&["A", "B", "C"], |_| {
                calls += 1;
                if calls == 1 {
                    ax_ffi::check_status(success)
                } else {
                    ax_ffi::check_status(kAXErrorCannotComplete)
                }
            });
            assert_eq!(calls, 2);
            assert_eq!(added, 1);
            assert_eq!(retry, ["B", "C"]);
        }
    }

    #[test]
    fn observer_batch_ignores_unsupported_notifications() {
        let (added, retry) = register_notification_batch(&["A", "B", "C"], |name| {
            if name == "A" {
                ax_ffi::check_status(kAXErrorNotificationUnsupported)
            } else {
                ax_ffi::check_status(kAXErrorSuccess)
            }
        });
        assert_eq!(added, 2);
        assert_eq!(retry, [] as [&str; 0]);
    }

    #[test]
    fn observer_batch_stops_early_on_api_disabled() {
        let mut calls = 0;
        let (added, retry) = register_notification_batch(&["A", "B", "C"], |_| {
            calls += 1;
            Err(kAXErrorAPIDisabled)
        });
        assert_eq!(calls, 1);
        assert_eq!(added, 0);
        assert_eq!(retry, [] as [&str; 0]);
    }

    #[test]
    fn notification_queue_preserves_fifo_drains_before_close_and_drops_after_close() {
        let queue = super::NotificationQueue::<u32>::new();
        queue.send(1);
        queue.send(2);
        queue.send(3);
        queue.close();
        // Items sent after close are dropped instead of retained.
        queue.send(4);

        assert_eq!(queue.recv(), Some(1));
        assert_eq!(queue.recv(), Some(2));
        assert_eq!(queue.recv(), Some(3));
        assert_eq!(queue.recv(), None);
    }
}
