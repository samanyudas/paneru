use accessibility_sys::{
    AXIsProcessTrusted, AXIsProcessTrustedWithOptions, kAXListRole, kAXTrustedCheckOptionPrompt,
};
use bevy::ecs::resource::Resource;
use bevy::math::{IRect, IVec2};
use bevy::tasks::{AsyncComputeTaskPool, Task};
use core::ptr::NonNull;
use derive_more::{DerefMut, with_trait::Deref};
use notify::{RecursiveMode, Watcher};
use objc2_app_kit::NSRunningApplication;
use objc2_core_foundation::{
    CFArray, CFBoolean, CFDictionary, CFMutableData, CFNumber, CFPreferencesAppSynchronize,
    CFPreferencesGetAppBooleanValue, CFRetained, CFString, CFType, CGPoint, CGRect, CGSize,
    kCFBooleanTrue,
};
use objc2_core_graphics::{
    CGAssociateMouseAndMouseCursorPosition, CGDirectDisplayID, CGDisplayBounds,
    CGDisplayCopyDisplayMode, CGDisplayIsBuiltin, CGDisplayMode, CGError, CGEventSource,
    CGEventSourceStateID, CGGetActiveDisplayList, CGMainDisplayID, CGMouseButton,
    CGRectMakeWithDictionaryRepresentation, CGWarpMouseCursorPosition, CGWindowLevelForKey,
    CGWindowLevelKey, CGWindowListCopyWindowInfo, CGWindowListCreateDescriptionFromArray,
    CGWindowListOption, kCGNullWindowID, kCGWindowBounds, kCGWindowLayer, kCGWindowNumber,
    kCGWindowOwnerPID,
};
use objc2_foundation::{NSBundle, NSString, ns_string};
use std::collections::{HashMap, HashSet};
use std::ffi::c_void;
use std::path::Path;
use std::ptr::{null, null_mut};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};
use stdext::function_name;
use tracing::{Level, debug, error, info, instrument, trace, warn};

use crate::config::Config;
use crate::errors::{Error, Result};
use crate::events::{Event, EventSender};
use crate::platform::slice_tap::{self, SlicePress};
use crate::platform::{ConnID, Pid, ProcessSerialNumber, WinID, WorkspaceId};
use crate::util::{AXUIAttributes, MacResult, create_array, round_px, symlink_target};
use app::ApplicationOS;
pub use app::{Application, ApplicationApi};
pub use display::{Display, DockFrame};
pub(crate) use process::ProcessKvoContext;
pub use process::{Process, ProcessApi};
use skylight::{
    SLSCopyActiveMenuBarDisplayIdentifier, SLSCopyManagedDisplaySpaces, SLSCopySpacesForWindows,
    SLSCopyWindowsWithOptionsAndTags, SLSFindWindowAndOwner, SLSGetConnectionIDForPSN,
    SLSGetCurrentCursorLocation, SLSGetSpaceManagementMode, SLSMainConnectionID,
    SLSManagedDisplayGetCurrentSpace, SLSMoveWindowsToManagedSpace, SLSNewConnection,
    SLSSpaceGetType, SLSWindowIsOrderedIn, SLSWindowIteratorAdvance,
    SLSWindowIteratorGetAttributes, SLSWindowIteratorGetBounds, SLSWindowIteratorGetParentID,
    SLSWindowIteratorGetTags, SLSWindowIteratorGetWindowID, SLSWindowQueryResultCopyWindows,
    SLSWindowQueryWindows,
};
pub use window_writer::Answer;
pub(crate) use windows::forget_enhanced_ui_state;
pub use windows::{
    Margins, Window, WindowApi, WindowOS, WindowPadding, ax_window_id, try_ax_window_id,
};

pub mod app;
pub(crate) mod ax_ffi;
mod display;
mod process;
pub(crate) mod skylight;
mod space_hop;
pub mod window_writer;
mod windows;

pub type Origin = IVec2;
pub type Size = IVec2;

pub fn origin_from(point: CGPoint) -> Origin {
    Origin::new(round_px(point.x), round_px(point.y))
}

pub fn origin_to(point: Origin) -> CGPoint {
    CGPoint::new(point.x.into(), point.y.into())
}

pub fn size_from(size: CGSize) -> Size {
    Size::new(round_px(size.width), round_px(size.height))
}

pub fn irect_from(rect: CGRect) -> IRect {
    let origin = origin_from(rect.origin);
    IRect::from_corners(origin, origin + size_from(rect.size))
}

fn display_backing_scale(id: CGDirectDisplayID) -> f64 {
    let Some(mode) = CGDisplayCopyDisplayMode(id) else {
        return 1.0;
    };
    let width = CGDisplayMode::width(Some(&mode));
    let pixel_width = CGDisplayMode::pixel_width(Some(&mode));
    if width == 0 || pixel_width == 0 {
        return 1.0;
    }
    #[expect(
        clippy::cast_precision_loss,
        reason = "screen coordinates and counts fit well within floating-point precision"
    )]
    let scale = (pixel_width as f64) / (width as f64);
    if scale.is_finite() && scale > 0.0 {
        scale
    } else {
        1.0
    }
}

#[cfg(test)]
mod geometry_tests {
    use super::*;

    #[test]
    fn odd_sized_ax_frame_keeps_its_origin_and_size() {
        let frame = CGRect::new(CGPoint::new(0.0, 20.0), CGSize::new(399.0, 701.0));

        assert_eq!(irect_from(frame), IRect::new(0, 20, 399, 721));
    }
}

/// Result of scanning an already-running application's windows at startup.
pub struct ExistingApplicationWindows {
    pub windows: Vec<Window>,
    pub offscreen: Vec<WinID>,
    /// Whether `app.window_list` answered without timing out.
    pub complete: bool,
}

pub trait WindowManagerApi: Send + Sync {
    fn new_application(&self, process: &dyn ProcessApi) -> Result<Application>;
    /// Asks the app with `pid` one Accessibility question on a worker thread.
    /// The task resolves to `false` when the app did not answer in time, as
    /// when its main thread is busy. Returns a task so the main loop never
    /// waits on a busy app.
    fn probe_accessibility(&self, pid: Pid) -> Task<bool>;
    fn present_displays(&self) -> Vec<(Display, Vec<WorkspaceId>)>;
    fn active_display_id(&self) -> Result<u32>;
    fn active_display_space(&self, display_id: CGDirectDisplayID) -> Result<WorkspaceId>;
    /// Whether `display_id` shows a full-screen Space.
    fn is_fullscreen_space(&self, display_id: CGDirectDisplayID) -> bool;
    /// Whether macOS made `space_id` for a full-screen app.
    fn space_is_fullscreen(&self, space_id: WorkspaceId) -> bool;
    fn warp_mouse(&self, origin: Origin);
    /// Focuses the desktop of the display with `bounds`, which makes that
    /// display the active one without moving the pointer.
    fn focus_desktop(&self, bounds: IRect) -> Result<()>;
    /// Brings the app with `pid` to the front, and its Space with it.
    fn activate_application(&self, pid: Pid);
    /// Asks macOS to show ordinary Space `space_id` on the display with
    /// `bounds`, without the help of a window there. The keyboard is nowhere
    /// until [`Self::finish_space_switch`].
    fn switch_to_space(&self, space_id: WorkspaceId, bounds: IRect) -> Result<()>;
    fn finish_space_switch(&self);
    fn find_existing_application_windows(
        &self,
        app: &mut Application,
        spaces: &[WorkspaceId],
        config: &Config,
    ) -> Result<ExistingApplicationWindows>;
    fn find_window_at_point(&self, point: &CGPoint) -> Result<WinID>;
    /// Posts `press` again at `point`, where a real mouse's presses enter,
    /// which moves the pointer there.
    fn post_press(&self, press: &SlicePress, point: CGPoint);
    /// Cancels held press `press_id` in the event tap when replay becomes
    /// impossible, so later clicks are not swallowed until `GIVE_UP`.
    fn cancel_press(&self, press_id: u32);
    fn windows_in_workspace(&self, space_id: WorkspaceId) -> Result<Vec<WinID>>;
    /// Whether the window server has the window ordered in. A failed query is
    /// an `Err`, never an answer: it is no evidence the window exists or is gone.
    fn window_ordered_in(&self, window_id: WinID) -> Result<bool>;
    /// Whether the screen is locked. While it is, every AX read from another
    /// process fails, so an AX answer is no evidence a window is gone.
    fn screen_locked(&self) -> bool;
    /// Uncached screen-lock read that queries macOS directly and refreshes the
    /// cache. Used before destructive window-removal decisions so a cached
    /// `false` from before sleep cannot drop locked windows on wake.
    fn screen_locked_fresh(&self) -> bool;
    /// Returns `true` when macOS reports no active displays or any display with
    /// no spaces yet (e.g. mid-reconfiguration or lid-closed transition).
    fn displays_unsettled(&self) -> bool;
    /// Whether this process currently holds Accessibility permission.
    fn accessibility_trusted(&self) -> bool;
    /// The Dock as the Dock itself shows it, or `None` when it cannot be read,
    /// as while the screen is locked.
    fn dock_frame(&self) -> Option<DockFrame>;
    /// The system menu bar height for `display_id` (`0` when auto-hidden), or
    /// `None` when the backend does not supply live updates.
    fn display_menubar_height(&self, display_id: CGDirectDisplayID) -> Option<i32>;
    fn quit(&self) -> Result<()>;
    fn setup_config_watcher(&self, path: &Path) -> Result<Box<dyn Watcher>>;
    /// Returns the current cursor position in absolute CG coordinates.
    fn cursor_position(&self) -> Option<CGPoint>;
    /// Whether the left mouse button is down right now, as the window
    /// server sees it, whatever events the tap did or did not deliver.
    fn left_button_down(&self) -> bool;
    /// Sets per-window brightness (`0.0` = normal, `1.0` = bright,
    /// `-1.0` = dark) in a single `WindowServer` call.
    fn dim_windows(&self, windows: &[(WinID, f32)]);
    /// Onscreen floating/PiP overlay windows (such as Chromium or `PIPAgent`
    /// Picture-in-Picture windows) that may not be tracked as ECS entities.
    fn floating_overlay_window_ids(&self) -> Vec<WinID>;
    fn windows_on_screen(&self) -> Option<Vec<WinID>>;
    /// Every window that exists right now, on any Space, minimized or not.
    fn all_window_ids(&self) -> Vec<WinID>;
    /// The process that owns `window_id`, as the window server knows it,
    /// without asking any app. `None` when no such window exists.
    fn window_owner(&self, window_id: WinID) -> Option<Pid>;
    /// Asks every window writer whose pid is not in `keep_open` to finish its
    /// sink once queued work drains, without waiting.
    fn finish_window_sinks_except(&self, keep_open: &[Pid]);
    /// Waits up to `timeout` for every window move, resize, and raise asked for
    /// so far to reach its app, without waiting on queued Accessibility
    /// questions or sink finishes. Returns whether all of them landed.
    fn wait_window_writes_landed(&self, timeout: Duration) -> bool;
    /// Waits up to `timeout` for every window move and resize asked for so
    /// far to reach its app. Returns whether all of them did.
    fn flush_window_writes(&self, timeout: Duration) -> bool;
    /// Drops every window move, resize, and raise that has not reached its app
    /// yet. Those asked for after this go out as usual.
    fn cancel_window_writes(&self);
    fn abort_window_writes(&self, timeout: Duration) -> bool;
}

