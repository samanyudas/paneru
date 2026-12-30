use arc_swap::ArcSwap;
use core::ptr::NonNull;
use objc2::msg_send;
use objc2::rc::Retained;
use objc2::runtime::AnyObject;
use objc2_app_kit::{NSEvent, NSEventPhase, NSEventType};
use objc2_core_foundation::{
    CFAbsoluteTimeGetCurrent, CFMachPort, CFRetained, CFRunLoop, CFRunLoopSource, CFRunLoopTimer,
    CFRunLoopTimerContext, kCFRunLoopCommonModes,
};
use objc2_core_graphics::{
    CGEvent, CGEventField, CGEventFlags, CGEventMask, CGEventSource, CGEventSourceStateID,
    CGEventTapLocation, CGEventTapOptions, CGEventTapPlacement, CGEventTapProxy, CGEventType,
};
use std::ffi::c_void;
use std::marker::PhantomPinned;
use std::pin::Pin;
use std::ptr::null_mut;
#[cfg(any(not(any(test, feature = "test-support")), feature = "lua"))]
use std::sync::Arc;
use std::sync::LazyLock;
use std::time::{Duration, Instant};
use stdext::function_name;
use tracing::{error, info, warn};

use crate::commands::{Command, Direction, Operation};
use crate::config::Config;
use crate::config::swipe::focus_direction;
use crate::errors::{Error, Result};
use crate::events::{Event, EventSender, MouseButton};
use crate::platform::slice_tap::{self, Mouse, Pointer, SliceTap, Verdict};
use crate::platform::{Modifiers, WinID, double_click_tap};
use crate::util::ScopeGuard;

const NX_DEVICEFNKEYMASK: u64 = 0x0080_0100;

/// The currently active set of passthrough keybindings, shared lock-free with
/// the `CGEvent` tap callback thread via `ArcSwap`.
static FOCUSED_PASSTHROUGH: LazyLock<ArcSwap<Vec<(u8, Modifiers)>>> =
    LazyLock::new(|| ArcSwap::from_pointee(Vec::new()));

#[cfg(any(test, feature = "test-support"))]
thread_local! {
    static TEST_FOCUSED_PASSTHROUGH: std::cell::RefCell<Vec<(u8, Modifiers)>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

/// Replace the passthrough keybinding set that the event tap checks on every
/// key-down. Called from the ECS thread on focus change and config reload.
pub fn set_focused_passthrough(keys: Vec<(u8, Modifiers)>) {
    #[cfg(any(test, feature = "test-support"))]
    {
        TEST_FOCUSED_PASSTHROUGH.with(|cell| *cell.borrow_mut() = keys);
    }
    #[cfg(not(any(test, feature = "test-support")))]
    {
        FOCUSED_PASSTHROUGH.store(Arc::new(keys));
    }
}

#[cfg(any(test, feature = "test-support"))]
#[must_use]
pub fn focused_passthrough() -> Vec<(u8, Modifiers)> {
    TEST_FOCUSED_PASSTHROUGH.with(|cell| cell.borrow().clone())
}

/// How long to suppress momentum scroll wheel events after a swipe gesture,
/// covering macOS momentum scroll that continues after finger lift.
const VERTICAL_GESTURE_SCROLL_SUPPRESS: Duration = Duration::from_millis(1200);

/// Hard upper bound for carrying an already-active momentum coast past
/// `VERTICAL_GESTURE_SCROLL_SUPPRESS` in case macOS never sends `End`.
const GESTURE_MOMENTUM_MAX_SUPPRESS: Duration = Duration::from_millis(2500);

/// Short grace period after a swipe ends to absorb staggered finger-liftoff
/// scroll events before allowing a fresh two-finger scroll through.
const POST_SWIPE_SCROLL_GRACE: Duration = Duration::from_millis(120);

mod cheat_sheet_hold;
mod overview;
mod swipe;
#[cfg(test)]
mod tests;

use self::cheat_sheet_hold::{CHEAT_SHEET_HOLD_DELAY, CheatSheetHoldTracker, HoldAction};
use self::overview::{OverviewTap, Verdict as OverviewVerdict};
pub(crate) use self::overview::{key_input as overview_key_input, set_overview_open};
use self::swipe::{
    SwipeAccumulator, SwipeAxis, SwipeMovement, SwipeSample, SwipeSampleOutcome, Touch,
};
#[cfg(test)]
use self::swipe::{SwipeState, physical_swipe_distance_cm};
/// `kCGScrollPhaseBegan` and `kCGScrollPhaseMayBegin` from `CGEventTypes.h`.
const CG_SCROLL_PHASE_BEGAN: i64 = 1;
const CG_SCROLL_PHASE_MAY_BEGIN: i64 = 128;
/// `kCGMomentumScrollPhaseEnd`: the final event of a macOS momentum coast.
const CG_MOMENTUM_PHASE_END: i64 = 3;

/// Limit repeated wheel inputs while the next window moves into view.
const WINDOW_SCROLL_INTERVAL: Duration = Duration::from_millis(180);

/// Keybinds registered by the Lua runtime as `(keycode, modifiers, handler_id)`,
/// shared lock-free with the event tap. Checked before the config bindings so a
/// scripted bind can override a TOML one.
#[cfg(feature = "lua")]
static LUA_KEYBINDS: LazyLock<ArcSwap<Vec<(u8, Modifiers, u32)>>> =
    LazyLock::new(|| ArcSwap::from_pointee(Vec::new()));

/// Replace the Lua keybind set that the event tap checks on every key-down.
/// Called from the main thread on script load and hot reload.
#[cfg(feature = "lua")]
pub fn set_lua_keybinds(keys: Vec<(u8, Modifiers, u32)>) {
    LUA_KEYBINDS.store(Arc::new(keys));
}

const SWIPE_THRESHOLD: f64 = 0.0005;
const GESTURE_MINIMAL_FINGERS: usize = 3;

/// Outcome of an event tap health check.
///
/// A dead tap is silent: the socket keeps answering and windows keep tiling on
/// command, so only an explicit check distinguishes it from a healthy daemon.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TapHealth {
    Healthy,
    Reenabled,
    Rebuilt,
    Failed,
    PermissionRevoked,
}

struct EventTap {
    port: CFRetained<CFMachPort>,
    source: CFRetained<CFRunLoopSource>,
}

impl EventTap {
    /// The handler must stay pinned and alive until this tap is dropped.
    unsafe fn create(
        location: CGEventTapLocation,
        mask: CGEventMask,
        handler: NonNull<InputHandler>,
    ) -> Result<Self> {
        // SAFETY: The caller keeps `handler` pinned and alive until this `EventTap` drops
        // (which invalidates the port and removes the run loop source), and
        // `InputHandler::callback` matches the `CGEventTapCallBack` ABI.
        let port = unsafe {
            CGEvent::tap_create(
                location,
                CGEventTapPlacement::HeadInsertEventTap,
                CGEventTapOptions::Default,
                mask,
                Some(InputHandler::callback),
                handler.as_ptr().cast(),
            )
        }
        .ok_or_else(|| {
            Error::PermissionDenied(format!("{}: Can not create EventTap.", function_name!()))
        })?;

        let source = CFMachPort::new_run_loop_source(None, Some(&port), 0).ok_or_else(|| {
            CGEvent::tap_enable(&port, false);
            CFMachPort::invalidate(&port);
            Error::PermissionDenied(format!(
                "{}: Unable to create run loop source",
                function_name!()
            ))
        })?;

        Ok(Self { port, source })
    }
}

