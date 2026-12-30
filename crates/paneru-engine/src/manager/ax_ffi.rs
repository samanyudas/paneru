//! Single private Accessibility FFI boundary.
//!
//! Every `AXUIElement*` and `AXObserver*` FFI call in Paneru lives in this
//! module. Every `AXError`-returning call funnels its status code through
//! [`check_status`], which unconditionally calls [`note_ax_error`] to latch
//! `kAXErrorAPIDisabled` (`-25211`) in [`super::AccessibilityTrust`]. Keeping
//! raw FFI symbols private here makes it structurally impossible for any caller
//! to observe `-25211` without latching revocation.

use std::ffi::c_void;
use std::ptr::{NonNull, null_mut};

use accessibility_sys::{AXError, AXObserverRef, AXUIElementRef, kAXErrorSuccess};
use objc2_core_foundation::{
    CFArray, CFGetTypeID, CFMutableData, CFRetained, CFRunLoopSource, CFString, CFType, CFTypeID,
};

use super::note_ax_error;
use crate::errors::{Error, Result};
use crate::platform::{CFStringRef, Pid, WinID};
use crate::util::AXUIWrapper;

/// Result of an Accessibility FFI call, returning the raw `AXError` on failure
/// after [`check_status`] has already latched `kAXErrorAPIDisabled`.
pub(crate) type AxResult<T> = std::result::Result<T, AXError>;

/// Callback function signature invoked by `AXObserver`.
pub(crate) type AXObserverCallback = unsafe extern "C" fn(
    observer: AXObserverRef,
    element: AXUIElementRef,
    notification: CFStringRef,
    refcon: *mut c_void,
);

#[link(name = "ApplicationServices", kind = "framework")]
unsafe extern "C" {
    fn AXUIElementGetTypeID() -> CFTypeID;
    fn AXValueGetTypeID() -> CFTypeID;
    fn AXUIElementCreateApplication(pid: Pid) -> AXUIElementRef;
    fn AXUIElementCreateSystemWide() -> AXUIElementRef;
    fn _AXUIElementCreateWithRemoteToken(data: &CFMutableData) -> AXUIElementRef;
    fn _AXUIElementGetWindow(element: AXUIElementRef, wid: &mut WinID) -> AXError;
    fn AXUIElementCopyAttributeValue(
        element: AXUIElementRef,
        attribute: &CFString,
        value: &mut *mut CFType,
    ) -> AXError;
    fn AXUIElementSetAttributeValue(
        element: AXUIElementRef,
        attribute: &CFString,
        value: &CFType,
    ) -> AXError;
    fn AXUIElementPerformAction(element: AXUIElementRef, action: &CFString) -> AXError;
    fn AXUIElementIsAttributeSettable(
        element: AXUIElementRef,
        attribute: &CFString,
        settable: &mut u8,
    ) -> AXError;
    fn AXUIElementGetPid(element: AXUIElementRef, pid: &mut Pid) -> AXError;
    fn AXUIElementSetMessagingTimeout(element: AXUIElementRef, timeout_sec: f32) -> AXError;
    fn AXUIElementCopyElementAtPosition(
        application: AXUIElementRef,
        x: f32,
        y: f32,
        element: &mut AXUIElementRef,
    ) -> AXError;
    fn AXObserverCreate(
        application: Pid,
        callback: AXObserverCallback,
        out_observer: &mut AXObserverRef,
    ) -> AXError;
    fn AXObserverAddNotification(
        observer: AXObserverRef,
        element: AXUIElementRef,
        notification: &CFString,
        refcon: *mut c_void,
    ) -> AXError;
    fn AXObserverRemoveNotification(
        observer: AXObserverRef,
        element: AXUIElementRef,
        notification: &CFString,
    ) -> AXError;
    fn AXObserverGetRunLoopSource(observer: AXObserverRef) -> *mut CFRunLoopSource;
}

