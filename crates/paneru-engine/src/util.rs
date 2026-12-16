use accessibility_sys::{
    AXObserverGetRunLoopSource, AXUIElementRef, kAXFocusedWindowAttribute, kAXMinimizedAttribute,
    kAXRoleAttribute, kAXSubroleAttribute, kAXTitleAttribute, kAXWindowsAttribute,
};
use core::ptr::NonNull;
use objc2::rc::{Retained, autoreleasepool};
use objc2_app_kit::NSScreen;
use objc2_core_foundation::{
    CFArray, CFBoolean, CFNumber, CFNumberType, CFRetained, CFRunLoop, CFRunLoopMode,
    CFRunLoopSource, CFString, CFType, Type, kCFTypeArrayCallBacks,
};
use objc2_core_graphics::{CGDirectDisplayID, CGError};
use objc2_foundation::{NSNumber, NSString, NSUserDefaults, ns_string};
use std::{
    ffi::{CStr, OsStr, c_int, c_void},
    os::unix::ffi::OsStrExt,
    path::{Path, PathBuf},
    ptr::null_mut,
};
use stdext::function_name;
use tracing::debug;

use crate::{
    errors::{Error, Result},
    manager::{AXUIElementCopyAttributeValue, ax_window_id},
    platform::{OSStatus, WinID},
};

/// Converts a floating-point pixel measurement into whole pixels.
///
/// Rounds rather than truncates, since truncating biases every derived
/// coordinate by up to a pixel and those errors compound through downstream
/// layout math. Clamped to `i32`'s range first, so the cast below cannot
/// truncate.
#[must_use]
#[expect(
    clippy::cast_possible_truncation,
    reason = "clamped to i32's range and rounded above, so the cast is exact"
)]
pub fn round_px(value: f64) -> i32 {
    value
        .round()
        .clamp(f64::from(i32::MIN), f64::from(i32::MAX)) as i32
}

/// Returns `true` if macOS is currently in Dark Mode.
pub fn is_dark_mode() -> bool {
    autoreleasepool(|_| {
        let defaults = NSUserDefaults::standardUserDefaults();
        let style = defaults.stringForKey(ns_string!("AppleInterfaceStyle"));
        // For dark themes, this will contain Some("Dark");
        style.is_some()
    })
}

#[derive(Debug)]
pub struct AXUIWrapper;
// SAFETY: `AXUIWrapper` is a zero-sized opaque wrapper representing CoreFoundation `AXUIElementRef` / `AXObserverRef` objects.
unsafe impl objc2_core_foundation::Type for AXUIWrapper {}

/// `CFEqual`, which for AX elements compares the UI element they name rather
/// than the wrapper's address.
impl PartialEq for AXUIWrapper {
    fn eq(&self, other: &Self) -> bool {
        AsRef::<CFType>::as_ref(self) == AsRef::<CFType>::as_ref(other)
    }
}

impl AXUIWrapper {
    pub fn as_ptr<T>(&self) -> *mut T {
        NonNull::from(self).cast::<T>().as_ptr()
    }

    pub fn from_ptr<T>(ptr: *mut T) -> Result<NonNull<Self>> {
        NonNull::new(ptr)
            .map(std::ptr::NonNull::cast)
            .ok_or(Error::InvalidInput(format!(
                "{}: nullptr passed.",
                function_name!()
            )))
    }

    /// Takes ownership of an already-retained CoreFoundation pointer.
    pub fn from_retained<T>(ptr: *mut T) -> Result<CFRetained<Self>> {
        let ptr = Self::from_ptr(ptr)?;
        // SAFETY: `ptr` is non-null (checked by `from_ptr`) and the caller transfers
        // an already-retained (+1) CoreFoundation reference.
        Ok(unsafe { CFRetained::from_raw(ptr) })
    }

    /// Increments the retain count of a borrowed CoreFoundation pointer.
    pub fn retain<T>(ptr: *mut T) -> Result<CFRetained<Self>> {
        let ptr = Self::from_ptr(ptr)?;
        // SAFETY: `ptr` is non-null (checked by `from_ptr`) and points to a live
        // CoreFoundation object borrowed for the duration of `retain()`.
        Ok(unsafe { ptr.as_ref() }.retain())
    }
}

impl std::convert::AsRef<CFType> for AXUIWrapper {
    fn as_ref(&self) -> &CFType {
        let ptr = NonNull::from(self).cast();
        // SAFETY: AXUIWrapper is a CFType-compatible opaque CoreFoundation object.
        unsafe { ptr.as_ref() }
    }
}

impl std::fmt::Display for AXUIWrapper {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:?}", self.as_ptr::<AXUIElementRef>())
    }
}

pub trait AXUIAttributes {
    fn subrole(&self) -> Result<String> {
        let axname = CFString::from_static_str(kAXSubroleAttribute);
        self.get_attribute::<CFString>(&axname)
            .map(|value| value.to_string())
    }