impl Drop for EventTap {
    fn drop(&mut self) {
        if let Some(main_loop) = CFRunLoop::main() {
            // SAFETY: `kCFRunLoopCommonModes` is an immutable Core Foundation constant.
            CFRunLoop::remove_source(&main_loop, Some(&self.source), unsafe {
                kCFRunLoopCommonModes
            });
        }
        if self.port.is_valid() {
            CGEvent::tap_enable(&self.port, false);
            CFMachPort::invalidate(&self.port);
        }
    }
}

struct CheatSheetHoldTimer {
    timer: CFRetained<CFRunLoopTimer>,
}

impl CheatSheetHoldTimer {
    /// Schedules a one-shot timer on the main run loop.
    ///
    /// # Safety
    ///
    /// `handler` must stay pinned and alive until this `CheatSheetHoldTimer` is
    /// dropped (which removes and invalidates the timer).
    unsafe fn schedule(delay: Duration, handler: NonNull<InputHandler>) -> Option<Self> {
        let main_loop = CFRunLoop::main()?;
        let mut context = CFRunLoopTimerContext {
            version: 0,
            info: handler.as_ptr().cast(),
            retain: None,
            release: None,
            copyDescription: None,
        };
        let fire_date = CFAbsoluteTimeGetCurrent() + delay.as_secs_f64();
        // SAFETY: `context` is copied by `CFRunLoopTimerCreate`, the caller keeps
        // `handler` pinned and alive until this `CheatSheetHoldTimer` drops, and
        // `InputHandler::cheat_sheet_hold_timer_callback` matches `CFRunLoopTimerCallBack`.
        let timer = unsafe {
            CFRunLoopTimer::new(
                None,
                fire_date,
                0.0,
                0,
                0,
                Some(InputHandler::cheat_sheet_hold_timer_callback),
                &raw mut context,
            )
        }?;
        // SAFETY: `kCFRunLoopCommonModes` is an immutable Core Foundation constant.
        CFRunLoop::add_timer(&main_loop, Some(&timer), unsafe { kCFRunLoopCommonModes });
        Some(Self { timer })
    }
}

impl Drop for CheatSheetHoldTimer {
    fn drop(&mut self) {
        if let Some(main_loop) = CFRunLoop::main() {
            // SAFETY: `kCFRunLoopCommonModes` is an immutable Core Foundation constant.
            CFRunLoop::remove_timer(&main_loop, Some(&self.timer), unsafe {
                kCFRunLoopCommonModes
            });
        }
        if self.timer.is_valid() {
            CFRunLoopTimer::invalidate(&self.timer);
        }
    }
}

/// Maps a native `CGEvent` timestamp (Mach ticks for physical HID devices or
/// nanoseconds for software-posted events, normalized via `slice_tap::made_at`)
/// directly onto Rust's monotonic `Instant` clock via `slice_tap::uptime()`.
/// That keeps event timestamps comparable with `Instant::now()` across threads
/// and preserves true inter-event intervals through delayed dispatch bursts.
/// Synthetic events with timestamp 0 fall back to `dispatch_now`.
#[must_use]
pub fn cg_event_timestamp_to_instant(cg_timestamp: u64, dispatch_now: Instant) -> Instant {
    if cg_timestamp == 0 {
        return dispatch_now;
    }
    event_timestamp_from_uptime(
        super::slice_tap::made_at(cg_timestamp),
        super::slice_tap::uptime(),
        dispatch_now,
    )
}

#[must_use]
pub fn event_timestamp_from_uptime(
    event_time: Duration,
    now_uptime: Duration,
    dispatch_now: Instant,
) -> Instant {
    dispatch_now
        .checked_sub(now_uptime.saturating_sub(event_time))
        .unwrap_or(dispatch_now)
}

fn read_motion_fields(event: &CGEvent) -> (objc2_core_foundation::CGPoint, i64, Instant) {
    let point = CGEvent::location(Some(event));
    let delta_y = CGEvent::integer_value_field(Some(event), CGEventField::MouseEventDeltaY);
    let timestamp = cg_event_timestamp_to_instant(CGEvent::timestamp(Some(event)), Instant::now());
    (point, delta_y, timestamp)
}

/// `InputHandler` manages low-level input events from macOS event taps.
/// It intercepts keyboard and mouse events, processes gestures, and dispatches them as higher-level `Event`s.
pub(super) struct InputHandler {
    /// The `EventSender` for dispatching input events.
    events: Option<EventSender>,
    /// The application `Config` for looking up keybindings.
    config: Config,
    slice_tap: SliceTap,
    /// Tracks finger motion since the last swipe sent to the ECS.
    swipe_accumulator: SwipeAccumulator<Retained<AnyObject>>,
    overview: OverviewTap,
    /// Tracks the fingers of the swipe that opens and closes the overview.
    overview_swipe: SwipeAccumulator<Retained<AnyObject>>,
    /// Tracks clean Control+Option holds for the shortcut cheat sheet.
    cheat_sheet_hold: CheatSheetHoldTracker,
    /// Active one-shot hold timer while waiting for the 500 ms hold delay.
    cheat_sheet_hold_timer: Option<CheatSheetHoldTimer>,
    /// Stable pointer to this pinned handler while taps are installed, shared
    /// with tap and one-shot timer callbacks.
    pinned_self: Option<NonNull<InputHandler>>,
    taps: Option<[EventTap; 2]>,
    /// Timestamp of the last swipe gesture event. Scroll wheel events
    /// are suppressed for a short window after this to prevent the OS from
    /// scrolling windows underneath (including momentum scroll after finger lift).
    last_swipe_time: Option<Instant>,
    /// Whether a macOS momentum coast started inside `VERTICAL_GESTURE_SCROLL_SUPPRESS`
    /// and should keep being dropped until `CG_MOMENTUM_PHASE_END`, a fresh user scroll,
    /// or `GESTURE_MOMENTUM_MAX_SUPPRESS`.
    suppressing_momentum: bool,
    last_window_scroll: Option<(Instant, Direction)>,
    invalid_device_size_warned: bool,
    trust: crate::manager::AccessibilityTrust,
    // Prevents from being Unpin automatically
    _pin: PhantomPinned,
}

pub(super) type PinnedInputHandler =
    ScopeGuard<Pin<Box<InputHandler>>, Box<dyn FnOnce(&mut Pin<Box<InputHandler>>)>>;