#[derive(Deref, DerefMut, Resource)]
pub struct WindowManager(pub Box<dyn WindowManagerApi>);

pub struct WindowManagerOS {
    main_cid: ConnID,
    event_sender: EventSender,
    resolver: app::WindowResolver,
    display_uuids: Mutex<HashMap<CGDirectDisplayID, String>>,
}

impl WindowManagerOS {
    pub fn new(event_sender: EventSender) -> Self {
        // SAFETY: `SLSMainConnectionID` takes no arguments and returns this process's SkyLight
        // connection ID.
        let main_cid = unsafe { SLSMainConnectionID() };
        debug!("My connection id: {main_cid}");
        let resolver = app::WindowResolver::new(event_sender.clone());

        Self {
            main_cid,
            event_sender,
            resolver,
            display_uuids: Mutex::new(HashMap::new()),
        }
    }

    fn cached_display_uuid(&self, display_id: CGDirectDisplayID) -> Result<CFRetained<CFString>> {
        if let Ok(cache) = self.display_uuids.lock()
            && let Some(uuid) = cache.get(&display_id)
        {
            return Ok(CFString::from_str(uuid));
        }
        let uuid = Display::uuid_from_id(display_id)?;
        if let Ok(mut cache) = self.display_uuids.lock() {
            cache.insert(display_id, uuid.to_string());
        }
        Ok(uuid)
    }

    fn active_display_uuid(&self) -> Result<CFRetained<CFString>> {
        // SAFETY: `self.main_cid` is a valid SkyLight connection ID, and
        // `SLSCopyActiveMenuBarDisplayIdentifier` follows the Core Foundation Copy rule returning
        // a `+1` retained `CFStringRef` (or null), checked non-null before `CFRetained::from_raw`.
        unsafe {
            let ptr = SLSCopyActiveMenuBarDisplayIdentifier(self.main_cid);
            let ptr = NonNull::new(ptr.cast_mut()).ok_or(Error::NotFound(format!(
                "can not find active display for connection {}.",
                self.main_cid
            )))?;
            Ok(CFRetained::from_raw(ptr))
        }
    }

    fn connection_for_process(&self, psn: ProcessSerialNumber) -> Option<ConnID> {
        let mut connection: ConnID = 0;
        // SAFETY: `self.main_cid` is a valid SkyLight connection ID, `&psn` is a valid
        // `ProcessSerialNumber` reference, and `&mut connection` is a valid writable out-pointer.
        unsafe { SLSGetConnectionIDForPSN(self.main_cid, &psn, &mut connection) };
        (connection != 0).then_some(connection)
    }
}

fn as_cf_string(ns: &NSString) -> &CFString {
    // SAFETY: `NSString` and `CFString` are toll-free bridged on macOS.
    unsafe { &*(&raw const *ns).cast::<CFString>() }
}

/// Extracts an integer from `value` only when its `CoreFoundation` type ID is
/// `CFNumber` and it is not a floating-point representation.
#[must_use]
fn cf_int_i64(value: &CFType) -> Option<i64> {
    value
        .downcast_ref::<CFNumber>()
        .filter(|n| !n.is_float_type())
        .and_then(CFNumber::as_i64)
}

#[must_use]
fn cf_space_id(value: &CFType) -> Option<WorkspaceId> {
    cf_int_i64(value)
        .and_then(|v| u64::try_from(v).ok())
        .filter(|&id| id != 0)
}

/// Safely queries active `CoreGraphics` display IDs without exposing
/// uninitialized memory if `CGGetActiveDisplayList` fails.
fn active_display_ids() -> Vec<CGDirectDisplayID> {
    let mut count = 0u32;
    // SAFETY: Passing `max_displays = 0` and a null buffer queries only the display count
    // into the valid writable `&raw mut count` pointer.
    let err = unsafe { CGGetActiveDisplayList(0, null_mut(), &raw mut count) };
    if err != CGError::Success || count == 0 {
        return Vec::new();
    }
    let len = usize::try_from(count).unwrap_or(0);
    let mut ids = vec![0u32; len];
    let mut actual = 0u32;
    // SAFETY: `ids` has `len == count as usize` initialized elements and `&raw mut actual`
    // is a valid writable `u32` out-pointer.
    let err = unsafe { CGGetActiveDisplayList(count, ids.as_mut_ptr(), &raw mut actual) };
    if err != CGError::Success {
        return Vec::new();
    }
    ids.truncate(usize::try_from(actual).unwrap_or(0).min(len));
    ids
}

fn active_display_table(
    cid: ConnID,
    display_ids: &[CGDirectDisplayID],
) -> Vec<(CGDirectDisplayID, String, WorkspaceId)> {
    display_ids
        .iter()
        .map(|&id| {
            let (uuid_str, current_space) = match Display::uuid_from_id(id) {
                Ok(uuid) => {
                    // SAFETY: `cid` is a valid SkyLight connection ID and `uuid` is a live
                    // retained `CFString`.
                    let cur = unsafe { SLSManagedDisplayGetCurrentSpace(cid, &raw const *uuid) };
                    (uuid.to_string(), cur)
                }
                Err(_) => (String::new(), 0),
            };
            (id, uuid_str, current_space)
        })
        .collect()
}

/// Resolves an opaque `SkyLight` `"Display Identifier"` (`"Main"` or UUID) to a
/// `CGDirectDisplayID` without letting `"Main"` shadow external displays.
///
/// Priority:
/// 1. Exact UUID match against `active_displays` `(display_id, uuid, current_space)`.
/// 2. Active-Space match (`current_space` matches `SLSManagedDisplayGetCurrentSpace` for that display).
/// 3. `"Main"` fallback to `main_display_id` (`CGMainDisplayID()`).
#[must_use]
fn resolve_skylight_display_id<S: AsRef<str>>(
    identifier: &str,
    current_space: WorkspaceId,
    main_display_id: CGDirectDisplayID,
    active_displays: &[(CGDirectDisplayID, S, WorkspaceId)],
) -> Option<CGDirectDisplayID> {
    if let Some((id, _, _)) = active_displays
        .iter()
        .find(|(_, uuid, _)| !uuid.as_ref().is_empty() && uuid.as_ref() == identifier)
    {
        return Some(*id);
    }
    if current_space != 0
        && let Some((id, _, _)) = active_displays
            .iter()
            .find(|(_, _, active_sid)| *active_sid == current_space)
    {
        return Some(*id);
    }
    (identifier == "Main" && main_display_id != 0).then_some(main_display_id)
}

/// Reads and validates `SLSCopyManagedDisplaySpaces` in a single `WindowServer` call,
/// reusing a pre-fetched `active_display_table` snapshot.
fn read_managed_display_spaces_for_table(
    cid: ConnID,
    active_displays: &[(CGDirectDisplayID, String, WorkspaceId)],
) -> Result<HashMap<CGDirectDisplayID, Vec<WorkspaceId>>> {
    // SAFETY: `cid` is a valid SkyLight connection ID from `SLSMainConnectionID`.
    let raw_list = NonNull::new(unsafe { SLSCopyManagedDisplaySpaces(cid) })
        .map(|ptr| {
            // SAFETY: `SLSCopyManagedDisplaySpaces` follows the Core Foundation Copy rule,
            // so a non-null pointer is a `+1` retained `CFArray` adopted by `CFRetained::from_raw`.
            unsafe { CFRetained::from_raw(ptr) }
        })
        .ok_or_else(|| {
            Error::PermissionDenied(format!("can not copy managed display spaces for {cid}."))
        })?;
    if raw_list.is_empty() {
        return Err(Error::NotFound(format!(
            "SLSCopyManagedDisplaySpaces returned zero displays for {cid}."
        )));
    }

    let main_display = CGMainDisplayID();
    let k_disp_id = as_cf_string(ns_string!("Display Identifier"));
    let k_current = as_cf_string(ns_string!("Current Space"));
    let k_id64 = as_cf_string(ns_string!("id64"));
    let k_spaces = as_cf_string(ns_string!("Spaces"));

    let mut seen_displays = HashSet::with_capacity(raw_list.len());
    let mut seen_spaces = HashSet::new();
    let mut result = HashMap::with_capacity(raw_list.len());

    for entry in raw_list.iter() {
        let display_dict = entry
            .downcast::<CFDictionary>()
            .map_err(|_| Error::InvalidInput("non-dict display entry".into()))?;
        // SAFETY: Each display dictionary from `SLSCopyManagedDisplaySpaces` has `CFString`
        // keys and `CFType` values checked via runtime downcasts below.
        let display_dict = unsafe { display_dict.cast_unchecked::<CFString, CFType>() };
        let identifier = display_dict
            .get(k_disp_id)
            .and_then(|v| v.downcast_ref::<CFString>().map(ToString::to_string))
            .filter(|id| !id.is_empty())
            .ok_or_else(|| Error::InvalidInput("missing Display Identifier".into()))?;
        let current_dict = display_dict
            .get(k_current)
            .and_then(|v| v.downcast::<CFDictionary>().ok())
            .ok_or_else(|| Error::InvalidInput("missing Current Space".into()))?;
        // SAFETY: `"Current Space"` is a `CFDictionary` with `CFString` keys and `CFType` values.
        let current_dict = unsafe { current_dict.cast_unchecked::<CFString, CFType>() };
        let current_space = current_dict
            .get(k_id64)
            .and_then(|v| cf_space_id(&v))
            .ok_or_else(|| Error::InvalidInput("missing Current Space id64".into()))?;
        let display_id =
            resolve_skylight_display_id(&identifier, current_space, main_display, active_displays)
                .ok_or_else(|| {
                    Error::NotFound(format!("unresolved display identifier '{identifier}'"))
                })?;
        if display_id == 0 || !seen_displays.insert(display_id) {
            return Err(Error::InvalidInput(format!(
                "invalid or duplicate display id {display_id} in SLSCopyManagedDisplaySpaces"
            )));
        }
        let spaces_arr = display_dict
            .get(k_spaces)
            .and_then(|v| v.downcast::<CFArray>().ok())
            .ok_or_else(|| {
                Error::PermissionDenied(format!(
                    "could not get any spaces for display '{identifier}'"
                ))
            })?;
        // SAFETY: Elements of `"Spaces"` are Core Foundation objects (`CFType`) downcast below.
        let spaces_arr = unsafe { spaces_arr.cast_unchecked::<CFType>() };
        let mut spaces = Vec::with_capacity(spaces_arr.len());
        for item in spaces_arr.iter() {
            let space = item
                .downcast::<CFDictionary>()
                .map_err(|_| Error::InvalidInput("non-dict space entry".into()))?;
            // SAFETY: Each space entry is a `CFDictionary` with `CFString` keys and `CFType` values.
            let space = unsafe { space.cast_unchecked::<CFString, CFType>() };
            let space_id = space
                .get(k_id64)
                .and_then(|v| cf_space_id(&v))
                .ok_or_else(|| Error::InvalidInput("invalid space id64".into()))?;
            if !seen_spaces.insert(space_id) {
                return Err(Error::InvalidInput(format!(
                    "duplicate space id {space_id} in SLSCopyManagedDisplaySpaces"
                )));
            }
            spaces.push(space_id);
        }
        if spaces.is_empty() || !spaces.contains(&current_space) {
            return Err(Error::InvalidInput(format!(
                "display {display_id} active space {current_space} missing from its Spaces list"
            )));
        }
        result.insert(display_id, spaces);
    }
    Ok(result)
}