/// Latches `kAXErrorAPIDisabled` (`-25211`) in [`super::AccessibilityTrust`]
/// and maps `kAXErrorSuccess` to `Ok(())`.
///
/// Every `AXError`-returning FFI wrapper in this module MUST return through
/// this gate before handing a result to any caller.
#[inline]
pub(crate) fn check_status(status: AXError) -> AxResult<()> {
    note_ax_error(status);
    if status == kAXErrorSuccess {
        Ok(())
    } else {
        Err(status)
    }
}

/// Maps a non-zero `AXError` already gated through [`check_status`] into the
/// engine's [`Error`] type.
pub(crate) fn map_error(code: AXError, place: &str) -> Error {
    match code {
        accessibility_sys::kAXErrorCannotComplete => Error::CannotComplete(place.to_string()),
        accessibility_sys::kAXErrorInvalidUIElement => Error::InvalidUIElement(place.to_string()),
        accessibility_sys::kAXErrorAPIDisabled => {
            Error::PermissionDenied(format!("{place}: MacOS Error Code: {code}"))
        }
        err => Error::Generic(format!("{place}: MacOS Error Code: {err}")),
    }
}

/// Creates an `AXUIElement` handle for the application with process ID `pid`.
pub(crate) fn create_application(pid: Pid) -> Result<CFRetained<AXUIWrapper>> {
    // SAFETY: `AXUIElementCreateApplication` accepts any `Pid` and returns a `+1` retained
    // `AXUIElementRef` (or null), which `AXUIWrapper::from_retained` validates and adopts.
    unsafe { AXUIWrapper::from_retained(AXUIElementCreateApplication(pid)) }
}

/// Creates the system-wide `AXUIElement` handle.
pub(crate) fn create_system_wide() -> Result<CFRetained<AXUIWrapper>> {
    // SAFETY: `AXUIElementCreateSystemWide` takes no pointers and returns a `+1` retained
    // `AXUIElementRef` (or null), which `AXUIWrapper::from_retained` validates and adopts.
    unsafe { AXUIWrapper::from_retained(AXUIElementCreateSystemWide()) }
}

/// Creates an `AXUIElement` handle from a remote token so windows on inactive
/// spaces can be queried when `kAXWindowsAttribute` omits them.
pub(crate) fn create_with_remote_token(data: &CFMutableData) -> Result<CFRetained<AXUIWrapper>> {
    // SAFETY: `data` is a valid `CFMutableData` remote-token buffer, and
    // `_AXUIElementCreateWithRemoteToken` returns a `+1` retained `AXUIElementRef` (or null),
    // which `AXUIWrapper::from_retained` validates and adopts.
    unsafe { AXUIWrapper::from_retained(_AXUIElementCreateWithRemoteToken(data)) }
}

/// Reads the `WindowServer` window ID for an `AXUIElement`.
pub(crate) fn window_id(element: &AXUIWrapper) -> AxResult<WinID> {
    let mut wid: WinID = 0;
    // SAFETY: `element.as_ptr()` is a valid retained `AXUIElementRef`, and `&mut wid` is a
    // valid writable `WinID` out-pointer.
    let status = unsafe { _AXUIElementGetWindow(element.as_ptr(), &mut wid) };
    check_status(status)?;
    Ok(wid)
}

/// Copies an Accessibility attribute value from `element`.
pub(crate) fn copy_attribute_value(
    element: &AXUIWrapper,
    attribute: &CFString,
) -> AxResult<Option<CFRetained<CFType>>> {
    let mut value: *mut CFType = null_mut();
    // SAFETY: `element.as_ptr()` is a valid retained `AXUIElementRef`, `attribute` is a valid
    // `CFString`, and `&mut value` is a valid writable out-pointer.
    let status = unsafe { AXUIElementCopyAttributeValue(element.as_ptr(), attribute, &mut value) };
    let value = NonNull::new(value).map(|ptr| {
        // SAFETY: `AXUIElementCopyAttributeValue` follows the Core Foundation Copy rule, so any
        // non-null output pointer is a `+1` retained `CFType` that must be released.
        unsafe { CFRetained::from_raw(ptr) }
    });
    check_status(status)?;
    Ok(value)
}