impl InputHandler {
    /// Creates a new `InputHandler` instance.
    ///
    /// # Arguments
    ///
    /// * `events` - An `EventSender` to send input-related events.
    /// * `config` - The `Config` object for looking up keybindings.
    /// * `trust` - Session-scoped Accessibility trust tracker.
    ///
    /// # Returns
    ///
    /// A new `InputHandler`.
    pub(super) fn new(
        events: EventSender,
        config: Config,
        trust: crate::manager::AccessibilityTrust,
    ) -> Self {
        InputHandler {
            events: Some(events),
            config,
            slice_tap: SliceTap::default(),
            swipe_accumulator: SwipeAccumulator::default(),
            overview: OverviewTap::default(),
            overview_swipe: SwipeAccumulator::default(),
            cheat_sheet_hold: CheatSheetHoldTracker::default(),
            cheat_sheet_hold_timer: None,
            pinned_self: None,
            taps: None,
            last_swipe_time: None,
            suppressing_momentum: false,
            last_window_scroll: None,
            invalid_device_size_warned: false,
            trust,
            _pin: PhantomPinned,
        }
    }

    /// Starts the input handler by creating and enabling its event taps. It also sets up a cleanup hook.
    ///
    /// # Returns
    ///
    /// `Ok(())` if the event tap is created and started successfully, otherwise `Err(Error)`.
    pub(super) fn start(self) -> Result<PinnedInputHandler> {
        let mut pinned = Box::pin(self);
        // Safety: the handler stays pinned in its Box for the life of the
        // daemon, so the pointer handed to the tap callback stays valid.
        unsafe { pinned.as_mut().get_unchecked_mut() }.install_tap()?;

        Ok(ScopeGuard::new(
            pinned,
            Box::new(|handler: &mut Pin<Box<Self>>| {
                info!("Unregistering event_handler");
                // Safety: as above. Tearing the tap down does not move it.
                unsafe { handler.as_mut().get_unchecked_mut() }.uninstall_tap();
            }),
        ))
    }

    /// Creates both event taps and wires their mach ports into the main run loop.
    ///
    /// The caller must keep `self` pinned: the tap callback holds a raw pointer
    /// back to this handler and dereferences it on every event.
    fn install_tap(&mut self) -> Result<()> {
        let main_loop = CFRunLoop::main().ok_or_else(|| {
            Error::PermissionDenied(format!("{}: Unable to get main run loop", function_name!()))
        })?;
        let hid_event_mask = (1 << CGEventType::MouseMoved.0)
            | (1 << CGEventType::LeftMouseDown.0)
            | (1 << CGEventType::LeftMouseUp.0)
            | (1 << CGEventType::LeftMouseDragged.0)
            | (1 << CGEventType::RightMouseDown.0)
            | (1 << CGEventType::RightMouseUp.0)
            | (1 << CGEventType::RightMouseDragged.0)
            | (1 << CGEventType::OtherMouseDown.0)
            | (1 << CGEventType::OtherMouseUp.0)
            | (1 << CGEventType::OtherMouseDragged.0)
            | (1 << CGEventType::ScrollWheel.0)
            | (1 << NSEventType::Gesture.0)
            | (1 << CGEventType::KeyDown.0)
            | (1 << CGEventType::FlagsChanged.0);

        let this = NonNull::from(&mut *self);
        // AppleScript posts keys after HID. Handled HID keys are swallowed,
        // so the session tap catches later input without dispatching them twice.
        // Safety: the caller keeps this handler pinned until both taps drop.
        let taps = unsafe {
            [
                EventTap::create(CGEventTapLocation::HIDEventTap, hid_event_mask, this)?,
                EventTap::create(
                    CGEventTapLocation::SessionEventTap,
                    1 << CGEventType::KeyDown.0,
                    this,
                )?,
            ]
        };

        self.pinned_self = Some(this);
        for tap in self.taps.insert(taps) {
            // SAFETY: `kCFRunLoopCommonModes` is an immutable Core Foundation constant.
            CFRunLoop::add_source(&main_loop, Some(&tap.source), unsafe {
                kCFRunLoopCommonModes
            });
        }
        Ok(())
    }

    fn reset_tap_state(&mut self) {
        self.slice_tap.reset();
        double_click_tap::reset();
        self.clear_swipe_on_tap_reset();
        self.overview = OverviewTap::default();
        self.overview_swipe = SwipeAccumulator::default();
        self.reset_cheat_sheet_hold();
    }

    fn uninstall_tap(&mut self) {
        self.reset_tap_state();
        self.taps = None;
        self.pinned_self = None;
    }

    unsafe extern "C-unwind" fn cheat_sheet_hold_timer_callback(
        timer: *mut CFRunLoopTimer,
        info: *mut c_void,
    ) {
        let Some(this) = NonNull::new(info).map(|this| {
            // SAFETY: `info` points to the pinned `InputHandler` passed to
            // `CheatSheetHoldTimer::schedule`, valid until `CheatSheetHoldTimer`
            // drops (which removes and invalidates the timer) and accessed
            // exclusively on the main run loop.
            unsafe { this.cast::<InputHandler>().as_mut() }
        }) else {
            error!("Zero passed to cheat sheet hold timer callback.");
            return;
        };
        this.on_cheat_sheet_hold_timer(timer);
    }

    fn on_cheat_sheet_hold_timer(&mut self, timer: *mut CFRunLoopTimer) {
        let matches_armed = self
            .cheat_sheet_hold_timer
            .as_ref()
            .is_some_and(|armed| std::ptr::eq(CFRetained::as_ptr(&armed.timer).as_ptr(), timer));
        if !matches_armed {
            return;
        }
        self.cheat_sheet_hold_timer = None;
        let live_mods = get_binding_modifiers(CGEventSource::flags_state(
            CGEventSourceStateID::HIDSystemState,
        ));
        let action = if CheatSheetHoldTracker::is_exact_ctrl_alt(live_mods) {
            self.cheat_sheet_hold.on_timer_fired()
        } else {
            self.cheat_sheet_hold.on_flags_changed(live_mods)
        };
        self.apply_cheat_sheet_hold_action(action);
    }

    fn arm_cheat_sheet_hold_timer(&mut self) {
        self.cheat_sheet_hold_timer = None;
        let Some(this) = self.pinned_self else {
            let _ = self.cheat_sheet_hold.on_reset();
            return;
        };
        // SAFETY: `this` is the pinned `InputHandler` installed in `install_tap`,
        // kept alive until `uninstall_tap` / `Drop` drops `self.cheat_sheet_hold_timer`.
        if let Some(timer) = unsafe { CheatSheetHoldTimer::schedule(CHEAT_SHEET_HOLD_DELAY, this) }
        {
            self.cheat_sheet_hold_timer = Some(timer);
        } else {
            warn!("unable to schedule cheat sheet hold timer");
            let _ = self.cheat_sheet_hold.on_reset();
        }
    }