impl WindowManagerApi for WindowManagerOS {
    fn new_application(&self, process: &dyn ProcessApi) -> Result<Application> {
        let connection = self.connection_for_process(process.psn());
        ApplicationOS::new(
            connection,
            process,
            &self.event_sender,
            self.resolver.sender(),
        )
        .map(|app| Application::new(Box::new(app)))
    }

    fn probe_accessibility(&self, pid: Pid) -> Task<bool> {
        AsyncComputeTaskPool::get().spawn(async move { app::answers_accessibility(pid) })
    }

    #[instrument(level = Level::DEBUG, skip_all, ret)]
    fn present_displays(&self) -> Vec<(Display, Vec<WorkspaceId>)> {
        let displays = active_display_ids();
        if displays.is_empty() {
            return vec![];
        }
        let table = active_display_table(self.main_cid, &displays);
        let Ok(mut spaces_by_display) =
            read_managed_display_spaces_for_table(self.main_cid, &table)
                .inspect_err(|err| warn!("unable to read managed display spaces: {err}"))
        else {
            return vec![];
        };
        let mut fresh_uuids = HashMap::with_capacity(table.len());
        let resolved: Vec<_> = table
            .into_iter()
            .filter_map(|(id, uuid_str, _)| {
                let workspaces = spaces_by_display.remove(&id)?;
                let bounds = CGDisplayBounds(id);
                let menubar_height = Display::system_menubar_height(id);
                debug!("menubar height: {menubar_height}");
                let uuid = (!uuid_str.is_empty()).then(|| {
                    fresh_uuids.insert(id, uuid_str.clone());
                    uuid_str
                });
                let display = Display::new(id, irect_from(bounds), menubar_height)
                    .with_uuid(uuid)
                    .with_builtin(CGDisplayIsBuiltin(id))
                    .with_backing_scale(display_backing_scale(id));
                Some((display, workspaces))
            })
            .collect();
        if let Ok(mut cache) = self.display_uuids.lock() {
            *cache = fresh_uuids;
        }
        resolved
    }

    #[instrument(level = Level::TRACE, skip_all, ret)]
    fn active_display_id(&self) -> Result<u32> {
        let uuid = self.active_display_uuid()?;
        Display::id_from_uuid(&uuid)
    }

    fn active_display_space(&self, display_id: CGDirectDisplayID) -> Result<WorkspaceId> {
        self.cached_display_uuid(display_id).map(|uuid| {
            // SAFETY: `self.main_cid` is a valid SkyLight connection ID and `uuid` is a live
            // retained `CFString`.
            unsafe { SLSManagedDisplayGetCurrentSpace(self.main_cid, &raw const *uuid) }
        })
    }

    fn is_fullscreen_space(&self, display_id: CGDirectDisplayID) -> bool {
        self.active_display_space(display_id)
            .is_ok_and(|space_id| self.space_is_fullscreen(space_id))
    }

    fn space_is_fullscreen(&self, space_id: WorkspaceId) -> bool {
        // SAFETY: `self.main_cid` is a valid SkyLight connection ID and `space_id` is a plain
        // workspace identifier.
        let space_type = unsafe { SLSSpaceGetType(self.main_cid, space_id) };
        space_type == 4
    }

    #[instrument(level = Level::DEBUG, skip_all, fields(?origin))]
    fn warp_mouse(&self, origin: Origin) {
        // Drop the local-event suppression interval to zero so HID mouse
        // events resume immediately after the warp. The default 250ms
        // interval drops physical mouse motion in that window, making the
        // cursor feel "stuck" at the warped position.
        #[expect(
            deprecated,
            reason = "no replacement API clears CGWarpMouseCursorPosition's 250ms HID suppression interval"
        )]
        objc2_core_graphics::CGSetLocalEventsSuppressionInterval(0.0);
        CGWarpMouseCursorPosition(origin_to(origin));
        // Re-associate the mouse and cursor so HID input continues to drive
        // the cursor immediately after the warp.
        CGAssociateMouseAndMouseCursorPosition(true);
    }

    fn focus_desktop(&self, bounds: IRect) -> Result<()> {
        let (window_id, pid) = desktop_window_at(bounds.center())
            .ok_or_else(|| Error::NotFound(format!("no desktop window covers {bounds:?}")))?;
        windows::focus_desktop_window(process::psn_for_pid(pid)?, window_id)
    }

    fn activate_application(&self, pid: Pid) {
        if let Some(app) = NSRunningApplication::runningApplicationWithProcessIdentifier(pid) {
            space_hop::activate(&app);
        }
    }

    fn switch_to_space(&self, space_id: WorkspaceId, bounds: IRect) -> Result<()> {
        space_hop::open(space_id, bounds)
    }

    fn finish_space_switch(&self) {
        space_hop::close();
    }

    fn find_existing_application_windows(
        &self,
        app: &mut Application,
        spaces: &[WorkspaceId],
        config: &Config,
    ) -> Result<ExistingApplicationWindows> {
        let global_window_list = existing_application_window_list(self.main_cid, app, spaces)?;
        if global_window_list.is_empty() {
            return Err(Error::InvalidInput(format!("No windows found for {app}")));
        }
        debug!("{app} has global windows: {global_window_list:?}");

        let listed = app.window_list(config);
        let resolved = resolve_existing_application_windows(global_window_list, listed);
        if resolved.offscreen.is_empty() {
            debug!("All windows for {:?} are now resolved", app.psn());
        } else {
            debug!(
                "{:?} has {} windows that are not yet resolved",
                app.psn(),
                resolved.offscreen.len()
            );
        }
        Ok(resolved)
    }

    fn find_window_at_point(&self, point: &CGPoint) -> Result<WinID> {
        let mut window_id: WinID = 0;
        let mut window_conn_id: ConnID = 0;
        let mut window_point = CGPoint { x: 0f64, y: 0f64 };
        // SAFETY: `self.main_cid` is a valid SkyLight connection ID, `point` is a valid `CGPoint`
        // reference, and the three out-pointers reference initialized local variables.
        unsafe {
            SLSFindWindowAndOwner(
                self.main_cid,
                0, // filter window id
                1,
                0,
                point,
                &mut window_point,
                &mut window_id,
                &mut window_conn_id,
            )
        }
        .to_result(function_name!())?;
        if self.main_cid == window_conn_id {
            if slice_tap::is_slice_panel(window_id) {
                return Err(Error::invalid_window(&format!(
                    "a slice panel covers {point:?}"
                )));
            }
            // SAFETY: `self.main_cid` is a valid SkyLight connection ID, `point` is a valid
            // `CGPoint` reference, and the three out-pointers reference initialized locals.
            unsafe {
                SLSFindWindowAndOwner(
                    self.main_cid,
                    window_id,
                    -1,
                    0,
                    point,
                    &mut window_point,
                    &mut window_id,
                    &mut window_conn_id,
                )
            }
            .to_result(function_name!())?;
        }
        if window_id == 0 {
            Err(Error::invalid_window(&format!(
                "could not find a window at {point:?}",
            )))
        } else {
            Ok(window_id)
        }
    }

    fn post_press(&self, press: &SlicePress, point: CGPoint) {
        slice_tap::post(press.id, press.button, true, point, press.flags);
    }

    fn cancel_press(&self, press_id: u32) {
        slice_tap::cancel_live_press(press_id);
    }

    /// Returns a list of `WinID`s for all windows in a given workspace (space).
    fn windows_in_workspace(&self, space_id: WorkspaceId) -> Result<Vec<WinID>> {
        space_window_list_for_connection(self.main_cid, &[space_id], None, true)
    }

    fn window_ordered_in(&self, window_id: WinID) -> Result<bool> {
        let mut ordered_in = 0;
        // SAFETY: `self.main_cid` is a valid SkyLight connection ID and `&mut ordered_in` is a
        // valid writable `u8` out-pointer.
        unsafe { SLSWindowIsOrderedIn(self.main_cid, window_id, &mut ordered_in) }
            .to_result(function_name!())?;
        Ok(ordered_in != 0)
    }

    fn screen_locked(&self) -> bool {
        cached_screen_is_locked()
    }

    fn screen_locked_fresh(&self) -> bool {
        refresh_screen_is_locked()
    }

    fn displays_unsettled(&self) -> bool {
        let displays = active_display_ids();
        if displays.is_empty() {
            return true;
        }
        let table = active_display_table(self.main_cid, &displays);
        let Ok(spaces_by_display) = read_managed_display_spaces_for_table(self.main_cid, &table)
            .inspect_err(|err| warn!("unable to read managed display spaces: {err}"))
        else {
            return true;
        };
        displays
            .into_iter()
            .any(|id| spaces_by_display.get(&id).is_none_or(Vec::is_empty))
    }

    fn accessibility_trusted(&self) -> bool {
        !is_active_ax_api_disabled() && check_ax_privilege()
    }

    fn dock_frame(&self) -> Option<DockFrame> {
        let dock = CFString::from_static_str("com.apple.dock");
        CFPreferencesAppSynchronize(&dock);
        let autohide = CFString::from_static_str("autohide");
        // SAFETY: `&autohide` and `&dock` are valid `CFString` references, and passing null for
        // `keyExistsAndHasValidFormat` is explicitly permitted by CoreFoundation.
        if unsafe { CFPreferencesGetAppBooleanValue(&autohide, &dock, null_mut()) } {
            return Some(DockFrame::AutoHidden);
        }
        let pid =
            crate::platform::pid_for_bundle_id(objc2_foundation::ns_string!("com.apple.dock"))?;
        let app = ax_ffi::create_application(pid).ok()?;
        app.children()
            .ok()?
            .into_iter()
            .find(|child| child.role().is_ok_and(|role| role == kAXListRole))
            .and_then(|list| windows::ax_frame(&list).ok())
            .and_then(DockFrame::shown)
    }

    fn display_menubar_height(&self, display_id: CGDirectDisplayID) -> Option<i32> {
        Some(Display::system_menubar_height(display_id))
    }

    fn quit(&self) -> Result<()> {
        self.event_sender.send(Event::Exit)
    }

    fn cursor_position(&self) -> Option<CGPoint> {
        let mut cursor = CGPoint::default();
        // SAFETY: `self.main_cid` is a valid SkyLight connection ID and `&mut cursor` is a valid
        // writable `CGPoint` out-pointer.
        unsafe { SLSGetCurrentCursorLocation(self.main_cid, &mut cursor) }
            .to_result(function_name!())
            .ok()?;
        Some(cursor)
    }

    fn left_button_down(&self) -> bool {
        CGEventSource::button_state(
            CGEventSourceStateID::CombinedSessionState,
            CGMouseButton::Left,
        )
    }

    fn setup_config_watcher(&self, path: &Path) -> Result<Box<dyn Watcher>> {
        let setup = notify::Config::default()
            .with_poll_interval(Duration::from_secs(3))
            .with_follow_symlinks(false);
        let config_handler = ConfigHandler(self.event_sender.clone());
        let symlink = symlink_target(path);

        let mut watcher = if let Some(symlink) = symlink {
            let setup = setup.with_follow_symlinks(true).with_compare_contents(true);
            let mut watcher = notify::PollWatcher::new(config_handler, setup)?;
            debug!("watching symlink target {} for changes.", symlink.display());
            watcher.watch(&symlink, RecursiveMode::NonRecursive)?;

            Ok::<Box<dyn Watcher>, Error>(Box::new(watcher))
        } else {
            Ok::<Box<dyn Watcher>, Error>(Box::new(notify::RecommendedWatcher::new(
                config_handler,
                setup,
            )?))
        }?;
        debug!("watching config file {} for changes.", path.display());
        watcher.watch(path, RecursiveMode::NonRecursive)?;
        Ok(watcher)
    }

    /// Sets per-window brightness (`0.0` = normal, `1.0` = bright, `-1.0` = dark)
    /// in a single `SLSSetWindowListBrightness` call.
    fn dim_windows(&self, windows: &[(WinID, f32)]) {
        if windows.is_empty() {
            return;
        }
        let ids: Vec<WinID> = windows.iter().map(|&(id, _)| id).collect();
        let levels: Vec<f32> = windows.iter().map(|&(_, level)| level).collect();

        if let Some(err) = skylight::set_window_list_brightness(self.main_cid, &ids, &levels) {
            _ = err
                .to_result(function_name!())
                .inspect_err(|err| debug!("{err}"));
        }
    }

    fn floating_overlay_window_ids(&self) -> Vec<WinID> {
        floating_overlay_window_ids_os()
    }

    fn windows_on_screen(&self) -> Option<Vec<WinID>> {
        window_ids(
            CGWindowListOption::OptionOnScreenOnly | CGWindowListOption::ExcludeDesktopElements,
        )
    }

    fn finish_window_sinks_except(&self, keep_open: &[Pid]) {
        windows::finish_window_sinks_except(keep_open);
    }

    fn wait_window_writes_landed(&self, timeout: Duration) -> bool {
        windows::wait_window_writes_landed(timeout)
    }

    fn flush_window_writes(&self, timeout: Duration) -> bool {
        windows::flush_window_writes(timeout)
    }

    fn cancel_window_writes(&self) {
        windows::cancel_window_writes();
    }

    fn abort_window_writes(&self, timeout: Duration) -> bool {
        windows::abort_window_writes(timeout)
    }

    fn all_window_ids(&self) -> Vec<WinID> {
        window_ids(CGWindowListOption::OptionAll | CGWindowListOption::ExcludeDesktopElements)
            .unwrap_or_default()
    }

    fn window_owner(&self, window_id: WinID) -> Option<Pid> {
        // The array holds the bare window number, which this call expects
        // rather than a `CFNumber`. Unlike a window list query, it describes
        // windows that are off screen too.
        let mut ids = [window_id.cast_unsigned() as usize as *const c_void];
        // SAFETY: `ids` has 1 element and null callbacks tell `CFArray` to copy the bare
        // pointer-sized window ID value without retaining or dereferencing it.
        let windows = unsafe { CFArray::new(None, ids.as_mut_ptr(), 1, null()) }?;
        // SAFETY: `windows` is a valid `CFArray` of bare `CGWindowID` values as required by
        // `CGWindowListCreateDescriptionFromArray`.
        let info = unsafe { CGWindowListCreateDescriptionFromArray(Some(&windows)) }?;
        // SAFETY: `CGWindowListCreateDescriptionFromArray` returns a `CFArray` of
        // `CFDictionary<CFString, CFType>` window description entries.
        let array = unsafe { info.cast_unchecked::<CFDictionary<CFString, CFType>>() };
        array.iter().find_map(|dict| {
            // SAFETY: `kCGWindowOwnerPID` is an immutable CoreGraphics extern static `CFString`
            // key.
            dict.get(unsafe { kCGWindowOwnerPID })?
                .downcast::<CFNumber>()
                .ok()?
                .as_i32()
        })
    }
}