    fn role(&self) -> Result<String> {
        let axname = CFString::from_static_str(kAXRoleAttribute);
        self.get_attribute::<CFString>(&axname)
            .map(|value| value.to_string())
    }

    fn title(&self) -> Result<String> {
        let axname = CFString::from_static_str(kAXTitleAttribute);
        self.get_attribute::<CFString>(&axname)
            .map(|value| value.to_string())
    }

    fn identifier(&self) -> Result<String> {
        let axname = CFString::from_str("AXIdentifier");
        self.get_attribute::<CFString>(&axname)
            .map(|value| value.to_string())
    }

    fn minimized(&self) -> Result<bool> {
        let axname = CFString::from_static_str(kAXMinimizedAttribute);
        self.get_attribute::<CFBoolean>(&axname)
            .map(|value| CFBoolean::value(&value))
    }

    fn full_screen(&self) -> Result<bool> {
        let axname = CFString::from_str("AXFullScreen");
        self.get_attribute::<CFBoolean>(&axname)
            .map(|value| CFBoolean::value(&value))
    }

    fn full_screen_button(&self) -> Result<CFRetained<AXUIWrapper>> {
        let axname = CFString::from_str("AXFullScreenButton");
        self.get_attribute::<AXUIWrapper>(&axname)
    }

    fn focused_window_element(&self) -> Result<CFRetained<AXUIWrapper>> {
        let axname = CFString::from_static_str(kAXFocusedWindowAttribute);
        self.get_attribute::<AXUIWrapper>(&axname)
    }

    fn focused_window_id(&self) -> Result<WinID> {
        self.focused_window_element()
            .and_then(|focused| ax_window_id(focused.as_ptr()))
    }

    fn windows(&self) -> Result<Vec<CFRetained<AXUIWrapper>>> {
        let axname = CFString::from_static_str(kAXWindowsAttribute);
        let array = self.get_attribute::<CFArray<AXUIWrapper>>(&axname)?;
        Ok(array.to_vec())
    }

    fn get_attribute<T: Type>(&self, name: &CFRetained<CFString>) -> Result<CFRetained<T>>;
}

impl AXUIAttributes for CFRetained<AXUIWrapper> {
    fn get_attribute<T: Type>(&self, name: &CFRetained<CFString>) -> Result<CFRetained<T>> {
        let mut attribute: *mut CFType = null_mut();
        // SAFETY: `self` is a retained `AXUIElementRef`, `name` is a live `CFString`,
        // and `attribute` is a valid out-pointer.
        unsafe { AXUIElementCopyAttributeValue(self.as_ptr(), name, &mut attribute) }
            .to_result(function_name!())?;
        NonNull::new(attribute)
            .map(|ptr| {
                // SAFETY: `AXUIElementCopyAttributeValue` succeeded and transferred an owned
                // (+1 retained) CoreFoundation object matching the caller's attribute type `T`.
                unsafe { CFRetained::from_raw(ptr.cast()) }
            })
            .ok_or(Error::InvalidInput(format!(
                "nullptr while getting attribute {name}.",
            )))
    }
}

pub fn create_array<T>(values: &[T], cftype: CFNumberType) -> Result<CFRetained<CFArray>> {
    let numbers = values
        .iter()
        .filter_map(|value: &T| {
            // SAFETY: `value` is a live reference matching `cftype`, and
            // `CFNumber::new` copies its bytes without retaining the pointer.
            unsafe { CFNumber::new(None, cftype, NonNull::from(value).as_ptr().cast()) }
        })
        .collect::<Vec<_>>();

    let mut ptrs = numbers
        .iter()
        .map(|num| NonNull::from(&**num).as_ptr() as *const c_void)
        .collect::<Vec<_>>();

    // SAFETY: `ptrs` holds `numbers.len()` valid `CFNumber` pointers kept alive by
    // `numbers` for the call, and `kCFTypeArrayCallBacks` is a static CF constant.
    unsafe {
        CFArray::new(
            None,
            ptrs.as_mut_ptr(),
            numbers.len().try_into()?,
            &raw const kCFTypeArrayCallBacks,
        )
    }
    .ok_or(Error::InvalidInput(format!(
        "{}: can not create an array.",
        function_name!()
    )))
}

fn run_loop_source(observer: &AXUIWrapper) -> Option<&CFRunLoopSource> {
    // SAFETY: `observer` is a live `AXObserverRef` (`AXUIWrapper`).
    let ptr = NonNull::new(unsafe { AXObserverGetRunLoopSource(observer.as_ptr()) })?;
    // SAFETY: `AXObserverGetRunLoopSource` follows the CoreFoundation Get rule, so the
    // returned `CFRunLoopSource` remains valid while `observer` is borrowed.
    Some(unsafe { ptr.cast::<CFRunLoopSource>().as_ref() })
}

