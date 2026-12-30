use core::ptr::NonNull;
use std::ffi::c_void;
use std::sync::{PoisonError, RwLock};
use stdext::function_name;
use tracing::{Level, debug, error, instrument};

use crate::errors::Result;
use crate::events::{DestroySource, Event, EventSender};
use crate::manager::skylight::{SLSMainConnectionID, SLSSpaceGetType};
use crate::platform::{ConnID, OSStatus, WinID, WorkspaceId};
use crate::util::MacResult;

unsafe extern "C" {
    fn SLSRegisterConnectionNotifyProc(
        cid: ConnID,
        callback: extern "C" fn(u32, *mut c_void, usize, *mut c_void, ConnID),
        event: u32,
        data: *mut c_void,
    ) -> OSStatus;
}

pub(super) struct NotifyHandler {
    events: EventSender,
    conn: ConnID,
}

struct NotifyState {
    conn: ConnID,
    events: RwLock<Option<EventSender>>,
}

/// Active handle for `SkyLight` connection notifications.
///
/// `SkyLight` retains the raw context pointer passed to
/// `SLSRegisterConnectionNotifyProc`, so the small [`NotifyState`] backing it
/// stays allocated for the process lifetime while `Drop` clears `events` to
/// silence any late callbacks and close the event sender cleanly.
pub(super) struct PinnedNotifyHandler {
    state: &'static NotifyState,
}

impl Drop for PinnedNotifyHandler {
    fn drop(&mut self) {
        debug!("Stopping notify handler");
        *self
            .state
            .events
            .write()
            .unwrap_or_else(PoisonError::into_inner) = None;
    }
}

impl NotifyHandler {
    pub(super) fn new(events: EventSender) -> Self {
        Self {
            events,
            // SAFETY: `SLSMainConnectionID` has no preconditions and returns the process's
            // default SkyLight connection ID.
            conn: unsafe { SLSMainConnectionID() },
        }
    }

    pub(super) fn start(self) -> Result<PinnedNotifyHandler> {
        debug!("Registering notify handler");
        let cid = self.conn;
        let state: &'static NotifyState = Box::leak(Box::new(NotifyState {
            conn: cid,
            events: RwLock::new(Some(self.events)),
        }));
        // Wrap before registering so a partial failure clears `events` via `Drop`.
        let handle = PinnedNotifyHandler { state };
        let context = std::ptr::from_ref(state).cast_mut().cast();
        let events = [
            SpaceEvent::Created,
            SpaceEvent::CurrentChanged,
            SpaceEvent::Destroyed,
            SpaceEvent::WindowDestroyed,
        ];
        for event in events {
            // SAFETY: `cid` is the main SkyLight connection, `Self::callback` matches the
            // C notify proc ABI, and `context` points to a leaked `'static NotifyState`
            // that remains valid for the entire process lifetime.
            unsafe { SLSRegisterConnectionNotifyProc(cid, Self::callback, event as u32, context) }
                .to_result(function_name!())?;
        }

        Ok(handle)
    }

    extern "C" fn callback(
        event_id: u32,
        data: *mut c_void,
        len: usize,
        context: *mut c_void,
        cid: ConnID,
    ) {
        if let Some(state) = NonNull::new(context).map(|ptr| {
            // SAFETY: `context` was created from `&'static NotifyState` in `start()`,
            // and the callback only takes a shared `&NotifyState`.
            unsafe { ptr.cast::<NotifyState>().as_ref() }
        }) {
            state.notify_handler(event_id, data, len, cid);
        } else {
            error!("Zero passed to Notify Handler.");
        }
    }
}