/// The ID and owner of Finder's on-screen desktop window under `point`.
/// Finder draws one over each display's desktop.
///
/// Only Finder's counts. macOS 27 also puts a `WindowManager` "Event Shield
/// Window" at the desktop-icon level, in front of Finder's. Bringing that
/// one to the front reveals the desktop of the display that has focus, and
/// focus stays there.
fn desktop_window_at(point: Origin) -> Option<(WinID, Pid)> {
    let finder =
        crate::platform::pid_for_bundle_id(objc2_foundation::ns_string!("com.apple.finder"))?;
    let level = CGWindowLevelForKey(CGWindowLevelKey::DesktopIconWindowLevelKey);
    let window_list_info =
        CGWindowListCopyWindowInfo(CGWindowListOption::OptionOnScreenOnly, kCGNullWindowID)?;
    // SAFETY: `CGWindowListCopyWindowInfo` returns a `CFArray` of `CFDictionary<CFString, CFType>`
    // window description entries.
    let array = unsafe { window_list_info.cast_unchecked::<CFDictionary<CFString, CFType>>() };
    let windows = array.iter().filter_map(|dict| {
        let number = |key: &CFString| dict.get(key)?.downcast::<CFNumber>().ok()?.as_i32();
        // SAFETY: `kCGWindowBounds` is an immutable CoreGraphics extern static `CFString` key.
        let bounds = dict
            .get(unsafe { kCGWindowBounds })?
            .downcast::<CFDictionary>()
            .ok()?;
        let mut frame = CGRect::default();
        // SAFETY: `bounds` is a valid `CFDictionary` and `&raw mut frame` is a valid writable
        // `CGRect` out-pointer.
        unsafe { CGRectMakeWithDictionaryRepresentation(Some(&bounds), &raw mut frame) }
            .then_some(())?;
        // SAFETY: `kCGWindowNumber`, `kCGWindowOwnerPID`, and `kCGWindowLayer` are immutable
        // CoreGraphics extern static `CFString` keys initialized by the framework.
        let (window_num_key, owner_pid_key, layer_key) =
            unsafe { (kCGWindowNumber, kCGWindowOwnerPID, kCGWindowLayer) };
        Some(ListedWindow {
            id: number(window_num_key)?,
            owner: number(owner_pid_key)?,
            level: number(layer_key)?,
            frame: irect_from(frame),
        })
    });
    finder_desktop_window(windows, finder, level, point).map(|id| (id, finder))
}

/// A window as the window server lists it.
struct ListedWindow {
    id: WinID,
    owner: Pid,
    level: i32,
    frame: IRect,
}

/// The first of `windows`, listed front to back, that `finder` owns at the
/// desktop-icon `level` and that covers `point`.
fn finder_desktop_window(
    windows: impl IntoIterator<Item = ListedWindow>,
    finder: Pid,
    level: i32,
    point: Origin,
) -> Option<WinID> {
    windows
        .into_iter()
        .find(|window| {
            window.owner == finder && window.level == level && window.frame.contains(point)
        })
        .map(|window| window.id)
}

/// The frames the window server shows windows `ids` at, which is what the
/// user sees. A window it does not list is left out.
///
/// Reads on a connection of its own. A window list read on the main
/// connection first waits for the engine's own drawing pending there, and
/// that drawing waits for the read, which froze the engine for 500 ms at a
/// time while a slice photo slid.
pub(crate) fn shown_frames(ids: &[WinID]) -> Vec<(WinID, IRect)> {
    static CONNECTION: OnceLock<Option<ConnID>> = OnceLock::new();
    let connection = *CONNECTION.get_or_init(|| {
        let mut cid = 0;
        // SAFETY: `&mut cid` is a valid writable `ConnID` out-pointer for `SLSNewConnection`.
        let opened = unsafe { SLSNewConnection(0, &mut cid) }.to_result(function_name!());
        opened.inspect_err(|err| warn!("{err}")).ok().map(|()| cid)
    });
    let Some(cid) = connection else {
        return Vec::new();
    };
    let Ok(windows) = create_array(ids) else {
        return Vec::new();
    };
    let Ok(count) = isize::try_from(ids.len()) else {
        return Vec::new();
    };
    let Ok(iterator) = window_iterator_for_array(cid, &windows, count) else {
        return Vec::new();
    };
    let mut frames = Vec::with_capacity(ids.len());
    // SAFETY: `iterator` is a valid retained SkyLight window iterator from
    // `window_iterator_for_array`.
    while unsafe { SLSWindowIteratorAdvance(&raw const *iterator) } {
        // SAFETY: `iterator` is valid and positioned on an entry after `SLSWindowIteratorAdvance`.
        let id = unsafe { SLSWindowIteratorGetWindowID(&raw const *iterator) };
        // SAFETY: `iterator` is valid and positioned on an entry after `SLSWindowIteratorAdvance`.
        let bounds = unsafe { SLSWindowIteratorGetBounds(&raw const *iterator) };
        frames.push((id, irect_from(bounds)));
    }
    frames
}

/// Returns onscreen elevated floating/PiP windows owned by other apps
/// (`NormalWindowLevelKey < level < MainMenuWindowLevelKey`, or owned by
/// `com.apple.PIPAgent`), excluding macOS system UI chrome, tiny helper badges,
/// and Miri's own processes.
fn floating_overlay_window_ids_os() -> Vec<WinID> {
    let normal_level = CGWindowLevelForKey(CGWindowLevelKey::NormalWindowLevelKey);
    let main_menu_level = CGWindowLevelForKey(CGWindowLevelKey::MainMenuWindowLevelKey);
    let pip_pid =
        crate::platform::pid_for_bundle_id(objc2_foundation::ns_string!("com.apple.PIPAgent"));
    let self_pid = Pid::try_from(std::process::id()).ok();
    let parent_pid = std::env::var("PANERU_PARENT_PID")
        .ok()
        .and_then(|value| value.parse::<Pid>().ok());
    let excluded_pids: [Option<Pid>; 7] = [
        self_pid,
        parent_pid,
        crate::platform::pid_for_bundle_id(objc2_foundation::ns_string!("com.apple.dock")),
        crate::platform::pid_for_bundle_id(objc2_foundation::ns_string!(
            "com.apple.systemuiserver"
        )),
        crate::platform::pid_for_bundle_id(objc2_foundation::ns_string!("com.apple.controlcenter")),
        crate::platform::pid_for_bundle_id(objc2_foundation::ns_string!(
            "com.apple.notificationcenterui"
        )),
        crate::platform::pid_for_bundle_id(objc2_foundation::ns_string!("com.apple.WindowManager")),
    ];
    let Some(window_list_info) = CGWindowListCopyWindowInfo(
        CGWindowListOption::OptionOnScreenOnly | CGWindowListOption::ExcludeDesktopElements,
        kCGNullWindowID,
    ) else {
        return Vec::new();
    };
    // SAFETY: `CGWindowListCopyWindowInfo` returns a `CFArray` of `CFDictionary<CFString, CFType>`
    // window description entries.
    let array = unsafe { window_list_info.cast_unchecked::<CFDictionary<CFString, CFType>>() };
    array
        .iter()
        .filter_map(|dict| {
            let number = |key: &CFString| dict.get(key)?.downcast::<CFNumber>().ok()?.as_i32();
            // SAFETY: `kCGWindowNumber` is an immutable CoreGraphics extern static `CFString` key.
            let id = number(unsafe { kCGWindowNumber })?;
            // SAFETY: `kCGWindowOwnerPID` is an immutable CoreGraphics extern static `CFString`
            // key.
            let owner = number(unsafe { kCGWindowOwnerPID })?;
            // SAFETY: `kCGWindowLayer` is an immutable CoreGraphics extern static `CFString` key.
            let level = number(unsafe { kCGWindowLayer })?;
            if excluded_pids.contains(&Some(owner)) {
                return None;
            }
            let is_floating_or_pip =
                (level > normal_level && level < main_menu_level) || Some(owner) == pip_pid;
            if !is_floating_or_pip {
                return None;
            }
            // SAFETY: `kCGWindowBounds` is an immutable CoreGraphics extern static `CFString` key.
            let bounds = dict
                .get(unsafe { kCGWindowBounds })?
                .downcast::<CFDictionary>()
                .ok()?;
            let mut frame = CGRect::default();
            // SAFETY: `bounds` is a valid `CFDictionary` and `&raw mut frame` is a valid writable
            // `CGRect` out-pointer.
            unsafe { CGRectMakeWithDictionaryRepresentation(Some(&bounds), &raw mut frame) }
                .then_some(())?;
            let rect = irect_from(frame);
            (rect.width() >= 100 && rect.height() >= 100).then_some(id)
        })
        .collect()
}