/// Downcasts a `CFType` to an `AXUIWrapper` after checking its runtime `CFTypeID`
/// matches `AXUIElementGetTypeID()`.
pub(crate) fn downcast_element(
    value: CFRetained<CFType>,
) -> std::result::Result<CFRetained<AXUIWrapper>, CFRetained<CFType>> {
    // SAFETY: `AXUIElementGetTypeID` has no preconditions and returns the runtime `CFTypeID`
    // for `AXUIElementRef`.
    if CFGetTypeID(Some(&*value)) == unsafe { AXUIElementGetTypeID() } {
        let ptr = CFRetained::into_raw(value);
        // SAFETY: Runtime `CFTypeID` matches `AXUIElementRef`, and `into_raw` transfers the
        // `+1` retain count directly into `from_raw`.
        Ok(unsafe { CFRetained::from_raw(ptr.cast::<AXUIWrapper>()) })
    } else {
        Err(value)
    }
}

/// Downcasts a `CFType` to an `AXUIWrapper` after checking its runtime `CFTypeID`
/// matches `AXValueGetTypeID()`.
pub(crate) fn downcast_value(
    value: CFRetained<CFType>,
) -> std::result::Result<CFRetained<AXUIWrapper>, CFRetained<CFType>> {
    // SAFETY: `AXValueGetTypeID` has no preconditions and returns the runtime `CFTypeID`
    // for `AXValueRef`.
    if CFGetTypeID(Some(&*value)) == unsafe { AXValueGetTypeID() } {
        let ptr = CFRetained::into_raw(value);
        // SAFETY: Runtime `CFTypeID` matches `AXValueRef`, and `into_raw` transfers the `+1`
        // retain count directly into `from_raw`.
        Ok(unsafe { CFRetained::from_raw(ptr.cast::<AXUIWrapper>()) })
    } else {
        Err(value)
    }
}

/// Downcasts a `CFType` to a `Vec` of `AXUIElement` handles after verifying both
/// the outer `CFArray` and every element's runtime `CFTypeID`.
pub(crate) fn downcast_element_array(
    value: CFRetained<CFType>,
) -> Option<Vec<CFRetained<AXUIWrapper>>> {
    let array = value.downcast::<CFArray>().ok()?;
    // SAFETY: `CFArray` returned by Accessibility attributes holds `CFType` object elements;
    // every element's concrete `CFTypeID` is verified below via `downcast_element`.
    let typed = unsafe { array.cast_unchecked::<CFType>() };
    typed
        .iter()
        .map(downcast_element)
        .collect::<std::result::Result<Vec<_>, _>>()
        .ok()
}

/// Sets an Accessibility attribute value on `element`.
pub(crate) fn set_attribute_value(
    element: &AXUIWrapper,
    attribute: &CFString,
    value: &CFType,
) -> AxResult<()> {
    // SAFETY: `element.as_ptr()` is a valid retained `AXUIElementRef`, `attribute` is a valid
    // `CFString`, and `value` is a valid `CFType`.
    let status = unsafe { AXUIElementSetAttributeValue(element.as_ptr(), attribute, value) };
    check_status(status)
}

/// Performs an Accessibility action on `element`.
pub(crate) fn perform_action(element: &AXUIWrapper, action: &CFString) -> AxResult<()> {
    // SAFETY: `element.as_ptr()` is a valid retained `AXUIElementRef` and `action` is a valid
    // `CFString`.
    let status = unsafe { AXUIElementPerformAction(element.as_ptr(), action) };
    check_status(status)
}

