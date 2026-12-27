use accessibility_sys::{
    AXUIElementRef, AXValueCreate, AXValueGetValue, kAXChildrenAttribute, kAXCloseButtonAttribute,
    kAXErrorAttributeUnsupported, kAXErrorCannotComplete, kAXErrorNoValue, kAXErrorSuccess,
    kAXFloatingWindowSubrole, kAXMinimizedAttribute, kAXParentAttribute, kAXPositionAttribute,
    kAXRaiseAction, kAXRoleAttribute, kAXSizeAttribute, kAXStandardWindowSubrole, kAXToolbarRole,
    kAXUnknownRole, kAXUnknownSubrole, kAXValueTypeCGPoint, kAXValueTypeCGSize, kAXWindowRole,
};
use bevy::ecs::component::Component;
use bevy::math::{IRect, IVec2};
use core::ptr::NonNull;
use derive_more::{DerefMut, with_trait::Deref};
use mockall::automock;
use objc2_core_foundation::{
    CFArray, CFBoolean, CFDictionary, CFNumber, CFRetained, CFString, CFType, CGPoint, CGRect,
    CGSize, Type, kCFBooleanFalse, kCFBooleanTrue,
};
use objc2_core_graphics::{
    CGWindowLevelForKey, CGWindowLevelKey, CGWindowListCopyWindowInfo, CGWindowListOption,
    kCGWindowLayer,
};
use std::collections::{HashMap, VecDeque};
use std::ops::Range;
use std::sync::{Arc, Condvar, LazyLock, Mutex, MutexGuard, OnceLock, PoisonError, RwLock};
use std::task::Poll;
use std::thread;
use std::time::{Duration, Instant};
use stdext::function_name;
use stdext::sync::rw_lock::RwLockExt;
use tracing::{Level, debug, instrument, trace, warn};

use super::ax_ffi;
use super::skylight::{
    _SLPSGetFrontProcess, _SLPSSetFrontProcessWithOptions, SLPSPostEventRecordTo,
    SLSWindowIteratorAdvance,
};
use super::window_writer::{Answer, FrameWrites, WindowWriters, WriteSink};
use crate::config::Config;
use crate::errors::{Error, Result};
use crate::manager::{Origin, Size, irect_from};
use crate::platform::{OSStatus, Pid, ProcessSerialNumber, WinID, macos_major_version};
use crate::util::{AXUIAttributes, AXUIWrapper, MacResult};

/// The registry lock only looks up per-app locks; AX calls never hold it.
static ENHANCED_UI_STATES: LazyLock<Mutex<HashMap<Pid, Arc<Mutex<EnhancedUiState>>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// How long an unanswered `AXEnhancedUserInterface` read or write
/// (`kAXErrorCannotComplete`) suppresses rechecks so an unresponsive app does
/// not stall every write for the full AX timeout. Only
/// `kAXErrorAttributeUnsupported` is cached permanently.
const ENHANCED_UI_UNANSWERED_BACKOFF: Duration = Duration::from_secs(1);

/// If an `AXEnhancedUserInterface` read waited longer than this, the app's
/// main thread was busy and an external accessibility tool may have queued a
/// write behind our read in the app's Mach port. Re-checking once the queue
/// drains narrows that TOCTOU window before sending `AXPosition`/`AXSize`.
const ENHANCED_UI_QUEUE_DRAIN_THRESHOLD: Duration = Duration::from_millis(2);

/// Upper bound on reassert iterations before a single window write.
const ENHANCED_UI_MAX_REASSERT_ATTEMPTS: usize = 4;

/// What reading an app's `AXEnhancedUserInterface` attribute returned.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum EnhancedUiFlag {
    Enabled,
    Disabled,
    /// The app does not implement the attribute at all.
    Unsupported,
}

impl EnhancedUiFlag {
    fn is_enabled(self) -> bool {
        matches!(self, Self::Enabled)
    }
}

#[derive(Debug, Default)]
struct EnhancedUiState {
    active_operations: usize,
    /// Permanently skip apps that do not implement the attribute.
    unsupported: bool,
    /// Back off rechecks after `kAXErrorCannotComplete` so a hung app does not
    /// pay the AX messaging timeout on every write.
    read_backoff_until: Option<Instant>,
    /// Retained after a failed restoration so our own false value isn't cached.
    restore_pending: bool,
}

impl EnhancedUiState {
    fn acquire(
        &mut self,
        now: Instant,
        read_flag: impl FnOnce() -> Result<EnhancedUiFlag>,
        disable: impl FnOnce() -> Result<()>,
    ) -> Result<bool> {
        if self.unsupported {
            return Ok(false);
        }
        if self.active_operations > 0 {
            self.active_operations += 1;
            return Ok(true);
        }
        if !self.restore_pending {
            if self.read_backoff_until.is_some_and(|until| now < until) {
                return Ok(false);
            }
            match read_flag() {
                Ok(EnhancedUiFlag::Unsupported) => {
                    self.unsupported = true;
                    self.read_backoff_until = None;
                    return Ok(false);
                }
                Ok(EnhancedUiFlag::Disabled) => {
                    self.read_backoff_until = None;
                    return Ok(false);
                }
                Ok(EnhancedUiFlag::Enabled) => {
                    self.read_backoff_until = None;
                }
                Err(err) => {
                    if matches!(err, Error::CannotComplete(_)) {
                        self.read_backoff_until = Some(now + ENHANCED_UI_UNANSWERED_BACKOFF);
                    }
                    return Err(err);
                }
            }
        }
        // AX setters can change app state before returning an error. Once a
        // write is attempted, owe a restoration even if it reports failure.
        self.restore_pending = true;
        if let Err(err) = disable()
            && matches!(err, Error::CannotComplete(_))
        {
            self.read_backoff_until = Some(now + ENHANCED_UI_UNANSWERED_BACKOFF);
        }
        self.active_operations = 1;
        Ok(true)
    }

    /// Re-reads the flag while a guard is already held and disables it again if
    /// another accessibility tool turned it back on mid-burst.
    fn reassert(
        &mut self,
        now: Instant,
        read_flag: impl FnOnce() -> Result<EnhancedUiFlag>,
        disable: impl FnOnce() -> Result<()>,
    ) -> Result<bool> {
        if self.unsupported || self.read_backoff_until.is_some_and(|until| now < until) {
            return Ok(false);
        }
        match read_flag() {
            Ok(EnhancedUiFlag::Unsupported) => {
                self.unsupported = true;
                self.read_backoff_until = None;
                Ok(false)
            }
            Ok(EnhancedUiFlag::Disabled) => {
                self.read_backoff_until = None;
                Ok(false)
            }
            Ok(EnhancedUiFlag::Enabled) => {
                self.read_backoff_until = None;
                if let Err(err) = disable()
                    && matches!(err, Error::CannotComplete(_))
                {
                    self.read_backoff_until = Some(now + ENHANCED_UI_UNANSWERED_BACKOFF);
                }
                Ok(true)
            }
            Err(err) => {
                if matches!(err, Error::CannotComplete(_)) {
                    self.read_backoff_until = Some(now + ENHANCED_UI_UNANSWERED_BACKOFF);
                }
                Err(err)
            }
        }
    }

    fn release(&mut self, restore: impl FnOnce() -> Result<()>) -> Result<()> {
        self.active_operations -= 1;
        if self.active_operations == 0 {
            restore()?;
            self.restore_pending = false;
        }
        Ok(())
    }
}

/// Owns one acquisition, without keeping the PID lock across window operations.
struct EnhancedUiGuard<F: FnOnce() -> Result<()>> {
    state: Arc<Mutex<EnhancedUiState>>,
    restore: Option<F>,
    pid: Pid,
}

impl<F: FnOnce() -> Result<()>> EnhancedUiGuard<F> {
    fn reassert(
        &self,
        now: Instant,
        read_flag: impl FnOnce() -> Result<EnhancedUiFlag>,
        disable: impl FnOnce() -> Result<()>,
    ) -> Result<bool> {
        let mut locked = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let pid = self.pid;
        let redisabled = locked.reassert(now, read_flag, || {
            disable().inspect_err(|err| {
                warn!(pid, "error re-disabling enhanced UI: {err}");
            })
        })?;
        trace!(
            target: "paneru::ax_diagnostics",
            pid,
            redisabled,
            active_operations = locked.active_operations,
            unsupported = locked.unsupported,
            read_backed_off = locked.read_backoff_until.is_some(),
            restore_pending = locked.restore_pending,
            "rechecked enhanced UI guard"
        );
        Ok(redisabled)
    }
}

impl<F: FnOnce() -> Result<()>> Drop for EnhancedUiGuard<F> {
    fn drop(&mut self) {
        if let Some(restore) = self.restore.take() {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let result = state.release(restore);
            trace!(
                target: "paneru::ax_diagnostics",
                pid = self.pid,
                active_operations = state.active_operations,
                restore_pending = state.restore_pending,
                "released enhanced UI guard"
            );
            let _ = result.inspect_err(|err| {
                warn!(pid = self.pid, "error restoring enhanced UI: {err}");
            });
        }
    }
}

fn enhanced_ui_state(pid: Pid) -> Arc<Mutex<EnhancedUiState>> {
    ENHANCED_UI_STATES
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .entry(pid)
        .or_default()
        .clone()
}

/// Retires a terminated app's cached flag and restoration debt before PID reuse.
/// Outstanding window operations keep their own `Arc` and finish independently.
pub(crate) fn forget_enhanced_ui_state(pid: Pid) {
    ENHANCED_UI_STATES
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .remove(&pid);
}

fn acquire_enhanced_ui<F: FnOnce() -> Result<()>>(
    state: Arc<Mutex<EnhancedUiState>>,
    pid: Pid,
    now: Instant,
    read_flag: impl FnOnce() -> Result<EnhancedUiFlag>,
    disable: impl FnOnce() -> Result<()>,
    make_restore: impl FnOnce() -> F,
) -> Result<Option<EnhancedUiGuard<F>>> {
    let mut locked = state
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let acquired = locked.acquire(now, read_flag, || {
        disable().inspect_err(|err| {
            warn!(
                pid,
                "error disabling enhanced UI; retaining restoration guard: {err}"
            );
        })
    })?;
    trace!(
        target: "paneru::ax_diagnostics",
        pid,
        acquired,
        active_operations = locked.active_operations,
        unsupported = locked.unsupported,
        read_backed_off = locked.read_backoff_until.is_some(),
        restore_pending = locked.restore_pending,
        "acquired enhanced UI guard"
    );
    drop(locked);
    Ok(acquired.then(|| EnhancedUiGuard {
        state,
        restore: Some(make_restore()),
        pid,
    }))
}

/// Turns the flag off before one window write if it is on, and leaves `guard`
/// holding the restoration. Reads the flag again after a disable or a slow
/// read, because another tool may have turned it on meanwhile.
#[cfg(test)]
fn drive_enhanced_ui_disable<F: FnOnce() -> Result<()>>(
    guard: &mut Option<EnhancedUiGuard<F>>,
    state: &Arc<Mutex<EnhancedUiState>>,
    pid: Pid,
    read_flag: impl FnMut() -> Result<EnhancedUiFlag>,
    disable: impl FnMut() -> Result<()>,
    make_restore: impl FnMut() -> F,
) -> Result<()> {
    drive_enhanced_ui_disable_until(guard, state, pid, read_flag, disable, make_restore, || {
        false
    })
}

/// [`drive_enhanced_ui_disable`] that stops before any further Accessibility
/// call once `is_aborted()` returns `true`.
fn drive_enhanced_ui_disable_until<F: FnOnce() -> Result<()>>(
    guard: &mut Option<EnhancedUiGuard<F>>,
    state: &Arc<Mutex<EnhancedUiState>>,
    pid: Pid,
    mut read_flag: impl FnMut() -> Result<EnhancedUiFlag>,
    mut disable: impl FnMut() -> Result<()>,
    mut make_restore: impl FnMut() -> F,
    is_aborted: impl Fn() -> bool,
) -> Result<()> {
    for _ in 0..ENHANCED_UI_MAX_REASSERT_ATTEMPTS {
        if is_aborted() {
            break;
        }
        let started = Instant::now();
        let mut checked_read = || {
            if is_aborted() {
                return Ok(EnhancedUiFlag::Disabled);
            }
            let result = read_flag();
            if is_aborted() {
                return Ok(EnhancedUiFlag::Disabled);
            }
            result
        };
        let mut checked_disable = || {
            if is_aborted() {
                return Ok(());
            }
            disable()
        };
        let disabled = if let Some(active) = guard.as_ref() {
            active.reassert(started, &mut checked_read, &mut checked_disable)?
        } else {
            *guard = acquire_enhanced_ui(
                state.clone(),
                pid,
                started,
                &mut checked_read,
                &mut checked_disable,
                &mut make_restore,
            )?;
            guard.is_some()
        };
        if is_aborted() || (!disabled && started.elapsed() < ENHANCED_UI_QUEUE_DRAIN_THRESHOLD) {
            break;
        }
    }
    Ok(())
}

fn decode_enhanced_ui_read(ax_error: OSStatus, value: Option<bool>) -> Result<EnhancedUiFlag> {
    if ax_error == kAXErrorSuccess {
        value
            .map(|enabled| {
                if enabled {
                    EnhancedUiFlag::Enabled
                } else {
                    EnhancedUiFlag::Disabled
                }
            })
            .ok_or_else(|| {
                Error::InvalidInput(
                    "nullptr while getting attribute AXEnhancedUserInterface.".into(),
                )
            })
    } else if ax_error == kAXErrorAttributeUnsupported {
        Ok(EnhancedUiFlag::Unsupported)
    } else if ax_error == kAXErrorNoValue {
        Ok(EnhancedUiFlag::Disabled)
    } else {
        Err(ax_ffi::map_error(ax_error, "read AXEnhancedUserInterface"))
    }
}

fn read_enhanced_ui(app_element: &CFRetained<AXUIWrapper>) -> Result<EnhancedUiFlag> {
    let name = CFString::from_static_str("AXEnhancedUserInterface");
    match ax_ffi::copy_attribute_value(app_element, &name) {
        Ok(value) => {
            let enabled = value
                .and_then(|cf| cf.downcast::<CFBoolean>().ok())
                .map(|boolean| CFBoolean::value(&boolean));
            decode_enhanced_ui_read(kAXErrorSuccess, enabled)
        }
        Err(ax_error) => decode_enhanced_ui_read(ax_error, None),
    }
}

fn verify_enhanced_ui_write(
    enabled: bool,
    result: Result<()>,
    read_enabled: impl FnOnce() -> Result<bool>,
) -> Result<()> {
    if result.is_err() && read_enabled().is_ok_and(|observed| observed == enabled) {
        return Ok(());
    }
    result
}

fn set_enhanced_ui_raw(
    app_element: &CFRetained<AXUIWrapper>,
    enabled: bool,
    pid: Pid,
) -> Result<ax_ffi::AxResult<()>> {
    // SAFETY: `kCFBooleanTrue` and `kCFBooleanFalse` are immutable CoreFoundation singletons.
    let Some(value) = (unsafe {
        if enabled {
            kCFBooleanTrue
        } else {
            kCFBooleanFalse
        }
    }) else {
        return Err(Error::Generic(
            "CoreFoundation boolean singleton missing".into(),
        ));
    };
    let result = ax_ffi::set_attribute_value(
        app_element,
        CFString::from_static_str("AXEnhancedUserInterface").as_ref(),
        value,
    );
    let ax_error = result.err().unwrap_or(kAXErrorSuccess);
    trace!(
        target: "paneru::ax_diagnostics",
        pid,
        requested = enabled,
        ax_error,
        "AXEnhancedUserInterface write"
    );
    Ok(result)
}

/// Issues `AXUIElementSetAttributeValue` for `AXEnhancedUserInterface` without
/// a verification readback. Used on the per-write disable path, where the next
/// reassert iteration reads the attribute back and checks queue-drain latency.
fn set_enhanced_ui_unverified(
    app_element: &CFRetained<AXUIWrapper>,
    enabled: bool,
    pid: Pid,
) -> Result<()> {
    match set_enhanced_ui_raw(app_element, enabled, pid)? {
        // Apps like Chrome apply the attribute even when returning an AX error
        // such as -25208; only surface CannotComplete so backoff still engages.
        Err(accessibility_sys::kAXErrorCannotComplete) => Err(ax_ffi::map_error(
            accessibility_sys::kAXErrorCannotComplete,
            "set AXEnhancedUserInterface",
        )),
        Ok(()) | Err(_) => Ok(()),
    }
}

fn set_enhanced_ui(app_element: &CFRetained<AXUIWrapper>, enabled: bool, pid: Pid) -> Result<()> {
    let result = set_enhanced_ui_raw(app_element, enabled, pid)?;
    let ax_error = result.err().unwrap_or(kAXErrorSuccess);
    verify_enhanced_ui_write(
        enabled,
        result.map_err(|err| ax_ffi::map_error(err, "set AXEnhancedUserInterface")),
        || {
            let observed = read_enhanced_ui(app_element).map(EnhancedUiFlag::is_enabled);
            if observed.as_ref().is_ok_and(|value| *value == enabled) {
                debug!(
                    pid,
                    requested = enabled,
                    ax_error,
                    observed = ?observed,
                    "AXEnhancedUserInterface changed despite reported error"
                );
            } else {
                warn!(
                    pid,
                    requested = enabled,
                    ax_error,
                    observed = ?observed,
                    "AXEnhancedUserInterface write failed verification"
                );
            }
            observed
        },
    )
}

