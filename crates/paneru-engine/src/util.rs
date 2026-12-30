use accessibility_sys::{
    AXUIElementRef, kAXChildrenAttribute, kAXFocusedWindowAttribute, kAXMinimizedAttribute,
    kAXRoleAttribute, kAXSubroleAttribute, kAXTitleAttribute, kAXWindowsAttribute,
};
use core::ptr::NonNull;
use objc2::rc::{Retained, autoreleasepool};
use objc2_app_kit::NSScreen;
use objc2_core_foundation::{
    CFArray, CFBoolean, CFNumber, CFRetained, CFRunLoop, CFRunLoopMode, CFRunLoopSource, CFString,
    CFType, Type, kCFTypeArrayCallBacks,
};
use objc2_core_graphics::{CGDirectDisplayID, CGError};
use objc2_foundation::{NSNumber, NSUserDefaults, ns_string};
use std::{
    ffi::{CStr, OsStr, c_int, c_void},
    os::unix::ffi::OsStrExt,
    path::{Path, PathBuf},
};
use stdext::function_name;
use tracing::debug;

use crate::{
    errors::{Error, Result},
    manager::{ax_ffi, ax_window_id},
    platform::{OSStatus, WinID},
};

pub use crate::types::layout_math::round_px;

/// Returns `true` if macOS is currently in Dark Mode.
pub fn is_dark_mode() -> bool {
    autoreleasepool(|_| {
        let defaults = NSUserDefaults::standardUserDefaults();
        let style = defaults.stringForKey(ns_string!("AppleInterfaceStyle"));
        // For dark themes, this will contain Some("Dark");
        style.is_some()
    })
}

#[repr(C)]
#[derive(Debug)]
pub struct AXUIWrapper {
    _private: [u8; 0],
}
// SAFETY: `AXUIWrapper` is an opaque CoreFoundation wrapper representing `AXUIElementRef` / `AXObserverRef` / `AXValueRef` objects.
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

    fn from_ptr<T>(ptr: *mut T) -> Result<NonNull<Self>> {
        NonNull::new(ptr)
            .map(std::ptr::NonNull::cast)
            .ok_or(Error::InvalidInput(format!(
                "{}: nullptr passed.",
                function_name!()
            )))
    }

    /// Takes ownership of an already-retained CoreFoundation pointer.
    ///
    /// # Safety
    ///
    /// If `ptr` is non-null, it must be a valid `+1` retained CoreFoundation
    /// object whose ownership is transferred to the returned `CFRetained`.
    pub unsafe fn from_retained<T>(ptr: *mut T) -> Result<CFRetained<Self>> {
        let ptr = Self::from_ptr(ptr)?;
        // SAFETY: `ptr` is non-null (checked by `from_ptr`) and the caller transfers
        // an already-retained (+1) CoreFoundation reference.
        Ok(unsafe { CFRetained::from_raw(ptr) })
    }

    /// Increments the retain count of a borrowed CoreFoundation pointer.
    ///
    /// # Safety
    ///
    /// If `ptr` is non-null, it must point to a live CoreFoundation object
    /// valid for the duration of this call.
    pub unsafe fn retain<T>(ptr: *mut T) -> Result<CFRetained<Self>> {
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
        self.string_attribute(kAXSubroleAttribute)
    }

    fn role(&self) -> Result<String> {
        self.string_attribute(kAXRoleAttribute)
    }

    fn title(&self) -> Result<String> {
        self.string_attribute(kAXTitleAttribute)
    }

    fn identifier(&self) -> Result<String> {
        self.string_attribute("AXIdentifier")
    }

    fn minimized(&self) -> Result<bool> {
        self.bool_attribute(kAXMinimizedAttribute)
    }

    fn full_screen(&self) -> Result<bool> {
        self.bool_attribute("AXFullScreen")
    }

    fn full_screen_button(&self) -> Result<CFRetained<AXUIWrapper>> {
        self.element_attribute("AXFullScreenButton")
    }

    fn focused_window_element(&self) -> Result<CFRetained<AXUIWrapper>> {
        self.element_attribute(kAXFocusedWindowAttribute)
    }

    fn focused_window_id(&self) -> Result<WinID> {
        self.focused_window_element()
            .and_then(|focused| ax_window_id(&focused))
    }

    fn windows(&self) -> Result<Vec<CFRetained<AXUIWrapper>>> {
        self.element_array_attribute(kAXWindowsAttribute)
    }

    fn children(&self) -> Result<Vec<CFRetained<AXUIWrapper>>> {
        self.element_array_attribute(kAXChildrenAttribute)
    }

    fn raw_attribute(&self, name: &CFString) -> Result<CFRetained<CFType>>;

    fn string_attribute(&self, name: &'static str) -> Result<String> {
        let axname = CFString::from_static_str(name);
        self.raw_attribute(&axname)?
            .downcast::<CFString>()
            .map(|value| value.to_string())
            .map_err(|_| Error::InvalidInput(format!("unexpected CFType for attribute {name}.")))
    }

    fn bool_attribute(&self, name: &'static str) -> Result<bool> {
        let axname = CFString::from_static_str(name);
        self.raw_attribute(&axname)?
            .downcast::<CFBoolean>()
            .map(|value| CFBoolean::value(&value))
            .map_err(|_| Error::InvalidInput(format!("unexpected CFType for attribute {name}.")))
    }

    fn element_attribute(&self, name: &'static str) -> Result<CFRetained<AXUIWrapper>> {
        let axname = CFString::from_static_str(name);
        ax_ffi::downcast_element(self.raw_attribute(&axname)?)
            .map_err(|_| Error::InvalidInput(format!("unexpected CFType for attribute {name}.")))
    }

    fn element_array_attribute(&self, name: &'static str) -> Result<Vec<CFRetained<AXUIWrapper>>> {
        let axname = CFString::from_static_str(name);
        ax_ffi::downcast_element_array(self.raw_attribute(&axname)?)
            .ok_or_else(|| Error::InvalidInput(format!("unexpected CFType for attribute {name}.")))
    }
}