    fn send_cheat_sheet_hold(&mut self, visible: bool, shift: bool, command: bool) {
        let Some(events) = &self.events else {
            return;
        };
        if let Err(err) = events.send(Event::CheatSheetHold {
            visible,
            shift,
            command,
        }) {
            error!("error sending cheat sheet hold event: {err}");
            self.events = None;
            self.cheat_sheet_hold_timer = None;
            let _ = self.cheat_sheet_hold.on_reset();
        }
    }

    fn apply_cheat_sheet_hold_action(&mut self, action: HoldAction) {
        match action {
            HoldAction::None => {}
            HoldAction::ArmTimer => self.arm_cheat_sheet_hold_timer(),
            HoldAction::CancelTimer => {
                self.cheat_sheet_hold_timer = None;
            }
            HoldAction::Emit {
                visible,
                shift,
                command,
            } => {
                self.send_cheat_sheet_hold(visible, shift, command);
            }
        }
    }

    fn handle_flags_changed(&mut self, flags: CGEventFlags) {
        if self.events.is_none() {
            self.reset_cheat_sheet_hold();
            return;
        }
        let action = self
            .cheat_sheet_hold
            .on_flags_changed(get_binding_modifiers(flags));
        self.apply_cheat_sheet_hold_action(action);
    }

    fn interrupt_cheat_sheet_hold(&mut self, flags: CGEventFlags) {
        let action = self
            .cheat_sheet_hold
            .on_interrupt(get_binding_modifiers(flags));
        self.apply_cheat_sheet_hold_action(action);
    }

    fn handle_key_down(&mut self, event: &CGEvent, flags: CGEventFlags) -> bool {
        self.interrupt_cheat_sheet_hold(flags);
        let keycode = CGEvent::integer_value_field(Some(event), CGEventField::KeyboardEventKeycode);
        let repeat =
            CGEvent::integer_value_field(Some(event), CGEventField::KeyboardEventAutorepeat) != 0;
        match self
            .overview
            .key(keycode, get_binding_modifiers(flags), repeat)
        {
            OverviewVerdict::Ignore => self.handle_keypress(keycode, flags, repeat),
            OverviewVerdict::Pass => false,
            OverviewVerdict::Swallow => true,
            OverviewVerdict::Send(input) => self.send_overview(input),
            OverviewVerdict::Shortcut { system } => {
                self.handle_keypress(keycode, flags, repeat) || !system
            }
        }
    }

    /// Hands the overview `input`, which its event always goes to.
    fn send_overview(&self, input: crate::ecs::overview::Input) -> bool {
        if let Some(events) = &self.events
            && let Err(err) = events.send(Event::Overview(input))
        {
            error!("error sending overview input: {err}");
        }
        true
    }

    fn overview_swipe_fingers(&self) -> Option<usize> {
        self.config
            .overview_swipe_fingers()
            .filter(|fingers| *fingers >= GESTURE_MINIMAL_FINGERS)
    }

