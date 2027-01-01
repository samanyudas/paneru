//! A small, nearly invisible window of the engine, which takes a display from a
//! full-screen Space to another one: macOS shows the Space of the window that
//! gets the keyboard. An empty desktop has no window of its own for that.
//!
//! macOS switches only for a window that it manages, with a title bar and an
//! alpha above zero.

use bevy::math::{IRect, IVec2};
use objc2::rc::Retained;
use objc2::{MainThreadMarker, MainThreadOnly as _};
use objc2_app_kit::{
    NSApplicationActivationOptions, NSBackingStoreType, NSRunningApplication, NSWindow,
    NSWindowAnimationBehavior, NSWindowCollectionBehavior, NSWindowStyleMask,
};
use std::cell::RefCell;

use super::move_to_space;
use crate::errors::{Error, Result};
use crate::platform::cocoa_ui::cocoa_frame;
use crate::platform::{WinID, WorkspaceId};

thread_local! {
    /// The window while a switch is under way. Main thread only.
    static HOP: RefCell<Option<Retained<NSWindow>>> = const { RefCell::new(None) };
}

/// Brings `app` to the front, also from a full-screen Space, where macOS
/// ignores the newer, cooperative activation.
pub(super) fn activate(app: &NSRunningApplication) {
    #[expect(
        deprecated,
        reason = "the replacement does not switch away from a full-screen Space"
    )]
    app.activateWithOptions(NSApplicationActivationOptions::ActivateIgnoringOtherApps);
}

/// Asks macOS to show `space` on the display with `bounds`.
pub(super) fn open(space: WorkspaceId, bounds: IRect) -> Result<()> {
    let mtm = MainThreadMarker::new()
        .ok_or_else(|| Error::InvalidInput("not on the main thread".to_string()))?;
    close();
    let corner = bounds.min + IVec2::new(20, 40);
    let frame = cocoa_frame(mtm, IRect::from_corners(corner, corner + IVec2::splat(40)));
    // SAFETY: `NSWindow::alloc` gives a new window for this designated
    // initializer, on the main thread as `mtm` shows.
    let window = unsafe {
        NSWindow::initWithContentRect_styleMask_backing_defer(
            NSWindow::alloc(mtm),
            frame,
            NSWindowStyleMask::Titled,
            NSBackingStoreType::Buffered,
            false,
        )
    };
    // SAFETY: `window` is retained, so closing it must not release it as well.
    unsafe { window.setReleasedWhenClosed(false) };
    window.setAlphaValue(0.01);
    window.setHasShadow(false);
    window.setHidesOnDeactivate(false);
    window.setAnimationBehavior(NSWindowAnimationBehavior::None);
    window.setCollectionBehavior(
        NSWindowCollectionBehavior::Managed | NSWindowCollectionBehavior::FullScreenNone,
    );
    window.orderFrontRegardless();
    let moved = WinID::try_from(window.windowNumber()).is_ok_and(|id| move_to_space(id, space));
    if !moved {
        window.orderOut(None);
        return Err(Error::NotFound(format!(
            "no window can go to Space {space}"
        )));
    }
    activate(&NSRunningApplication::currentApplication());
    window.makeKeyAndOrderFront(None);
    HOP.with_borrow_mut(|hop| *hop = Some(window));
    Ok(())
}

pub(super) fn close() {
    if let Some(window) = HOP.take() {
        window.orderOut(None);
    }
}