impl NotifyState {
    #[instrument(level = Level::DEBUG, skip_all, fields(event_id = event_id, len = len))]
    fn notify_handler(&self, event_id: u32, data: *mut c_void, len: usize, _cid: ConnID) {
        let Ok(event) = SpaceEvent::try_from(event_id) else {
            debug!("Unknown event received: {event_id}");
            return;
        };
        let Some(events) = self
            .events
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
        else {
            return;
        };

        match event {
            SpaceEvent::Destroyed => {
                // SAFETY: SkyLight provides `len` readable bytes at `data` for this callback.
                if let Some(space_id) = unsafe { from_bytes::<WorkspaceId>(data, len) }
                    && space_id != 0
                {
                    _ = events.send(Event::SpaceDestroyed { space_id });
                }
            }

            SpaceEvent::CurrentChanged => {
                // SAFETY: SkyLight provides `len` readable bytes at `data` for this callback.
                if let Some(space_id) = unsafe { from_bytes::<WorkspaceId>(data, len) }
                    && space_id != 0
                {
                    _ = events.send(Event::SpaceCurrentChanged { space_id });
                }
            }

            SpaceEvent::Created => {
                // SAFETY: SkyLight provides `len` readable bytes at `data` for this callback.
                if let Some(space_id) = unsafe { from_bytes::<WorkspaceId>(data, len) }
                    && space_id != 0
                {
                    // SAFETY: `self.conn` is the main SkyLight connection and `space_id`
                    // is passed by value.
                    let space_type = unsafe { SLSSpaceGetType(self.conn, space_id) };
                    if space_type == 0 {
                        _ = events.send(Event::SpaceCreated { space_id });
                    } else {
                        debug!("{event:?} space = {space_id}, space_type = {space_type}");
                    }
                }
            }

            SpaceEvent::WindowDestroyed => {
                let offset = std::mem::size_of::<u64>();
                // SAFETY: `SkyLight` provides `len` readable bytes at `data`.
                if let Some(space) = unsafe { from_bytes::<WorkspaceId>(data, len) }
                    // SAFETY: `from_bytes::<WorkspaceId>` verified `data` is non-null
                    // and `len >= offset`, so `data.byte_add(offset)` has `len - offset`
                    // readable bytes remaining.
                    && let Some(window_id) = unsafe {
                        from_bytes::<WinID>(data.byte_add(offset), len.saturating_sub(offset))
                    }
                {
                    debug!("{event:?} space = {space}, window_id = {window_id}");
                    _ = events.send(Event::WindowDestroyed {
                        window_id,
                        source: DestroySource::SpaceNotification,
                    });
                }
            }
        }
    }
}

/// Reads an unaligned value of type `T` from a `SkyLight` notification payload.
///
/// # Safety
///
/// When `data` is non-null, it must point to at least `len` valid readable bytes,
/// and any bit pattern of size `size_of::<T>()` must be valid for `T`.
unsafe fn from_bytes<T: Copy>(data: *const c_void, len: usize) -> Option<T> {
    let size = std::mem::size_of::<T>();
    (!data.is_null() && len >= size).then(|| {
        // SAFETY: Caller guarantees `data` has at least `len >= size` readable bytes
        // and any bit pattern is valid for `T`.
        unsafe { std::ptr::read_unaligned(data.cast::<T>()) }
    })
}

// Credits for reverse-engineered SkyLight CGS notification IDs:
// - https://github.com/asmagill/hs._asm.undocumented.spaces/blob/master/CGSSpace.h
// - https://github.com/koekeishiya/yabai/blob/d55a647913ab72d8d8b348bee2d3e59e52ce4a5d/src/misc/extern.h
// - https://github.com/acsandmann/rift
// Full catalog of observed IDs and payload layouts: docs/skylight-notifications.md.
#[repr(u32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum SpaceEvent {
    WindowDestroyed = 1326,
    Created = 1327,
    Destroyed = 1328,
    CurrentChanged = 1329,
}

impl TryFrom<u32> for SpaceEvent {
    type Error = u32;

    fn try_from(value: u32) -> std::result::Result<Self, Self::Error> {
        match value {
            1326 => Ok(Self::WindowDestroyed),
            1327 => Ok(Self::Created),
            1328 => Ok(Self::Destroyed),
            1329 => Ok(Self::CurrentChanged),
            other => Err(other),
        }
    }
}