/// The IDs of the windows `CGWindowListCopyWindowInfo` lists for `options`.
fn window_ids(options: CGWindowListOption) -> Option<Vec<WinID>> {
    let window_list_info = CGWindowListCopyWindowInfo(options, kCGNullWindowID);
    window_list_info.map(|window_info| {
        // SAFETY: `CGWindowListCopyWindowInfo` returns a `CFArray` of `CFDictionary` entries
        // keyed by `CFString` with heterogeneous `CFType` values.
        let array = unsafe { window_info.cast_unchecked::<CFDictionary<CFString, CFType>>() };
        array
            .iter()
            .filter_map(|dict| {
                // SAFETY: `kCGWindowNumber` is an immutable CoreGraphics extern static `CFString`
                // key.
                dict.get(unsafe { kCGWindowNumber })
                    .and_then(|value| value.downcast::<CFNumber>().ok())
                    .and_then(|id| id.as_i32())
            })
            .collect::<Vec<_>>()
    })
}

/// Retrieves a list of window IDs for specified spaces and connection, with an option to include minimized windows.
/// This function uses `SkyLight` API calls to query windows based on their space, connection, and visibility tags.
///
/// # Arguments
///
/// * `main_cid` - The main connection ID.
/// * `spaces` - A slice of space IDs to query windows from.
/// * `cid` - An optional connection ID. If `None`, the main connection ID is used.
/// * `also_minimized` - A boolean indicating whether to include minimized windows in the result.
///
/// # Returns
///
/// `Ok(Vec<WinID>)` containing the list of window IDs if successful, otherwise `Err(Error)`.
fn space_window_list_for_connection(
    main_cid: ConnID,
    spaces: &[WorkspaceId],
    cid: Option<ConnID>,
    also_minimized: bool,
) -> Result<Vec<WinID>> {
    let iterator = window_iterator_for_connection(main_cid, spaces, cid, also_minimized)?;
    let count = spaces.len();
    let mut window_list = Vec::with_capacity(count);
    // SAFETY: `iterator` is a valid retained SkyLight window iterator from
    // `window_iterator_for_connection`.
    while unsafe { SLSWindowIteratorAdvance(&raw const *iterator) } {
        // SAFETY: `iterator` is valid and positioned on an entry after `SLSWindowIteratorAdvance`.
        let tags = unsafe { SLSWindowIteratorGetTags(&raw const *iterator) };
        // SAFETY: `iterator` is valid and positioned on an entry after `SLSWindowIteratorAdvance`.
        let attributes = unsafe { SLSWindowIteratorGetAttributes(&raw const *iterator) };
        // SAFETY: `iterator` is valid and positioned on an entry after `SLSWindowIteratorAdvance`.
        let parent_wid: WinID = unsafe { SLSWindowIteratorGetParentID(&raw const *iterator) };
        // SAFETY: `iterator` is valid and positioned on an entry after `SLSWindowIteratorAdvance`.
        let window_id: WinID = unsafe { SLSWindowIteratorGetWindowID(&raw const *iterator) };

        trace!(
            "id: {window_id} parent: {parent_wid} tags: 0x{tags:x} attributes: 0x{attributes:x}",
        );
        if found_valid_window(parent_wid, attributes, tags) {
            window_list.push(window_id);
        }
    }
    Ok(window_list)
}

fn window_iterator_for_connection(
    main_cid: ConnID,
    spaces: &[WorkspaceId],
    cid: Option<ConnID>,
    also_minimized: bool,
) -> Result<CFRetained<CFType>> {
    let space_list_ref = create_array(spaces)?;

    let mut set_tags = 0i64;
    let mut clear_tags = 0i64;
    let options = if also_minimized { 0x7 } else { 0x2 };
    // SAFETY: `main_cid` is a valid SkyLight connection ID, `space_list_ref` is a valid `CFArray`
    // of space IDs, and `&mut set_tags` / `&mut clear_tags` are valid writable out-pointers.
    let ptr = NonNull::new(unsafe {
        SLSCopyWindowsWithOptionsAndTags(
            main_cid,
            cid.unwrap_or(0),
            &raw const *space_list_ref,
            options,
            &mut set_tags,
            &mut clear_tags,
        )
    })
    .ok_or(Error::InvalidInput(format!(
        "{}: nullptr returned from SLSCopyWindowsWithOptionsAndTags.",
        function_name!()
    )))?;
    // SAFETY: `SLSCopyWindowsWithOptionsAndTags` follows the Core Foundation Copy rule, so the
    // non-null `ptr` is a `+1` retained `CFArray` adopted by `CFRetained::from_raw`.
    let window_list_ref = unsafe { CFRetained::from_raw(ptr) };

    let count = window_list_ref.count();
    if count == 0 {
        return Err(Error::NotFound(format!(
            "{}: zero windows returned",
            function_name!()
        )));
    }

    window_iterator_for_array(main_cid, &window_list_ref, count)
}

fn window_iterator_for_array(
    cid: ConnID,
    windows: &CFArray,
    count: isize,
) -> Result<CFRetained<CFType>> {
    // SAFETY: `cid` is a valid SkyLight connection ID and `windows` is a valid `CFArray`
    // of `count` window IDs. `SLSWindowQueryWindows` returns a `+1` retained `CFType` or null.
    let query_ptr = NonNull::new(unsafe { SLSWindowQueryWindows(cid, &raw const *windows, count) })
        .ok_or_else(|| {
            Error::InvalidInput(format!(
                "{}: nullptr returned from SLSWindowQueryWindows.",
                function_name!()
            ))
        })?;
    // SAFETY: `query_ptr` is non-null and `+1` retained by `SLSWindowQueryWindows`.
    let query = unsafe { CFRetained::from_raw(query_ptr) };
    // SAFETY: `query` is a valid retained query object; `SLSWindowQueryResultCopyWindows`
    // follows the Copy rule returning a `+1` retained `CFType` or null.
    let iter_ptr = NonNull::new(unsafe { SLSWindowQueryResultCopyWindows(query.deref().into()) })
        .ok_or_else(|| {
        Error::InvalidInput(format!(
            "{}: nullptr returned from SLSWindowQueryResultCopyWindows.",
            function_name!()
        ))
    })?;
    // SAFETY: `iter_ptr` is non-null and `+1` retained by `SLSWindowQueryResultCopyWindows`.
    Ok(unsafe { CFRetained::from_raw(iter_ptr) })
}

pub fn window_iterator_for_id(window_id: WinID) -> Option<CFRetained<CFType>> {
    // SAFETY: `SLSMainConnectionID` takes no arguments and returns this process's SkyLight
    // connection ID.
    let cid = unsafe { SLSMainConnectionID() };
    let windows = create_array(&[window_id]).ok()?;
    window_iterator_for_array(cid, &windows, 1).ok()
}

/// Moves `window`, one of the engine's own, to the desktop `space`, and
/// returns whether it is there and on no other.
pub(crate) fn move_to_space(window: WinID, space: WorkspaceId) -> bool {
    let Ok(windows) = create_array(&[window]) else {
        return false;
    };
    // SAFETY: `SLSMainConnectionID` takes no arguments, `windows` is an array
    // of window IDs that lives through both calls, and the second returns a
    // `+1` retained array of space IDs or null.
    let spaces = unsafe {
        let cid = SLSMainConnectionID();
        SLSMoveWindowsToManagedSpace(cid, &raw const *windows, space);
        NonNull::new(SLSCopySpacesForWindows(cid, 0x7, &raw const *windows))
            .map(|spaces| CFRetained::from_raw(spaces.cast::<CFArray<CFType>>()))
    };
    spaces.is_some_and(|spaces| {
        let mut spaces = spaces.iter().map(|on| cf_space_id(&on));
        spaces.next() == Some(Some(space)) && spaces.next().is_none()
    })
}

/// Determines if a window is valid based on its parent ID, attributes, and tags.
/// This function implements complex logic to filter out irrelevant or invalid windows.
///
/// # Arguments
///
/// * `parent_wid` - The parent window ID.
/// * `attributes` - The attributes of the window.
/// * `tags` - The tags associated with the window.
///
/// # Returns
///
/// `true` if the window is considered valid, `false` otherwise.
fn found_valid_window(parent_wid: WinID, attributes: i64, tags: i64) -> bool {
    parent_wid == 0
        && ((0 != (attributes & 0x2) || 0 != (tags & 0x0400_0000_0000_0000))
            && (0 != (tags & 0x1) || (0 != (tags & 0x2) && 0 != (tags & 0x8000_0000))))
        || ((attributes == 0x0 || attributes == 0x1)
            && (0 != (tags & 0x1000_0000_0000_0000) || 0 != (tags & 0x0300_0000_0000_0000))
            && (0 != (tags & 0x1) || (0 != (tags & 0x2) && 0 != (tags & 0x8000_0000))))
}

/// Retrieves a list of existing application window IDs for a given application.
/// It queries windows across all active displays and spaces associated with the application's connection.
///
/// # Arguments
///
/// * `cid` - The main connection ID.
/// * `app` - A reference to the `Application` for which to retrieve window IDs.
/// * `spaces` - A slice of space IDs to query.
///
/// # Returns
///
/// `Ok(Vec<WinID>)` containing the list of window IDs if successful, otherwise `Err(Error)`.
fn existing_application_window_list(
    cid: ConnID,
    app: &Application,
    spaces: &[WorkspaceId],
) -> Result<Vec<WinID>> {
    if spaces.is_empty() {
        return Err(Error::NotFound(format!(
            "{}: no spaces returned",
            function_name!()
        )));
    }
    space_window_list_for_connection(cid, spaces, app.connection(), true)
}

/// Wall-clock ceiling on a single application's brute-force scan. A scan
/// normally ends sooner, once it passes the app's newest element, so this only
/// stops an app with an unusually large accessibility tree from holding up
/// initialisation, which waits on these tasks.
const BRUTEFORCE_BUDGET: Duration = Duration::from_secs(2);

/// How many element ids in a row may hold no window's element before the scan
/// decides it has passed the app's newest element. Closed tabs leave gaps: a
/// Helium with about 70 tabs had a gap of 8768 ids below its newest window.
const BRUTEFORCE_TRAILING_GAP: u64 = 0x4000;

/// How many applications may run [`bruteforce_windows`] at the same time.
///
/// Each loop iteration is a synchronous, private-API AX round trip. Letting
/// every newly discovered app brute-force in parallel is bounded only by the
/// async compute pool's thread count (one per core), and a burst of that
/// many concurrent AX round trips at startup has been enough to pin tccd and
/// wedge `WindowServer`'s main thread past the watchdog's timeout. Capping
/// concurrency keeps the aggregate call rate bounded no matter how many apps
/// need a scan.
const MAX_CONCURRENT_BRUTEFORCE: usize = 2;