    /// Follows the swipe that opens and closes the overview. Returns true to
    /// keep the event from macOS and the apps, once the swipe is one.
    fn handle_overview_swipe(&mut self, event: &CGEvent) -> bool {
        let Some(fingers) = self.overview_swipe_fingers() else {
            self.overview_swipe = SwipeAccumulator::default();
            return false;
        };
        let now = Instant::now();
        objc2::rc::autoreleasepool(|_| {
            let Some(event) = NSEvent::eventWithCGEvent(event)
                .filter(|event| event.r#type() == NSEventType::Gesture)
            else {
                return false;
            };
            if event
                .phase()
                .intersects(NSEventPhase::Ended | NSEventPhase::Cancelled)
            {
                self.overview_swipe.end(now);
                return false;
            }
            let touches = Touch::sample(&event.allTouches());
            // As in `handle_swipe`, no touches at all is a phase event between
            // two samples and not a lift.
            if touches.raw_count == 0 {
                return self.overview_swipe.is_active_along(SwipeAxis::Vertical);
            }
            let ours = self.overview_swipe.is_active_along(SwipeAxis::Vertical);
            if touches.active.len() < fingers {
                self.overview_swipe.end(now);
                return ours && touches.any_lifted;
            }
            let samples = touches.active.into_iter().map(SwipeSample::from).collect();
            let outcome = self
                .overview_swipe
                .sample(samples, fingers, true, now, same_touch);
            if let Some(input) = self.overview.swiped(&outcome, fingers) {
                self.send_overview(input);
            }
            self.overview_swipe.is_active_along(SwipeAxis::Vertical)
        })
    }

    fn reset_cheat_sheet_hold(&mut self) {
        self.cheat_sheet_hold_timer = None;
        let action = self.cheat_sheet_hold.on_reset();
        self.apply_cheat_sheet_hold_action(action);
    }

    /// Releases the event taps without sending another exit event, used when
    /// the main loop is already exiting (for example after trust revocation).
    pub(super) fn disable_taps(&mut self) {
        self.uninstall_tap();
        self.events = None;
    }

    /// Releases the event taps immediately and asks the daemon to exit once
    /// Accessibility permission is no longer granted. Called outside the tap
    /// callback (from `ensure_tap_alive`), where dropping the ports is safe.
    fn revoke_taps_and_exit(&mut self) {
        self.trust.mark_api_disabled();
        self.uninstall_tap();
        if let Some(events) = self.events.take() {
            warn!("Accessibility permission revoked; releasing input taps and exiting");
            let _ = events.send(Event::Exit);
        }
    }

    /// Disables the event taps from inside the tap callback without destroying
    /// the run-loop source or mach port while the callback is still on the
    /// stack, then wakes the main loop to finish tearing them down and exit.
    fn disable_taps_in_callback_and_exit(&mut self) {
        self.trust.mark_api_disabled();
        self.reset_tap_state();
        for tap in self.taps.iter().flatten() {
            if tap.port.is_valid() {
                CGEvent::tap_enable(&tap.port, false);
            }
        }
        if let Some(events) = self.events.take() {
            warn!("Accessibility permission revoked; disabling input taps and exiting");
            let _ = events.send(Event::Exit);
        }
    }

    /// Verifies the tap still delivers events, and revives it when it does not.
    ///
    /// macOS can invalidate the tap's mach port across a sleep cycle without
    /// ever delivering `TapDisabled` to the callback. No further event then
    /// reaches the callback, so the re-arm branch there can never fire and the
    /// tap stays dead until the daemon restarts. Re-enabling an invalid port is
    /// a no-op, so that case needs a full rebuild.
    pub(super) fn ensure_tap_alive(&mut self) -> TapHealth {
        if self.trust.is_revoked() {
            self.revoke_taps_and_exit();
            return TapHealth::PermissionRevoked;
        }
        let Some(taps) = self
            .taps
            .as_ref()
            .filter(|taps| taps.iter().all(|tap| tap.port.is_valid()))
        else {
            return self.rebuild_tap();
        };

        if taps.iter().all(|tap| CGEvent::tap_is_enabled(&tap.port)) {
            return TapHealth::Healthy;
        }

        for tap in taps {
            if !CGEvent::tap_is_enabled(&tap.port) {
                CGEvent::tap_enable(&tap.port, true);
            }
        }
        let reenabled = taps.iter().all(|tap| CGEvent::tap_is_enabled(&tap.port));
        self.reset_tap_state();
        if reenabled {
            warn!("event tap was disabled, re-enabled it");
            TapHealth::Reenabled
        } else {
            self.rebuild_tap()
        }
    }

    fn rebuild_tap(&mut self) -> TapHealth {
        self.uninstall_tap();
        match self.install_tap() {
            Ok(()) => {
                warn!("event tap was unusable, rebuilt it");
                TapHealth::Rebuilt
            }
            Err(err) => {
                error!("unable to rebuild event tap: {err}");
                TapHealth::Failed
            }
        }
    }

    extern "C-unwind" fn callback(
        _: CGEventTapProxy,
        event_type: CGEventType,
        mut event_ref: NonNull<CGEvent>,
        this: *mut c_void,
    ) -> *mut CGEvent {
        if let Some(this) = NonNull::new(this).map(|this| {
            // SAFETY: `this` points to the pinned `InputHandler` passed to `CGEvent::tap_create`,
            // valid until both taps drop and accessed exclusively on the main run loop.
            unsafe { this.cast::<InputHandler>().as_mut() }
        }) {
            // SAFETY: Core Graphics passes a valid `CGEvent` for the duration of the callback,
            // and no mutable reference to `event_ref` exists during `input_handler`.
            let intercept = this.input_handler(event_type, unsafe { event_ref.as_ref() });
            if intercept {
                return null_mut();
            }
        } else {
            error!("Zero passed to Event Handler.");
        }
        // SAFETY: Core Graphics passes a valid `CGEvent` for the duration of the callback,
        // and the shared borrow above has ended before returning the event pointer.
        unsafe { event_ref.as_mut() }
    }

    fn rearm_taps(&mut self) {
        if self.trust.is_revoked() {
            self.disable_taps_in_callback_and_exit();
            return;
        }
        warn!("Tap Disabled, re-enabling");
        self.reset_tap_state();
        for tap in self.taps.iter().flatten() {
            if tap.port.is_valid() {
                CGEvent::tap_enable(&tap.port, true);
            }
        }
    }

    fn handle_slice_tap(&mut self, mouse: Mouse, event: &CGEvent) -> Option<bool> {
        slice_tap::apply_cancellations(&mut self.slice_tap);
        let pointer = Pointer::read(mouse, event);
        match self.slice_tap.handle(&pointer) {
            Verdict::Pass => None,
            Verdict::Quiet => Some(false),
            Verdict::Swallow => Some(true),
            Verdict::Move(to) => {
                CGEvent::set_location(Some(event), to);
                None
            }
            Verdict::Hold(press) => {
                if let Some(events) = &self.events
                    && let Err(err) = events.send(Event::SlicePress { press })
                {
                    error!("error sending event: {err}");
                    self.events = None;
                }
                Some(true)
            }
            Verdict::PassAndRelease { id, button } => {
                slice_tap::post(id, button, false, pointer.point, pointer.flags);
                None
            }
        }
    }

    /// Handles various input events received from the `CGEventTap` callback. It sends corresponding `Event`s.
    ///
    /// # Arguments
    ///
    /// * `event_type` - The `CGEventType` of the event.
    /// * `event` - A reference to the `CGEvent`.
    ///
    /// # Returns
    ///
    /// `true` if the event should be intercepted (not passed further), `false` otherwise.
    fn input_handler(&mut self, event_type: CGEventType, event: &CGEvent) -> bool {
        // Re-arm before any early return can swallow it. This is the only
        // notice macOS gives that it switched the tap off, and dropping it
        // leaves paneru deaf for the rest of the process lifetime.
        if matches!(
            event_type,
            CGEventType::TapDisabledByTimeout | CGEventType::TapDisabledByUserInput
        ) {
            self.rearm_taps();
            return false;
        }

        if event_type == CGEventType::FlagsChanged {
            self.handle_flags_changed(CGEvent::flags(Some(event)));
            return false;
        }

        match self.overview.pointer(event_type, event) {
            OverviewVerdict::Swallow => return true,
            OverviewVerdict::Pass => return false,
            OverviewVerdict::Send(input) => return self.send_overview(input),
            OverviewVerdict::Ignore | OverviewVerdict::Shortcut { .. } => {}
        }

        if self.handle_other_mouse(event_type, event) {
            return false;
        }

        if double_click_tap::is_replayed(event) {
            return false;
        }

        let flags = CGEvent::flags(Some(event));
        if should_interrupt_hold_on_pointer(event_type, event) {
            self.interrupt_cheat_sheet_hold(flags);
        }

        if let Some(mouse) = Mouse::of(event_type)
            && let Some(intercept) = self.handle_slice_tap(mouse, event)
        {
            return intercept;
        }
        let Some(events) = &self.events else {
            return false;
        };

        let hold = match double_click_tap::intercept(event_type, event) {
            double_click_tap::TapAction::Pass => None,
            double_click_tap::TapAction::PassQuiet => return false,
            double_click_tap::TapAction::SwallowQuiet => return true,
            double_click_tap::TapAction::HoldForEngine(token) => Some(token),
        };

        let modifiers = get_modifiers(flags);

        let result = match event_type {
            CGEventType::LeftMouseDown | CGEventType::RightMouseDown => {
                let point = CGEvent::location(Some(event));
                let button = mouse_button(event_type);
                let window_id = CGEvent::integer_value_field(
                    Some(event),
                    CGEventField::MouseEventWindowUnderMousePointer,
                );
                events.send(Event::MouseDown {
                    point,
                    modifiers,
                    button,
                    window_id: WinID::try_from(window_id).ok().filter(|id| *id != 0),
                    clicks: CGEvent::integer_value_field(
                        Some(event),
                        CGEventField::MouseEventClickState,
                    ),
                    hold,
                })
            }
            CGEventType::LeftMouseUp | CGEventType::RightMouseUp => events.send(Event::MouseUp {
                point: CGEvent::location(Some(event)),
                modifiers,
                button: mouse_button(event_type),
            }),
            CGEventType::LeftMouseDragged | CGEventType::RightMouseDragged => {
                let (point, delta_y, timestamp) = read_motion_fields(event);
                events.send(Event::MouseDragged {
                    point,
                    delta_y,
                    timestamp,
                    modifiers,
                    button: mouse_button(event_type),
                })
            }
            CGEventType::MouseMoved => {
                let (point, delta_y, timestamp) = read_motion_fields(event);
                events.send(Event::MouseMoved {
                    point,
                    delta_y,
                    timestamp,
                    modifiers,
                })
            }
            // KeyDown, ScrollWheel, and swipe return their own intercept flag directly.
            CGEventType::KeyDown => return self.handle_key_down(event, flags),
            CGEventType::ScrollWheel => return self.handle_scroll_wheel(event),
            _ => return self.handle_overview_swipe(event) || self.handle_swipe(event, flags),
        };
        if let Err(err) = result {
            error!("error sending event: {err}");
            // The socket is dead, so no use trying to send to it.
            // Trigger cleanup destructor, unregistering the handler.
            self.events = None;
            self.reset_cheat_sheet_hold();
        }
        // Intercept only when the title-bar double-click gate is holding this
        // press for `maximize::double_click_toggle`; otherwise fall through.
        hold.is_some()
    }

    fn handle_other_mouse(&mut self, event_type: CGEventType, event: &CGEvent) -> bool {
        match event_type {
            CGEventType::OtherMouseDown => {
                self.interrupt_cheat_sheet_hold(CGEvent::flags(Some(event)));
                true
            }
            CGEventType::OtherMouseDragged | CGEventType::OtherMouseUp => true,
            _ => false,
        }
    }

    fn configured_swipe_fingers(&self) -> Option<usize> {
        self.config
            .swipe_gesture_fingers()
            .filter(|fingers| *fingers >= GESTURE_MINIMAL_FINGERS)
    }

    fn cancel_disabled_swipe(&mut self, now: Instant) {
        if self.swipe_accumulator.end(now) {
            self.send_touchpad_up();
        }
        self.swipe_accumulator.clear_retouch();
        self.last_swipe_time = None;
        self.suppressing_momentum = false;
    }

    fn clear_swipe_on_tap_reset(&mut self) {
        if self.swipe_accumulator.end(Instant::now()) {
            self.send_touchpad_up();
        }
        self.swipe_accumulator.clear_retouch();
        self.suppressing_momentum = false;
    }

    fn ensure_active_swipe_compatible(&mut self, now: Instant) {
        let Some(configured_fingers) = self.configured_swipe_fingers() else {
            self.cancel_disabled_swipe(now);
            return;
        };
        if !self
            .swipe_accumulator
            .is_active_compatible(configured_fingers, self.config.swipe_vertical())
        {
            self.cancel_disabled_swipe(now);
        }
    }

    /// Use the configured modifier to scroll the strip or select an adjacent window.
    fn handle_scroll_wheel(&mut self, event: &CGEvent) -> bool {
        let now = Instant::now();
        self.ensure_active_swipe_compatible(now);

        let is_continuous =
            CGEvent::integer_value_field(Some(event), CGEventField::ScrollWheelEventIsContinuous)
                != 0;
        let scroll_phase =
            CGEvent::integer_value_field(Some(event), CGEventField::ScrollWheelEventScrollPhase);
        let momentum_phase =
            CGEvent::integer_value_field(Some(event), CGEventField::ScrollWheelEventMomentumPhase);

        if should_suppress_scroll_wheel(
            self.swipe_accumulator.is_active(),
            &mut self.last_swipe_time,
            &mut self.suppressing_momentum,
            is_continuous,
            scroll_phase,
            momentum_phase,
            now,
        ) {
            return true;
        }

        let flags = CGEvent::flags(Some(event));
        let modifiers = get_binding_modifiers(flags);

        let target_modifier = self.config.swipe_scroll_modifier();
        let vertical_mod = self.config.swipe_scroll_vertical_modifier();

        // Check the combined modifier (base + vertical) first, then fall back to
        // base-only. matches() rejects extra modifier groups, so cmd+shift held
        // would fail a cmd-only check. We need to accept both.
        let base_match = target_modifier.matches(modifiers);
        let combined_match =
            vertical_mod.is_some_and(|vm| (target_modifier | vm).matches(modifiers));
        if !combined_match && !base_match {
            return false;
        }

        if let Some(events) = &self.events {
            let h_delta = CGEvent::double_value_field(
                Some(event),
                CGEventField::ScrollWheelEventFixedPtDeltaAxis2,
            );
            let v_delta = CGEvent::double_value_field(
                Some(event),
                CGEventField::ScrollWheelEventFixedPtDeltaAxis1,
            );

            // Vertical workspace switching when vertical modifier is also held.
            // Don't set last_vertical_gesture here: the suppress timer is for
            // trackpad momentum scroll, not discrete wheel ticks.
            if combined_match && v_delta.abs() > 0.001 {
                _ = events.send(Event::VerticalScrollTick { delta: v_delta });
                return true;
            }

            // Normalize macOS scroll deltas into Paneru's horizontal gesture sign
            // convention (positive = fingers left / forward) so modifier+scroll
            // matches multi-finger swipes under the shared `direction` setting.
            let inverted = !is_continuous
                || h_delta.abs() <= 0.001
                || objc2::rc::autoreleasepool(|_| {
                    NSEvent::eventWithCGEvent(event)
                        .is_none_or(|ns_event| ns_event.isDirectionInvertedFromDevice())
                });
            let delta = horizontal_scroll_delta(h_delta, v_delta, is_continuous, inverted);

            if delta.abs() > 0.001 {
                if self.config.swipe_scroll_window_step() {
                    let direction = scroll_step_direction(&self.config, delta);
                    let momentum = CGEvent::integer_value_field(
                        Some(event),
                        CGEventField::ScrollWheelEventMomentumPhase,
                    );
                    if accept_window_scroll(
                        &mut self.last_window_scroll,
                        &direction,
                        momentum != 0,
                        Instant::now(),
                    ) {
                        _ = events.send(Event::Command {
                            command: Command::Window(Operation::Focus(direction)),
                        });
                    }
                } else {
                    _ = events.send(Event::Scroll { delta });
                }
                return true; // Intercept: don't let the window scroll
            }
        }
        false
    }

    fn send_touchpad_down(&self) {
        if let Some(events) = &self.events {
            _ = events.send(Event::TouchpadDown);
        }
    }

    fn send_touchpad_up(&self) {
        if let Some(events) = &self.events {
            _ = events.send(Event::TouchpadUp);
        }
    }

    fn finish_active_swipe(&mut self, now: Instant) -> bool {
        let was_active = self.swipe_accumulator.end(now);
        if was_active {
            self.send_touchpad_up();
            self.last_swipe_time = Some(now);
        }
        was_active
    }

    /// Handles swipe gesture events. Routes to horizontal `Swipe` or vertical
    /// `VerticalSwipe` based on coordinated multi-finger arming. Returns true
    /// to intercept the event once the gesture has committed.
    fn handle_swipe(&mut self, event: &CGEvent, flags: CGEventFlags) -> bool {
        const NS_EVENT_PHASE_ENDED: usize = 1 << 3; // 8
        const NS_EVENT_PHASE_CANCELLED: usize = 1 << 4; // 16

        let now = Instant::now();
        let fingers = self.configured_swipe_fingers();
        let Some(configured_fingers) = fingers.filter(|_| !overview::is_open()) else {
            // No valid gesture is configured, or the overview covers the
            // strip, so cancel any stale active swipe and leave native macOS
            // gestures alone.
            self.cancel_disabled_swipe(now);
            return false;
        };
        if !self
            .swipe_accumulator
            .is_active_compatible(configured_fingers, self.config.swipe_vertical())
        {
            self.cancel_disabled_swipe(now);
        }

        objc2::rc::autoreleasepool(|_| {
            let Some(ns_event) = NSEvent::eventWithCGEvent(event) else {
                error!("{}: Unable to convert CGEvent to NSEvent", function_name!());
                return false;
            };
            if ns_event.r#type() != NSEventType::Gesture {
                return false;
            }

            // Fingers lifted off touchpad or gesture cancelled.
            let phase = ns_event.phase();
            let cancelled = phase.0 & NS_EVENT_PHASE_CANCELLED != 0;
            if cancelled || phase.0 & NS_EVENT_PHASE_ENDED != 0 {
                self.finish_active_swipe(now);
                if cancelled {
                    self.swipe_accumulator.clear_retouch();
                }
                self.invalid_device_size_warned = false;
                return false;
            }

            let touch_batch = Touch::sample(&ns_event.allTouches());
            // AppKit interleaves phase events with an empty raw touch set
            // between usable samples. They do not mean the fingers lifted;
            // swallow them while a swipe is active so macOS does not see
            // stray gesture phases mid-swipe. A non-empty raw set whose
            // contacts all filtered out (resting or ended) is NOT an empty
            // intermediate frame and must end the swipe.
            if touch_batch.raw_count == 0 {
                return self.swipe_accumulator.is_active();
            }

            if touch_batch.active.len() < configured_fingers {
                let was_active = self.finish_active_swipe(now);
                return was_active && touch_batch.any_lifted;
            }

            // Interrupt only for configured multi-finger gestures; two-finger
            // scrolls are already covered by `ScrollWheel`, and a single
            // resting/moving finger must not cancel a Control+Option hold.
            self.interrupt_cheat_sheet_hold(flags);

            let any_began = touch_batch.active.iter().any(|finger| finger.began);
            let any_lifted = touch_batch.any_lifted;
            let samples = touch_batch
                .active
                .into_iter()
                .map(SwipeSample::from)
                .collect();

            if !self.swipe_accumulator.is_active() && any_began {
                self.invalid_device_size_warned = false;
                let outcome =
                    if self
                        .swipe_accumulator
                        .begin_or_retouch(samples, configured_fingers, now)
                    {
                        SwipeSampleOutcome::Resumed
                    } else {
                        SwipeSampleOutcome::Pending
                    };
                return self.dispatch_swipe_outcome(
                    outcome,
                    configured_fingers,
                    self.config.swipe_vertical(),
                    any_lifted,
                    now,
                );
            }

            let vertical_enabled = self.config.swipe_vertical();
            let outcome = self.swipe_accumulator.sample(
                samples,
                configured_fingers,
                vertical_enabled,
                now,
                same_touch,
            );
            self.dispatch_swipe_outcome(
                outcome,
                configured_fingers,
                vertical_enabled,
                any_lifted,
                now,
            )
        })
    }