/// Every window move and resize, carried to the window's app.
static WRITERS: LazyLock<Arc<WindowWriters<AxApp>>> =
    LazyLock::new(|| Arc::new(WindowWriters::new(WRITER_IDLE, WRITER_SETTLE, AxApp::new)));

/// How long an app's writer outlives its last write.
const WRITER_IDLE: Duration = Duration::from_secs(5);

/// How long an app keeps `AXEnhancedUserInterface` off after its last write.
/// Chromium takes 10 to 360 ms to turn it back on, longer than a frame, and
/// a second spans the pauses between key presses in a burst.
const WRITER_SETTLE: Duration = Duration::from_secs(1);

/// Asks every window writer whose pid is not in `keep_open` to finish its sink
/// once queued work drains, without waiting.
pub(super) fn finish_window_sinks_except(keep_open: &[Pid]) {
    WRITERS.finish_sinks_except(keep_open);
}

/// Waits up to `timeout` for every window move, resize, and raise asked for
/// so far to reach its app, without waiting on queued Accessibility questions
/// or sink finishes.
pub(super) fn wait_window_writes_landed(timeout: Duration) -> bool {
    WRITERS.wait_writes_landed(timeout)
}

/// Waits up to `timeout` for every window move and resize asked for so far
/// to reach its app, and for each app to get its `AXEnhancedUserInterface`
/// back. Returns whether all of them did.
pub(super) fn flush_window_writes(timeout: Duration) -> bool {
    WRITERS.flush(timeout)
}

/// Discards queued window writes and raises, then finishes active writer sinks
/// within `timeout` so apps recover `AXEnhancedUserInterface` on conflict exit.
pub(super) fn abort_window_writes(timeout: Duration) -> bool {
    WRITERS.abort_and_finish(timeout)
}

/// Asks `pid`'s app `question` on its window writer, after the moves,
/// resizes, and raise asked for it so far. Waits only briefly on the app, so
/// an app that answers at once has its answer ready.
pub(super) fn ask_app<T: Send + 'static>(
    pid: Pid,
    question: impl FnOnce() -> T + Send + 'static,
) -> Answer<T> {
    let answer = WRITERS.ask(pid, question);
    WRITERS.wait_briefly(pid, &answer);
    answer
}

type RestoreEnhancedUi = Box<dyn FnOnce() -> Result<()> + Send>;

/// One app as its window writer sees it.
struct AxApp {
    pid: Option<Pid>,
    app: Option<CFRetained<AXUIWrapper>>,
    /// Held from the first observed-on write until [`WriteSink::finish`], so
    /// the app keeps `AXEnhancedUserInterface` off for a whole motion of writes
    /// and gets it back once writes settle or the engine stops.
    enhanced_ui: Option<EnhancedUiGuard<RestoreEnhancedUi>>,
    /// The app did not answer a position or size write in time.
    unanswered: bool,
}

/// A window as its app's writer addresses it.
struct AxWindow {
    element: CFRetained<AXUIWrapper>,
    margins: Margins,
}

impl AxApp {
    fn new(pid: Option<Pid>) -> Self {
        let app = pid.and_then(|pid| {
            ax_ffi::create_application(pid)
                .inspect_err(|err| warn!("error getting app reference: {err}"))
                .ok()
        });
        Self {
            pid,
            app,
            enhanced_ui: None,
            unanswered: false,
        }
    }

    fn is_aborted() -> bool {
        WRITERS.is_aborted()
    }

    /// Suppresses app-driven move/resize animations until the guard drops.
    /// With `AXEnhancedUserInterface` on, apps like Chrome, Firefox, and Zen
    /// Browser animate every move and resize, which breaks window
    /// management. Accessibility clients such as Kindavim turn it on, and may
    /// re-enable it mid-burst while the writer is still moving windows.
    fn ensure_enhanced_ui_disabled(&mut self) {
        if Self::is_aborted() {
            return;
        }
        let Some(pid) = self.pid else {
            return;
        };
        let Some(app_element) = self.app.clone() else {
            return;
        };
        let state = enhanced_ui_state(pid);
        if let Err(err) = drive_enhanced_ui_disable_until(
            &mut self.enhanced_ui,
            &state,
            pid,
            || {
                read_enhanced_ui(&app_element).inspect(|flag| {
                    trace!(
                        target: "paneru::ax_diagnostics",
                        pid,
                        ?flag,
                        "read AXEnhancedUserInterface"
                    );
                })
            },
            || set_enhanced_ui_unverified(&app_element, false, pid),
            || {
                let restore_element = app_element.clone();
                Box::new(move || set_enhanced_ui(&restore_element, true, pid))
            },
            Self::is_aborted,
        ) {
            warn!(pid, "error reading enhanced UI: {err}");
        }
    }
}

impl WriteSink for AxApp {
    type Window = AxWindow;

    fn set_position(&mut self, window: &AxWindow, origin: Origin) {
        if Self::is_aborted() {
            return;
        }
        self.ensure_enhanced_ui_disabled();
        if Self::is_aborted() {
            return;
        }
        let result = set_ax_position(&window.element, origin + window.margins.min);
        self.unanswered |= result == Err(kAXErrorCannotComplete);
    }

    fn restore_position(&mut self, window: &AxWindow, origin: Origin) {
        let _ = set_ax_position(&window.element, origin + window.margins.min);
    }

    fn set_size(&mut self, window: &AxWindow, size: Size) {
        if Self::is_aborted() {
            return;
        }
        self.ensure_enhanced_ui_disabled();
        if Self::is_aborted() {
            return;
        }
        let result = set_ax_size(
            &window.element,
            size - window.margins.min - window.margins.max,
        );
        self.unanswered |= result == Err(kAXErrorCannotComplete);
    }

    fn take_unanswered(&mut self) -> bool {
        std::mem::take(&mut self.unanswered)
    }

    fn read_frame(&mut self, window: &AxWindow) -> Option<IRect> {
        let frame = ax_frame_until(&window.element, Self::is_aborted).ok()?;
        Some(window.margins.tracked(frame))
    }

    fn raise(&mut self, window: &AxWindow) {
        if Self::is_aborted() {
            return;
        }
        ax_raise(&window.element);
    }

    fn finish(&mut self) {
        self.enhanced_ui = None;
    }
}

/// Asks the app to bring the window in front of its other windows. The app
/// answers on its main thread, so a busy app holds the caller until it does.
fn ax_raise(element: &AXUIWrapper) {
    let action = CFString::from_static_str(kAXRaiseAction);
    if let Err(result) = ax_ffi::perform_action(element, &action) {
        debug!("AXRaise answered {result}");
    }
}

/// Returns the app's answer, or success when no value could be made.
fn set_ax_position(element: &AXUIWrapper, origin: Origin) -> ax_ffi::AxResult<()> {
    let mut point = CGPoint::new(f64::from(origin.x), f64::from(origin.y));
    // SAFETY: `&mut point` points to an initialized `CGPoint` matching `kAXValueTypeCGPoint`, and
    // `AXValueCreate` copies it into a newly retained `AXValueRef`.
    let position_ref = unsafe {
        AXValueCreate(
            kAXValueTypeCGPoint,
            NonNull::from(&mut point).as_ptr().cast(),
        )
    };
    AXUIWrapper::from_retained(position_ref).map_or(Ok(()), |position| {
        ax_ffi::set_attribute_value(
            element,
            CFString::from_static_str(kAXPositionAttribute).as_ref(),
            position.as_ref(),
        )
    })
}

/// Returns the app's answer, or success when no value could be made.
fn set_ax_size(element: &AXUIWrapper, size: Size) -> ax_ffi::AxResult<()> {
    let mut cgsize = CGSize::new(f64::from(size.x), f64::from(size.y));
    // SAFETY: `&mut cgsize` points to an initialized `CGSize` matching `kAXValueTypeCGSize`, and
    // `AXValueCreate` copies it into a newly retained `AXValueRef`.
    let size_ref = unsafe {
        AXValueCreate(
            kAXValueTypeCGSize,
            NonNull::from(&mut cgsize).as_ptr().cast(),
        )
    };
    AXUIWrapper::from_retained(size_ref).map_or(Ok(()), |size_value| {
        ax_ffi::set_attribute_value(
            element,
            CFString::from_static_str(kAXSizeAttribute).as_ref(),
            size_value.as_ref(),
        )
    })
}

#[derive(Debug)]
pub enum WindowPadding {
    Vertical(i32),
    Horizontal(i32),
}

/// How far the frame a window shows sits inside the frame the engine tracks
/// for it, on each side.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Margins {
    /// The left and top margins.
    pub min: IVec2,
    /// The right and bottom margins.
    pub max: IVec2,
}

impl Margins {
    pub fn padding(padding: IVec2) -> Self {
        Self {
            min: padding,
            max: padding,
        }
    }

    /// The margins of a window drawn over `edges`, the display's edge
    /// padding: the shown frame reaches past the tracked one by `edges`.
    pub fn filling(edges: Self) -> Self {
        Self {
            min: -edges.min,
            max: -edges.max,
        }
    }

    pub fn shown(self, frame: IRect) -> IRect {
        IRect::from_corners(frame.min + self.min, frame.max - self.max)
    }

    pub fn tracked(self, frame: IRect) -> IRect {
        IRect {
            min: frame.min - self.min,
            max: frame.max + self.max,
        }
    }
}

#[automock]
pub trait WindowApi: Send + Sync {
    fn id(&self) -> WinID;
    fn frame(&self) -> IRect;
    fn element(&self) -> Option<CFRetained<AXUIWrapper>>;
    fn title(&self) -> Result<String>;
    /// Drops the cached title so the next [`Self::title`] reads it afresh.
    /// Called when the app reports the title changed.
    fn invalidate_title(&self);
    fn identifier(&self) -> Result<String>;
    /// Cached after the first successful read. Not a liveness check: use
    /// [`Window::is_alive`] for that.
    fn role(&self) -> Result<String>;
    fn subrole(&self) -> Result<String>;
    /// Reads the window's role straight from its AX element. Always a fresh
    /// cross-process read, never cached: use [`Window::is_alive`] to ask
    /// whether the window still exists.
    fn read_role(&self) -> Result<String>;
    fn is_minimized(&self) -> bool;
    /// Asks macOS to deminiaturize the window (`AXMinimized = false`).
    fn unminimize(&self) -> Result<()>;
    fn is_full_screen(&self) -> bool;
    /// Whether the window has a full-screen button. Every resizable standard
    /// window of the apps checked has one, and Chrome's Picture-in-Picture
    /// window has none, so a window without one may still rise above
    /// ordinary windows just after it opens.
    fn has_full_screen_button(&self) -> bool;
    /// Whether the app lets the window's size change at all. A window that
    /// does not, such as a fixed-size panel, floats unless a rule says
    /// otherwise. A failed read counts as resizable.
    fn is_resizable(&self) -> bool;
    /// Whether the window is a Finder window displaying a mounted disk image
    /// without a toolbar, such as a branded DMG installer. Such a window floats
    /// unless a rule says otherwise.
    ///
    /// Finder does not expose a folder URL via Accessibility (`AXDocument` and
    /// `AXProxy` have no URL on macOS 27), so detection matches the window title
    /// against mounted disk images in `/Volumes/` when `AXToolbar` is absent.
    /// A toolbar-less Finder window on a local folder whose name matches a
    /// currently mounted disk image also matches this heuristic and can be
    /// tiled with the float toggle or a window rule.
    fn is_mounted_disk_image(&self) -> bool;
    /// Whether its app keeps the window above ordinary windows, as for a
    /// Picture-in-Picture video. Such a window floats unless a rule says
    /// otherwise. A failed read counts as an ordinary window.
    fn is_above_ordinary_windows(&self) -> bool;
    /// Reads the window's level again and keeps the answer for
    /// [`Self::is_above_ordinary_windows`]. Chrome shows its
    /// Picture-in-Picture window at the normal level and raises it a few
    /// tens of milliseconds later, so a read on arrival can miss the raise.
    /// A failed read leaves the earlier answer.
    fn refresh_above_ordinary_windows(&self) -> bool;
    fn reposition(&mut self, origin: Origin);
    fn resize(&mut self, size: Size);
    /// Moves and resizes the window in one write: the size at the old
    /// position, then the position, then the size again if the app limited
    /// it at the old position. A write that only narrows the window moves it
    /// first.
    fn place(&mut self, frame: IRect);
    /// [`Self::place`] for a frame that lands under a picture cover: the
    /// window moves before it sizes, so its app lays it out once.
    fn place_moved_first(&mut self, frame: IRect);
    /// Reads the window's frame back from the OS. Waits first, up to
    /// `LANDING_TIMEOUT`, for any move or resize the engine asked for to
    /// land, and fails if it has not. A system that must never wait on an
    /// app checks [`Self::write_pending`] first.
    fn update_frame(&mut self) -> Result<IRect>;
    /// Reads the window's frame back from the OS, on its app's writer after
    /// the engine's own moves and resizes, waiting only briefly on the app.
    /// An app that answers at once gives the frame now. Otherwise this
    /// returns `Pending`, and a later call returns the frame once the app
    /// answered. A busy app can take the whole Accessibility timeout to
    /// answer, and a frame that waited on it stopped every window. `fresh`
    /// says the app reported a move or resize since the last call.
    fn poll_frame(&mut self, fresh: bool) -> Poll<Result<IRect>>;
    /// Whether a move or resize the engine asked for has yet to reach the
    /// window. Until it does, the OS reports the frame the window is
    /// leaving, and [`Self::frame`] is the frame the engine asked for.
    fn write_pending(&self) -> bool;
    fn focus_without_raise(
        &self,
        psn: ProcessSerialNumber,
        currently_focused: &Window,
        focused_psn: ProcessSerialNumber,
    );
    fn focus_with_raise(&self, psn: ProcessSerialNumber);
    /// Raises the window in the OS z-order without changing focus. Used to
    /// shuffle the floating-vs-tiled tier order. Best-effort: AX raise can't
    /// lift a window above another app's frontmost window.
    fn raise_without_focus(&self);
    fn pid(&self) -> Result<Pid>;
    fn set_padding(&mut self, padding: WindowPadding);
    fn horizontal_padding(&self) -> i32;
    fn vertical_padding(&self) -> i32;
    /// Maps the frame the engine tracks to the frame the window shows. The
    /// engine writes and reads every frame through it.
    fn margins(&self) -> Margins;
    /// `Some(edges)` while the window fills a maximized column: it then shows
    /// over `edges`, the display's edge padding, instead of keeping its
    /// window padding. The frame the window shows stays where it is until
    /// the next write.
    fn set_fill(&mut self, edges: Option<Margins>);
    fn fill(&self) -> Option<Margins>;
    fn border_radius(&self) -> Option<f64>;
    /// How far the window's top bar (title bar, toolbar, or navigation bar)
    /// reaches below its top edge, read through Accessibility. `Ok(None)`
    /// when the window exposes neither a close button nor a toolbar. An error
    /// when any read fails, such as while its app is busy, even after part of
    /// the top bar was read, so the caller tries again later rather than
    /// keeping a top bar that is missing a toolbar.
    fn top_bar_height(&self) -> Result<Option<i32>>;
    /// Whether the element at `point` is a control, such as a button, tab,
    /// or text field, or lies inside one. The bar around the controls is not
    /// a control. An error when Accessibility cannot name the element.
    fn control_at(&self, point: Origin) -> Result<bool>;
}

#[derive(Component, Deref, DerefMut)]
pub struct Window(Box<dyn WindowApi>);

impl Window {
    pub fn new(window: Box<dyn WindowApi>) -> Self {
        Window(window)
    }

    /// The frame the user sees, in screen points.
    pub fn shown_frame(&self) -> IRect {
        self.margins().shown(self.frame())
    }

    /// Whether the window's AX element may still exist. Every window has a
    /// role, so a fresh read AX answers with `kAXErrorInvalidUIElement` means
    /// the element is gone; any other failure is AX not answering (e.g. a busy
    /// app or revoked/unavailable AX session) and leaves the window alive.
    pub fn is_alive(&self) -> bool {
        alive_after_role_read(&self.read_role())
    }

    /// Whether `element` is this window's AX element. A window without an
    /// element cannot tell, so it claims every element.
    pub fn is_current_element(&self, element: &AXUIWrapper) -> bool {
        self.element().is_none_or(|own| *own == *element)
    }

    /// Swaps in `fresh`, a new AX element the app made for this same window,
    /// keeping the padding applied to the old one. Returns the old handle.
    ///
    /// # Errors
    ///
    /// Fails, leaving `self` unchanged, unless `fresh` names the same window
    /// through a different element and its frame can be read.
    pub fn replace_handle(&mut self, mut fresh: Window) -> Result<Window> {
        let replaces = fresh.id() == self.id()
            && fresh
                .element()
                .is_some_and(|element| !self.is_current_element(&element));
        if !replaces {
            return Err(Error::InvalidWindow);
        }
        fresh.set_padding(WindowPadding::Horizontal(self.horizontal_padding()));
        fresh.set_padding(WindowPadding::Vertical(self.vertical_padding()));
        fresh.set_fill(self.fill());
        fresh.update_frame()?;
        Ok(std::mem::replace(self, fresh))
    }
}

