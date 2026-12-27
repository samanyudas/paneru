use bevy::{ecs::component::Component, math::IRect};
use core::ptr::NonNull;
use objc2_core_foundation::{CFRetained, CFString, CFUUID};
use objc2_core_graphics::CGDirectDisplayID;
use stdext::function_name;
use tracing::{Level, instrument};

use super::skylight::{
    CGDisplayCreateUUIDFromDisplayID, CGDisplayGetDisplayIDFromUUID, SLSGetDisplayMenubarHeight,
};
use crate::{
    config::Config,
    ecs::DockPosition,
    errors::{Error, Result},
};

/// The Dock as the Dock itself shows it, read apart from the macOS work area.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DockFrame {
    /// Auto-hide is on, so the Dock reserves no space.
    AutoHidden,
    /// The frame of the Dock's icon list, in global points.
    Shown(IRect),
}

impl DockFrame {
    /// The Dock shown at `frame`, or `None` for an empty frame, which the
    /// icon list reports right after the Dock restarts.
    pub fn shown(frame: IRect) -> Option<Self> {
        (!frame.is_empty()).then_some(Self::Shown(frame))
    }
}

#[derive(Component, Debug)]
pub struct Display {
    id: CGDirectDisplayID,
    bounds: IRect,
    menubar_height: i32,
    menubar_height_override: Option<i32>,
    notch_height: i32,
    /// The display's UUID, which outlives a reconnect that changes `id`.
    uuid: Option<String>,
    is_builtin: bool,
    /// The localized name macOS shows for the display, read on the main thread.
    name: Option<String>,
    /// Backing pixel scale factor (`pixel_width / width`, e.g. `2.0` on Retina,
    /// `1.0` on non-HiDPI external monitors). `AppKit`'s `NSWindow.screen`
    /// weighs overlap by `backing_scale^2`.
    backing_scale: f64,
}

impl Display {
    pub fn new(id: CGDirectDisplayID, bounds: IRect, menubar_height: i32) -> Self {
        Self {
            id,
            bounds,
            menubar_height,
            menubar_height_override: None,
            notch_height: 0,
            uuid: None,
            is_builtin: false,
            name: None,
            backing_scale: 1.0,
        }
    }

    #[must_use]
    pub fn with_uuid(mut self, uuid: Option<String>) -> Self {
        self.uuid = uuid;
        self
    }

    #[must_use]
    pub fn with_builtin(mut self, is_builtin: bool) -> Self {
        self.is_builtin = is_builtin;
        self
    }

    #[must_use]
    pub fn with_name(mut self, name: Option<String>) -> Self {
        self.name = name;
        self
    }

    #[must_use]
    pub fn with_backing_scale(mut self, scale: f64) -> Self {
        if scale.is_finite() && scale > 0.0 {
            self.backing_scale = scale;
        }
        self
    }

    pub fn backing_scale(&self) -> f64 {
        self.backing_scale
    }

    pub fn set_name(&mut self, name: Option<String>) {
        self.name = name;
    }

    pub fn uuid(&self) -> Option<&str> {
        self.uuid.as_deref()
    }

    /// Whether this is the computer's own screen, as a laptop's.
    pub fn is_builtin(&self) -> bool {
        self.is_builtin
    }

    pub fn name(&self) -> Option<&str> {
        self.name.as_deref()
    }

    /// Whether this is the main display, the one holding the global origin.
    pub fn is_main(&self) -> bool {
        self.bounds.min == bevy::math::IVec2::ZERO
    }

    pub fn uuid_from_id(id: CGDirectDisplayID) -> Result<CFRetained<CFString>> {
        // SAFETY: `CGDisplayCreateUUIDFromDisplayID` accepts any `CGDirectDisplayID` and returns a
        // `+1` retained `CFUUID` (or null), which `NonNull::new` checks before
        // `CFRetained::from_raw` adopts it; `CFUUID::new_string` receives that valid `&CFUUID`.
        unsafe {
            let uuid = NonNull::new(CGDisplayCreateUUIDFromDisplayID(id))
                .map(|ptr| CFRetained::from_raw(ptr))
                .ok_or(Error::InvalidInput(format!(
                    "{}: can not create uuid from {id}.",
                    function_name!()
                )))?;
            CFUUID::new_string(None, Some(&uuid)).ok_or(Error::InvalidInput(format!(
                "{}: can not create string from {uuid:?}.",
                function_name!()
            )))
        }
    }

    pub fn id_from_uuid(uuid: &CFRetained<CFString>) -> Result<u32> {
        // SAFETY: `CFUUID::from_string` returns a valid retained `CFUUID`, so `&id` is a valid
        // non-null `CFUUIDRef` for `CGDisplayGetDisplayIDFromUUID`.
        unsafe {
            let id = CFUUID::from_string(None, Some(uuid)).ok_or(Error::NotFound(format!(
                "{}: can not convert from {uuid}.",
                function_name!()
            )))?;
            Ok(CGDisplayGetDisplayIDFromUUID(&id))
        }
    }

    pub fn id(&self) -> CGDirectDisplayID {
        self.id
    }

    /// Queries `SkyLight` for the display's current system menu bar height
    /// (returns `0` when menu bar auto-hide is enabled).
    pub fn system_menubar_height(id: CGDirectDisplayID) -> i32 {
        let mut menubar_height: u32 = 0;
        // SAFETY: `id` is a `CGDirectDisplayID` and `&raw mut menubar_height` is a valid
        // writable `u32` out-pointer.
        unsafe { SLSGetDisplayMenubarHeight(id, &raw mut menubar_height) };
        menubar_height.cast_signed()
    }