    fn dispatch_swipe_outcome(
        &mut self,
        outcome: SwipeSampleOutcome,
        configured_fingers: usize,
        vertical_enabled: bool,
        any_lifted: bool,
        now: Instant,
    ) -> bool {
        match outcome {
            SwipeSampleOutcome::Resumed => {
                self.suppressing_momentum = false;
                self.send_touchpad_down();
                true
            }
            SwipeSampleOutcome::Movement {
                movement: SwipeMovement::Horizontal { delta, distance_cm },
                just_committed,
            } => {
                if just_committed {
                    self.suppressing_momentum = false;
                    self.send_touchpad_down();
                }
                if distance_cm.is_none() && !self.invalid_device_size_warned {
                    warn!("trackpad did not provide a valid device size for paging");
                    self.invalid_device_size_warned = true;
                }
                if let Some(events) = &self.events {
                    let _ = events.send(Event::Swipe {
                        delta,
                        fingers: configured_fingers,
                        distance_cm: distance_cm.unwrap_or(0.0),
                    });
                    self.last_swipe_time = Some(now);
                }
                true
            }
            SwipeSampleOutcome::Movement {
                movement: SwipeMovement::Vertical(delta),
                just_committed,
            } if vertical_enabled => {
                if just_committed {
                    self.suppressing_momentum = false;
                    self.send_touchpad_down();
                }
                if let Some(events) = &self.events {
                    let _ = events.send(Event::VerticalSwipe {
                        delta,
                        fingers: configured_fingers,
                    });
                    self.last_swipe_time = Some(now);
                }
                true
            }
            SwipeSampleOutcome::Ended => {
                self.send_touchpad_up();
                self.last_swipe_time = Some(now);
                any_lifted
            }
            SwipeSampleOutcome::Movement {
                movement: SwipeMovement::Vertical(_),
                ..
            }
            | SwipeSampleOutcome::Rejected => false,
            SwipeSampleOutcome::Pending => self.swipe_accumulator.is_active(),
        }
    }