/// Blocking counting semaphore gating concurrent [`bruteforce_windows`] scans.
struct BruteforceGate {
    available: Mutex<usize>,
    freed: Condvar,
}

impl BruteforceGate {
    fn get() -> &'static BruteforceGate {
        static GATE: OnceLock<BruteforceGate> = OnceLock::new();
        GATE.get_or_init(|| BruteforceGate {
            available: Mutex::new(MAX_CONCURRENT_BRUTEFORCE),
            freed: Condvar::new(),
        })
    }

    /// Blocks until a scan slot is free, then reserves it until the returned
    /// guard is dropped.
    fn acquire(&self) -> BruteforcePermit<'_> {
        let mut available = self
            .available
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        while *available == 0 {
            available = self
                .freed
                .wait(available)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
        }
        *available -= 1;
        BruteforcePermit(self)
    }
}

struct BruteforcePermit<'a>(&'a BruteforceGate);

impl Drop for BruteforcePermit<'_> {
    fn drop(&mut self) {
        *self
            .0
            .available
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) += 1;
        self.0.freed.notify_one();
    }
}

fn resolve_existing_application_windows(
    global_window_list: Vec<WinID>,
    listed: app::WindowList,
) -> ExistingApplicationWindows {
    let found_windows = listed.windows;
    if found_windows.len() == global_window_list.len() {
        return ExistingApplicationWindows {
            windows: found_windows,
            offscreen: vec![],
            complete: listed.complete,
        };
    }

    let find_window = |window_id| found_windows.iter().find(|window| window.id() == window_id);
    let offscreen = global_window_list
        .into_iter()
        .filter(|&window_id| find_window(window_id).is_none())
        .collect::<Vec<_>>();
    ExistingApplicationWindows {
        windows: found_windows,
        offscreen,
        complete: listed.complete,
    }
}

/// Attempts to find and add unresolved windows for a given application by brute-forcing `element_id` values.
/// This is a workaround for macOS API limitations that do not return `AXUIElementRef` for windows on inactive spaces.
///
/// # Arguments
///
/// * `pid` - The process ID of the application whose windows are to be brute-forced.
/// * `bundle_id` - The bundle identifier of the application, if known.
/// * `window_list` - A mutable vector of `WinID`s representing the expected global window list; found windows are removed from this list.
/// * `config` - The current Paneru configuration, used to evaluate window rules.
pub fn bruteforce_windows(
    pid: Pid,
    bundle_id: Option<&str>,
    mut window_list: Vec<WinID>,
    config: &Config,
) -> Vec<Window> {
    const MAGIC: u32 = 0x636f_636f;
    const BUFSIZE: isize = 0x14;
    debug!("{pid} has unresolved window on other desktops, bruteforcing them.");

    // Blocks until fewer than `MAX_CONCURRENT_BRUTEFORCE` apps are scanning.
    let _permit = BruteforceGate::get().acquire();

    //
    // NOTE: MacOS API does not return AXUIElementRef of windows on inactive spaces. However,
    // we can just brute-force the element_id and create the AXUIElementRef ourselves.
    //  https://github.com/decodism
    //  https://github.com/lwouis/alt-tab-macos/issues/1324#issuecomment-2631035482
    //

    let Some(data_ref) = CFMutableData::new(None, BUFSIZE) else {
        error!("error creating mutable data");
        return Vec::new();
    };
    CFMutableData::increase_length(data_ref.deref().into(), BUFSIZE);

    let data_ptr = CFMutableData::mutable_byte_ptr(data_ref.deref().into());
    if data_ptr.is_null() {
        error!("error obtaining mutable data pointer");
        return Vec::new();
    }
    let pid_bytes = pid.to_ne_bytes();
    let magic_bytes = MAGIC.to_ne_bytes();
    // SAFETY: `increase_length` extended `data_ref` to `BUFSIZE` (20) bytes,
    // `data_ptr` is non-null, and writing through raw pointers avoids holding a
    // `&mut [u8]` slice that aliases `&CFMutableData` across the FFI call below.
    unsafe {
        std::ptr::copy_nonoverlapping(pid_bytes.as_ptr(), data_ptr, pid_bytes.len());
        std::ptr::copy_nonoverlapping(magic_bytes.as_ptr(), data_ptr.add(0x8), magic_bytes.len());
    }

    let deadline = Instant::now() + BRUTEFORCE_BUDGET;

    // `bruteforce_windows` runs on `AsyncComputeTaskPool` worker threads, which
    // have no CFRunLoop to drain a thread-local `NSAutoreleasePool`.
    objc2::rc::autoreleasepool(|_| {
        let (windows, end) = scan_elements(
            &mut window_list,
            deadline,
            |element_id| {
                // Every call is a synchronous cross-process AX round trip.
                let bytes = element_id.to_ne_bytes();
                // SAFETY: `0xc + 8 == 0x14 == BUFSIZE`, `data_ref` is neither
                // resized nor dropped, and no Rust reference aliases `data_ptr`.
                unsafe {
                    std::ptr::copy_nonoverlapping(bytes.as_ptr(), data_ptr.add(0xc), bytes.len());
                }
                let element_ref = ax_ffi::create_with_remote_token(data_ref.as_ref()).ok()?;
                let window_id = try_ax_window_id(&element_ref)?;
                Some((window_id, element_ref))
            },
            |element_ref| {
                WindowOS::new_with_config(&element_ref, config, bundle_id)
                    .inspect_err(|err| warn!("{err}"))
                    .ok()
                    .map(|window| Window::new(Box::new(window)))
            },
        );
        if end != ScanEnd::Resolved {
            warn!(
                "{pid}: giving up the brute-force scan ({end:?}) with {} window(s) unresolved: \
                 {window_list:?}",
                window_list.len()
            );
        }
        windows
    })
}

/// Why [`scan_elements`] stopped.
#[derive(Debug, PartialEq, Eq)]
enum ScanEnd {
    /// Every listed window resolved.
    Resolved,
    /// The scan passed the app's newest element before reaching this id.
    PastLastElement(u64),
    /// [`BRUTEFORCE_BUDGET`] ran out at this id.
    Deadline(u64),
}

/// Walks element ids upward from 0 and claims each element that `accept` takes
/// for a window still in `window_list`.
///
/// An app numbers its elements in creation order, so a window opened late can
/// sit far above the app's other windows, and above 0x7fff. The walk ends when
/// every window resolves, or [`BRUTEFORCE_TRAILING_GAP`] ids after the last
/// element that belongs to any window. A window `SkyLight` lists but that never
/// resolves to an AX element (a panel, helper, anything non-AX) so costs only
/// the app's own elements plus the gap.
fn scan_elements<E, T>(
    window_list: &mut Vec<WinID>,
    deadline: Instant,
    mut element_at: impl FnMut(u64) -> Option<(WinID, E)>,
    mut accept: impl FnMut(E) -> Option<T>,
) -> (Vec<T>, ScanEnd) {
    let mut found = Vec::new();
    let mut last_live = 0;
    let mut element_id = 0;
    let end = loop {
        if window_list.is_empty() {
            break ScanEnd::Resolved;
        }
        if element_id - last_live > BRUTEFORCE_TRAILING_GAP {
            break ScanEnd::PastLastElement(element_id);
        }
        if Instant::now() >= deadline {
            break ScanEnd::Deadline(element_id);
        }
        if let Some((window_id, element)) = element_at(element_id) {
            last_live = element_id;
            if let Some(window) =
                claim_unresolved_window(window_list, window_id, || accept(element))
            {
                debug!("Found window {window_id:?}");
                found.push(window);
            }
        }
        element_id += 1;
    };
    (found, end)
}

/// Removes `window_id` from `window_list` only once `accept` takes the element,
/// because an app can list another element with the window's id before the
/// window itself, as Notes does with an outline.
fn claim_unresolved_window<T>(
    window_list: &mut Vec<WinID>,
    window_id: WinID,
    accept: impl FnOnce() -> Option<T>,
) -> Option<T> {
    let index = window_list.iter().position(|&id| id == window_id)?;
    let accepted = accept()?;
    window_list.remove(index);
    Some(accepted)
}

/// Exit status returned by `paneru launch` when Accessibility permission is
/// revoked mid-session (POSIX `EX_NOPERM`). Miri uses this to distinguish a
/// permission revocation from an engine crash, and `launchd`'s `KeepAlive`
/// (`SuccessfulExit = false`) restarts standalone Paneru into its
/// permission-wait flow.
pub const PERMISSION_REVOKED_EXIT_CODE: u8 = 77;

/// Exit status returned by `paneru launch` when another process repeatedly
/// overrides tiled window frames, so Miri can stop cleanly without restarting
/// into a cross-process window-movement loop.
pub const WINDOW_CONFLICT_EXIT_CODE: u8 = 78;

#[derive(Clone)]
struct ActiveTrustSignal {
    api_disabled: Arc<AtomicBool>,
    waker: Arc<crate::platform::EventLoopWaker>,
}

static ACTIVE_TRUST_SIGNAL: Mutex<Option<ActiveTrustSignal>> = Mutex::new(None);

#[cfg(test)]
thread_local! {
    static THREAD_TRUST_SIGNAL: std::cell::RefCell<Option<ActiveTrustSignal>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
pub(crate) struct ActiveTrustTestGuard;

#[cfg(test)]
impl Drop for ActiveTrustTestGuard {
    fn drop(&mut self) {
        THREAD_TRUST_SIGNAL.with(|slot| {
            *slot.borrow_mut() = None;
        });
    }
}

/// Session-scoped Accessibility trust tracker shared between `PlatformCallbacks`
/// and `InputHandler`. Latches `kAXErrorAPIDisabled` (`-25211`) for the life of
/// the session so input taps cannot re-enable even if `AXIsProcessTrusted()`
/// lags behind an observed `-25211` error.
#[derive(Clone)]
pub struct AccessibilityTrust {
    api_disabled: Arc<AtomicBool>,
    waker: Option<Arc<crate::platform::EventLoopWaker>>,
    check_os_trust: fn() -> bool,
}

impl AccessibilityTrust {
    /// Creates a new session tracker and installs it as the active sink for
    /// `kAXErrorAPIDisabled` notifications from Accessibility calls.
    pub fn new(waker: Arc<crate::platform::EventLoopWaker>) -> Self {
        let api_disabled = Arc::new(AtomicBool::new(false));
        if let Ok(mut guard) = ACTIVE_TRUST_SIGNAL.lock() {
            *guard = Some(ActiveTrustSignal {
                api_disabled: Arc::clone(&api_disabled),
                waker: Arc::clone(&waker),
            });
        }
        Self {
            api_disabled,
            waker: Some(waker),
            check_os_trust: check_ax_privilege,
        }
    }

    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub fn for_test(api_disabled: Arc<AtomicBool>, check_os_trust: fn() -> bool) -> Self {
        Self {
            api_disabled,
            waker: None,
            check_os_trust,
        }
    }

    /// Installs a thread-scoped active trust tracker so unit tests can assert
    /// `note_ax_error` latching without racing against parallel tests.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn install_for_test(check_os_trust: fn() -> bool) -> (ActiveTrustTestGuard, Self) {
        let api_disabled = Arc::new(AtomicBool::new(false));
        let waker = Arc::new(crate::platform::EventLoopWaker::new());
        THREAD_TRUST_SIGNAL.with(|slot| {
            *slot.borrow_mut() = Some(ActiveTrustSignal {
                api_disabled: Arc::clone(&api_disabled),
                waker: Arc::clone(&waker),
            });
        });
        (
            ActiveTrustTestGuard,
            Self {
                api_disabled,
                waker: Some(waker),
                check_os_trust,
            },
        )
    }

    /// Latches Accessibility revocation for this session and wakes the main loop.
    pub fn mark_api_disabled(&self) {
        self.api_disabled.store(true, Ordering::Release);
        if let Some(waker) = &self.waker {
            waker.wake();
        }
    }

    /// Returns whether `kAXErrorAPIDisabled` has been latched in this session.
    pub fn api_disabled(&self) -> bool {
        self.api_disabled.load(Ordering::Acquire)
    }

    /// Returns `true` if either `kAXErrorAPIDisabled` was latched or macOS
    /// currently reports `AXIsProcessTrusted() == false`.
    pub fn is_revoked(&self) -> bool {
        self.api_disabled() || !(self.check_os_trust)()
    }
}