/// Queries whether `attribute` can be set on `element`.
pub(crate) fn is_attribute_settable(element: &AXUIWrapper, attribute: &CFString) -> AxResult<bool> {
    let mut settable: u8 = 0;
    // SAFETY: `element.as_ptr()` is a valid retained `AXUIElementRef`, `attribute` is a valid
    // `CFString`, and `&mut settable` is a valid writable `Boolean` out-pointer.
    let status =
        unsafe { AXUIElementIsAttributeSettable(element.as_ptr(), attribute, &mut settable) };
    check_status(status)?;
    Ok(settable != 0)
}

/// Reads the owning process ID of `element`.
pub(crate) fn pid(element: &AXUIWrapper) -> AxResult<Pid> {
    let mut owner_pid: Pid = 0;
    // SAFETY: `element.as_ptr()` is a valid retained `AXUIElementRef` and `&mut owner_pid` is a
    // valid writable `Pid` out-pointer.
    let status = unsafe { AXUIElementGetPid(element.as_ptr(), &mut owner_pid) };
    check_status(status)?;
    Ok(owner_pid)
}

/// Sets the Accessibility messaging timeout in seconds on `element`.
pub(crate) fn set_messaging_timeout(element: &AXUIWrapper, timeout_sec: f32) -> AxResult<()> {
    // SAFETY: `element.as_ptr()` is a valid retained `AXUIElementRef`.
    let status = unsafe { AXUIElementSetMessagingTimeout(element.as_ptr(), timeout_sec) };
    check_status(status)
}

/// Copies the Accessibility element at screen coordinates `(x, y)` inside `app`.
pub(crate) fn copy_element_at_position(
    app: &AXUIWrapper,
    x: f32,
    y: f32,
) -> AxResult<Option<CFRetained<AXUIWrapper>>> {
    let mut element: AXUIElementRef = null_mut();
    // SAFETY: `app.as_ptr()` is a valid retained `AXUIElementRef` and `&mut element` is a
    // valid writable `AXUIElementRef` out-pointer.
    let status = unsafe { AXUIElementCopyElementAtPosition(app.as_ptr(), x, y, &mut element) };
    // SAFETY: On success `AXUIElementCopyElementAtPosition` follows the Core Foundation Copy
    // rule and returns a `+1` retained `AXUIElementRef`; null is rejected by `from_retained`.
    let element = unsafe { AXUIWrapper::from_retained(element) }.ok();
    check_status(status)?;
    Ok(element)
}

/// Creates an `AXObserver` for `application` delivering notifications to `callback`.
pub(crate) fn observer_create(
    application: Pid,
    callback: AXObserverCallback,
) -> AxResult<Option<CFRetained<AXUIWrapper>>> {
    let mut observer_ref: AXObserverRef = null_mut();
    // SAFETY: `callback` matches the `AXObserverCallback` C ABI, `&mut observer_ref` is a
    // valid out-pointer, and on success `AXObserverCreate` returns a `+1` retained
    // `AXObserverRef`.
    let status = unsafe { AXObserverCreate(application, callback, &mut observer_ref) };
    // SAFETY: `observer_ref` is either null or a `+1` retained `AXObserverRef` created above.
    let observer = unsafe { AXUIWrapper::from_retained(observer_ref) }.ok();
    check_status(status)?;
    Ok(observer)
}

/// Registers `notification` on `observer` for `element` with caller-managed `refcon`.
///
/// # Safety
///
/// `refcon` must remain valid for any callback delivered before `observer` is
/// removed from the run loop or the notification is removed.
pub(crate) unsafe fn observer_add_notification(
    observer: &AXUIWrapper,
    element: &AXUIWrapper,
    notification: &CFString,
    refcon: *mut c_void,
) -> AxResult<()> {
    // SAFETY: `observer` and `element` are valid retained AX objects, `notification` is a valid
    // `CFString`, and the caller guarantees `refcon` outlives callback delivery.
    let status = unsafe {
        AXObserverAddNotification(observer.as_ptr(), element.as_ptr(), notification, refcon)
    };
    check_status(status)
}