    /// Handles key press events. It determines the modifier mask and attempts to find a matching keybinding in the configuration.
    /// If a binding is found, it sends a `Command` event and intercepts the key press.
    ///
    /// # Arguments
    ///
    /// * `keycode` - The key code of the pressed key.
    /// * `eventflags` - The `CGEventFlags` representing active modifiers.
    /// * `repeat` - Whether macOS sent the press as a key auto-repeat.
    ///
    /// # Returns
    ///
    /// `true` if the key press was handled and should be intercepted, `false` otherwise.
    fn handle_keypress(&self, keycode: i64, eventflags: CGEventFlags, repeat: bool) -> bool {
        let Some(events) = &self.events else {
            return false;
        };

        let mask = get_binding_modifiers(eventflags);

        // On a native fullscreen space, keybindings are still intercepted so
        // that paneru can actively switch back to the previous workspace.
        // Non-paneru keys pass through naturally (find_keybind returns None).

        let keycode = keycode.try_into().ok();
        keycode
            .and_then(|keycode| {
                let passthrough = FOCUSED_PASSTHROUGH.load();
                if passthrough
                    .iter()
                    .any(|(c, m)| *c == keycode && m.matches(mask))
                {
                    return None;
                }
                // Lua-registered binds take precedence over the TOML config.
                #[cfg(feature = "lua")]
                {
                    let lua_binds = LUA_KEYBINDS.load();
                    if let Some((_, _, id)) = lua_binds
                        .iter()
                        .find(|(c, m, _)| *c == keycode && m.matches(mask))
                    {
                        return Some(Command::Lua(*id));
                    }
                }
                self.config.find_keybind(keycode, mask)
            })
            .and_then(|command| {
                if repeat
                    && matches!(
                        command,
                        Command::Overview
                            | Command::Window(
                                Operation::FocusPrevious
                                    | Operation::FocusBack
                                    | Operation::FocusForward
                            )
                    )
                {
                    return Some(());
                }
                events
                    .send(Event::Command {
                        command: command.for_keypress(repeat),
                    })
                    .inspect_err(|err| error!("Error sending command: {err}"))
                    .ok()
            })
            .is_some()
    }
}