/// Retrieves the window ID (`WinID`) from an `AXUIElementRef`.
///
/// # Arguments
///
/// * `element_ref` - The `AXUIElementRef` to extract the window ID from.
///
/// # Returns
///
/// `Ok(WinID)` with the window ID if successful, otherwise `Err(Error)`.
pub fn ax_window_id(element_ref: AXUIElementRef) -> Result<WinID> {
    read_ax_window_id(element_ref).map_err(|status| match status {
        accessibility_sys::kAXErrorCannotComplete => {
            Error::CannotComplete(function_name!().to_string())
        }
        accessibility_sys::kAXErrorAPIDisabled => ax_ffi::map_error(status, function_name!()),
        _ => Error::InvalidInput(format!(
            "{}: Unable to get window id from element {element_ref:?}.",
            function_name!()
        )),
    })
}

/// Allocation-free variant of [`ax_window_id`].
///
/// [`crate::manager::bruteforce_windows`] calls this tens of thousands of times in
/// a row and discards nearly every result, so the error path must not format a
/// message it will only drop.
pub fn try_ax_window_id(element_ref: AXUIElementRef) -> Option<WinID> {
    read_ax_window_id(element_ref).ok()
}

/// The window id of `element_ref`, or the status of the failed read. A read
/// that succeeds without an id fails with status 0.
fn read_ax_window_id(element_ref: AXUIElementRef) -> std::result::Result<WinID, OSStatus> {
    // SAFETY: Callers pass a live `AXUIElementRef` (or null, which `ax_ffi::window_id` rejects).
    match unsafe { ax_ffi::window_id(element_ref) } {
        Ok(window_id) if window_id != 0 => Ok(window_id),
        Ok(_) => Err(kAXErrorSuccess),
        Err(status) => Err(status),
    }
}

/// The window server layer of window `id`, or `None` when it lists no such
/// window.
fn window_layer(id: WinID) -> Option<i32> {
    let id = u32::try_from(id).ok()?;
    let info = CGWindowListCopyWindowInfo(CGWindowListOption::OptionIncludingWindow, id)?;
    // SAFETY: `CGWindowListCopyWindowInfo` returns a `CFArray` of `CFDictionary<CFString, CFType>`
    // window description entries.
    let array = unsafe { info.cast_unchecked::<CFDictionary<CFString, CFType>>() };
    let dict = array.iter().next()?;
    // SAFETY: `kCGWindowLayer` is an immutable CoreGraphics extern static `CFString` key.
    dict.get(unsafe { kCGWindowLayer })?
        .downcast::<CFNumber>()
        .ok()?
        .as_i32()
}

#[link(name = "DiskArbitration", kind = "framework")]
unsafe extern "C" {
    fn DASessionCreate(allocator: *const std::ffi::c_void) -> *const CFType;
    fn DADiskCreateFromBSDName(
        allocator: *const std::ffi::c_void,
        session: *const CFType,
        name: *const libc::c_char,
    ) -> *const CFType;
    fn DADiskCopyDescription(disk: *const CFType) -> *const CFDictionary;
}

fn disk_image_mount_path(volume_name: &str) -> Option<String> {
    if volume_name.is_empty()
        || volume_name == "."
        || volume_name == ".."
        || volume_name.contains('/')
        || volume_name.contains('\0')
    {
        return None;
    }
    Some(format!("/Volumes/{volume_name}"))
}

fn is_disk_image_description(model: Option<&str>, protocol: Option<&str>) -> bool {
    model == Some("Disk Image") && protocol == Some("Virtual Interface")
}

fn is_mounted_disk_image_volume(volume_name: &str) -> bool {
    let Some(mount_path) = disk_image_mount_path(volume_name) else {
        return false;
    };
    let Ok(c_path) = std::ffi::CString::new(mount_path.as_str()) else {
        return false;
    };
    let mut stat = std::mem::MaybeUninit::<libc::statfs>::zeroed();
    // SAFETY: `c_path` is a NUL-terminated C string and `stat.as_mut_ptr()` points to writable,
    // aligned storage for `libc::statfs`.
    if unsafe { libc::statfs(c_path.as_ptr(), stat.as_mut_ptr()) } != 0 {
        return false;
    }
    // SAFETY: `stat` was zeroed and `libc::statfs` succeeded, leaving all fields initialized.
    let stat = unsafe { stat.assume_init() };
    // SAFETY: `stat.f_mntonname` is a NUL-terminated fixed-size char array live for `mounted_on`.
    let mounted_on = unsafe { std::ffi::CStr::from_ptr(stat.f_mntonname.as_ptr()) };
    if mounted_on.to_str().ok() != Some(mount_path.as_str()) {
        return false;
    }
    // SAFETY: `stat.f_mntfromname` is a NUL-terminated fixed-size char array live for `bsd_name`.
    let bsd_name = unsafe { std::ffi::CStr::from_ptr(stat.f_mntfromname.as_ptr()) };

    // SAFETY: Passing null selects `kCFAllocatorDefault`; `DASessionCreate` returns an owned
    // `DASessionRef` or null.
    let Some(session) =
        NonNull::new(unsafe { DASessionCreate(std::ptr::null()) }.cast_mut()).map(|ptr| {
            // SAFETY: `DASessionCreate` follows the Create rule and `ptr` is non-null.
            unsafe { CFRetained::from_raw(ptr) }
        })
    else {
        return false;
    };
    // SAFETY: Null selects `kCFAllocatorDefault`, `session` is a valid retained `DASessionRef`,
    // and `bsd_name` is a valid NUL-terminated C string.
    let Some(disk) = NonNull::new(
        unsafe {
            DADiskCreateFromBSDName(std::ptr::null(), &raw const *session, bsd_name.as_ptr())
        }
        .cast_mut(),
    )
    .map(|ptr| {
        // SAFETY: `DADiskCreateFromBSDName` follows the Create rule and `ptr` is non-null.
        unsafe { CFRetained::from_raw(ptr) }
    }) else {
        return false;
    };
    // SAFETY: `disk` is a valid retained `DADiskRef`; `DADiskCopyDescription` returns an owned
    // `CFDictionaryRef` or null.
    let Some(description) =
        NonNull::new(unsafe { DADiskCopyDescription(&raw const *disk) }.cast_mut()).map(|ptr| {
            // SAFETY: `DADiskCopyDescription` follows the Copy rule and `ptr` is non-null.
            unsafe { CFRetained::from_raw(ptr) }
        })
    else {
        return false;
    };
    // SAFETY: `DADiskCopyDescription` returns a `CFDictionary` with `CFString` keys and
    // Core Foundation (`CFType`) values.
    let dict = unsafe { description.cast_unchecked::<CFString, CFType>() };
    let model = dict
        .get(&CFString::from_static_str("DADeviceModel"))
        .and_then(|value| value.downcast::<CFString>().ok())
        .map(|value| value.to_string());
    let protocol = dict
        .get(&CFString::from_static_str("DADeviceProtocol"))
        .and_then(|value| value.downcast::<CFString>().ok())
        .map(|value| value.to_string());
    is_disk_image_description(model.as_deref(), protocol.as_deref())
}

fn window_has_toolbar(element: &CFRetained<AXUIWrapper>) -> bool {
    let Ok(children) = AxTopBarTree.children(element) else {
        return true;
    };
    children
        .iter()
        .any(|child| AxTopBarTree.role(child).ok().flatten().as_deref() == Some(kAXToolbarRole))
}

fn ax_rect(position: &AXUIWrapper, size: &AXUIWrapper) -> IRect {
    let mut frame = CGRect::default();
    // SAFETY: `position` and `size` are valid `AXValue` wrappers and `&mut frame.origin` /
    // `&mut frame.size` are valid writable `CGPoint` / `CGSize` pointers matching the type tags.
    unsafe {
        AXValueGetValue(
            position.as_ptr(),
            kAXValueTypeCGPoint,
            NonNull::from(&mut frame.origin).as_ptr().cast(),
        );
        AXValueGetValue(
            size.as_ptr(),
            kAXValueTypeCGSize,
            NonNull::from(&mut frame.size).as_ptr().cast(),
        );
    }
    irect_from(frame)
}

/// Reads an element's frame through Accessibility.
pub(super) fn ax_frame(element: &CFRetained<AXUIWrapper>) -> Result<IRect> {
    ax_frame_until(element, || false)
}

/// [`ax_frame`] that stops before each Accessibility read once `is_aborted()`
/// returns `true`.
fn ax_frame_until(
    element: &CFRetained<AXUIWrapper>,
    is_aborted: impl Fn() -> bool,
) -> Result<IRect> {
    let read = |attribute: &'static str| {
        if is_aborted() {
            return Err(Error::Generic(
                "window writer cancelled before Accessibility read".to_string(),
            ));
        }
        let name = CFString::from_static_str(attribute);
        // SAFETY: `kAXPositionAttribute` and `kAXSizeAttribute` yield `AXValue` objects wrapped
        // as `AXUIWrapper`.
        unsafe { ax_ffi::copy_attribute_value_as::<AXUIWrapper>(element, &name) }
            .map_err(|err| ax_ffi::map_error(err, function_name!()))?
            .ok_or_else(|| {
                Error::InvalidInput(format!("nullptr while getting attribute {attribute}."))
            })
    };
    let position = read(kAXPositionAttribute)?;
    let size = read(kAXSizeAttribute)?;
    Ok(ax_rect(&position, &size))
}

/// How many levels below the window the top bar search looks. Chromium
/// browsers nest their toolbars six levels down.
const TOP_BAR_SEARCH_DEPTH: usize = 6;
/// How many elements the top bar search inspects in total, so a window with a
/// large or wide tree costs a bounded number of Accessibility calls. Each
/// child read counts, whether or not the search descends into it.
const TOP_BAR_SEARCH_BUDGET: usize = 200;
/// Elements that start further below the window's top edge than this hold
/// content, not the top bar.
const TOP_BAR_SEARCH_REACH: i32 = 200;
/// A toolbar starting at most this far below the top bar found so far
/// continues it.
const TOOLBAR_JOIN_SLACK: i32 = 8;
/// Roles that hold content or controls, never a toolbar.
const TOP_BAR_LEAF_ROLES: [&str; 12] = [
    "AXBrowser",
    "AXButton",
    "AXImage",
    "AXList",
    "AXMenuBar",
    "AXOutline",
    "AXScrollArea",
    "AXStaticText",
    "AXTable",
    "AXTextArea",
    "AXTextField",
    "AXWebArea",
];

/// How many levels above the pressed element [`WindowApi::control_at`] looks
/// for a control, so text inside a tab or button counts as that control.
const CONTROL_SEARCH_DEPTH: usize = 6;
/// Roles a press in a top bar acts on, so a double-click there is the
/// control's own and does not maximize the window.
const CONTROL_ROLES: [&str; 17] = [
    "AXButton",
    "AXCheckBox",
    "AXComboBox",
    "AXDisclosureTriangle",
    "AXIncrementor",
    "AXLink",
    "AXMenuBar",
    "AXMenuBarItem",
    "AXMenuButton",
    "AXMenuItem",
    "AXPopUpButton",
    "AXRadioButton",
    "AXSlider",
    "AXSplitter",
    "AXTextArea",
    "AXTextField",
    "AXValueIndicator",
];

/// The Accessibility reads a top bar measurement makes. `Ok(None)` means the
/// element does not have the attribute. An error means the read failed, such
/// as while the app is busy, and may succeed later.
trait TopBarTree {
    type Node;
    fn frame(&self, node: &Self::Node) -> Result<Option<IRect>>;
    fn close_button(&self, node: &Self::Node) -> Result<Option<Self::Node>>;
    fn children(&self, node: &Self::Node) -> Result<Vec<Self::Node>>;
    fn role(&self, node: &Self::Node) -> Result<Option<String>>;
}

/// The live Accessibility tree of a window.
struct AxTopBarTree;

impl AxTopBarTree {
    fn decode_read<T>(
        attribute: &'static str,
        result: ax_ffi::AxResult<Option<T>>,
    ) -> Result<Option<T>> {
        match result {
            Ok(value) => Ok(value),
            Err(
                accessibility_sys::kAXErrorAttributeUnsupported
                | accessibility_sys::kAXErrorNoValue
                | accessibility_sys::kAXErrorNotImplemented,
            ) => Ok(None),
            Err(code) => Err(ax_ffi::map_error(code, &format!("reading {attribute}"))),
        }
    }

    /// Reads an attribute, telling an element that lacks it apart from a
    /// read that failed.
    fn read<T: Type>(
        element: &CFRetained<AXUIWrapper>,
        attribute: &'static str,
    ) -> Result<Option<CFRetained<T>>> {
        let name = CFString::from_static_str(attribute);
        // SAFETY: The caller's `T` matches the Core Foundation object type returned for
        // `attribute`.
        let result = unsafe { ax_ffi::copy_attribute_value_as::<T>(element, &name) };
        Self::decode_read(attribute, result)
    }
}

impl TopBarTree for AxTopBarTree {
    type Node = CFRetained<AXUIWrapper>;

    fn frame(&self, node: &Self::Node) -> Result<Option<IRect>> {
        let position = Self::read::<AXUIWrapper>(node, kAXPositionAttribute)?;
        let size = Self::read::<AXUIWrapper>(node, kAXSizeAttribute)?;
        Ok(position.zip(size).map(|(pos, sz)| ax_rect(&pos, &sz)))
    }

    fn close_button(&self, node: &Self::Node) -> Result<Option<Self::Node>> {
        Self::read::<AXUIWrapper>(node, kAXCloseButtonAttribute)
    }

    fn children(&self, node: &Self::Node) -> Result<Vec<Self::Node>> {
        Ok(
            Self::read::<CFArray<AXUIWrapper>>(node, kAXChildrenAttribute)?
                .map(|children| children.to_vec())
                .unwrap_or_default(),
        )
    }

    fn role(&self, node: &Self::Node) -> Result<Option<String>> {
        Ok(Self::read::<CFString>(node, kAXRoleAttribute)?.map(|role| role.to_string()))
    }
}

/// Measures how far a window's top bar reaches below its top edge.
///
/// The title bar is twice the distance from the window top to the middle of
/// the close button, since macOS centers the window buttons in the bar that
/// holds them, whether that is a plain title bar or a unified toolbar. Each
/// `AXToolbar` near the top that starts where the bar found so far ends, such
/// as a browser's address bar and bookmarks bar under its tab strip, extends it.
///
/// Any failed read fails the measurement, so the caller tries again later
/// instead of keeping a top bar that is missing the part it could not read.
fn measure_top_bar<T: TopBarTree>(tree: &T, window: &T::Node) -> Result<Option<i32>>
where
    T::Node: Clone,
{
    let frame = tree
        .frame(window)?
        .ok_or_else(|| Error::Generic("window has no frame".to_string()))?;
    let top = frame.min.y;
    let title_bar = match tree.close_button(window)? {
        Some(button) => tree
            .frame(&button)?
            .map(|button| button.min.y + button.max.y - 2 * top),
        None => None,
    };

    let toolbars = search_toolbars(
        window.clone(),
        |element| tree.children(element),
        |child| {
            let Some(role) = tree.role(child)? else {
                return Ok(TopBarElement::Other);
            };
            if TOP_BAR_LEAF_ROLES.contains(&role.as_str()) {
                return Ok(TopBarElement::Other);
            }
            let Some(child_frame) = tree.frame(child)? else {
                return Ok(TopBarElement::Other);
            };
            Ok(if child_frame.min.y - top > TOP_BAR_SEARCH_REACH {
                TopBarElement::Other
            } else if role == kAXToolbarRole {
                TopBarElement::Toolbar(child_frame.min.y - top..child_frame.max.y - top)
            } else {
                TopBarElement::Container
            })
        },
    )?;
    Ok(top_bar_extent(title_bar, toolbars).filter(|height| *height < frame.height()))
}

/// What the top bar search learns about one element.
#[derive(Debug)]
enum TopBarElement {
    /// A toolbar, given as offsets from the window top.
    Toolbar(Range<i32>),
    /// An element near the top that may hold a toolbar.
    Container,
    /// Content, a control, or an element too far down to matter.
    Other,
}

/// Walks the tree under `root` breadth first, at most
/// [`TOP_BAR_SEARCH_DEPTH`] levels deep, and returns every toolbar found.
/// `inspect` classifies an element, and every call counts against one
/// [`TOP_BAR_SEARCH_BUDGET`], so a wide tree costs no more than a deep one.
/// A failed read from either closure ends the search with that error.
fn search_toolbars<N>(
    root: N,
    mut children: impl FnMut(&N) -> Result<Vec<N>>,
    mut inspect: impl FnMut(&N) -> Result<TopBarElement>,
) -> Result<Vec<Range<i32>>> {
    let mut toolbars = vec![];
    let mut budget = TOP_BAR_SEARCH_BUDGET;
    let mut queue = VecDeque::from([(root, 0)]);
    while let Some((element, depth)) = queue.pop_front() {
        for child in children(&element)? {
            if budget == 0 {
                return Ok(toolbars);
            }
            budget -= 1;
            match inspect(&child)? {
                TopBarElement::Toolbar(range) => toolbars.push(range),
                TopBarElement::Container if depth + 1 < TOP_BAR_SEARCH_DEPTH => {
                    queue.push_back((child, depth + 1));
                }
                TopBarElement::Container | TopBarElement::Other => {}
            }
        }
    }
    Ok(toolbars)
}