/// Unregisters `notification` on `observer` for `element`.
pub(crate) fn observer_remove_notification(
    observer: &AXUIWrapper,
    element: &AXUIWrapper,
    notification: &CFString,
) -> AxResult<()> {
    // SAFETY: `observer` and `element` are valid retained AX objects and `notification` is a
    // valid `CFString`.
    let status =
        unsafe { AXObserverRemoveNotification(observer.as_ptr(), element.as_ptr(), notification) };
    check_status(status)
}

/// Returns the borrowed `CFRunLoopSource` associated with `observer`.
pub(crate) fn observer_run_loop_source(observer: &AXUIWrapper) -> Option<&CFRunLoopSource> {
    // SAFETY: `observer` is a live `AXObserverRef` (`AXUIWrapper`).
    let ptr = NonNull::new(unsafe { AXObserverGetRunLoopSource(observer.as_ptr()) })?;
    // SAFETY: `AXObserverGetRunLoopSource` follows the Core Foundation Get rule, so the
    // returned `CFRunLoopSource` remains valid while `observer` is borrowed.
    Some(unsafe { ptr.as_ref() })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::manager::{AccessibilityTrust, is_active_ax_api_disabled};
    use accessibility_sys::{
        kAXErrorAPIDisabled, kAXErrorAttributeUnsupported, kAXErrorCannotComplete,
    };
    use objc2_core_foundation::Type;

    #[test]
    fn check_status_latches_api_disabled_revocation() {
        let (_guard, trust) = AccessibilityTrust::install_for_test(|| true);
        assert!(!trust.api_disabled());
        assert!(!trust.is_revoked());
        assert!(!is_active_ax_api_disabled());

        assert_eq!(check_status(kAXErrorSuccess), Ok(()));
        assert_eq!(
            check_status(kAXErrorCannotComplete),
            Err(kAXErrorCannotComplete)
        );
        assert_eq!(
            check_status(kAXErrorAttributeUnsupported),
            Err(kAXErrorAttributeUnsupported)
        );
        assert!(!trust.api_disabled());
        assert!(!trust.is_revoked());
        assert!(!is_active_ax_api_disabled());

        assert_eq!(check_status(kAXErrorAPIDisabled), Err(kAXErrorAPIDisabled));
        assert!(trust.api_disabled());
        assert!(trust.is_revoked());
        assert!(is_active_ax_api_disabled());
    }

    #[test]
    fn downcast_helpers_verify_runtime_cf_type_id() {
        let text: CFRetained<CFType> = CFString::from_static_str("not-an-ax-object").into();
        assert!(downcast_element(text.clone()).is_err());
        assert!(downcast_value(text.clone()).is_err());
        assert!(downcast_element_array(text).is_none());

        let system_wide = create_system_wide().expect("system-wide AXUIElement");
        let element_cf = system_wide.as_ref().retain();
        assert!(downcast_value(element_cf.clone()).is_err());
        assert!(downcast_element(element_cf).is_ok());

        let mut pt = objc2_core_foundation::CGPoint::new(1.0, 2.0);
        // SAFETY: `pt` is an initialized `CGPoint` matching `kAXValueTypeCGPoint`.
        let ax_val = unsafe {
            AXUIWrapper::from_retained(accessibility_sys::AXValueCreate(
                accessibility_sys::kAXValueTypeCGPoint,
                NonNull::from(&mut pt).as_ptr().cast(),
            ))
        }
        .expect("AXValueCreate");
        let value_cf = ax_val.as_ref().retain();
        assert!(downcast_element(value_cf.clone()).is_err());
        assert!(downcast_value(value_cf).is_ok());

        let wrong_array = crate::util::create_array(&[1_i32, 2_i32]).expect("CFArray");
        assert!(downcast_element_array(wrong_array.into()).is_none());
    }
}