    /// Where the Dock sits on this display by the Dock's own frame. A shown
    /// Dock lies inside one display, 10 points from the edge it holds to,
    /// and macOS reserves the space up to 4 points short of its inner edge,
    /// as measured on macOS 27 at two sizes on each side. An auto-hidden
    /// Dock, or a frame that does not hold to an edge of this display, as
    /// while the Dock slides, reserves nothing here.
    pub fn dock_from_frame(&self, dock: DockFrame) -> DockPosition {
        const INSET: i32 = 4;
        const MAX_EDGE_GAP: i32 = 24;
        let DockFrame::Shown(list) = dock else {
            return DockPosition::Hidden;
        };
        let bounds = self.bounds;
        if list.intersect(bounds) != list {
            return DockPosition::Hidden;
        }
        if list.width() >= list.height() {
            if bounds.max.y - list.max.y <= MAX_EDGE_GAP {
                return DockPosition::Bottom(bounds.max.y - list.min.y - INSET);
            }
        } else if list.min.x - bounds.min.x <= MAX_EDGE_GAP {
            return DockPosition::Left(list.max.x - bounds.min.x - INSET);
        } else if bounds.max.x - list.max.x <= MAX_EDGE_GAP {
            return DockPosition::Right(bounds.max.x - list.min.x - INSET);
        }
        DockPosition::Hidden
    }

    /// Where the Dock sits, from the macOS work area. The work area leaves
    /// out the real menu bar, so a configured menu bar height does not count.
    pub fn locate_dock(&self, visible_frame: &IRect) -> DockPosition {
        let menubar = self.menubar_height.max(self.notch_height);
        if self.bounds.min.x < visible_frame.min.x {
            DockPosition::Left(visible_frame.min.x - self.bounds.min.x)
        } else if visible_frame.width() < self.bounds.width() {
            DockPosition::Right(self.bounds.max.x - visible_frame.max.x)
        } else if visible_frame.height() < self.bounds.height() - menubar {
            DockPosition::Bottom(self.bounds.height() - visible_frame.height() - menubar)
        } else {
            DockPosition::Hidden
        }
    }

    pub fn bounds(&self) -> IRect {
        let mut bounds = self.bounds;
        bounds.min.y += self.menubar_height();
        bounds
    }

    pub(crate) fn physical_bounds(&self) -> IRect {
        self.bounds
    }

    pub fn raw_menubar_height(&self) -> i32 {
        self.menubar_height
    }

    pub fn set_menubar_height(&mut self, height: i32) {
        self.menubar_height = height;
    }

    pub fn menubar_height(&self) -> i32 {
        self.menubar_height_override
            .unwrap_or(self.menubar_height)
            .max(self.notch_height)
    }

    pub fn menubar_height_override(&self) -> Option<i32> {
        self.menubar_height_override
    }

    pub fn set_menubar_height_override(&mut self, height: Option<i32>) {
        self.menubar_height_override = height;
    }

    pub fn notch_height(&self) -> i32 {
        self.notch_height
    }

    pub fn set_notch_height(&mut self, height: i32) {
        self.notch_height = height;
    }

    /// The macOS work area, without the engine's configured edge padding.
    pub fn visible_bounds(&self, dock: Option<&DockPosition>) -> IRect {
        let mut visible = self.bounds();
        match dock {
            Some(DockPosition::Bottom(size)) => visible.max.y -= size,
            Some(DockPosition::Left(size)) => visible.min.x += size,
            Some(DockPosition::Right(size)) => visible.max.x -= size,
            _ => {}
        }
        visible
    }

    /// The macOS screen work area (`NSScreen.visibleFrame`), using the real
    /// menu bar / notch height rather than any configured `menubar_height`
    /// override, minus any visible Dock.
    pub(crate) fn os_visible_bounds(&self, dock: Option<&DockPosition>) -> IRect {
        let mut visible = self.bounds;
        visible.min.y += self.menubar_height.max(self.notch_height);
        match dock {
            Some(DockPosition::Bottom(size)) => visible.max.y -= size,
            Some(DockPosition::Left(size)) => visible.min.x += size,
            Some(DockPosition::Right(size)) => visible.max.x -= size,
            _ => {}
        }
        visible
    }

    #[instrument(level = Level::TRACE, skip_all, ret)]
    pub fn actual_display_bounds(&self, dock: Option<&DockPosition>, config: &Config) -> IRect {
        let (pad_top, pad_right, pad_bottom, pad_left) = config.edge_padding();
        let mut viewport = self.visible_bounds(dock);
        viewport.min.x += pad_left;
        viewport.min.y += pad_top;
        viewport.max.x -= pad_right;
        viewport.max.y -= pad_bottom;

        viewport
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn locate_dock_ignores_menubar_height_override() {
        let mut display = Display::new(1, IRect::new(0, 0, 3008, 1692), 31);
        display.set_menubar_height_override(Some(0));

        // Visible frame excludes only the 31px OS menu bar -> Dock is hidden,
        // even though the config overrides menubar_height to 0.
        let hidden_visible = IRect::new(0, 0, 3008, 1661);
        assert_eq!(display.locate_dock(&hidden_visible), DockPosition::Hidden);

        // Visible frame excludes both the 31px OS menu bar and a 90px bottom Dock.
        let bottom_visible = IRect::new(0, 90, 3008, 1661);
        assert_eq!(
            display.locate_dock(&bottom_visible),
            DockPosition::Bottom(90)
        );
    }
}