/// The top bar's reach below the window top: the title bar, extended by each
/// toolbar that starts where the bar so far ends. Toolbars are given as
/// offsets from the window top.
fn top_bar_extent(title_bar: Option<i32>, mut toolbars: Vec<Range<i32>>) -> Option<i32> {
    toolbars.sort_by_key(|toolbar| toolbar.start);
    let mut bottom = title_bar;
    for toolbar in toolbars {
        let so_far = bottom.unwrap_or(0);
        if toolbar.start <= so_far + TOOLBAR_JOIN_SLACK {
            bottom = Some(so_far.max(toolbar.end));
        }
    }
    bottom.filter(|height| *height > 0)
}

// const CPS_ALL_WINDOWS: u32 = 0x100;
const CPS_USER_GENERATED: u32 = 0x200;
// const CPS_NO_WINDOWS: u32 = 0x400;

/// Delay between deactivating the old window and activating the new window
/// when switching focus between two windows of the same process without raising.
/// Some applications get confused if both `SkyLight` events arrive back-to-back.
const SAME_APP_FOCUS_DELAY: Duration = Duration::from_millis(20);

/// `SkyLight` focus calls abstracted behind a sink so delayed same-app focus
/// dispatch can be tested without talking to the live window server.
trait FocusSink: Send + Sync + 'static {
    fn post_event_record(&self, psn: ProcessSerialNumber, event_bytes: &[u8; 0xf8]);
    fn set_front_process(&self, psn: ProcessSerialNumber, window_id: WinID, mode: u32);
}

struct SkyLightFocusSink;

impl FocusSink for SkyLightFocusSink {
    fn post_event_record(&self, psn: ProcessSerialNumber, event_bytes: &[u8; 0xf8]) {
        // SAFETY: `&psn` is a valid `ProcessSerialNumber` reference and `event_bytes` is a live
        // `0xf8`-byte SkyLight event record buffer with its length header at offset `0x04`.
        unsafe {
            SLPSPostEventRecordTo(&psn, event_bytes.as_ptr().cast());
        }
    }

    fn set_front_process(&self, psn: ProcessSerialNumber, window_id: WinID, mode: u32) {
        // SAFETY: `&psn` is a valid `ProcessSerialNumber` reference.
        unsafe {
            _SLPSSetFrontProcessWithOptions(&psn, window_id, mode);
        }
    }
}

/// Builds the `0xf8`-byte `SkyLight` event record used to deactivate (`action = 0x02`)
/// or activate (`action = 0x01`) a window during a same-app focus switch.
fn same_app_focus_event(window_id: WinID, action: u8) -> [u8; 0xf8] {
    let mut event_bytes = [0u8; 0xf8];
    event_bytes[0x04] = 0xf8;
    event_bytes[0x08] = 0x0d;
    event_bytes[0x8a] = action;
    event_bytes[0x3c..0x40].copy_from_slice(&window_id.to_ne_bytes());
    event_bytes
}

/// Makes `window_id` the key window of the process `psn` by sending synthesized events.
fn make_key_window_with(sink: &impl FocusSink, psn: ProcessSerialNumber, window_id: WinID) {
    // Reason: On macOS 14 (Sonoma), CGSEncodeEventRecord serializes the raw event
    // buffer via NSKeyedArchiver, misinterpreting 0xFF fill as an ObjC class pointer,
    // causing SIGABRT. See https://github.com/karinushka/paneru/issues/123
    if macos_major_version() == 14 {
        debug!("make_key_window: skipped on macOS 14 (Sonoma) to prevent crash");
        return;
    }
    let mut event_bytes = [0u8; 0xf8];
    event_bytes[0x04] = 0xf8;
    event_bytes[0x3a] = 0x10;
    event_bytes[0x3c..0x40].copy_from_slice(&window_id.to_ne_bytes());
    event_bytes[0x20..0x30].fill(0xff);

    event_bytes[0x08] = 0x01;
    sink.post_event_record(psn, &event_bytes);

    event_bytes[0x08] = 0x02;
    sink.post_event_record(psn, &event_bytes);
}

fn deliver_front_and_key(sink: &impl FocusSink, psn: ProcessSerialNumber, window_id: WinID) {
    sink.set_front_process(psn, window_id, CPS_USER_GENERATED);
    make_key_window_with(sink, psn, window_id);
}

#[derive(Clone, Copy, Debug)]
struct DelayedSameAppFocus {
    psn: ProcessSerialNumber,
    window_id: WinID,
    deliver_at: Instant,
}

struct FocusDispatchState {
    pending: Option<DelayedSameAppFocus>,
    worker: Option<thread::JoinHandle<()>>,
    shutdown: bool,
}

struct FocusDispatcherInner<S: FocusSink> {
    /// Holds both the pending delayed activation and serializes `SkyLight` focus
    /// writes so a worker waking at its deadline can never interleave after a
    /// newer synchronous focus request.
    state: Mutex<FocusDispatchState>,
    wake: Condvar,
    sink: S,
    delay: Duration,
}

/// Dispatches `SkyLight` focus transitions without blocking the engine main
/// thread across the 20 ms same-app deactivate/activate gap.
///
/// At most one lazily-spawned worker thread sleeps via `Condvar::wait_timeout`
/// for the latest pending same-app activation. Any newer focus switch replaces
/// or clears `pending` under the same mutex, cancelling the stale activation
/// so it can never steal focus back.
struct FocusDispatcher<S: FocusSink> {
    inner: Arc<FocusDispatcherInner<S>>,
}

static FOCUS_DISPATCHER: LazyLock<FocusDispatcher<SkyLightFocusSink>> =
    LazyLock::new(|| FocusDispatcher::new(SkyLightFocusSink, SAME_APP_FOCUS_DELAY));

fn lock_focus_state(mutex: &Mutex<FocusDispatchState>) -> MutexGuard<'_, FocusDispatchState> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl<S: FocusSink> FocusDispatcher<S> {
    fn new(sink: S, delay: Duration) -> Self {
        Self {
            inner: Arc::new(FocusDispatcherInner {
                state: Mutex::new(FocusDispatchState {
                    pending: None,
                    worker: None,
                    shutdown: false,
                }),
                wake: Condvar::new(),
                sink,
                delay,
            }),
        }
    }

    /// Cancels any pending delayed same-app activation.
    fn cancel_pending(&self) {
        let mut state = lock_focus_state(&self.inner.state);
        let had_pending = state.pending.take().is_some();
        drop(state);
        if had_pending {
            self.inner.wake.notify_one();
        }
    }

    /// Cancels any pending delayed same-app activation and focuses `window_id`
    /// synchronously.
    fn focus_immediate(&self, psn: ProcessSerialNumber, window_id: WinID) {
        let mut state = lock_focus_state(&self.inner.state);
        let had_pending = state.pending.take().is_some();
        deliver_front_and_key(&self.inner.sink, psn, window_id);
        drop(state);
        if had_pending {
            self.inner.wake.notify_one();
        }
    }

    /// Focuses `window_id` without raising it. When `focused_psn == psn`, posts
    /// the deactivate event immediately and schedules the activate + front/key
    /// sequence after `delay` on the background worker so the main thread
    /// returns immediately.
    fn focus_without_raise(
        &self,
        psn: ProcessSerialNumber,
        window_id: WinID,
        currently_focused_id: WinID,
        focused_psn: ProcessSerialNumber,
    ) {
        if focused_psn != psn || currently_focused_id == window_id {
            self.focus_immediate(psn, window_id);
            return;
        }

        let mut state = lock_focus_state(&self.inner.state);

        let deactivate = same_app_focus_event(currently_focused_id, 0x02);
        self.inner.sink.post_event_record(focused_psn, &deactivate);

        let delayed = DelayedSameAppFocus {
            psn,
            window_id,
            deliver_at: Instant::now() + self.inner.delay,
        };
        if state.worker.is_none() {
            match self.spawn_worker() {
                Ok(handle) => state.worker = Some(handle),
                Err(err) => {
                    warn!(
                        ?err,
                        "failed to spawn focus worker; completing same-app focus immediately"
                    );
                    state.pending = None;
                    let activate = same_app_focus_event(window_id, 0x01);
                    self.inner.sink.post_event_record(psn, &activate);
                    deliver_front_and_key(&self.inner.sink, psn, window_id);
                    return;
                }
            }
        }
        state.pending = Some(delayed);
        drop(state);
        self.inner.wake.notify_one();
    }

    fn spawn_worker(&self) -> std::io::Result<thread::JoinHandle<()>> {
        let inner = Arc::clone(&self.inner);
        thread::Builder::new()
            .name("paneru-focus".into())
            .spawn(move || Self::worker_loop(&inner))
    }

    fn worker_loop(inner: &FocusDispatcherInner<S>) {
        let mut state = lock_focus_state(&inner.state);
        loop {
            if state.shutdown {
                return;
            }
            let Some(pending) = state.pending else {
                state = inner
                    .wake
                    .wait(state)
                    .unwrap_or_else(PoisonError::into_inner);
                continue;
            };
            let remaining = pending.deliver_at.saturating_duration_since(Instant::now());
            if !remaining.is_zero() {
                state = inner
                    .wake
                    .wait_timeout(state, remaining)
                    .unwrap_or_else(PoisonError::into_inner)
                    .0;
                continue;
            }
            state.pending = None;
            let activate = same_app_focus_event(pending.window_id, 0x01);
            inner.sink.post_event_record(pending.psn, &activate);
            deliver_front_and_key(&inner.sink, pending.psn, pending.window_id);
        }
    }
}

impl<S: FocusSink> Drop for FocusDispatcher<S> {
    fn drop(&mut self) {
        let mut state = lock_focus_state(&self.inner.state);
        state.shutdown = true;
        state.pending = None;
        let worker = state.worker.take();
        drop(state);
        self.inner.wake.notify_one();
        if let Some(handle) = worker {
            let _ = handle.join();
        }
    }
}

/// Brings the process `psn` to the front with `window_id` as its key window,
/// without raising the window.
pub(super) fn focus_window(psn: ProcessSerialNumber, window_id: WinID) {
    FOCUS_DISPATCHER.focus_immediate(psn, window_id);
}

/// Brings the process `psn` to the front with its desktop window `window_id`
/// as the key window, as [`focus_window`] does.
///
/// macOS ignores the request when `psn` is already in front, as Finder is
/// when one of its windows has focus, so the menu bar stays on the old
/// display. Fronting this process first, which has no window, makes the
/// request a real switch.
pub(super) fn focus_desktop_window(psn: ProcessSerialNumber, window_id: WinID) -> Result<()> {
    FOCUS_DISPATCHER.cancel_pending();
    let mut front = ProcessSerialNumber::default();
    // SAFETY: `&mut front` is a valid initialized `ProcessSerialNumber` out-pointer.
    if unsafe { _SLPSGetFrontProcess(&mut front) }
        .to_result(function_name!())
        .is_ok_and(|()| front == psn)
    {
        let own = super::process::psn_for_pid(Pid::try_from(std::process::id())?)?;
        // SAFETY: `&own` is a valid `ProcessSerialNumber` reference for this process.
        unsafe {
            _SLPSSetFrontProcessWithOptions(&own, 0, CPS_USER_GENERATED);
        }
    }
    focus_window(psn, window_id);
    Ok(())
}

#[derive(Debug)]
pub struct WindowOS {
    id: WinID,
    ax_element: CFRetained<AXUIWrapper>,
    /// The frame last asked for or read back, and the writes on their way.
    writes: FrameWrites<AxApp>,
    vertical_padding: i32,
    horizontal_padding: i32,
    fill: Option<Margins>,
    border_radius: OnceLock<Option<f64>>,
    pid: OnceLock<Result<Pid>>,

    /// The last title read off the element, cached because reading one is a
    /// synchronous cross-process call and many callers want it for every
    /// window at once.
    ///
    /// An `RwLock` rather than a `OnceLock` like its neighbours: a title can
    /// change, and [`Self::invalidate_title`] clears it when the app reports
    /// `kAXTitleChangedNotification`. Missing that notification is the one
    /// way this can go stale.
    title: RwLock<Option<String>>,

    /// Role and subrole, cached after the first successful read: both are
    /// cross-process calls and neither changes over a window's life. Failed
    /// reads are not cached, so a transiently busy app is asked again.
    /// Dropped with the `Window` component when the entity despawns.
    role: OnceLock<String>,
    /// Never caches `AXUnknown`: some apps report it briefly while a window
    /// is still being created.
    subrole: OnceLock<String>,
    /// Whether the size can be set, cached after the first successful read:
    /// a window keeps its style for its whole life.
    resizable: OnceLock<bool>,
    /// Whether the app keeps the window above ordinary windows, cached after
    /// the first successful read. An `RwLock` because an app can raise a
    /// window just after it shows it, and
    /// [`WindowApi::refresh_above_ordinary_windows`] then reads it again.
    above_ordinary: RwLock<Option<bool>>,
}

/// Resolves whether a window is resizable from an `AXUIElementIsAttributeSettable`
/// probe, caching the result once a definitive non-transient answer is read.
///
/// Transient AX failures fail open (`true`) without caching. Native fullscreen
/// temporarily makes `AXSize` non-settable on macOS, so `Ok(false)` while
/// fullscreen also returns `true` without poisoning the cache.
fn resolve_resizable(
    cache: &OnceLock<bool>,
    probe_settable: impl FnOnce() -> Result<bool>,
    is_full_screen: impl FnOnce() -> bool,
) -> bool {
    if let Some(&resizable) = cache.get() {
        return resizable;
    }
    let Ok(resizable) = probe_settable() else {
        return true;
    };
    if !resizable && is_full_screen() {
        return true;
    }
    let _ = cache.set(resizable);
    resizable
}

impl WindowOS {
    /// Creates a new `Window` instance using an empty configuration.
    /// Non-standard windows are rejected unless they match a `manage = true` rule.
    ///
    /// # Arguments
    ///
    /// * `element` - A `CFRetained<AXUIWrapper>` reference to the Accessibility UI element.
    ///
    /// # Returns
    ///
    /// `Ok(Window)` if the window is created successfully, otherwise `Err(Error)`.
    #[instrument(level = Level::TRACE, ret)]
    pub fn new(element: &CFRetained<AXUIWrapper>) -> Result<Self> {
        Self::new_with_config(element, &Config::default(), None)
    }

    /// Creates a new `Window` instance.
    ///
    /// # Arguments
    ///
    /// * `element` - A `CFRetained<AXUIWrapper>` reference to the Accessibility UI element.
    /// * `config` - The current Paneru configuration, used to evaluate window rules.
    /// * `bundle_id` - The bundle identifier of the owning application, if known.
    ///
    /// # Returns
    ///
    /// `Ok(Window)` if the window is created successfully, otherwise `Err(Error)`.
    #[instrument(level = Level::TRACE, ret)]
    pub fn new_with_config(
        element: &CFRetained<AXUIWrapper>,
        config: &Config,
        bundle_id: Option<&str>,
    ) -> Result<Self> {
        let id = ax_window_id(element.as_ptr())?;
        let window = Self {
            id,
            ax_element: element.clone(),
            writes: FrameWrites::new(WRITERS.clone()),
            vertical_padding: 0,
            horizontal_padding: 0,
            fill: None,
            border_radius: OnceLock::new(),
            pid: OnceLock::new(),
            title: RwLock::new(None),
            role: OnceLock::new(),
            subrole: OnceLock::new(),
            resizable: OnceLock::new(),
            above_ordinary: RwLock::new(None),
        };

        // A read the app did not answer says nothing about the window, so
        // let the caller ask again instead of rejecting it as not real.
        if let Err(err @ Error::CannotComplete(_)) = window.subrole().and_then(|_| window.role()) {
            return Err(err);
        }

        let forced = window.is_forced_manage(config, bundle_id);

        if window.is_unknown() && !forced {
            return Err(Error::invalid_window(&format!(
                "Ignoring AXUnknown window, id: {}, role {}, subrole {}",
                window.id(),
                window.role().unwrap_or_default(),
                window.subrole().unwrap_or_default(),
            )));
        }

        if !window.is_real() && !forced {
            return Err(Error::invalid_window(&format!(
                "Ignoring non-real window, id: {}, role {}, subrole {}",
                window.id(),
                window.role().unwrap_or_default(),
                window.subrole().unwrap_or_default(),
            )));
        }

        trace!(
            "created {} title: {} role: {} subrole: {}",
            window.id(),
            window.title().unwrap_or_default(),
            window.role().unwrap_or_default(),
            window.subrole().unwrap_or_default(),
        );
        Ok(window)
    }