pub fn add_run_loop(observer: &AXUIWrapper, mode: Option<&CFRunLoopMode>) -> Result<()> {
    let run_loop = run_loop_source(observer);

    match CFRunLoop::main() {
        Some(main_loop) if run_loop.is_some() => {
            debug!(
                "add runloop: {run_loop:?} observer {:?}",
                observer.as_ptr::<CFRunLoopSource>(),
            );
            CFRunLoop::add_source(&main_loop, run_loop, mode);
            Ok(())
        }
        _ => Err(Error::PermissionDenied(format!(
            "Unable to register run loop source for observer {:?} ",
            observer.as_ptr::<CFRunLoopSource>(),
        ))),
    }
}

pub fn remove_run_loop(observer: &AXUIWrapper) {
    if let Some(run_loop_source) = run_loop_source(observer) {
        debug!(
            "removing runloop: {run_loop_source:?} observer {:?}",
            observer.as_ptr::<CFRunLoopSource>(),
        );
        CFRunLoopSource::invalidate(run_loop_source);
    }
}

/// Returns the path of the current executable.
#[must_use]
pub fn exe_path() -> Option<PathBuf> {
    #[link(name = "Foundation", kind = "framework")]
    unsafe extern "C" {
        fn _NSGetExecutablePath(buf: *mut u8, buf_size: *mut u32) -> c_int;
    }

    let mut path_buf = [0_u8; 4096];

    let mut path_buf_size = u32::try_from(path_buf.len()).ok()?;
    // SAFETY: `path_buf` is writable for `path_buf_size` bytes and `path_buf_size`
    // is a valid in/out pointer for `_NSGetExecutablePath`.
    let path = unsafe { _NSGetExecutablePath(path_buf.as_mut_ptr(), &raw mut path_buf_size) == 0 }
        .then(|| CStr::from_bytes_until_nul(&path_buf).ok())??;
    Some(OsStr::from_bytes(path.to_bytes()).into())
}

pub fn symlink_target(path: &Path) -> Option<PathBuf> {
    if let Ok(metadata) = std::fs::symlink_metadata(path)
        && metadata.file_type().is_symlink()
        && let Ok(target) = std::fs::canonicalize(path)
    {
        Some(target)
    } else {
        None
    }
}

pub trait MacResult {
    fn to_result(self, place: &str) -> Result<()>;
}

impl MacResult for OSStatus {
    fn to_result(self, place: &str) -> Result<()> {
        match self {
            0 => Ok(()),
            accessibility_sys::kAXErrorCannotComplete => {
                Err(Error::CannotComplete(place.to_string()))
            }
            accessibility_sys::kAXErrorAPIDisabled => {
                crate::manager::note_ax_api_disabled();
                Err(Error::PermissionDenied(format!(
                    "{place}: MacOS Error Code: {self}"
                )))
            }
            err => Err(Error::Generic(format!("{place}: MacOS Error Code: {err}"))),
        }
    }
}

impl MacResult for CGError {
    fn to_result(self, place: &str) -> Result<()> {
        match self {
            CGError::Success => Ok(()),
            err => Err(Error::Generic(format!(
                "{place}: MacOS Error Code: {err:?}"
            ))),
        }
    }
}

pub fn read_screen_property<F, R>(
    screens: &Retained<objc2_foundation::NSArray<NSScreen>>,
    display_id: CGDirectDisplayID,
    getter: F,
) -> Option<R>
where
    F: Fn(Retained<NSScreen>) -> R,
{
    screens.iter().find_map(|screen| {
        let dict = screen.deviceDescription();
        // SAFETY: `NSScreenNumber` maps to an `NSNumber` in `deviceDescription`, and
        // only that key is looked up here.
        let numbers = unsafe { dict.cast_unchecked::<NSString, NSNumber>() };
        let id = numbers.objectForKey(ns_string!("NSScreenNumber"));
        id.is_some_and(|id| id.as_u32() == display_id)
            .then(|| getter(screen))
    })
}

/// Returns the XDG state file path for `file_name` under the `paneru` prefix.
#[must_use]
pub(crate) fn xdg_state_file(file_name: &str) -> PathBuf {
    #[expect(
        clippy::expect_used,
        reason = "startup requires a writable XDG state directory for state.json"
    )]
    xdg::BaseDirectories::with_prefix("paneru")
        .get_state_file(file_name)
        .expect("XDG state directory should be available")
}

/// Serializes `value` as pretty JSON and replaces `path` atomically via a
/// sibling `.json.tmp` file.
pub(crate) fn write_json_atomic<T: serde::Serialize>(
    path: &Path,
    value: &T,
) -> std::io::Result<()> {
    let json = serde_json::to_string_pretty(value).map_err(std::io::Error::other)?;
    if let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        std::fs::create_dir_all(parent)?;
    }
    let tmp_path = path.with_extension("json.tmp");
    std::fs::write(&tmp_path, json)?;
    std::fs::rename(tmp_path, path)
}