/// Returns whether the active session has latched `kAXErrorAPIDisabled`.
pub fn is_active_ax_api_disabled() -> bool {
    #[cfg(test)]
    if let Some(disabled) = THREAD_TRUST_SIGNAL.with(|slot| {
        slot.borrow()
            .as_ref()
            .map(|signal| signal.api_disabled.load(Ordering::Acquire))
    }) {
        return disabled;
    }
    ACTIVE_TRUST_SIGNAL
        .lock()
        .ok()
        .and_then(|guard| {
            guard
                .as_ref()
                .map(|signal| signal.api_disabled.load(Ordering::Acquire))
        })
        .unwrap_or(false)
}

/// Records that an Accessibility call returned `kAXErrorAPIDisabled` (`-25211`),
/// latching the active session's trust tracker and waking the event loop.
pub fn note_ax_api_disabled() {
    #[cfg(test)]
    if THREAD_TRUST_SIGNAL.with(|slot| {
        if let Some(signal) = slot.borrow().as_ref() {
            signal.api_disabled.store(true, Ordering::Release);
            signal.waker.wake();
            true
        } else {
            false
        }
    }) {
        return;
    }
    if let Ok(guard) = ACTIVE_TRUST_SIGNAL.lock()
        && let Some(signal) = guard.as_ref()
    {
        signal.api_disabled.store(true, Ordering::Release);
        signal.waker.wake();
    }
}

/// Records `kAXErrorAPIDisabled` when an `AXError` reports revoked trust.
pub fn note_ax_error(code: accessibility_sys::AXError) {
    if code == accessibility_sys::kAXErrorAPIDisabled {
        note_ax_api_disabled();
    }
}

/// Checks if the application has Accessibility privileges without showing UI.
///
/// # Returns
///
/// `true` if Accessibility privileges are granted, `false` otherwise.
pub fn check_ax_privilege() -> bool {
    // SAFETY: `AXIsProcessTrusted` takes no arguments and queries this process's trust state.
    unsafe { AXIsProcessTrusted() }
}

/// Maximum age of a cached screen-lock reading before falling back to a fresh
/// `CGSessionCopyCurrentDictionary` query. Distributed lock/unlock notifications
/// update the cache immediately, so this only bounds recovery if a notification
/// is ever missed.
const SCREEN_LOCK_CACHE_TTL: Duration = Duration::from_secs(2);

#[derive(Clone, Copy, Debug)]
struct ScreenLockCacheEntry {
    locked: bool,
    checked_at: Instant,
}

static SCREEN_LOCK_CACHE: Mutex<Option<ScreenLockCacheEntry>> = Mutex::new(None);

/// Updates the process-wide screen-lock cache from a macOS lock/unlock notification.
pub(crate) fn set_screen_locked_hint(locked: bool) {
    if let Ok(mut cache) = SCREEN_LOCK_CACHE.lock() {
        *cache = Some(ScreenLockCacheEntry {
            locked,
            checked_at: Instant::now(),
        });
    }
}

/// Drops the cached screen-lock reading so the next check queries macOS directly.
pub(crate) fn invalidate_screen_lock_cache() {
    if let Ok(mut cache) = SCREEN_LOCK_CACHE.lock() {
        *cache = None;
    }
}

fn cached_screen_is_locked_with(
    cache: &Mutex<Option<ScreenLockCacheEntry>>,
    now: Instant,
    ttl: Duration,
    query: impl FnOnce() -> bool,
) -> bool {
    if let Ok(guard) = cache.lock()
        && let Some(entry) = *guard
        && now.saturating_duration_since(entry.checked_at) < ttl
    {
        return entry.locked;
    }
    let locked = query();
    if let Ok(mut guard) = cache.lock() {
        *guard = Some(ScreenLockCacheEntry {
            locked,
            checked_at: now,
        });
    }
    locked
}

fn refresh_screen_is_locked_with(
    cache: &Mutex<Option<ScreenLockCacheEntry>>,
    now: Instant,
    query: impl FnOnce() -> bool,
) -> bool {
    let locked = query();
    if let Ok(mut guard) = cache.lock() {
        *guard = Some(ScreenLockCacheEntry {
            locked,
            checked_at: now,
        });
    }
    locked
}

/// Cached `screen_is_locked` for the running engine, kept fresh by
/// `WorkspaceObserver`'s lock/unlock notifications with a short fallback TTL.
fn cached_screen_is_locked() -> bool {
    cached_screen_is_locked_with(
        &SCREEN_LOCK_CACHE,
        Instant::now(),
        SCREEN_LOCK_CACHE_TTL,
        screen_is_locked,
    )
}

/// Queries `screen_is_locked` directly and updates the cache.
fn refresh_screen_is_locked() -> bool {
    refresh_screen_is_locked_with(&SCREEN_LOCK_CACHE, Instant::now(), screen_is_locked)
}

fn session_flag(dict: &CFDictionary<CFString, CFType>, key: &NSString) -> Result<Option<bool>> {
    let Some(value) = dict.get(as_cf_string(key)) else {
        return Ok(None);
    };
    if let Some(boolean) = value.downcast_ref::<CFBoolean>() {
        return Ok(Some(boolean.value()));
    }
    if let Some(int_val) = cf_int_i64(&value) {
        return Ok(Some(int_val != 0));
    }
    Err(Error::InvalidInput(format!(
        "unparseable session flag {key}"
    )))
}

fn session_screen_locked_from_dict(dict: &CFDictionary<CFString, CFType>) -> bool {
    match session_flag(dict, ns_string!("CGSSessionScreenIsLocked")) {
        Ok(Some(locked)) => locked,
        Ok(None) => false,
        // Fail closed when the lock flag exists with an unexpected CFType.
        Err(_) => true,
    }
}

/// Whether the login session's screen is locked. While it is, Accessibility
/// answers for no application's windows, so a scan then finds none.
pub fn screen_is_locked() -> bool {
    let Some(session) = objc2_core_graphics::CGSessionCopyCurrentDictionary() else {
        return false;
    };
    // SAFETY: `CGSessionCopyCurrentDictionary` returns a `CFDictionary` with `CFString` keys and
    // Core Foundation (`CFType`) values.
    let session = unsafe { session.cast_unchecked::<CFString, CFType>() };
    session_screen_locked_from_dict(session)
}

#[cfg(test)]
mod screen_lock_cache_tests {
    use super::*;

    #[test]
    fn screen_lock_cache_reuses_fresh_entry_and_refreshes_after_ttl() {
        let cache = Mutex::new(None);
        let t0 = Instant::now();
        let mut queries = 0;

        assert!(!cached_screen_is_locked_with(
            &cache,
            t0,
            Duration::from_secs(2),
            || {
                queries += 1;
                false
            }
        ));
        assert_eq!(queries, 1);

        // Within TTL: does not re-query WindowServer.
        assert!(!cached_screen_is_locked_with(
            &cache,
            t0 + Duration::from_millis(500),
            Duration::from_secs(2),
            || {
                queries += 1;
                true
            }
        ));
        assert_eq!(queries, 1);

        // Past TTL: refreshes from WindowServer.
        assert!(cached_screen_is_locked_with(
            &cache,
            t0 + Duration::from_secs(2),
            Duration::from_secs(2),
            || {
                queries += 1;
                true
            }
        ));
        assert_eq!(queries, 2);
    }

    #[test]
    fn screen_lock_refresh_bypasses_and_updates_cached_entry() {
        let cache = Mutex::new(None);
        let t0 = Instant::now();

        assert!(!cached_screen_is_locked_with(
            &cache,
            t0,
            Duration::from_secs(2),
            || false
        ));

        // Even within TTL (e.g. immediately after sleep when Instant paused),
        // refresh queries macOS directly and overwrites the stale cached entry.
        assert!(refresh_screen_is_locked_with(
            &cache,
            t0 + Duration::from_millis(500),
            || true
        ));
        assert!(cached_screen_is_locked_with(
            &cache,
            t0 + Duration::from_millis(600),
            Duration::from_secs(2),
            || panic!("expected refreshed cache hit")
        ));
    }
}

/// Requests Accessibility privileges once through the native macOS prompt.
///
/// Subsequent permission polling must use [`check_ax_privilege`] so the system
/// dialog is not requested repeatedly while the application waits.
pub fn request_ax_privilege() -> bool {
    // SAFETY: `kAXTrustedCheckOptionPrompt` is an immutable Accessibility `CFStringRef` constant
    // (checked non-null via `as_ref`), `kCFBooleanTrue` is an immutable CoreFoundation singleton,
    // and `opts` is a valid retained `CFDictionary` for `AXIsProcessTrustedWithOptions`.
    unsafe {
        let (Some(key), Some(val)) = (
            kAXTrustedCheckOptionPrompt.cast::<CFString>().as_ref(),
            kCFBooleanTrue,
        ) else {
            return false;
        };
        let keys = [key];
        let values = [val];
        let opts = CFDictionary::from_slices(&keys, &values);
        AXIsProcessTrustedWithOptions((&raw const *opts).cast())
    }
}

pub fn accessibility_reset_command(bundle_id: Option<&str>) -> Option<std::process::Command> {
    let bundle_id = bundle_id.filter(|bundle_id| !bundle_id.is_empty())?;
    let mut command = std::process::Command::new("/usr/bin/tccutil");
    command.args(["reset", "Accessibility", bundle_id]);
    Some(command)
}

/// Resets the TCC Accessibility entry for the running application's bundle identity.
///
/// Rebuilding the binary or switching between Homebrew and Cargo changes the
/// ad-hoc code-signing hash (`cdhash`), leaving a stale TCC entry that
/// prevents macOS from honoring the existing toggle or re-displaying the
/// system prompt until the entry is cleared.
pub fn reset_ax_privilege() -> bool {
    let bundle_id = NSBundle::mainBundle()
        .bundleIdentifier()
        .map(|bundle_id| bundle_id.to_string());
    let Some(mut command) = accessibility_reset_command(bundle_id.as_deref()) else {
        warn!("unable to reset Accessibility entry without a bundle identity");
        return false;
    };
    match command.output() {
        Ok(output) if output.status.success() => {
            info!(
                bundle_id = bundle_id.as_deref(),
                "reset TCC Accessibility entry"
            );
            true
        }
        Ok(output) => {
            warn!(
                status = %output.status,
                stderr = %String::from_utf8_lossy(&output.stderr).trim(),
                "tccutil reset Accessibility failed"
            );
            false
        }
        Err(error) => {
            warn!(%error, "unable to run tccutil to reset Accessibility entry");
            false
        }
    }
}