    /// Checks whether a configured window rule forces this window to be managed
    /// despite having a non-standard role/subrole.
    fn is_forced_manage(&self, config: &Config, bundle_id: Option<&str>) -> bool {
        let Ok(title) = self.title() else {
            return false;
        };
        // Same transient-AX-failure caveat as `WindowProperties::new`.
        let role = self.role().ok();
        let subrole = self.subrole().ok();
        let identifier = self.identifier().ok().filter(|id| !id.is_empty());
        config
            .find_window_properties(
                &title,
                bundle_id.unwrap_or_default(),
                role.as_deref(),
                subrole.as_deref(),
                identifier.as_deref(),
            )
            .iter()
            .any(|params| params.manage.is_some_and(|manage| manage))
    }

    /// Checks if the window's subrole is "`AXUnknownSubrole`".
    ///
    /// # Returns
    ///
    /// `true` if the subrole is unknown, `false` otherwise.
    fn is_unknown(&self) -> bool {
        self.subrole()
            .is_ok_and(|subrole| subrole.eq(kAXUnknownSubrole))
    }

    /// Checks if the window is a "real" window based on its role and subrole.
    /// It considers standard and floating window subroles as real.
    ///
    /// # Returns
    ///
    /// `true` if the window is real, `false` otherwise.
    fn is_real(&self) -> bool {
        let role = self.role().ok();
        let subrole = self.subrole().ok();

        subrole.as_deref() == Some(kAXStandardWindowSubrole)
            || (role.as_deref() == Some(kAXWindowRole)
                && subrole.as_deref() == Some(kAXFloatingWindowSubrole))
    }

    /// The window as its app's writer addresses it.
    fn ax_window(&self) -> AxWindow {
        AxWindow {
            element: self.ax_element.clone(),
            margins: self.margins(),
        }
    }
}

impl WindowApi for WindowOS {
    /// Returns the ID of the window.
    ///
    /// # Returns
    ///
    /// The window ID as `WinID`.
    fn id(&self) -> WinID {
        self.id
    }

    /// Returns the current frame (`CGRect`) of the window.
    ///
    /// # Returns
    ///
    /// The window's frame as `CGRect`.
    fn frame(&self) -> IRect {
        self.writes.frame()
    }

    /// Returns the accessibility element of the window.
    ///
    /// # Returns
    ///
    /// A `CFRetained<AXUIWrapper>` representing the accessibility element.
    fn element(&self) -> Option<CFRetained<AXUIWrapper>> {
        Some(self.ax_element.clone())
    }

    /// Retrieves the title of the window.
    ///
    /// # Returns
    ///
    /// `Ok(String)` with the window title if successful, otherwise `Err(Error)`.
    fn title(&self) -> Result<String> {
        if let Some(cached) = self.title.force_read().clone() {
            return Ok(cached);
        }
        let title = self.ax_element.title()?;
        *self.title.force_write() = Some(title.clone());
        Ok(title)
    }

    fn invalidate_title(&self) {
        self.title.force_write().take();
    }

    fn identifier(&self) -> Result<String> {
        self.ax_element.identifier()
    }

    /// Retrieves the role of the window (e.g., "`AXWindow`").
    ///
    /// # Returns
    ///
    /// `Ok(String)` with the window role if successful, otherwise `Err(Error)`.
    fn role(&self) -> Result<String> {
        if let Some(role) = self.role.get() {
            return Ok(role.clone());
        }
        let role = self.ax_element.role()?;
        if role != kAXUnknownRole {
            let _ = self.role.set(role.clone());
        }
        Ok(role)
    }

    /// Retrieves the subrole of the window (e.g., "`AXStandardWindow`").
    ///
    /// # Returns
    ///
    /// `Ok(String)` with the window subrole if successful, otherwise `Err(Error)`.
    fn subrole(&self) -> Result<String> {
        if let Some(subrole) = self.subrole.get() {
            return Ok(subrole.clone());
        }
        let subrole = self.ax_element.subrole()?;
        if subrole != kAXUnknownSubrole {
            let _ = self.subrole.set(subrole.clone());
        }
        Ok(subrole)
    }

    /// Reads the role straight from AX, deliberately bypassing the `role`
    /// cache. `Self::role` keeps returning its stored value after the window
    /// is gone, so it always looks alive; only a fresh read fails once the
    /// AX element is torn down. Don't "simplify" this to `self.role()`.
    fn read_role(&self) -> Result<String> {
        self.ax_element.role()
    }

    #[instrument(level = Level::DEBUG, ret)]
    fn is_minimized(&self) -> bool {
        self.ax_element.minimized().is_ok_and(|minimized| minimized)
    }

    #[instrument(level = Level::DEBUG, ret)]
    fn unminimize(&self) -> Result<()> {
        // SAFETY: `kCFBooleanFalse` is an immutable CoreFoundation singleton.
        let Some(value) = (unsafe { kCFBooleanFalse }) else {
            return Err(Error::Generic(
                "CoreFoundation boolean singleton missing".into(),
            ));
        };
        ax_ffi::set_attribute_value(
            &self.ax_element,
            CFString::from_static_str(kAXMinimizedAttribute).as_ref(),
            value,
        )
        .map_err(|err| ax_ffi::map_error(err, function_name!()))
    }

    fn is_full_screen(&self) -> bool {
        self.ax_element.full_screen().unwrap_or(false)
    }

    fn has_full_screen_button(&self) -> bool {
        self.ax_element.full_screen_button().is_ok()
    }

    fn is_resizable(&self) -> bool {
        resolve_resizable(
            &self.resizable,
            || {
                let attribute = CFString::from_static_str(kAXSizeAttribute);
                ax_ffi::is_attribute_settable(&self.ax_element, &attribute)
                    .map_err(|err| ax_ffi::map_error(err, function_name!()))
            },
            || self.is_full_screen(),
        )
    }

    fn is_mounted_disk_image(&self) -> bool {
        let Ok(title) = self.title() else {
            return false;
        };
        if !is_mounted_disk_image_volume(&title) {
            return false;
        }
        !window_has_toolbar(&self.ax_element)
    }

    fn is_above_ordinary_windows(&self) -> bool {
        if let Some(above) = *self.above_ordinary.force_read() {
            return above;
        }
        self.refresh_above_ordinary_windows()
    }

    fn refresh_above_ordinary_windows(&self) -> bool {
        let Some(layer) = window_layer(self.id) else {
            return self.above_ordinary.force_read().unwrap_or(false);
        };
        let above = layer > CGWindowLevelForKey(CGWindowLevelKey::NormalWindowLevelKey);
        *self.above_ordinary.force_write() = Some(above);
        above
    }

    #[instrument(level = Level::TRACE)]
    fn reposition(&mut self, origin: Origin) {
        let pid = self.pid().ok();
        let window = self.ax_window();
        self.writes.reposition(pid, || window, origin);
    }

    #[instrument(level = Level::TRACE)]
    fn resize(&mut self, size: Size) {
        let pid = self.pid().ok();
        let window = self.ax_window();
        self.writes.resize(pid, || window, size);
    }

    #[instrument(level = Level::TRACE)]
    fn place(&mut self, frame: IRect) {
        let pid = self.pid().ok();
        let window = self.ax_window();
        self.writes.place(pid, || window, frame);
    }

    #[instrument(level = Level::TRACE)]
    fn place_moved_first(&mut self, frame: IRect) {
        let pid = self.pid().ok();
        let window = self.ax_window();
        self.writes.place_moved_first(pid, || window, frame);
    }

    /// Reads the window's frame back from Accessibility, padding included.
    fn update_frame(&mut self) -> Result<IRect> {
        let pid = self.pid().ok();
        let margins = self.margins();
        let element = &self.ax_element;
        self.writes
            .update_frame(pid, || Ok(margins.tracked(ax_frame(element)?)))
    }

    fn poll_frame(&mut self, fresh: bool) -> Poll<Result<IRect>> {
        let pid = self.pid().ok();
        let window = self.ax_window();
        self.writes.poll_frame(pid, fresh, move || {
            Ok(window
                .margins
                .tracked(ax_frame_until(&window.element, AxApp::is_aborted)?))
        })
    }

    fn write_pending(&self) -> bool {
        self.writes.write_pending(self.pid().ok())
    }

    /// Focuses the window without raising it. This involves sending specific events to the process.
    ///
    /// # Arguments
    ///
    /// * `currently_focused` - A reference to the currently focused window.
    #[instrument(level = Level::DEBUG, skip(currently_focused))]
    fn focus_without_raise(
        &self,
        psn: ProcessSerialNumber,
        currently_focused: &Window,
        focused_psn: ProcessSerialNumber,
    ) {
        let window_id = self.id();
        debug!("{window_id}");
        FOCUS_DISPATCHER.focus_without_raise(psn, window_id, currently_focused.id(), focused_psn);
    }

    /// Focuses the window and raises it to the front. The app answers the
    /// raise on its main thread, up to 206 ms later when busy (miri#326), so the
    /// raise goes to the app's writer and the frame that starts the slide
    /// does not wait for it.
    #[instrument(level = Level::DEBUG)]
    fn focus_with_raise(&self, psn: ProcessSerialNumber) {
        let window_id = self.id();
        FOCUS_DISPATCHER.focus_immediate(psn, window_id);
        self.writes.raise(self.pid().ok(), self.ax_window());
    }

    #[instrument(level = Level::DEBUG)]
    fn raise_without_focus(&self) {
        ax_raise(&self.ax_element);
    }

    fn pid(&self) -> Result<Pid> {
        self.pid
            .get_or_init(|| {
                let pid = ax_ffi::pid(&self.ax_element)
                    .map_err(|err| ax_ffi::map_error(err, function_name!()))?;
                (pid != 0).then_some(pid).ok_or_else(|| {
                    Error::InvalidInput(format!("can not get pid from {:?}.", self.ax_element))
                })
            })
            .clone()
    }

    fn set_padding(&mut self, padding: WindowPadding) {
        let shown = self.margins().shown(self.writes.frame());
        match padding {
            WindowPadding::Vertical(padding) => self.vertical_padding = padding,
            WindowPadding::Horizontal(padding) => self.horizontal_padding = padding,
        }
        self.writes.track(self.margins().tracked(shown));
    }

    fn horizontal_padding(&self) -> i32 {
        self.horizontal_padding
    }

    fn vertical_padding(&self) -> i32 {
        self.vertical_padding
    }

    fn margins(&self) -> Margins {
        self.fill.map_or_else(
            || Margins::padding(IVec2::new(self.horizontal_padding, self.vertical_padding)),
            Margins::filling,
        )
    }

    fn set_fill(&mut self, edges: Option<Margins>) {
        let shown = self.margins().shown(self.writes.frame());
        self.fill = edges;
        self.writes.track(self.margins().tracked(shown));
    }

    fn fill(&self) -> Option<Margins> {
        self.fill
    }

    // Based on:
    // - https://github.com/y3owk1n/rift/blob/cca067145f0282b532e848bb63d26a38c61f3c14/src/sys/window_server.rs#L175
    // - https://github.com/FelixKratz/JankyBorders/blob/a56a76a8a6ed77325f03655b23fcf525144d120b/src/windows.c#L67
    #[expect(
        clippy::cast_precision_loss,
        reason = "screen coordinates and counts fit well within floating-point precision"
    )]
    fn border_radius(&self) -> Option<f64> {
        *self.border_radius.get_or_init(|| {
            let iterator = super::window_iterator_for_id(self.id)?;
            // SAFETY: `iterator` is a valid retained SkyLight window iterator from
            // `window_iterator_for_id`.
            if !unsafe { SLSWindowIteratorAdvance(&raw const *iterator) } {
                return None;
            }

            // SAFETY: `RTLD_DEFAULT` and the NUL-terminated symbol literal are valid inputs to
            // `dlsym`. When non-null, `SLSWindowIteratorGetCornerRadii` matches the C ABI
            // signature and `iterator` is valid and positioned on an entry after advance.
            let radii_ref = unsafe {
                // Load the function dynamicaly, because it exists only on macOS 26.x
                let s = c"SLSWindowIteratorGetCornerRadii";
                let p = libc::dlsym(libc::RTLD_DEFAULT, s.as_ptr());
                if p.is_null() {
                    return None;
                }
                let f: unsafe extern "C" fn(*const CFType) -> *mut CFArray<CFNumber> =
                    std::mem::transmute(p);
                f(&raw const *iterator)
            };
            // SAFETY: `NonNull::new` checks for null and `SLSWindowIteratorGetCornerRadii` returns
            // a `+1` retained `CFArray<CFNumber>` adopted by `CFRetained::from_raw`.
            let radii: CFRetained<CFArray<CFNumber>> =
                unsafe { CFRetained::from_raw(NonNull::new(radii_ref)?) };
            if radii.is_empty() {
                return None;
            }
            // Get first corner radius (usually all corners are the same)
            radii.get(0)?.as_i64().map(|v| v as f64)
        })
    }

    fn top_bar_height(&self) -> Result<Option<i32>> {
        measure_top_bar(&AxTopBarTree, &self.ax_element)
    }

    #[expect(
        clippy::cast_precision_loss,
        reason = "screen coordinates are far below f32's exact integer range"
    )]
    fn control_at(&self, point: Origin) -> Result<bool> {
        let app = ax_ffi::create_application(self.pid()?)?;
        let mut element = ax_ffi::copy_element_at_position(&app, point.x as f32, point.y as f32)
            .map_err(|err| ax_ffi::map_error(err, function_name!()))?
            .ok_or_else(|| {
                Error::InvalidInput(format!(
                    "{}: nullptr returned for element at position.",
                    function_name!()
                ))
            })?;
        for _ in 0..CONTROL_SEARCH_DEPTH {
            match AxTopBarTree.role(&element)?.as_deref() {
                Some(role) if CONTROL_ROLES.contains(&role) => return Ok(true),
                Some(role) if role == kAXWindowRole => return Ok(false),
                _ => {}
            }
            let Some(parent) = AxTopBarTree::read::<AXUIWrapper>(&element, kAXParentAttribute)?
            else {
                return Ok(false);
            };
            element = parent;
        }
        Ok(false)
    }
}