/// Whether two touches are the same finger.
fn same_touch(previous: &Retained<AnyObject>, current: &Retained<AnyObject>) -> bool {
    // SAFETY: NSTouch identities conform to NSObject and answer isEqual:.
    unsafe { msg_send![&**previous, isEqual: &**current] }
}

/// Whether a pointer or scroll event should interrupt an active Control+Option
/// hold. Coasting momentum scroll ticks (`momentum_phase != 0`) and synthetic
/// slice-tap replays are excluded so inertia after a scroll does not cancel a
/// fresh hold.
fn should_interrupt_hold_on_pointer(event_type: CGEventType, event: &CGEvent) -> bool {
    match event_type {
        CGEventType::LeftMouseDown | CGEventType::RightMouseDown => !slice_tap::is_posted(event),
        CGEventType::ScrollWheel => {
            !slice_tap::is_posted(event)
                && CGEvent::integer_value_field(
                    Some(event),
                    CGEventField::ScrollWheelEventMomentumPhase,
                ) == 0
        }
        _ => false,
    }
}

/// Decides whether to suppress a `ScrollWheel` event while or after a strip
/// swipe is active. Discrete mouse wheels always pass through; trackpad
/// momentum tails are suppressed for `VERTICAL_GESTURE_SCROLL_SUPPRESS` unless
/// a fresh non-momentum scroll sequence (`Began` / `MayBegin`) starts after
/// `POST_SWIPE_SCROLL_GRACE`; and non-momentum `Changed` events pass after
/// grace while preserving momentum suppression for the prior swipe.
fn should_suppress_scroll_wheel(
    swipe_active: bool,
    last_swipe_time: &mut Option<Instant>,
    suppressing_momentum: &mut bool,
    is_continuous: bool,
    scroll_phase: i64,
    momentum_phase: i64,
    now: Instant,
) -> bool {
    if !is_continuous {
        return false;
    }
    if swipe_active {
        *suppressing_momentum = false;
        return true;
    }
    let Some(last) = *last_swipe_time else {
        *suppressing_momentum = false;
        return false;
    };
    let elapsed = now.saturating_duration_since(last);
    if elapsed >= VERTICAL_GESTURE_SCROLL_SUPPRESS {
        if *suppressing_momentum
            && elapsed < GESTURE_MOMENTUM_MAX_SUPPRESS
            && scroll_phase == 0
            && momentum_phase != 0
        {
            if momentum_phase == CG_MOMENTUM_PHASE_END {
                *suppressing_momentum = false;
                *last_swipe_time = None;
            }
            return true;
        }
        *suppressing_momentum = false;
        *last_swipe_time = None;
        return false;
    }
    if momentum_phase != 0 {
        *suppressing_momentum = momentum_phase != CG_MOMENTUM_PHASE_END;
        return true;
    }
    if elapsed < POST_SWIPE_SCROLL_GRACE {
        return true;
    }
    if scroll_phase == CG_SCROLL_PHASE_BEGAN || scroll_phase == CG_SCROLL_PHASE_MAY_BEGIN {
        *last_swipe_time = None;
        *suppressing_momentum = false;
    }
    false
}

// Automation and remote input can send group flags without left or right flags.
// Use the group only when the event does not specify a side.
fn get_binding_modifiers(eventflags: CGEventFlags) -> Modifiers {
    const GROUP_FLAGS: [(Modifiers, u64); 4] = [
        (Modifiers::ALT, CGEventFlags::MaskAlternate.0),
        (Modifiers::SHIFT, CGEventFlags::MaskShift.0),
        (Modifiers::CMD, CGEventFlags::MaskCommand.0),
        (Modifiers::CTRL, CGEventFlags::MaskControl.0),
    ];

    GROUP_FLAGS
        .iter()
        .fold(get_modifiers(eventflags), |modifiers, (group, flag)| {
            if !modifiers.intersects(*group) && eventflags.0 & flag != 0 {
                modifiers | *group
            } else {
                modifiers
            }
        })
}

/// The button behind a mouse press, release, or drag event type.
fn mouse_button(event_type: CGEventType) -> MouseButton {
    match event_type {
        CGEventType::RightMouseDown
        | CGEventType::RightMouseUp
        | CGEventType::RightMouseDragged => MouseButton::Right,
        _ => MouseButton::Left,
    }
}

fn get_modifiers(eventflags: CGEventFlags) -> Modifiers {
    const MODIFIER_MASKS: [(Modifiers, u64); 8] = [
        (Modifiers::LALT, 0x0000_0020),
        (Modifiers::RALT, 0x0000_0040),
        (Modifiers::LSHIFT, 0x0000_0002),
        (Modifiers::RSHIFT, 0x0000_0004),
        (Modifiers::LCMD, 0x0000_0008),
        (Modifiers::RCMD, 0x0000_0010),
        (Modifiers::LCTRL, 0x0000_0001),
        (Modifiers::RCTRL, 0x0000_2000),
    ];

    // Fn key should be checked for separately, because pressing
    // some keys (i.e. leftarrow) seems to inadvertently toggling it.
    if eventflags.0 == NX_DEVICEFNKEYMASK {
        tracing::debug!("event flags {:#x}", eventflags.0);
        return Modifiers::FN;
    }

    MODIFIER_MASKS
        .iter()
        .fold(Modifiers::empty(), |modifiers, (modifier, mask)| {
            if eventflags.0 & mask != 0 {
                modifiers | *modifier
            } else {
                modifiers
            }
        })
}

/// Converts macOS `CGEvent` scroll-wheel deltas into Paneru's horizontal
/// gesture sign convention (matching [`SwipeAccumulator`]: positive = fingers
/// moving left / advancing forward through the strip, negative = right).
///
/// For continuous trackpad horizontal scrolls, macOS already applies its system
/// "Natural scrolling" inversion (`isDirectionInvertedFromDevice`). Undoing
/// that inversion recovers physical finger direction so two-finger
/// modifier-scroll and multi-finger `NSTouch` swipes always agree under
/// Paneru's single `direction = "Natural" | "Reversed"` setting.
/// For discrete wheels and vertical-wheel fallback, macOS reports negative
/// deltas for forward motion (right / down), so negating aligns them too.
fn horizontal_scroll_delta(h_delta: f64, v_delta: f64, continuous: bool, inverted: bool) -> f64 {
    if h_delta.abs() > 0.001 {
        if continuous && !inverted {
            h_delta
        } else {
            -h_delta
        }
    } else if v_delta.abs() > 0.001 {
        -v_delta
    } else {
        0.0
    }
}

fn scroll_step_direction(config: &Config, delta: f64) -> Direction {
    focus_direction(config.swipe_gesture_direction(), delta)
}

fn accept_window_scroll(
    last: &mut Option<(Instant, Direction)>,
    direction: &Direction,
    momentum: bool,
    now: Instant,
) -> bool {
    if momentum
        || last.as_ref().is_some_and(|(time, previous)| {
            previous == direction && now.duration_since(*time) < WINDOW_SCROLL_INTERVAL
        })
    {
        return false;
    }
    *last = Some((now, direction.clone()));
    true
}