/// Checks if the macOS "Displays have separate Spaces" option is enabled.
/// This is crucial for the window manager's functionality, as Paneru relies on independent spaces per display.
///
/// # Returns
///
/// `true` if separate spaces are enabled, `false` otherwise.
pub fn check_separate_spaces() -> bool {
    // SAFETY: `SLSMainConnectionID` returns this process's valid SkyLight connection ID, which is
    // passed directly to `SLSGetSpaceManagementMode`.
    unsafe {
        let cid = SLSMainConnectionID();
        SLSGetSpaceManagementMode(cid) == 1
    }
}

/// Sends every file system event of the watched configuration files on as a
/// `ConfigRefresh` event. The engine decides which ones call for a reload.
struct ConfigHandler(EventSender);

impl notify::EventHandler for ConfigHandler {
    fn handle_event(&mut self, event: notify::Result<notify::Event>) {
        if let Ok(event) = event {
            _ = self.0.send(Event::ConfigRefresh(event)).inspect_err(|err| {
                warn!("error sending config refresh: {err}");
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use objc2_core_foundation::{
        CFBoolean, CFDictionary, CFNumber, CFString, CFType, CGPoint, CGRect, CGSize,
    };

    use std::time::{Duration, Instant};

    use bevy::math::IRect;

    use super::{
        BRUTEFORCE_TRAILING_GAP, ListedWindow, ScanEnd, accessibility_reset_command,
        claim_unresolved_window, finder_desktop_window, irect_from, resolve_skylight_display_id,
        scan_elements, session_screen_locked_from_dict,
    };
    use crate::platform::{Pid, WinID};

    /// macOS 27 lists a `WindowManager` "Event Shield Window" over each
    /// display at the desktop-icon level, in front of Finder's desktop
    /// windows. Focus on the empty built-in display must go to Finder's
    /// desktop window there, not to a shield.
    #[test]
    fn an_empty_display_focuses_finders_desktop_window_not_a_shield_in_front_of_it() {
        const DESKTOP_ICON_LEVEL: i32 = -2_147_483_603;
        const FINDER: Pid = 400;
        const WINDOW_MANAGER: Pid = 500;
        let built_in = IRect::new(0, 0, 2048, 1332);
        let external = IRect::new(2048, 0, 3968, 1080);
        let listed = |id: WinID, owner, level, frame| ListedWindow {
            id,
            owner,
            level,
            frame,
        };
        let front_to_back = || {
            [
                listed(10, WINDOW_MANAGER, DESKTOP_ICON_LEVEL - 1, built_in),
                listed(11, WINDOW_MANAGER, DESKTOP_ICON_LEVEL, built_in),
                listed(12, WINDOW_MANAGER, DESKTOP_ICON_LEVEL, external),
                listed(13, FINDER, DESKTOP_ICON_LEVEL, external),
                listed(14, FINDER, DESKTOP_ICON_LEVEL, built_in),
            ]
        };

        assert_eq!(
            finder_desktop_window(
                front_to_back(),
                FINDER,
                DESKTOP_ICON_LEVEL,
                built_in.center()
            ),
            Some(14),
            "Finder's desktop window on the built-in display"
        );
        assert_eq!(
            finder_desktop_window(
                front_to_back(),
                FINDER,
                DESKTOP_ICON_LEVEL,
                external.center()
            ),
            Some(13),
            "Finder's desktop window on the external display"
        );
        assert_eq!(
            finder_desktop_window(
                front_to_back()
                    .into_iter()
                    .filter(|window| window.owner != FINDER),
                FINDER,
                DESKTOP_ICON_LEVEL,
                built_in.center()
            ),
            None,
            "no desktop to focus without Finder's window"
        );
    }

    #[test]
    fn rejected_element_leaves_window_unresolved_for_a_later_element() {
        let mut window_list = vec![40966, 100];

        let outline: Option<&str> = claim_unresolved_window(&mut window_list, 40966, || None);
        assert!(outline.is_none());
        assert_eq!(window_list, vec![40966, 100]);

        let window = claim_unresolved_window(&mut window_list, 40966, || Some("AXWindow"));
        assert_eq!(window, Some("AXWindow"));
        assert_eq!(window_list, vec![100]);
    }

    /// Element ids and window ids from a Helium with about 70 tabs on
    /// 27 October 2026, where the newest window sat above 0x7fff.
    fn helium_element(element_id: u64) -> Option<(WinID, WinID)> {
        let window_id = match element_id {
            44 => 339,
            45..=19077 if element_id.is_multiple_of(97) => 339,
            27845 => 55561,
            32890 => 62288,
            _ => return None,
        };
        Some((window_id, window_id))
    }

    #[test]
    fn scan_finds_windows_past_a_gap_and_above_0x7fff() {
        let mut window_list = vec![62288, 55561];

        let (found, end) = scan_elements(&mut window_list, far_deadline(), helium_element, Some);

        assert_eq!(found, vec![55561, 62288]);
        assert_eq!(end, ScanEnd::Resolved);
        assert_eq!(window_list, [] as [i32; 0]);
    }

    #[test]
    fn scan_of_a_window_that_never_resolves_stops_after_the_apps_last_element() {
        let mut window_list = vec![41068];
        let mut calls = 0;

        let (found, end) = scan_elements(
            &mut window_list,
            far_deadline(),
            |element_id| {
                calls += 1;
                (element_id <= 58).then_some((41068, ()))
            },
            |()| None::<()>,
        );

        assert_eq!(found, [] as [(); 0]);
        assert_eq!(
            end,
            ScanEnd::PastLastElement(58 + BRUTEFORCE_TRAILING_GAP + 1)
        );
        assert_eq!(calls, 58 + BRUTEFORCE_TRAILING_GAP + 1);
        assert_eq!(window_list, vec![41068]);
    }

    #[test]
    fn scan_stops_at_the_deadline() {
        let mut window_list = vec![62288];

        let (found, end) = scan_elements(&mut window_list, Instant::now(), helium_element, Some);

        assert_eq!(found, [] as [i32; 0]);
        assert_eq!(end, ScanEnd::Deadline(0));
    }

    #[test]
    fn scan_stops_at_the_deadline_before_256_elements() {
        let mut window_list = vec![62288];
        let deadline = Instant::now() + Duration::from_millis(5);
        let mut calls = 0u64;

        let (found, end) = scan_elements(
            &mut window_list,
            deadline,
            |_| {
                calls += 1;
                while Instant::now() < deadline {
                    std::hint::spin_loop();
                }
                None::<(WinID, WinID)>
            },
            Some,
        );

        assert_eq!(found, [] as [WinID; 0]);
        assert_eq!(end, ScanEnd::Deadline(1));
        assert_eq!(calls, 1);
    }

    #[test]
    fn incomplete_startup_listing_still_computes_offscreen_windows() {
        let state = crate::test_support::MockState::new();
        let answered = state.spawn_window(1, 0, 10, IRect::default());

        let resolved = super::resolve_existing_application_windows(
            vec![10, 20, 30],
            super::app::WindowList {
                windows: vec![answered],
                complete: false,
            },
        );

        assert!(!resolved.complete);
        assert_eq!(
            resolved.windows.iter().map(|w| w.id()).collect::<Vec<_>>(),
            vec![10]
        );
        assert_eq!(resolved.offscreen, vec![20, 30]);
    }

    fn far_deadline() -> Instant {
        Instant::now() + Duration::from_secs(60)
    }

    #[test]
    fn accessibility_reset_rejects_missing_bundle_identity() {
        assert!(accessibility_reset_command(None).is_none());
    }

    #[test]
    fn accessibility_reset_rejects_empty_bundle_identity() {
        assert!(accessibility_reset_command(Some("")).is_none());
    }

    fn rect(x: f64, y: f64, width: f64, height: f64) -> CGRect {
        CGRect::new(CGPoint::new(x, y), CGSize::new(width, height))
    }

    #[test]
    fn irect_from_keeps_odd_sizes() {
        let frame = irect_from(rect(8.0, 30.0, 629.0, 401.0));
        assert_eq!((frame.min.x, frame.min.y), (8, 30));
        assert_eq!((frame.width(), frame.height()), (629, 401));
    }

    #[test]
    fn irect_from_keeps_odd_sizes_at_negative_origins() {
        let frame = irect_from(rect(-643.0, -1003.0, 629.0, 401.0));
        assert_eq!((frame.min.x, frame.min.y), (-643, -1003));
        assert_eq!((frame.width(), frame.height()), (629, 401));
    }

    #[test]
    fn resolve_skylight_display_id_prefers_uuid_and_active_space_without_main_shadowing() {
        let active = vec![(10, "UUID-MAIN", 100), (20, "UUID-EXT", 200)];
        assert_eq!(
            resolve_skylight_display_id("UUID-EXT", 200, 10, &active),
            Some(20)
        );
        assert_eq!(
            resolve_skylight_display_id("Main", 100, 10, &active),
            Some(10)
        );
        // Active-space match resolves an external display even when identifier is opaque.
        assert_eq!(
            resolve_skylight_display_id("OPAQUE", 200, 10, &active),
            Some(20)
        );
        // "Main" falls back to main_display_id only after UUID and active-space checks.
        assert_eq!(
            resolve_skylight_display_id("Main", 999, 10, &active),
            Some(10)
        );
        assert_eq!(
            resolve_skylight_display_id("UNKNOWN", 999, 10, &active),
            None
        );
    }

    #[test]
    fn session_screen_locked_accepts_bool_and_int_and_fails_closed_on_corrupt_type() {
        let key = CFString::from_static_str("CGSSessionScreenIsLocked");

        let empty = CFDictionary::<CFString, CFType>::from_slices(&[], &[]);
        assert!(!session_screen_locked_from_dict(&empty));

        let bool_true = CFBoolean::new(true);
        let dict_true =
            CFDictionary::<CFString, CFType>::from_slices(&[&*key], &[bool_true.as_ref()]);
        assert!(session_screen_locked_from_dict(&dict_true));

        let bool_false = CFBoolean::new(false);
        let dict_false =
            CFDictionary::<CFString, CFType>::from_slices(&[&*key], &[bool_false.as_ref()]);
        assert!(!session_screen_locked_from_dict(&dict_false));

        let int_one = CFNumber::new_i64(1);
        let dict_int_one =
            CFDictionary::<CFString, CFType>::from_slices(&[&*key], &[int_one.as_ref()]);
        assert!(session_screen_locked_from_dict(&dict_int_one));

        let int_zero = CFNumber::new_i64(0);
        let dict_int_zero =
            CFDictionary::<CFString, CFType>::from_slices(&[&*key], &[int_zero.as_ref()]);
        assert!(!session_screen_locked_from_dict(&dict_int_zero));

        let bad_str = CFString::from_static_str("corrupt");
        let dict_bad_str =
            CFDictionary::<CFString, CFType>::from_slices(&[&*key], &[bad_str.as_ref()]);
        assert!(session_screen_locked_from_dict(&dict_bad_str));

        let bad_float = CFNumber::new_f64(0.0);
        let dict_bad_float =
            CFDictionary::<CFString, CFType>::from_slices(&[&*key], &[bad_float.as_ref()]);
        assert!(session_screen_locked_from_dict(&dict_bad_float));
    }
}