/// Only `kAXErrorInvalidUIElement` (`Error::InvalidUIElement`) proves a window
/// is gone; transient AX failures keep the window alive.
fn alive_after_role_read(result: &Result<String>) -> bool {
    !matches!(result, Err(Error::InvalidUIElement(_)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::events::Event;
    use crate::platform::ProcessSerialNumber;
    use crate::tests::TestHarness;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::mpsc;

    fn flag_from(enabled: bool) -> EnhancedUiFlag {
        if enabled {
            EnhancedUiFlag::Enabled
        } else {
            EnhancedUiFlag::Disabled
        }
    }

    fn never_restore() -> fn() -> Result<()> {
        panic!("must not construct a restore closure when not acquired")
    }

    #[test]
    fn enhanced_ui_termination_discards_failed_restoration_before_pid_reuse() {
        let pid: Pid = 175_003;
        let psn = ProcessSerialNumber {
            high: 0,
            low: pid.cast_unsigned(),
        };
        let guard = acquire_enhanced_ui(
            enhanced_ui_state(pid),
            pid,
            Instant::now(),
            || Ok(EnhancedUiFlag::Enabled),
            || Ok(()),
            || || Err(Error::Generic("process exited before restoration".into())),
        )
        .unwrap()
        .unwrap();
        drop(guard);

        TestHarness::new()
            .with_app(pid, "terminated", "TerminatedApp", |_| {})
            .on_iteration(0, move |world, _| {
                assert!(
                    world
                        .query::<&crate::ecs::BProcess>()
                        .iter(world)
                        .all(|process| process.psn() != psn)
                );
                let enabled = AtomicBool::new(false);
                let reads = AtomicUsize::new(0);
                let replacement = acquire_enhanced_ui(
                    enhanced_ui_state(pid),
                    pid,
                    Instant::now(),
                    || {
                        reads.fetch_add(1, Ordering::Relaxed);
                        Ok(flag_from(enabled.load(Ordering::Relaxed)))
                    },
                    || {
                        enabled.store(false, Ordering::Relaxed);
                        Ok(())
                    },
                    || {
                        || {
                            enabled.store(true, Ordering::Relaxed);
                            Ok(())
                        }
                    },
                )
                .unwrap();
                drop(replacement);
                assert_eq!(reads.load(Ordering::Relaxed), 1);
                assert!(!enabled.load(Ordering::Relaxed));
            })
            .run(vec![Event::ApplicationTerminated { psn }]);
    }

    #[test]
    fn enhanced_ui_termination_discards_cached_false_before_pid_reuse() {
        let pid: Pid = 175_004;
        let guard = acquire_enhanced_ui(
            enhanced_ui_state(pid),
            pid,
            Instant::now(),
            || Ok(EnhancedUiFlag::Disabled),
            || panic!("an initially false flag must not be disabled"),
            never_restore,
        )
        .unwrap();
        assert!(guard.is_none());

        TestHarness::new()
            .with_app(pid, "terminated", "TerminatedApp", |_| {})
            .on_iteration(0, move |_, _| {
                let enabled = AtomicBool::new(true);
                let replacement = acquire_enhanced_ui(
                    enhanced_ui_state(pid),
                    pid,
                    Instant::now(),
                    || Ok(flag_from(enabled.load(Ordering::Relaxed))),
                    || {
                        enabled.store(false, Ordering::Relaxed);
                        Ok(())
                    },
                    || {
                        || {
                            enabled.store(true, Ordering::Relaxed);
                            Ok(())
                        }
                    },
                )
                .unwrap();
                assert!(!enabled.load(Ordering::Relaxed));
                drop(replacement);
                assert!(enabled.load(Ordering::Relaxed));
            })
            .run(vec![Event::ApplicationTerminated {
                psn: ProcessSerialNumber {
                    high: 0,
                    low: pid.cast_unsigned(),
                },
            }]);
    }

    #[test]
    fn enhanced_ui_termination_preserves_outstanding_guards_without_sharing_with_reused_pid() {
        let pid: Pid = 175_005;
        let old_restorations = Arc::new(AtomicUsize::new(0));
        let restore_count = old_restorations.clone();
        let old_guard = acquire_enhanced_ui(
            enhanced_ui_state(pid),
            pid,
            Instant::now(),
            || Ok(EnhancedUiFlag::Enabled),
            || Ok(()),
            move || {
                move || {
                    restore_count.fetch_add(1, Ordering::Relaxed);
                    Ok(())
                }
            },
        )
        .unwrap()
        .unwrap();
        let mut old_guard = Some(old_guard);

        TestHarness::new()
            .with_app(pid, "terminated", "TerminatedApp", |_| {})
            .on_iteration(0, move |_, _| {
                let enabled = AtomicBool::new(true);
                let restorations = AtomicUsize::new(0);
                let replacement = acquire_enhanced_ui(
                    enhanced_ui_state(pid),
                    pid,
                    Instant::now(),
                    || Ok(flag_from(enabled.load(Ordering::Relaxed))),
                    || {
                        enabled.store(false, Ordering::Relaxed);
                        Ok(())
                    },
                    || {
                        || {
                            restorations.fetch_add(1, Ordering::Relaxed);
                            enabled.store(true, Ordering::Relaxed);
                            Ok(())
                        }
                    },
                )
                .unwrap()
                .unwrap();
                assert!(!enabled.load(Ordering::Relaxed));
                drop(old_guard.take());
                assert_eq!(old_restorations.load(Ordering::Relaxed), 1);
                assert_eq!(restorations.load(Ordering::Relaxed), 0);
                assert!(!enabled.load(Ordering::Relaxed));
                drop(replacement);
                assert_eq!(restorations.load(Ordering::Relaxed), 1);
                assert!(enabled.load(Ordering::Relaxed));
            })
            .run(vec![Event::ApplicationTerminated {
                psn: ProcessSerialNumber {
                    high: 0,
                    low: pid.cast_unsigned(),
                },
            }]);
    }

    #[test]
    fn enhanced_ui_overlapping_operations_restore_only_after_last_guard() {
        let state = Arc::new(Mutex::new(EnhancedUiState::default()));
        let enabled = AtomicBool::new(true);
        let restorations = AtomicUsize::new(0);
        let restore = || {
            restorations.fetch_add(1, Ordering::Relaxed);
            enabled.store(true, Ordering::Relaxed);
            Ok(())
        };
        let now = Instant::now();
        let first = acquire_enhanced_ui(
            state.clone(),
            1,
            now,
            || {
                Ok(if enabled.load(Ordering::Relaxed) {
                    EnhancedUiFlag::Enabled
                } else {
                    EnhancedUiFlag::Disabled
                })
            },
            || {
                enabled.store(false, Ordering::Relaxed);
                Ok(())
            },
            || restore,
        )
        .unwrap()
        .unwrap();
        assert!(
            state.try_lock().is_ok(),
            "window operations must not hold the lock"
        );

        thread::scope(|scope| {
            let second = scope
                .spawn(|| {
                    acquire_enhanced_ui(
                        state.clone(),
                        1,
                        now,
                        || panic!("must not read another operation's temporary false"),
                        || panic!("the app is already disabled"),
                        || restore,
                    )
                    .unwrap()
                    .unwrap()
                })
                .join()
                .unwrap();
            assert_eq!(state.lock().unwrap().active_operations, 2);
            drop(first);
            assert!(!enabled.load(Ordering::Relaxed));
            assert_eq!(restorations.load(Ordering::Relaxed), 0);
            drop(second);
        });

        assert!(enabled.load(Ordering::Relaxed));
        assert_eq!(restorations.load(Ordering::Relaxed), 1);
        let state = state.lock().unwrap();
        assert_eq!(state.active_operations, 0);
        assert!(!state.unsupported);
        assert!(state.read_backoff_until.is_none());
        assert!(!state.restore_pending);
    }

    #[test]
    fn enhanced_ui_flag_transitions_hold_pid_lock() {
        let state = Arc::new(Mutex::new(EnhancedUiState::default()));
        let enabled = AtomicBool::new(true);
        let guard = acquire_enhanced_ui(
            state.clone(),
            1,
            Instant::now(),
            || {
                assert!(state.try_lock().is_err());
                Ok(if enabled.load(Ordering::Relaxed) {
                    EnhancedUiFlag::Enabled
                } else {
                    EnhancedUiFlag::Disabled
                })
            },
            || {
                enabled.store(false, Ordering::Relaxed);
                // Another window must not read false before the count is published.
                assert!(state.try_lock().is_err());
                Ok(())
            },
            || {
                || {
                    // Nor after the count reaches zero but before true is restored.
                    assert!(state.try_lock().is_err());
                    enabled.store(true, Ordering::Relaxed);
                    Ok(())
                }
            },
        )
        .unwrap()
        .unwrap();
        drop(guard);
        assert!(enabled.load(Ordering::Relaxed));
    }

    #[test]
    fn enhanced_ui_different_pids_can_transition_independently() {
        let first_state = enhanced_ui_state(-175_001);
        assert!(Arc::ptr_eq(&first_state, &enhanced_ui_state(-175_001)));
        let (entered_tx, entered_rx) = mpsc::channel();
        let (resume_tx, resume_rx) = mpsc::channel();
        let now = Instant::now();
        thread::scope(|scope| {
            let first = scope.spawn(move || {
                let guard = acquire_enhanced_ui(
                    first_state,
                    -175_001,
                    now,
                    || Ok(EnhancedUiFlag::Enabled),
                    || {
                        entered_tx.send(()).unwrap();
                        resume_rx.recv_timeout(Duration::from_secs(5)).unwrap();
                        Ok(())
                    },
                    || || Ok(()),
                )
                .unwrap()
                .unwrap();
                drop(guard);
            });
            entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();
            let second = acquire_enhanced_ui(
                enhanced_ui_state(-175_002),
                -175_002,
                now,
                || Ok(EnhancedUiFlag::Enabled),
                || Ok(()),
                || || Ok(()),
            )
            .unwrap()
            .unwrap();
            drop(second);
            resume_tx.send(()).unwrap();
            first.join().unwrap();
        });
    }

    #[test]
    fn enhanced_ui_disabled_is_rechecked_immediately_without_ttl_blind_spot() {
        let state = Arc::new(Mutex::new(EnhancedUiState::default()));
        let t0 = Instant::now();
        let guard = acquire_enhanced_ui(
            state.clone(),
            1,
            t0,
            || Ok(EnhancedUiFlag::Disabled),
            || panic!("must not disable an already false flag"),
            never_restore,
        )
        .unwrap();
        assert!(guard.is_none());

        // Even 100 ms later (well within the old 5s TTL), a mid-session enable
        // is detected and disabled immediately.
        let restorations = AtomicUsize::new(0);
        let guard = acquire_enhanced_ui(
            state.clone(),
            1,
            t0 + Duration::from_millis(100),
            || Ok(EnhancedUiFlag::Enabled),
            || Ok(()),
            || {
                || {
                    restorations.fetch_add(1, Ordering::Relaxed);
                    Ok(())
                }
            },
        )
        .unwrap()
        .expect("recheck must acquire once app turns AXEnhancedUserInterface on");
        drop(guard);
        assert_eq!(restorations.load(Ordering::Relaxed), 1);
        let state = state.lock().unwrap();
        assert!(!state.unsupported);
        assert!(state.read_backoff_until.is_none());
        assert_eq!(state.active_operations, 0);
    }

    #[test]
    fn enhanced_ui_cannot_complete_backs_off_then_retries() {
        let state = Arc::new(Mutex::new(EnhancedUiState::default()));
        let t0 = Instant::now();
        let err = acquire_enhanced_ui(
            state.clone(),
            1,
            t0,
            || Err(Error::CannotComplete("read AXEnhancedUserInterface".into())),
            || panic!("must not disable after a read timeout"),
            never_restore,
        );
        assert!(matches!(err, Err(Error::CannotComplete(_))));
        assert!(state.lock().unwrap().read_backoff_until.is_some());

        // Within the unanswered backoff window, skip reading so an unresponsive
        // app does not stall every write batch.
        let skipped = acquire_enhanced_ui(
            state.clone(),
            1,
            t0 + Duration::from_millis(100),
            || panic!("must back off reads while unresponsive"),
            || panic!("must not disable while backed off"),
            never_restore,
        )
        .unwrap();
        assert!(skipped.is_none());

        // Once the backoff expires, re-read and acquire normally.
        let restorations = AtomicUsize::new(0);
        let guard = acquire_enhanced_ui(
            state.clone(),
            1,
            t0 + ENHANCED_UI_UNANSWERED_BACKOFF,
            || Ok(EnhancedUiFlag::Enabled),
            || Ok(()),
            || {
                || {
                    restorations.fetch_add(1, Ordering::Relaxed);
                    Ok(())
                }
            },
        )
        .unwrap()
        .expect("must retry after unanswered backoff expires");
        drop(guard);
        assert_eq!(restorations.load(Ordering::Relaxed), 1);
        assert!(state.lock().unwrap().read_backoff_until.is_none());
    }

    struct MidBurstSink {
        state: Arc<Mutex<EnhancedUiState>>,
        flag: Arc<AtomicBool>,
        guard: Option<EnhancedUiGuard<RestoreEnhancedUi>>,
        disables: Arc<AtomicUsize>,
        restores: Arc<AtomicUsize>,
        flag_during_writes: Arc<Mutex<Vec<bool>>>,
        pid: Pid,
    }

    impl MidBurstSink {
        fn check_flag(&mut self) {
            let _ = drive_enhanced_ui_disable(
                &mut self.guard,
                &self.state,
                self.pid,
                || Ok(flag_from(self.flag.load(Ordering::SeqCst))),
                || {
                    self.disables.fetch_add(1, Ordering::SeqCst);
                    self.flag.store(false, Ordering::SeqCst);
                    Ok(())
                },
                || {
                    let flag = self.flag.clone();
                    let restores = self.restores.clone();
                    Box::new(move || {
                        restores.fetch_add(1, Ordering::SeqCst);
                        flag.store(true, Ordering::SeqCst);
                        Ok(())
                    })
                },
            );
        }
    }

    impl WriteSink for MidBurstSink {
        type Window = ();

        fn set_position(&mut self, (): &(), _origin: Origin) {
            self.check_flag();
            self.flag_during_writes
                .lock()
                .unwrap()
                .push(self.flag.load(Ordering::SeqCst));
        }

        fn set_size(&mut self, (): &(), _size: Size) {
            self.check_flag();
        }

        fn read_frame(&mut self, (): &()) -> Option<IRect> {
            None
        }

        fn raise(&mut self, (): &()) {}

        fn finish(&mut self) {
            self.guard = None;
        }
    }

    fn mid_burst_write(x: i32) -> crate::manager::window_writer::PendingWrite<()> {
        crate::manager::window_writer::PendingWrite {
            window: (),
            from: IRect::new(0, 0, 100, 100),
            to: IRect::new(x, 0, x + 100, 100),
            position: true,
            size: false,
            move_first: false,
            size_limited: Arc::default(),
        }
    }

    /// Regression test for miri#751 (miss a): `AXEnhancedUserInterface` is off
    /// when a window-writer burst begins, then an external accessibility tool
    /// turns it on mid-burst before the next write batch arrives.
    #[test]
    fn enhanced_ui_enabled_mid_burst_from_off_is_disabled_and_restored() {
        let state = Arc::new(Mutex::new(EnhancedUiState::default()));
        let flag = Arc::new(AtomicBool::new(false));
        let disables = Arc::new(AtomicUsize::new(0));
        let restores = Arc::new(AtomicUsize::new(0));
        let flag_during_writes = Arc::new(Mutex::new(Vec::new()));

        let writers = WindowWriters::new(Duration::from_secs(5), Duration::from_secs(10), {
            let state = state.clone();
            let flag = flag.clone();
            let disables = disables.clone();
            let restores = restores.clone();
            let flag_during_writes = flag_during_writes.clone();
            move |_| MidBurstSink {
                state: state.clone(),
                flag: flag.clone(),
                guard: None,
                disables: disables.clone(),
                restores: restores.clone(),
                flag_during_writes: flag_during_writes.clone(),
                pid: 42,
            }
        });
        let key = crate::manager::window_writer::WriteKey::next();

        // Batch 1: the flag is off, so nothing is disabled and no guard is held.
        writers.push(42, key, mid_burst_write(10));
        assert!(writers.wait_landed(42, key, Duration::from_secs(1)));
        assert_eq!(disables.load(Ordering::SeqCst), 0);
        assert_eq!(restores.load(Ordering::SeqCst), 0);

        // External accessibility tool turns AXEnhancedUserInterface on mid-burst.
        flag.store(true, Ordering::SeqCst);

        // Batch 2 (same burst, before settle): the check before the write sees it,
        // disables it before writing, and acquires the restoration guard.
        writers.push(42, key, mid_burst_write(20));
        assert!(writers.wait_landed(42, key, Duration::from_secs(1)));
        assert_eq!(disables.load(Ordering::SeqCst), 1);
        assert_eq!(restores.load(Ordering::SeqCst), 0);
        assert!(!flag.load(Ordering::SeqCst));

        // Burst ends (settle or Miri stop/quit): guard drops and restores true.
        assert!(writers.flush(Duration::from_secs(1)));
        assert_eq!(*flag_during_writes.lock().unwrap(), vec![false, false]);
        assert_eq!(restores.load(Ordering::SeqCst), 1);
        assert!(flag.load(Ordering::SeqCst));
        assert_eq!(state.lock().unwrap().active_operations, 0);
    }

    /// Regression test for miri#751 (miss b): `AXEnhancedUserInterface` is on
    /// when a burst begins (so Miri disables it and holds a guard), then an
    /// external accessibility tool sets it back to true mid-burst (once or
    /// repeatedly). Each subsequent batch must re-disable it while keeping one
    /// guard and restoring true exactly once when the burst finishes.
    #[test]
    fn enhanced_ui_reenabled_mid_burst_while_guarded_is_redisabled_and_restored_once() {
        let state = Arc::new(Mutex::new(EnhancedUiState::default()));
        let flag = Arc::new(AtomicBool::new(true));
        let disables = Arc::new(AtomicUsize::new(0));
        let restores = Arc::new(AtomicUsize::new(0));
        let flag_during_writes = Arc::new(Mutex::new(Vec::new()));

        let writers = WindowWriters::new(Duration::from_secs(5), Duration::from_secs(10), {
            let state = state.clone();
            let flag = flag.clone();
            let disables = disables.clone();
            let restores = restores.clone();
            let flag_during_writes = flag_during_writes.clone();
            move |_| MidBurstSink {
                state: state.clone(),
                flag: flag.clone(),
                guard: None,
                disables: disables.clone(),
                restores: restores.clone(),
                flag_during_writes: flag_during_writes.clone(),
                pid: 43,
            }
        });
        let key = crate::manager::window_writer::WriteKey::next();

        // Batch 1: the flag is on, so the engine disables it and holds 1 guard.
        writers.push(43, key, mid_burst_write(10));
        assert!(writers.wait_landed(43, key, Duration::from_secs(1)));
        assert_eq!(disables.load(Ordering::SeqCst), 1);
        assert_eq!(state.lock().unwrap().active_operations, 1);

        // External tool sets flag back to true mid-burst twice.
        for x in [20, 30] {
            flag.store(true, Ordering::SeqCst);
            writers.push(43, key, mid_burst_write(x));
            assert!(writers.wait_landed(43, key, Duration::from_secs(1)));
            assert!(!flag.load(Ordering::SeqCst));
            assert_eq!(state.lock().unwrap().active_operations, 1);
            assert_eq!(restores.load(Ordering::SeqCst), 0);
        }

        // Batch 4 with flag still off: no redundant disable.
        writers.push(43, key, mid_burst_write(40));
        assert!(writers.wait_landed(43, key, Duration::from_secs(1)));
        assert_eq!(disables.load(Ordering::SeqCst), 3);

        // Burst ends: single restore turns flag back to true.
        assert!(writers.flush(Duration::from_secs(1)));
        assert_eq!(
            *flag_during_writes.lock().unwrap(),
            vec![false, false, false, false]
        );
        assert_eq!(restores.load(Ordering::SeqCst), 1);
        assert!(flag.load(Ordering::SeqCst));
        assert_eq!(state.lock().unwrap().active_operations, 0);
    }

    #[test]
    fn enhanced_ui_off_throughout_burst_is_never_disabled_or_turned_on() {
        let state = Arc::new(Mutex::new(EnhancedUiState::default()));
        let flag = Arc::new(AtomicBool::new(false));
        let disables = Arc::new(AtomicUsize::new(0));
        let restores = Arc::new(AtomicUsize::new(0));
        let flag_during_writes = Arc::new(Mutex::new(Vec::new()));

        let writers = WindowWriters::new(Duration::from_secs(5), Duration::from_secs(10), {
            let state = state.clone();
            let flag = flag.clone();
            let disables = disables.clone();
            let restores = restores.clone();
            let flag_during_writes = flag_during_writes.clone();
            move |_| MidBurstSink {
                state: state.clone(),
                flag: flag.clone(),
                guard: None,
                disables: disables.clone(),
                restores: restores.clone(),
                flag_during_writes: flag_during_writes.clone(),
                pid: 44,
            }
        });
        let key = crate::manager::window_writer::WriteKey::next();

        for x in [10, 20, 30] {
            writers.push(44, key, mid_burst_write(x));
            assert!(writers.wait_landed(44, key, Duration::from_secs(1)));
        }
        assert!(writers.flush(Duration::from_secs(1)));
        assert_eq!(disables.load(Ordering::SeqCst), 0);
        assert_eq!(restores.load(Ordering::SeqCst), 0);
        assert!(!flag.load(Ordering::SeqCst));
        assert_eq!(state.lock().unwrap().active_operations, 0);
    }

    #[test]
    fn enhanced_ui_reassert_backs_off_on_cannot_complete_and_still_restores() {
        let state = Arc::new(Mutex::new(EnhancedUiState::default()));
        let t0 = Instant::now();
        let restores = AtomicUsize::new(0);
        let guard = acquire_enhanced_ui(
            state.clone(),
            1,
            t0,
            || Ok(EnhancedUiFlag::Enabled),
            || Ok(()),
            || {
                || {
                    restores.fetch_add(1, Ordering::Relaxed);
                    Ok(())
                }
            },
        )
        .unwrap()
        .unwrap();

        let err = guard.reassert(
            t0 + Duration::from_millis(20),
            || Err(Error::CannotComplete("read AXEnhancedUserInterface".into())),
            || panic!("must not disable on read timeout"),
        );
        assert!(matches!(err, Err(Error::CannotComplete(_))));

        // Skipped during backoff window.
        assert!(
            !guard
                .reassert(
                    t0 + Duration::from_millis(200),
                    || panic!("must back off reads while unresponsive"),
                    || panic!("must not disable while backed off"),
                )
                .unwrap()
        );

        // Retried after backoff window expires.
        let redisables = AtomicUsize::new(0);
        assert!(
            guard
                .reassert(
                    t0 + Duration::from_millis(20) + ENHANCED_UI_UNANSWERED_BACKOFF,
                    || Ok(EnhancedUiFlag::Enabled),
                    || {
                        redisables.fetch_add(1, Ordering::Relaxed);
                        Ok(())
                    },
                )
                .unwrap()
        );
        assert_eq!(redisables.load(Ordering::Relaxed), 1);

        drop(guard);
        assert_eq!(restores.load(Ordering::Relaxed), 1);
        assert_eq!(state.lock().unwrap().active_operations, 0);
    }

    #[test]
    fn enhanced_ui_slow_read_rechecks_to_catch_queued_enable() {
        let state = Arc::new(Mutex::new(EnhancedUiState::default()));
        let mut guard: Option<EnhancedUiGuard<RestoreEnhancedUi>> = None;
        let reads = AtomicUsize::new(0);
        let disables = AtomicUsize::new(0);
        let restores = Arc::new(AtomicUsize::new(0));
        let flag = Arc::new(AtomicBool::new(false));

        drive_enhanced_ui_disable(
            &mut guard,
            &state,
            45,
            || {
                let n = reads.fetch_add(1, Ordering::SeqCst);
                if n == 0 {
                    // Simulate a slow read that waited behind main-thread work,
                    // during which an external tool queued `set(true)`.
                    thread::sleep(ENHANCED_UI_QUEUE_DRAIN_THRESHOLD + Duration::from_millis(2));
                    flag.store(true, Ordering::SeqCst);
                    Ok(EnhancedUiFlag::Disabled)
                } else {
                    Ok(flag_from(flag.load(Ordering::SeqCst)))
                }
            },
            || {
                disables.fetch_add(1, Ordering::SeqCst);
                flag.store(false, Ordering::SeqCst);
                Ok(())
            },
            || {
                let restores = restores.clone();
                let flag = flag.clone();
                Box::new(move || {
                    restores.fetch_add(1, Ordering::SeqCst);
                    flag.store(true, Ordering::SeqCst);
                    Ok(())
                })
            },
        )
        .unwrap();

        assert!(guard.is_some());
        assert_eq!(reads.load(Ordering::SeqCst), 3);
        assert_eq!(disables.load(Ordering::SeqCst), 1);
        assert!(!flag.load(Ordering::SeqCst));
        drop(guard);
        assert_eq!(restores.load(Ordering::SeqCst), 1);
        assert!(flag.load(Ordering::SeqCst));
    }

    #[test]
    fn enhanced_ui_unsupported_is_permanent_while_no_value_rechecks() {
        assert_eq!(
            decode_enhanced_ui_read(kAXErrorSuccess, Some(false)).unwrap(),
            EnhancedUiFlag::Disabled
        );
        assert_eq!(
            decode_enhanced_ui_read(kAXErrorSuccess, Some(true)).unwrap(),
            EnhancedUiFlag::Enabled
        );
        assert!(decode_enhanced_ui_read(kAXErrorSuccess, None).is_err());
        assert!(decode_enhanced_ui_read(accessibility_sys::kAXErrorCannotComplete, None).is_err());

        let t0 = Instant::now();
        let unsupported_state = Arc::new(Mutex::new(EnhancedUiState::default()));
        let guard = acquire_enhanced_ui(
            unsupported_state.clone(),
            1,
            t0,
            || decode_enhanced_ui_read(kAXErrorAttributeUnsupported, None),
            || panic!("unsupported attribute must not be disabled"),
            never_restore,
        )
        .unwrap();
        assert!(guard.is_none());
        assert!(unsupported_state.lock().unwrap().unsupported);
        // Even well after the recheck interval, unsupported apps are never re-queried.
        let guard = acquire_enhanced_ui(
            unsupported_state,
            1,
            t0 + Duration::from_secs(60),
            || panic!("unsupported attribute must stay cached permanently"),
            || panic!("unsupported attribute must not be disabled"),
            never_restore,
        )
        .unwrap();
        assert!(guard.is_none());

        let no_value_state = Arc::new(Mutex::new(EnhancedUiState::default()));
        let guard = acquire_enhanced_ui(
            no_value_state.clone(),
            1,
            t0,
            || decode_enhanced_ui_read(kAXErrorNoValue, None),
            || panic!("no-value attribute must not be disabled"),
            never_restore,
        )
        .unwrap();
        assert!(guard.is_none());
        assert!(!no_value_state.lock().unwrap().unsupported);
        assert!(no_value_state.lock().unwrap().read_backoff_until.is_none());
        let restorations = AtomicUsize::new(0);
        let guard = acquire_enhanced_ui(
            no_value_state,
            1,
            t0,
            || Ok(EnhancedUiFlag::Enabled),
            || Ok(()),
            || {
                || {
                    restorations.fetch_add(1, Ordering::Relaxed);
                    Ok(())
                }
            },
        )
        .unwrap()
        .expect("no-value must recheck on the next batch");
        drop(guard);
        assert_eq!(restorations.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn enhanced_ui_read_errors_are_retried_without_acquiring() {
        let state = Arc::new(Mutex::new(EnhancedUiState::default()));
        let now = Instant::now();
        let read_error = acquire_enhanced_ui(
            state.clone(),
            1,
            now,
            || Err(Error::Generic("transient AX read failure".into())),
            || panic!("a failed read must not disable the flag"),
            never_restore,
        );
        assert!(read_error.is_err());
        {
            let state = state.lock().unwrap();
            assert!(!state.unsupported);
            assert!(state.read_backoff_until.is_none());
            assert!(!state.restore_pending);
            assert_eq!(state.active_operations, 0);
        }
        let restorations = AtomicUsize::new(0);
        let guard = acquire_enhanced_ui(
            state.clone(),
            1,
            now,
            || Ok(EnhancedUiFlag::Enabled),
            || Ok(()),
            || {
                || {
                    restorations.fetch_add(1, Ordering::Relaxed);
                    Ok(())
                }
            },
        )
        .unwrap()
        .unwrap();
        drop(guard);
        assert_eq!(restorations.load(Ordering::Relaxed), 1);
        assert_eq!(state.lock().unwrap().active_operations, 0);
    }

    #[test]
    fn enhanced_ui_failed_disable_still_restores_possible_side_effects() {
        let state = Arc::new(Mutex::new(EnhancedUiState::default()));
        let enabled = AtomicBool::new(true);
        let guard = acquire_enhanced_ui(
            state.clone(),
            1,
            Instant::now(),
            || {
                Ok(if enabled.load(Ordering::Relaxed) {
                    EnhancedUiFlag::Enabled
                } else {
                    EnhancedUiFlag::Disabled
                })
            },
            || {
                enabled.store(false, Ordering::Relaxed);
                Err(Error::Generic(
                    "setter changed state but returned -25208".into(),
                ))
            },
            || {
                || {
                    enabled.store(true, Ordering::Relaxed);
                    Ok(())
                }
            },
        )
        .unwrap()
        .unwrap();
        assert!(!enabled.load(Ordering::Relaxed));
        assert_eq!(state.lock().unwrap().active_operations, 1);
        drop(guard);
        assert!(enabled.load(Ordering::Relaxed));
        let state = state.lock().unwrap();
        assert_eq!(state.active_operations, 0);
        assert!(!state.unsupported);
        assert!(state.read_backoff_until.is_none());
        assert!(!state.restore_pending);
    }

    #[test]
    fn enhanced_ui_write_errors_use_readback_to_verify_actual_state() {
        for requested in [false, true] {
            assert!(
                verify_enhanced_ui_write(
                    requested,
                    Err(Error::Generic("setter returned -25208".into())),
                    || Ok(requested),
                )
                .is_ok()
            );
            assert!(
                verify_enhanced_ui_write(
                    requested,
                    Err(Error::Generic("write rejected".into())),
                    || Ok(!requested),
                )
                .is_err()
            );
            assert!(
                verify_enhanced_ui_write(
                    requested,
                    Err(Error::Generic("write failed".into())),
                    || Err(Error::Generic("read also failed".into())),
                )
                .is_err()
            );
            assert!(
                verify_enhanced_ui_write(requested, Ok(()), || {
                    panic!("successful writes must not incur a readback round-trip")
                })
                .is_ok()
            );
        }
    }

    #[test]
    fn enhanced_ui_failed_restore_is_retried_without_caching_our_false() {
        let state = Arc::new(Mutex::new(EnhancedUiState::default()));
        let enabled = AtomicBool::new(true);
        let now = Instant::now();
        let first = acquire_enhanced_ui(
            state.clone(),
            1,
            now,
            || Ok(EnhancedUiFlag::Enabled),
            || {
                enabled.store(false, Ordering::Relaxed);
                Ok(())
            },
            || || Err(Error::Generic("transient AX restore failure".into())),
        )
        .unwrap()
        .unwrap();
        drop(first);
        {
            let state = state.lock().unwrap();
            assert_eq!(state.active_operations, 0);
            assert!(state.restore_pending);
            assert!(!state.unsupported);
            assert!(state.read_backoff_until.is_none());
        }
        let retry = acquire_enhanced_ui(
            state.clone(),
            1,
            now,
            || panic!("our own unrestored false must not be read or cached"),
            || Ok(()),
            || {
                || {
                    enabled.store(true, Ordering::Relaxed);
                    Ok(())
                }
            },
        )
        .unwrap()
        .unwrap();
        drop(retry);
        assert!(enabled.load(Ordering::Relaxed));
        let state = state.lock().unwrap();
        assert!(!state.unsupported);
        assert!(state.read_backoff_until.is_none());
        assert!(!state.restore_pending);
        assert_eq!(state.active_operations, 0);
    }

    /// Offsets read from Helium, a Chromium browser, on macOS 27: the close
    /// button centers in the 34 point tab strip, and the address bar and
    /// bookmarks bar toolbars follow it.
    #[test]
    fn a_top_bar_extends_through_the_toolbars_under_the_title_bar() {
        assert_eq!(top_bar_extent(Some(34), vec![65..96, 31..65]), Some(96));
    }

    #[test]
    fn a_top_bar_is_the_title_bar_without_toolbars() {
        assert_eq!(top_bar_extent(Some(28), vec![]), Some(28));
    }

    /// A toolbar lower in the window, such as one at its bottom, is not part
    /// of the top bar.
    #[test]
    fn a_toolbar_apart_from_the_top_bar_is_ignored() {
        assert_eq!(top_bar_extent(Some(28), vec![120..150, 180..200]), Some(28));
        assert_eq!(top_bar_extent(None, vec![0..52, 180..200]), Some(52));
    }

    /// A wide tree, where every element has 1000 children, costs at most the
    /// budget in inspected elements, not the budget in parents read.
    #[test]
    fn the_top_bar_search_inspects_at_most_its_budget_in_a_wide_tree() {
        let mut inspected = 0;
        let toolbars = search_toolbars(
            0_usize,
            |depth| Ok(vec![depth + 1; 1000]),
            |_| {
                inspected += 1;
                Ok(TopBarElement::Container)
            },
        );
        assert!(toolbars.is_ok_and(|toolbars| toolbars.is_empty()));
        assert_eq!(inspected, TOP_BAR_SEARCH_BUDGET);
    }

    /// The search finds a toolbar nested under containers, and stops
    /// descending at its depth limit.
    #[test]
    fn the_top_bar_search_finds_nested_toolbars_within_its_depth() {
        let toolbar_at = |depth: usize| {
            search_toolbars(
                0_usize,
                |level| Ok(if *level < 10 { vec![level + 1] } else { vec![] }),
                |level| {
                    Ok(if *level == depth {
                        TopBarElement::Toolbar(31..65)
                    } else {
                        TopBarElement::Container
                    })
                },
            )
            .expect("no read fails")
        };
        assert_eq!(toolbar_at(TOP_BAR_SEARCH_DEPTH), vec![31..65]);
        assert_eq!(toolbar_at(TOP_BAR_SEARCH_DEPTH + 1), vec![]);
    }

    /// An Accessibility read in a [`FakeTree`].
    #[derive(Clone, Copy, Debug, PartialEq)]
    enum Read {
        Frame,
        CloseButton,
        Children,
        Role,
    }

    #[derive(Default)]
    struct FakeNode {
        frame: Option<IRect>,
        close_button: Option<usize>,
        children: Vec<usize>,
        role: Option<&'static str>,
    }

    /// A window's Accessibility tree, where one read can fail.
    #[derive(Default)]
    struct FakeTree {
        nodes: HashMap<usize, FakeNode>,
        failing: Option<(usize, Read)>,
    }

    impl FakeTree {
        fn check(&self, node: usize, read: Read) -> Result<&FakeNode> {
            if self.failing == Some((node, read)) {
                return Err(Error::Generic(format!("{read:?} of {node} timed out")));
            }
            Ok(&self.nodes[&node])
        }
    }

    impl TopBarTree for FakeTree {
        type Node = usize;

        fn frame(&self, node: &usize) -> Result<Option<IRect>> {
            Ok(self.check(*node, Read::Frame)?.frame)
        }

        fn close_button(&self, node: &usize) -> Result<Option<usize>> {
            Ok(self.check(*node, Read::CloseButton)?.close_button)
        }

        fn children(&self, node: &usize) -> Result<Vec<usize>> {
            Ok(self.check(*node, Read::Children)?.children.clone())
        }

        fn role(&self, node: &usize) -> Result<Option<String>> {
            Ok(self.check(*node, Read::Role)?.role.map(str::to_string))
        }
    }

    /// A browser window 100 points down the screen, shaped like Helium's: the
    /// close button centers in a 34 point tab strip, and the address bar and
    /// bookmarks bar toolbars follow it at different depths, next to a web
    /// area with no role or frame.
    fn browser_tree() -> FakeTree {
        let rect = |top, bottom| Some(IRect::new(0, top, 800, bottom));
        let nodes = [
            (
                0,
                FakeNode {
                    frame: rect(100, 900),
                    close_button: Some(1),
                    children: vec![2, 3],
                    role: Some("AXWindow"),
                },
            ),
            (
                1,
                FakeNode {
                    frame: Some(IRect::new(8, 110, 22, 124)),
                    role: Some("AXButton"),
                    ..FakeNode::default()
                },
            ),
            (
                2,
                FakeNode {
                    frame: rect(100, 300),
                    children: vec![4, 5],
                    role: Some("AXGroup"),
                    ..FakeNode::default()
                },
            ),
            (3, FakeNode::default()),
            (
                4,
                FakeNode {
                    frame: rect(131, 165),
                    role: Some(kAXToolbarRole),
                    ..FakeNode::default()
                },
            ),
            (
                5,
                FakeNode {
                    frame: rect(165, 200),
                    children: vec![6],
                    role: Some("AXGroup"),
                    ..FakeNode::default()
                },
            ),
            (
                6,
                FakeNode {
                    frame: rect(165, 196),
                    role: Some(kAXToolbarRole),
                    ..FakeNode::default()
                },
            ),
        ];
        FakeTree {
            nodes: nodes.into_iter().collect(),
            failing: None,
        }
    }

    /// Attributes an element does not have leave it out of the top bar, but
    /// do not fail the measurement.
    #[test]
    fn a_browser_top_bar_reaches_through_its_toolbars() {
        assert_eq!(measure_top_bar(&browser_tree(), &0).ok(), Some(Some(96)));
    }

    /// A read that fails partway, such as a busy browser timing out on its
    /// toolbars, fails the whole measurement so the engine tries again. It
    /// must not measure the title bar alone and keep 34 points.
    #[test]
    fn a_read_that_fails_partway_fails_the_top_bar_measurement() {
        for failing in [
            (0, Read::Frame),
            (0, Read::CloseButton),
            (1, Read::Frame),
            (0, Read::Children),
            (2, Read::Role),
            (2, Read::Frame),
            (5, Read::Children),
            (6, Read::Role),
            (6, Read::Frame),
        ] {
            let tree = FakeTree {
                failing: Some(failing),
                ..browser_tree()
            };
            let measured = measure_top_bar(&tree, &0);
            assert!(
                measured.is_err(),
                "failing {failing:?} measured {measured:?}"
            );
        }
    }

    #[test]
    fn a_window_without_buttons_or_toolbars_has_no_measured_top_bar() {
        assert_eq!(top_bar_extent(None, vec![]), None);
        assert_eq!(top_bar_extent(None, vec![60..90, 120..150]), None);
    }

    #[test]
    fn top_bar_tree_decode_read_maps_missing_and_api_disabled_errors() {
        for missing in [
            kAXErrorAttributeUnsupported,
            kAXErrorNoValue,
            accessibility_sys::kAXErrorNotImplemented,
        ] {
            let result: Result<Option<()>> =
                AxTopBarTree::decode_read(kAXCloseButtonAttribute, Err(missing));
            assert!(matches!(result, Ok(None)));
        }

        let result: Result<Option<()>> = AxTopBarTree::decode_read(
            kAXCloseButtonAttribute,
            Err(accessibility_sys::kAXErrorAPIDisabled),
        );
        assert!(matches!(result, Err(Error::PermissionDenied(_))));
    }

    #[test]
    fn disk_image_mount_path_accepts_plain_volume_names_and_rejects_traversal() {
        assert_eq!(
            disk_image_mount_path("Miri Developer").as_deref(),
            Some("/Volumes/Miri Developer")
        );
        assert_eq!(disk_image_mount_path(""), None);
        assert_eq!(disk_image_mount_path("."), None);
        assert_eq!(disk_image_mount_path(".."), None);
        assert_eq!(disk_image_mount_path("../etc"), None);
        assert_eq!(disk_image_mount_path("a/b"), None);
    }

    #[test]
    fn disk_image_description_matches_only_virtual_disk_images() {
        assert!(is_disk_image_description(
            Some("Disk Image"),
            Some("Virtual Interface")
        ));
        assert!(!is_disk_image_description(
            Some("APPLE SSD AP0512Z"),
            Some("Apple Fabric")
        ));
        assert!(!is_disk_image_description(Some("Disk Image"), Some("USB")));
        assert!(!is_disk_image_description(None, Some("Virtual Interface")));
    }

    #[derive(Clone, Debug, PartialEq, Eq)]
    enum FocusCall {
        PostEvent {
            psn: ProcessSerialNumber,
            bytes: Box<[u8; 0xf8]>,
        },
        SetFrontProcess {
            psn: ProcessSerialNumber,
            window_id: WinID,
            mode: u32,
        },
    }

    impl FocusCall {
        fn post_event(psn: ProcessSerialNumber, bytes: [u8; 0xf8]) -> Self {
            Self::PostEvent {
                psn,
                bytes: Box::new(bytes),
            }
        }
    }

    #[derive(Clone, Debug)]
    struct RecordedFocusCall {
        call: FocusCall,
        at: Instant,
        thread_id: thread::ThreadId,
    }

    #[derive(Clone, Default)]
    struct RecordingFocusSink {
        log: Arc<(Mutex<Vec<RecordedFocusCall>>, Condvar)>,
    }

    impl RecordingFocusSink {
        fn record(&self, call: FocusCall) {
            let mut entries = self.log.0.lock().unwrap();
            entries.push(RecordedFocusCall {
                call,
                at: Instant::now(),
                thread_id: thread::current().id(),
            });
            drop(entries);
            self.log.1.notify_all();
        }

        fn snapshot(&self) -> Vec<RecordedFocusCall> {
            self.log.0.lock().unwrap().clone()
        }

        fn wait_for_len(&self, min_len: usize, timeout: Duration) -> Vec<RecordedFocusCall> {
            let deadline = Instant::now() + timeout;
            let mut entries = self.log.0.lock().unwrap();
            while entries.len() < min_len {
                let left = deadline.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    break;
                }
                entries = self.log.1.wait_timeout(entries, left).unwrap().0;
            }
            entries.clone()
        }

        fn wait_no_new_events(
            &self,
            expected_len: usize,
            duration: Duration,
        ) -> Vec<RecordedFocusCall> {
            let deadline = Instant::now() + duration;
            let mut entries = self.log.0.lock().unwrap();
            while entries.len() == expected_len {
                let left = deadline.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    break;
                }
                entries = self.log.1.wait_timeout(entries, left).unwrap().0;
            }
            entries.clone()
        }
    }

    impl FocusSink for RecordingFocusSink {
        fn post_event_record(&self, psn: ProcessSerialNumber, event_bytes: &[u8; 0xf8]) {
            self.record(FocusCall::post_event(psn, *event_bytes));
        }

        fn set_front_process(&self, psn: ProcessSerialNumber, window_id: WinID, mode: u32) {
            self.record(FocusCall::SetFrontProcess {
                psn,
                window_id,
                mode,
            });
        }
    }

    fn expected_front_and_key_calls(psn: ProcessSerialNumber, window_id: WinID) -> Vec<FocusCall> {
        let mut calls = vec![FocusCall::SetFrontProcess {
            psn,
            window_id,
            mode: CPS_USER_GENERATED,
        }];
        if macos_major_version() != 14 {
            let mut key_bytes = [0u8; 0xf8];
            key_bytes[0x04] = 0xf8;
            key_bytes[0x3a] = 0x10;
            key_bytes[0x3c..0x40].copy_from_slice(&window_id.to_ne_bytes());
            key_bytes[0x20..0x30].fill(0xff);
            key_bytes[0x08] = 0x01;
            calls.push(FocusCall::post_event(psn, key_bytes));
            key_bytes[0x08] = 0x02;
            calls.push(FocusCall::post_event(psn, key_bytes));
        }
        calls
    }

    #[test]
    fn focus_without_raise_returns_immediately_and_delivers_same_app_sequence_in_order() {
        let sink = RecordingFocusSink::default();
        let delay = Duration::from_millis(120);
        let dispatcher = FocusDispatcher::new(sink.clone(), delay);
        let psn = ProcessSerialNumber { high: 0, low: 42 };
        let caller_thread = thread::current().id();

        let started = Instant::now();
        dispatcher.focus_without_raise(psn, 200, 100, psn);
        let call_duration = started.elapsed();

        assert!(
            call_duration < delay / 2,
            "focus_without_raise blocked the caller for {call_duration:?} (delay {delay:?})"
        );

        let immediate = sink.snapshot();
        assert_eq!(immediate.len(), 1);
        assert_eq!(
            immediate[0].call,
            FocusCall::post_event(psn, same_app_focus_event(100, 0x02))
        );
        assert_eq!(immediate[0].thread_id, caller_thread);

        let mut expected = vec![
            FocusCall::post_event(psn, same_app_focus_event(100, 0x02)),
            FocusCall::post_event(psn, same_app_focus_event(200, 0x01)),
        ];
        expected.extend(expected_front_and_key_calls(psn, 200));

        let recorded = sink.wait_for_len(expected.len(), Duration::from_secs(1));
        assert_eq!(recorded.len(), expected.len());
        let actual_calls: Vec<FocusCall> =
            recorded.iter().map(|entry| entry.call.clone()).collect();
        assert_eq!(actual_calls, expected);

        let gap = recorded[1].at.saturating_duration_since(recorded[0].at);
        assert!(
            gap >= Duration::from_millis(90),
            "expected ~120 ms delay between deactivate and activate, got {gap:?}"
        );
        assert_ne!(
            recorded[1].thread_id, caller_thread,
            "delayed activation must run on the background worker thread"
        );
    }

    #[test]
    fn rapid_same_app_focus_switch_cancels_stale_delayed_activation() {
        let sink = RecordingFocusSink::default();
        let delay = Duration::from_millis(35);
        let dispatcher = FocusDispatcher::new(sink.clone(), delay);
        let psn = ProcessSerialNumber { high: 0, low: 7 };

        dispatcher.focus_without_raise(psn, 20, 10, psn);
        dispatcher.focus_without_raise(psn, 30, 20, psn);
        dispatcher.focus_without_raise(psn, 40, 30, psn);

        let mut expected = vec![
            FocusCall::post_event(psn, same_app_focus_event(10, 0x02)),
            FocusCall::post_event(psn, same_app_focus_event(20, 0x02)),
            FocusCall::post_event(psn, same_app_focus_event(30, 0x02)),
            FocusCall::post_event(psn, same_app_focus_event(40, 0x01)),
        ];
        expected.extend(expected_front_and_key_calls(psn, 40));

        let recorded = sink.wait_for_len(expected.len(), Duration::from_secs(1));
        assert_eq!(recorded.len(), expected.len());
        let settled = sink.wait_no_new_events(expected.len(), Duration::from_millis(70));
        let actual_calls: Vec<FocusCall> = settled.iter().map(|entry| entry.call.clone()).collect();
        assert_eq!(actual_calls, expected);
    }

    #[test]
    fn immediate_focus_cancels_pending_same_app_delayed_activation() {
        let sink = RecordingFocusSink::default();
        let delay = Duration::from_millis(35);
        let dispatcher = FocusDispatcher::new(sink.clone(), delay);
        let psn_a = ProcessSerialNumber { high: 0, low: 11 };
        let psn_b = ProcessSerialNumber { high: 0, low: 22 };

        dispatcher.focus_without_raise(psn_a, 20, 10, psn_a);
        dispatcher.focus_immediate(psn_b, 99);

        let mut expected = vec![FocusCall::post_event(psn_a, same_app_focus_event(10, 0x02))];
        expected.extend(expected_front_and_key_calls(psn_b, 99));

        let settled = sink.wait_no_new_events(expected.len(), Duration::from_millis(75));
        let actual_calls: Vec<FocusCall> = settled.iter().map(|entry| entry.call.clone()).collect();
        assert_eq!(actual_calls, expected);
    }

    #[test]
    fn cross_app_focus_without_raise_cancels_pending_and_runs_synchronously() {
        let sink = RecordingFocusSink::default();
        let delay = Duration::from_millis(35);
        let dispatcher = FocusDispatcher::new(sink.clone(), delay);
        let psn_a = ProcessSerialNumber { high: 0, low: 11 };
        let psn_b = ProcessSerialNumber { high: 0, low: 22 };

        dispatcher.focus_without_raise(psn_a, 20, 10, psn_a);
        dispatcher.focus_without_raise(psn_b, 99, 20, psn_a);

        let mut expected = vec![FocusCall::post_event(psn_a, same_app_focus_event(10, 0x02))];
        expected.extend(expected_front_and_key_calls(psn_b, 99));

        let immediate: Vec<FocusCall> = sink
            .snapshot()
            .into_iter()
            .map(|entry| entry.call)
            .collect();
        assert_eq!(immediate, expected);

        let settled = sink.wait_no_new_events(expected.len(), Duration::from_millis(75));
        let actual_calls: Vec<FocusCall> = settled.iter().map(|entry| entry.call.clone()).collect();
        assert_eq!(actual_calls, expected);
    }

    #[test]
    fn rapid_focus_spam_reuses_single_worker_thread() {
        let sink = RecordingFocusSink::default();
        let delay = Duration::from_millis(20);
        let dispatcher = FocusDispatcher::new(sink.clone(), delay);
        let psn = ProcessSerialNumber { high: 0, low: 5 };
        let caller_thread = thread::current().id();
        let delayed_count = 1 + expected_front_and_key_calls(psn, 0).len();

        for wid in 1..=10 {
            dispatcher.focus_without_raise(psn, wid + 1, wid, psn);
        }
        let round_one = sink.wait_for_len(10 + delayed_count, Duration::from_secs(1));
        assert_eq!(round_one.len(), 10 + delayed_count);

        for wid in 11..=20 {
            dispatcher.focus_without_raise(psn, wid + 1, wid, psn);
        }
        let round_two = sink.wait_for_len(20 + 2 * delayed_count, Duration::from_secs(1));
        assert_eq!(round_two.len(), 20 + 2 * delayed_count);

        let worker_threads: std::collections::HashSet<thread::ThreadId> = round_two
            .iter()
            .filter(|entry| entry.thread_id != caller_thread)
            .map(|entry| entry.thread_id)
            .collect();
        assert_eq!(
            worker_threads.len(),
            1,
            "expected all delayed focus deliveries to reuse a single worker thread"
        );
    }

    #[test]
    fn drive_enhanced_ui_disable_until_stops_after_read_on_abort() {
        let state = Arc::new(Mutex::new(EnhancedUiState::default()));
        let mut guard: Option<EnhancedUiGuard<RestoreEnhancedUi>> = None;
        let aborted = Arc::new(AtomicBool::new(false));
        let reads = Arc::new(AtomicUsize::new(0));
        let disables = Arc::new(AtomicUsize::new(0));

        let a_read = aborted.clone();
        let r_count = reads.clone();
        let d_count = disables.clone();
        let a_check = aborted.clone();
        drive_enhanced_ui_disable_until(
            &mut guard,
            &state,
            42,
            move || {
                r_count.fetch_add(1, Ordering::SeqCst);
                // Cancellation arrives while the AX read is in flight.
                a_read.store(true, Ordering::SeqCst);
                Ok(EnhancedUiFlag::Enabled)
            },
            move || {
                d_count.fetch_add(1, Ordering::SeqCst);
                Ok(())
            },
            || Box::new(|| Ok(())),
            move || a_check.load(Ordering::SeqCst),
        )
        .expect("abort stops cleanly");

        assert_eq!(reads.load(Ordering::SeqCst), 1);
        assert_eq!(disables.load(Ordering::SeqCst), 0);
        assert!(guard.is_none());
    }

    #[test]
    fn resizable_skips_errors_and_fullscreen_then_caches_definitive_reads() {
        let cache = OnceLock::new();

        // Transient AX failure fails open without caching.
        assert!(resolve_resizable(
            &cache,
            || Err(Error::Generic("busy".into())),
            || panic!("is_full_screen must not be queried on AX error"),
        ));
        assert!(cache.get().is_none());

        // Native fullscreen temporarily marks AXSize non-settable; must not
        // float or poison the cache.
        assert!(resolve_resizable(&cache, || Ok(false), || true));
        assert!(cache.get().is_none());

        // Non-fullscreen fixed-size window caches `false` and skips re-probing.
        assert!(!resolve_resizable(&cache, || Ok(false), || false));
        assert_eq!(cache.get(), Some(&false));
        assert!(!resolve_resizable(
            &cache,
            || panic!("cached resizable state must not re-probe AX"),
            || panic!("cached resizable state must not re-check fullscreen"),
        ));

        // Normal resizable window caches `true` without checking fullscreen.
        let resizable_cache = OnceLock::new();
        assert!(resolve_resizable(
            &resizable_cache,
            || Ok(true),
            || panic!("is_full_screen must not be queried when AXSize is settable"),
        ));
        assert_eq!(resizable_cache.get(), Some(&true));
        assert!(resolve_resizable(
            &resizable_cache,
            || panic!("cached resizable state must not re-probe AX"),
            || panic!("cached resizable state must not re-check fullscreen"),
        ));
    }

    #[test]
    fn only_an_invalid_element_is_a_closed_window() {
        let from_ax = |code| {
            let result: Result<String> = if code == kAXErrorSuccess {
                Ok(kAXWindowRole.to_string())
            } else {
                Err(ax_ffi::map_error(code, "role"))
            };
            alive_after_role_read(&result)
        };

        assert!(!from_ax(accessibility_sys::kAXErrorInvalidUIElement));
        assert!(from_ax(kAXErrorSuccess));
        assert!(from_ax(accessibility_sys::kAXErrorCannotComplete));
        assert!(from_ax(accessibility_sys::kAXErrorAPIDisabled));
        assert!(from_ax(accessibility_sys::kAXErrorFailure));
        assert!(from_ax(kAXErrorAttributeUnsupported));
    }
}