impl AXUIAttributes for CFRetained<AXUIWrapper> {
    fn raw_attribute(&self, name: &CFString) -> Result<CFRetained<CFType>> {
        let value = ax_ffi::copy_attribute_value(self, name)
            .map_err(|err| ax_ffi::map_error(err, function_name!()))?;
        value.ok_or(Error::InvalidInput(format!(
            "nullptr while getting attribute {name}.",
        )))
    }
}

/// Types that convert safely to a CoreFoundation `CFNumber`.
pub trait IntoCFNumber: Copy {
    fn into_cf_number(self) -> CFRetained<CFNumber>;
}

impl IntoCFNumber for i32 {
    fn into_cf_number(self) -> CFRetained<CFNumber> {
        CFNumber::new_i32(self)
    }
}

impl IntoCFNumber for u64 {
    fn into_cf_number(self) -> CFRetained<CFNumber> {
        CFNumber::new_i64(self.cast_signed())
    }
}

pub fn create_array<T: IntoCFNumber>(values: &[T]) -> Result<CFRetained<CFArray>> {
    let numbers = values
        .iter()
        .copied()
        .map(IntoCFNumber::into_cf_number)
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
    ax_ffi::observer_run_loop_source(observer)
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
            accessibility_sys::kAXErrorInvalidUIElement => {
                Err(Error::InvalidUIElement(place.to_string()))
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
        screen
            .deviceDescription()
            .objectForKey(ns_string!("NSScreenNumber"))
            .and_then(|value| value.downcast::<NSNumber>().ok())
            .is_some_and(|id| id.as_u32() == display_id)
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

/// Runs a cleanup closure with a mutable reference to `value` before `value` is dropped.
pub(crate) struct ScopeGuard<T, F: FnOnce(&mut T)> {
    value: T,
    drop_fn: Option<F>,
}

impl<T, F: FnOnce(&mut T)> ScopeGuard<T, F> {
    pub(crate) fn new(value: T, drop_fn: F) -> Self {
        Self {
            value,
            drop_fn: Some(drop_fn),
        }
    }
}

impl<T, F: FnOnce(&mut T)> std::ops::Deref for ScopeGuard<T, F> {
    type Target = T;

    fn deref(&self) -> &Self::Target {
        &self.value
    }
}

impl<T, F: FnOnce(&mut T)> std::ops::DerefMut for ScopeGuard<T, F> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.value
    }
}

impl<T, F: FnOnce(&mut T)> Drop for ScopeGuard<T, F> {
    fn drop(&mut self) {
        if let Some(drop_fn) = self.drop_fn.take() {
            drop_fn(&mut self.value);
        }
    }
}
