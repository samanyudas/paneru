use core::ptr::NonNull;
use objc2_core_graphics::{
    CGDirectDisplayID, CGDisplayChangeSummaryFlags, CGDisplayRegisterReconfigurationCallback,
    CGDisplayRemoveReconfigurationCallback, CGError,
};
use std::ffi::c_void;
use std::marker::PhantomPinned;
use std::pin::Pin;
use tracing::{debug, error, info, warn};

use crate::errors::{Error, Result};
use crate::events::{Event, EventSender};
use crate::util::ScopeGuard;

pub(super) struct DisplayHandler {
    events: EventSender,
    _pin: PhantomPinned,
}

pub(super) type PinnedDisplayHandler =
    ScopeGuard<Pin<Box<DisplayHandler>>, Box<dyn FnOnce(&mut Pin<Box<DisplayHandler>>)>>;

impl DisplayHandler {
    pub(super) fn new(events: EventSender) -> Self {
        Self {
            events,
            _pin: PhantomPinned,
        }
    }

    pub(super) fn start(self) -> Result<PinnedDisplayHandler> {
        info!(" Registering display handler");
        let mut pinned = Box::pin(self);
        // SAFETY: `get_unchecked_mut` returns a non-null reference, and we only take its
        // address without moving `self` while it remains pinned until the guard drops.
        let this = unsafe { NonNull::new_unchecked(pinned.as_mut().get_unchecked_mut()) }.as_ptr();
        // SAFETY: `this` points to the pinned `DisplayHandler`, which remains alive until
        // the scope guard unregisters `Self::callback` on drop.
        let result =
            unsafe { CGDisplayRegisterReconfigurationCallback(Some(Self::callback), this.cast()) };
        if result != CGError::Success {
            return Err(Error::PermissionDenied(format!(
                "registering display handler callback: {result:?}",
            )));
        }
        Ok(ScopeGuard::new(
            pinned,
            Box::new(|pin: &mut Pin<Box<Self>>| {
                info!("Unregistering display handler");
                // SAFETY: `get_unchecked_mut` returns a non-null reference, and we only take
                // its address without moving `self`.
                let this =
                    unsafe { NonNull::new_unchecked(pin.as_mut().get_unchecked_mut()) }.as_ptr();
                // SAFETY: `Self::callback` and `this` match the registration from `start`,
                // and `pin` is still alive while unregistering.
                unsafe {
                    CGDisplayRemoveReconfigurationCallback(Some(Self::callback), this.cast())
                };
            }),
        ))
    }

    extern "C-unwind" fn callback(
        display_id: CGDirectDisplayID,
        flags: CGDisplayChangeSummaryFlags,
        context: *mut c_void,
    ) {
        if let Some(this) = NonNull::new(context).map(|this| {
            // SAFETY: `context` was registered from a pinned `DisplayHandler` in `start` and
            // remains valid for shared access until the guard unregisters this callback.
            unsafe { this.cast::<DisplayHandler>().as_ref() }
        }) {
            this.display_handler(display_id, flags);
        } else {
            error!("Zero passed to Display Handler.");
        }
    }

    fn display_handler(&self, display_id: CGDirectDisplayID, flags: CGDisplayChangeSummaryFlags) {
        debug!("display change {display_id:?}: {flags:?}");
        let event = if flags.contains(CGDisplayChangeSummaryFlags::AddFlag) {
            Event::DisplayAdded { display_id }
        } else if flags.contains(CGDisplayChangeSummaryFlags::RemoveFlag) {
            Event::DisplayRemoved { display_id }
        } else if flags.contains(CGDisplayChangeSummaryFlags::MovedFlag) {
            Event::DisplayMoved { display_id }
        } else if flags.contains(CGDisplayChangeSummaryFlags::DesktopShapeChangedFlag) {
            Event::DisplayResized { display_id }
        } else if flags.contains(CGDisplayChangeSummaryFlags::BeginConfigurationFlag) {
            Event::DisplayConfigured { display_id }
        } else {
            // Changes to the main display, mode or mirroring also need a full
            // scan, even when macOS does not send an add/remove/move flag.
            Event::DisplayConfigured { display_id }
        };
        _ = self
            .events
            .send(event)
            .inspect_err(|err| warn!("error sending event: {err}"));
    }
}
