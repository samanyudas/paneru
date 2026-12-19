use accessibility_sys::{AXObserverRef, AXUIElementRef};
use core::ptr::NonNull;
use objc2_core_foundation::{CFRetained, CFString, kCFRunLoopDefaultMode};
use objc2_foundation::ns_string;
use std::ffi::c_void;
use stdext::function_name;
use tracing::{debug, error, warn};

use super::{CFStringRef, Pid};
use crate::errors::{Error, Result};
use crate::events::{Event, EventSender};
use crate::manager::ax_ffi;
use crate::util::{AXUIWrapper, add_run_loop, remove_run_loop};

/// `MissionControlHandler` manages observation of Mission Control related accessibility events from the Dock process.
/// It dispatches specific `Event` types when Mission Control actions (e.g., showing all windows, showing desktop) occur.
#[derive(Debug)]
pub(super) struct MissionControlHandler {
    /// The `EventSender` to dispatch Mission Control events.
    events: EventSender,
    /// An optional `AXUIWrapper` for the Dock application's UI element.
    element: Option<CFRetained<AXUIWrapper>>,
    /// An optional `AXUIWrapper` for the `AXObserver` instance.
    observer: Option<CFRetained<AXUIWrapper>>,
}

impl MissionControlHandler {
    /// Creates a new `MissionControlHandler` instance.
    ///
    /// # Arguments
    ///
    /// * `events` - An `EventSender` to send Mission Control related events.
    ///
    /// # Returns
    ///
    /// A new `MissionControlHandler`.
    pub(super) fn new(events: EventSender) -> Self {
        Self {
            events,
            element: None,
            observer: None,
        }
    }

    /// A constant array of `&str` representing the Mission Control accessibility event names that are observed.
    const EVENTS: [&str; 4] = [
        "AXExposeShowAllWindows",
        "AXExposeShowFrontWindows",
        "AXExposeShowDesktop",
        "AXExposeExit",
    ];

    /// Handles Mission Control accessibility notifications. It translates the notification string into a corresponding `Event`.
    ///
    /// # Arguments
    ///
    /// * `_observer` - The `AXObserverRef` (unused).
    /// * `_element` - The `AXUIElementRef` (unused).
    /// * `notification` - The name of the Mission Control notification as a string.
    fn mission_control_handler(
        &self,
        _observer: AXObserverRef,
        _element: AXUIElementRef,
        notification: &str,
    ) {
        let event = match notification {
            "AXExposeShowAllWindows" => Event::MissionControlShowAllWindows,
            "AXExposeShowFrontWindows" => Event::MissionControlShowFrontWindows,
            "AXExposeShowDesktop" => Event::MissionControlShowDesktop,
            "AXExposeExit" => Event::MissionControlExit,
            _ => {
                warn!("Unknown mission control event: {notification}");
                return;
            }
        };
        _ = self
            .events
            .send(event)
            .inspect_err(|err| error!("error sending event: {err}"));
    }

    fn dock_pid() -> Result<Pid> {
        super::process::pid_for_bundle_id(ns_string!("com.apple.dock"))
            .ok_or_else(|| Error::NotFound(format!("{}: can not find dock.", function_name!())))
    }

    /// Starts observing Mission Control accessibility notifications from the Dock process.
    /// It creates an `AXObserver` for the Dock application and registers for specific Mission Control events.
    /// The observer is then added to the run loop.
    ///
    /// # Returns
    ///
    /// `Ok(())` if observation is started successfully, otherwise `Err(Error)` if permissions are denied or setup fails.
    pub(super) fn observe(&mut self) -> Result<()> {
        let pid = MissionControlHandler::dock_pid()?;
        let element = ax_ffi::create_application(pid)?;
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

        for name in &Self::EVENTS {
            debug!("{name:?} {:?}", observer.as_ptr::<AXObserverRef>());
            let notification = CFString::from_static_str(name);
            // SAFETY: `observer`, `element`, and `notification` are valid CF objects, and `self`
            // is a non-null field of pinned `PlatformCallbacks` unregistered in `Drop`.
            match unsafe {
                ax_ffi::observer_add_notification(
                    &observer,
                    &element,
                    &notification,
                    std::ptr::from_mut(self).cast(),
                )
            } {
                Ok(()) | Err(accessibility_sys::kAXErrorNotificationAlreadyRegistered) => (),
                Err(result) => error!("error registering {name} for application {pid}: {result}"),
            }
        }
        // SAFETY: `kCFRunLoopDefaultMode` is an immutable Core Foundation constant.
        unsafe { add_run_loop(&observer, kCFRunLoopDefaultMode)? };
        self.observer = observer.into();
        self.element = element.into();
        Ok(())
    }

    /// Stops observing Mission Control accessibility notifications and cleans up resources.
    /// It removes all registered notifications from the `AXObserver` and invalidates the run loop source.
    ///
    /// # Side Effects
    ///
    /// - Deregisters `AXObserver` notifications.
    /// - Removes the `AXObserver` from the run loop.
    fn unobserve(&mut self) {
        if let Some((observer, element)) = self.observer.take().zip(self.element.as_ref()) {
            for name in &Self::EVENTS {
                debug!("{name:?} {:?}", observer.as_ptr::<AXObserverRef>());
                let notification = CFString::from_static_str(name);
                match ax_ffi::observer_remove_notification(&observer, element, &notification) {
                    Ok(()) | Err(accessibility_sys::kAXErrorNotificationAlreadyRegistered) => {}
                    Err(result) => error!("error unregistering {name}: {result}"),
                }
            }
            remove_run_loop(&observer);
            drop(observer);
        } else {
            warn!("unobserving without observe or element");
        }
    }

    /// The static callback function for the Mission Control `AXObserver`. It dispatches to the `mission_control_handler` method.
    /// This function is declared as `extern "C"`.
    ///
    /// # Arguments
    ///
    /// * `observer` - The `AXObserverRef` that invoked the callback.
    /// * `element` - The `AXUIElementRef` associated with the notification.
    /// * `notification` - The raw `CFStringRef` representing the notification name.
    /// * `context` - A raw pointer to the `MissionControlHandler` instance.
    extern "C" fn callback(
        observer: AXObserverRef,
        element: AXUIElementRef,
        notification: CFStringRef,
        context: *mut c_void,
    ) {
        let Some(notification) = NonNull::new(notification.cast_mut()) else {
            error!("nullptr 'notification' passed.");
            return;
        };

        if let Some(this) = NonNull::new(context).map(|this| {
            // SAFETY: `context` was registered from a `MissionControlHandler` inside pinned
            // `PlatformCallbacks`, unregistered on drop, and invoked on the main run loop.
            unsafe { this.cast::<MissionControlHandler>().as_ref() }
        }) {
            // SAFETY: Accessibility passes a valid `CFString` for the callback's duration,
            // and `notification` was verified non-null above.
            let notification = unsafe { notification.as_ref() }.to_string();
            this.mission_control_handler(observer, element, &notification);
        } else {
            error!("Zero passed to MissionControlHandler.");
        }
    }
}

impl Drop for MissionControlHandler {
    /// Unobserves Mission Control notifications when the `MissionControlHandler` is dropped.
    /// This ensures that system resources are properly released when the handler is no longer needed.
    fn drop(&mut self) {
        self.unobserve();
    }
}
