use std::cell::{Cell, RefCell};

use bevy::math::{IRect, IVec2};
use objc2::rc::Retained;
use objc2::runtime::{AnyClass, AnyObject};
use objc2::{AnyThread, DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send};
use objc2_app_kit::{
    NSAffineTransformNSAppKitAdditions, NSAnimatablePropertyContainer, NSAnimationContext,
    NSAppearanceCustomization, NSAppearanceNameDarkAqua, NSBackingStoreType, NSBezierPath, NSColor,
    NSCompositingOperation, NSFont, NSFontWeightSemibold, NSGlassEffectView,
    NSGlassEffectViewStyle, NSGradient, NSGradientDrawingOptions, NSGraphicsContext, NSImage,
    NSImageSymbolConfiguration, NSParagraphStyle, NSScreen, NSView, NSWindow,
    NSWindowCollectionBehavior, NSWindowStyleMask, NSWorkspace,
};
use objc2_core_foundation::CGFloat;
use objc2_foundation::{
    NSAffineTransform, NSArray, NSAttributedString, NSDictionary, NSMutableCopying, NSPoint,
    NSRect, NSSize, NSString,
};
use objc2_quartz_core::CAMediaTimingFunction;

use crate::ecs::drag::{DragOverlayApi, EdgeGlow, GlowSide};
use crate::platform::cocoa_ui::{
    OverlayLevel, cg_abs_to_cocoa, cocoa_frame, cocoa_to_local_flipped, primary_screen_height,
    primary_screen_height_from,
};

#[derive(Clone, Debug, PartialEq)]
pub struct BorderParams {
    pub color: (f64, f64, f64),
    pub opacity: f64,
    pub width: f64,
    pub radius: f64,
}

/// Parameters for the fullscreen dim + cutout overlay.
#[derive(Clone, Debug, PartialEq)]
pub struct DimParams {
    pub opacity: f32,
    pub color: (f64, f64, f64),
    /// The focused window rect to cut out (in the view's local flipped coordinates).
    /// `None` means dim everything (no focused window).
    pub cutout: Option<NSRect>,
    pub border: Option<BorderParams>,
}

// ── DimView: fullscreen dark overlay with a transparent cutout + border ──

#[derive(Debug)]
struct DimViewIvars {
    params: RefCell<DimParams>,
}

define_class!(
    #[unsafe(super(NSView))]
    #[thread_kind = MainThreadOnly]
    #[name = "PaneruDimView"]
    #[ivars = DimViewIvars]
    #[derive(Debug)]
    struct DimView;

    impl DimView {
        #[unsafe(method(drawRect:))]
        fn draw_rect(&self, _dirty_rect: NSRect) {
            let params = self.ivars().params.borrow();
            let bounds = self.bounds();

            let dim_color = NSColor::colorWithSRGBRed_green_blue_alpha(
                params.color.0 as CGFloat,
                params.color.1 as CGFloat,
                params.color.2 as CGFloat,
                CGFloat::from(params.opacity),
            );
            dim_color.setFill();
            NSBezierPath::fillRect(bounds);

            if let Some(cutout_rect) = params.cutout {
                let border_width = params.border.as_ref().map_or(0.0, |b| b.width);
                let half = border_width / 2.0;
                let radius = params.border.as_ref().map_or(0.0, |b| b.radius) as CGFloat;

                // Expand the cutout by half the border width so the clear hole
                // extends just past the window edge. The border straddles the
                // window edge: outer half visible in the cutout, inner half
                // hidden behind the window.
                let cutout = NSRect::new(
                    NSPoint::new(cutout_rect.origin.x - half, cutout_rect.origin.y - half),
                    NSSize::new(
                        cutout_rect.size.width + border_width,
                        cutout_rect.size.height + border_width,
                    ),
                );

                if let Some(ctx) = NSGraphicsContext::currentContext() {
                    ctx.setCompositingOperation(NSCompositingOperation::Clear);
                    let hole = NSBezierPath::bezierPathWithRoundedRect_xRadius_yRadius(
                        cutout, radius, radius,
                    );
                    hole.fill();
                    ctx.setCompositingOperation(NSCompositingOperation::SourceOver);
                }

                if let Some(border) = &params.border {
                    let path = NSBezierPath::bezierPathWithRoundedRect_xRadius_yRadius(
                        cutout_rect,
                        radius,
                        radius,
                    );
                    path.setLineWidth(border.width as CGFloat);
                    let border_color = NSColor::colorWithSRGBRed_green_blue_alpha(
                        border.color.0 as CGFloat,
                        border.color.1 as CGFloat,
                        border.color.2 as CGFloat,
                        border.opacity as CGFloat,
                    );
                    border_color.setStroke();
                    path.stroke();
                }
            }
        }

        #[unsafe(method(isFlipped))]
        fn is_flipped(&self) -> bool {
            true
        }
    }
);

impl DimView {
    fn new(mtm: MainThreadMarker, frame: NSRect, params: DimParams) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(DimViewIvars {
            params: RefCell::new(params),
        });
        // SAFETY: `this` is freshly allocated on the main thread with initialized ivars,
        // and `NSView`'s `initWithFrame:` takes `NSRect` and returns `Retained<Self>`.
        unsafe { msg_send![super(this), initWithFrame: frame] }
    }

    fn update_params(&self, params: DimParams) -> bool {
        let mut stored = self.ivars().params.borrow_mut();
        if *stored == params {
            return false;
        }
        *stored = params;
        true
    }
}

/// Do two Cocoa rects overlap? Used to decide which displays a focused window
/// touches (a window straddling a seam touches both).
fn rects_intersect(a: NSRect, b: NSRect) -> bool {
    a.origin.x < b.origin.x + b.size.width
        && b.origin.x < a.origin.x + a.size.width
        && a.origin.y < b.origin.y + b.size.height
        && b.origin.y < a.origin.y + a.size.height
}

// ── Overlay window factory ──────────────────────────────────────────────

fn make_overlay_window(
    mtm: MainThreadMarker,
    cocoa_frame: NSRect,
    level: OverlayLevel,
) -> Retained<NSWindow> {
    // SAFETY: called on the main thread (`mtm`) with a freshly allocated `NSWindow`
    // and valid borderless/buffered window parameters.
    let window = unsafe {
        NSWindow::initWithContentRect_styleMask_backing_defer(
            NSWindow::alloc(mtm),
            cocoa_frame,
            NSWindowStyleMask::Borderless,
            NSBackingStoreType::Buffered,
            false,
        )
    };
    window.setOpaque(false);
    window.setBackgroundColor(Some(&NSColor::clearColor()));
    window.setIgnoresMouseEvents(true);
    window.setHasShadow(false);
    window.setLevel(level.window_level());
    window.setCollectionBehavior(
        NSWindowCollectionBehavior::Transient
            | NSWindowCollectionBehavior::IgnoresCycle
            | NSWindowCollectionBehavior::CanJoinAllSpaces
            | NSWindowCollectionBehavior::Stationary
            | NSWindowCollectionBehavior::FullScreenNone,
    );

    window
}

// ── OverlayManager ──────────────────────────────────────────────────────

pub struct OverlayManager {
    mtm: Option<MainThreadMarker>,
    /// One overlay window per display. macOS will not reliably let a single
    /// window span multiple displays (with "Displays have separate Spaces" it
    /// renders on only one), so each screen gets its own overlay drawn in that
    /// screen's local coordinates. Indexed in lockstep with `NSScreen::screens`.
    overlays: Vec<(Retained<NSWindow>, Retained<DimView>)>,
    hidden: bool,
}

impl OverlayManager {
    pub fn new(mtm: MainThreadMarker) -> Self {
        Self {
            mtm: Some(mtm),
            overlays: Vec::new(),
            hidden: false,
        }
    }

    /// Creates a headless overlay manager for unit tests running off the main
    /// thread: tracks `hidden` transitions without invoking `AppKit`.
    #[cfg(any(test, feature = "test-support"))]
    pub fn new_headless() -> Self {
        Self {
            mtm: None,
            overlays: Vec::new(),
            hidden: false,
        }
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn is_hidden(&self) -> bool {
        self.hidden
    }

    /// Update the per-display overlays.
    /// `focused_abs_cg` is the focused window rect in absolute CG coords,
    /// or `None` if no window is focused.
    pub fn update(
        &mut self,
        dim_opacity: f32,
        dim_color: (f64, f64, f64),
        focused_abs_cg: Option<IRect>,
        border: Option<&BorderParams>,
    ) {
        let Some(mtm) = self.mtm else {
            self.hidden = false;
            return;
        };
        let screens = NSScreen::screens(mtm);
        let screen_h = primary_screen_height_from(&screens);

        // The focused window in Cocoa global coords (shared across all screens).
        let focused_cocoa = focused_abs_cg.map(|cg| {
            let size = cg.size();
            let rect = NSRect::new(
                NSPoint::new(f64::from(cg.min.x), f64::from(cg.min.y)),
                NSSize::new(f64::from(size.x), f64::from(size.y)),
            );
            cg_abs_to_cocoa(rect, screen_h)
        });

        // A display was added/removed - tear down and rebuild from scratch.
        if self.overlays.len() != screens.len() {
            for (window, _) in self.overlays.drain(..) {
                window.orderOut(None::<&AnyObject>);
            }
        }

        for (i, screen) in (&screens).into_iter().enumerate() {
            let frame = screen.frame();

            // Cut out the focused window on every display it touches, each in
            // that display's local (flipped, top-left origin) coordinates. A
            // window straddling a seam draws on both, clipped to each.
            let cutout_local = focused_cocoa
                .filter(|wc| rects_intersect(*wc, frame))
                .map(|wc| cocoa_to_local_flipped(wc, frame));

            let params = DimParams {
                opacity: dim_opacity,
                color: dim_color,
                cutout: cutout_local,
                border: border.cloned(),
            };

            if let Some((window, view)) = self.overlays.get(i) {
                if view.update_params(params) {
                    view.setNeedsDisplay(true);
                }
                if window.frame() != frame {
                    window.setFrame_display(frame, false);
                    view.setNeedsDisplay(true);
                }
                if self.hidden {
                    window.orderFront(None::<&AnyObject>);
                }
            } else {
                let window = make_overlay_window(mtm, frame, OverlayLevel::DimOverlay);
                let view = DimView::new(mtm, frame, params);
                window.setContentView(Some(&view));
                window.orderFront(None::<&AnyObject>);
                self.overlays.push((window, view));
            }
        }
        self.hidden = false;
    }

    pub fn remove_all(&mut self) {
        for (window, _) in self.overlays.drain(..) {
            window.orderOut(None::<&AnyObject>);
        }
        self.hidden = false;
    }

    pub fn hide_all(&mut self) {
        if self.hidden {
            return;
        }
        for (window, _) in &self.overlays {
            window.orderOut(None::<&AnyObject>);
        }
        self.hidden = true;
    }
}

// ── DragOverlay ─────────────────────────────────────────────────────────

/// Thickness of the frosted Liquid Glass insertion line (both vertical new-column
/// and horizontal stack-insertion filaments), in points.
const INSERTION_GLASS_THICKNESS: CGFloat = 7.0;

/// Inset along the long axis of an insertion line so its rounded caps stay
/// cleanly inside viewport and column edges.
const GLASS_LENGTH_INSET: CGFloat = 4.0;

/// Diameter of the circular Liquid Glass refusal medallion, in points.
const REFUSAL_BADGE_DIAMETER: CGFloat = 30.0;

/// Point size of the `nosign` SF Symbol inside the refusal medallion.
const REFUSAL_GLYPH_SIZE: CGFloat = 17.0;

/// Minimum edge clearance when deciding whether to flip the refusal medallion
/// above or to the left of the pointer.
const REFUSAL_EDGE_MARGIN: CGFloat = 4.0;

/// Entrance scale factor for Liquid Glass materialization (`emil-design-eng`:
/// never animate from `scale(0)`).
const MATERIALIZE_START_SCALE: CGFloat = 0.95;

/// Insertion glass materialize duration (`160 ms`, ease-out).
const INSERTION_MATERIALIZE: f64 = 0.16;

/// Refusal medallion enter duration (`120 ms`, ease-out).
const REFUSAL_ENTER: f64 = 0.12;

/// How long the refusal medallion takes to fade out after the drag ends.
const REFUSAL_FADE: f64 = 0.15;

/// Reduced-motion opacity cross-fade duration (`140 ms`).
const REDUCED_MOTION_FADE: f64 = 0.14;

/// Asymmetric aura enter/exit durations (`better-motion`: exit shorter than enter).
const AURA_FADE_IN: f64 = 0.18;
const AURA_FADE_OUT: f64 = 0.12;

/// Snapshot of macOS display accessibility preferences that govern glass
/// translucency, border contrast, and motion.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct AccessibilityDisplay {
    reduce_transparency: bool,
    increase_contrast: bool,
    reduce_motion: bool,
}

impl AccessibilityDisplay {
    fn current() -> Self {
        let workspace = NSWorkspace::sharedWorkspace();
        Self {
            reduce_transparency: workspace.accessibilityDisplayShouldReduceTransparency(),
            increase_contrast: workspace.accessibilityDisplayShouldIncreaseContrast(),
            reduce_motion: workspace.accessibilityDisplayShouldReduceMotion(),
        }
    }
}

/// Returns whether `window`'s effective appearance is dark.
fn is_dark_appearance(window: &NSWindow) -> bool {
    let appearance = window.effectiveAppearance();
    // SAFETY: `NSAppearanceNameDarkAqua` is an immutable AppKit constant.
    let dark = unsafe { NSAppearanceNameDarkAqua };
    let names = NSArray::from_slice(&[dark]);
    appearance
        .bestMatchFromAppearancesWithNames(&names)
        .is_some()
}

/// Resolves the configured RGB border color to a concrete `NSColor`, treating
/// the pure-white default `(1.0, 1.0, 1.0)` as the system accent color.
fn resolved_accent_color(color: (f64, f64, f64)) -> Retained<NSColor> {
    if color.0 >= 1.0 && color.1 >= 1.0 && color.2 >= 1.0 {
        NSColor::controlAccentColor()
    } else {
        NSColor::colorWithSRGBRed_green_blue_alpha(color.0, color.1, color.2, 1.0)
    }
}

/// Returns whether macOS provides `NSGlassEffectView` (macOS 26+).
fn glass_effect_available() -> bool {
    AnyClass::get(c"NSGlassEffectView").is_some()
}

/// Expands a 3 pt insertion seam in local flipped coordinates into a slim
/// frosted Liquid Glass filament (vertical for a new column, horizontal for a
/// stack insertion), clamped inside `bounds`.
fn insertion_glass_rect(seam: NSRect, bounds: NSRect) -> NSRect {
    let is_vertical = seam.size.height >= seam.size.width;
    let max_x = bounds.origin.x + bounds.size.width;
    let max_y = bounds.origin.y + bounds.size.height;

    if is_vertical {
        let width = INSERTION_GLASS_THICKNESS.min(bounds.size.width.max(1.0));
        let center_x = seam.origin.x + seam.size.width / 2.0;
        let x = (center_x - width / 2.0).clamp(bounds.origin.x, max_x - width);

        let inset = if seam.size.height > GLASS_LENGTH_INSET * 4.0 {
            GLASS_LENGTH_INSET
        } else {
            0.0
        };
        let y = (seam.origin.y + inset).clamp(bounds.origin.y, max_y);
        let bottom = (seam.origin.y + seam.size.height - inset).clamp(y, max_y);
        let height = (bottom - y).max(width.min(bounds.size.height));
        NSRect::new(NSPoint::new(x, y), NSSize::new(width, height))
    } else {
        let height = INSERTION_GLASS_THICKNESS.min(bounds.size.height.max(1.0));
        let center_y = seam.origin.y + seam.size.height / 2.0;
        let y = (center_y - height / 2.0).clamp(bounds.origin.y, max_y - height);

        let inset = if seam.size.width > GLASS_LENGTH_INSET * 4.0 {
            GLASS_LENGTH_INSET
        } else {
            0.0
        };
        let x = (seam.origin.x + inset).clamp(bounds.origin.x, max_x);
        let right = (seam.origin.x + seam.size.width - inset).clamp(x, max_x);
        let width = (right - x).max(height.min(bounds.size.width));
        NSRect::new(NSPoint::new(x, y), NSSize::new(width, height))
    }
}

/// Returns a 1x1 hit rect at the pointer position corresponding to a refusal
/// `square`, used to pick the pointer's display before flipping the badge.
fn refusal_pointer_rect(square: IRect) -> IRect {
    let pointer = square.min - crate::ecs::drag::REFUSAL_OFFSET;
    IRect::new(pointer.x, pointer.y, pointer.x + 1, pointer.y + 1)
}

/// Computes the circular refusal medallion rect in local flipped coordinates
/// from the pointer-offset refusal `square`, flipping above or to the left of
/// the pointer when the default bottom-right placement would crowd the display
/// edge.
fn refusal_medallion_rect(square: NSRect, bounds: NSRect) -> NSRect {
    let diameter = REFUSAL_BADGE_DIAMETER.min(bounds.size.width.min(bounds.size.height).max(1.0));
    let offset_x = CGFloat::from(crate::ecs::drag::REFUSAL_OFFSET.x);
    let offset_y = CGFloat::from(crate::ecs::drag::REFUSAL_OFFSET.y);
    let pointer_x = square.origin.x - offset_x;
    let pointer_y = square.origin.y - offset_y;

    let max_x = bounds.origin.x + bounds.size.width;
    let max_y = bounds.origin.y + bounds.size.height;

    let default_x = pointer_x + offset_x;
    let x = if default_x + diameter + REFUSAL_EDGE_MARGIN > max_x {
        pointer_x - offset_x - diameter
    } else {
        default_x
    }
    .clamp(bounds.origin.x, max_x - diameter);

    let default_y = pointer_y + offset_y;
    let y = if default_y + diameter + REFUSAL_EDGE_MARGIN > max_y {
        pointer_y - offset_y - diameter
    } else {
        default_y
    }
    .clamp(bounds.origin.y, max_y - diameter);

    NSRect::new(NSPoint::new(x, y), NSSize::new(diameter, diameter))
}

/// Converts a rect in local flipped (top-left origin) coordinates into
/// `AppKit`'s non-flipped (bottom-left origin) coordinates within a container of
/// `container_height`.
fn flipped_to_cocoa_local(rect: NSRect, container_height: CGFloat) -> NSRect {
    NSRect::new(
        NSPoint::new(
            rect.origin.x,
            container_height - rect.origin.y - rect.size.height,
        ),
        rect.size,
    )
}

/// Scales `rect` around its center by `factor` (e.g. `0.95` for entrance
/// materialization).
fn centered_scaled_rect(rect: NSRect, factor: CGFloat) -> NSRect {
    let w = rect.size.width * factor;
    let h = rect.size.height * factor;
    NSRect::new(
        NSPoint::new(
            rect.origin.x + (rect.size.width - w) / 2.0,
            rect.origin.y + (rect.size.height - h) / 2.0,
        ),
        NSSize::new(w, h),
    )
}

/// Display-edge proximity glow in one display's local, flipped coordinates.
#[derive(Clone, Copy, Debug, PartialEq)]
struct LocalEdgeGlow {
    edge: NSRect,
    focus_y: CGFloat,
    side: GlowSide,
    intensity: f32,
}

/// Visual parameters drawn inside `NSGlassEffectView`'s `contentView` (or
/// directly in the fallback content view on macOS 15).
#[derive(Clone, Copy, Debug, PartialEq)]
enum GlassMark {
    Insertion {
        color: (f64, f64, f64),
        is_dark: bool,
        a11y: AccessibilityDisplay,
    },
    Refusal {
        is_dark: bool,
        a11y: AccessibilityDisplay,
    },
}

#[derive(Debug)]
struct DragGlassContentIvars {
    mark: Cell<Option<GlassMark>>,
    symbol: Option<Retained<NSImage>>,
}

define_class!(
    #[unsafe(super(NSView))]
    #[thread_kind = MainThreadOnly]
    #[name = "PaneruDragGlassContentView"]
    #[ivars = DragGlassContentIvars]
    #[derive(Debug)]
    struct DragGlassContentView;

    impl DragGlassContentView {
        #[unsafe(method(drawRect:))]
        fn draw_rect(&self, _dirty_rect: NSRect) {
            let ivars = self.ivars();
            let bounds = self.bounds();
            match ivars.mark.get() {
                Some(GlassMark::Insertion {
                    color,
                    is_dark,
                    a11y,
                }) => draw_insertion_glass_details(bounds, color, is_dark, a11y),
                Some(GlassMark::Refusal { is_dark, a11y }) => {
                    draw_refusal_medallion_details(bounds, ivars.symbol.as_deref(), is_dark, a11y);
                }
                None => {}
            }
        }

        #[unsafe(method(isFlipped))]
        fn is_flipped(&self) -> bool {
            true
        }
    }
);

impl DragGlassContentView {
    fn new(
        mtm: MainThreadMarker,
        frame: NSRect,
        symbol: Option<Retained<NSImage>>,
    ) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(DragGlassContentIvars {
            mark: Cell::new(None),
            symbol,
        });
        // SAFETY: `this` is freshly allocated on the main thread with initialized ivars,
        // and `NSView`'s `initWithFrame:` takes `NSRect` and returns `Retained<Self>`.
        unsafe { msg_send![super(this), initWithFrame: frame] }
    }
}

/// Draws the frosted Liquid Glass filament fill, adaptive Light/Dark specular
/// rim, and accessibility fallbacks inside the insertion view.
fn draw_insertion_glass_details(
    bounds: NSRect,
    color: (f64, f64, f64),
    is_dark: bool,
    a11y: AccessibilityDisplay,
) {
    let accent = resolved_accent_color(color);
    let radius = bounds.size.width.min(bounds.size.height) / 2.0;

    if a11y.reduce_transparency {
        let solid = if is_dark {
            accent
                .blendedColorWithFraction_ofColor(0.55, &NSColor::whiteColor())
                .unwrap_or(accent.clone())
                .colorWithAlphaComponent(0.96)
        } else {
            accent.colorWithAlphaComponent(0.94)
        };
        solid.setFill();
        NSBezierPath::bezierPathWithRoundedRect_xRadius_yRadius(bounds, radius, radius).fill();
    } else {
        // Frosted inner wash: subtle white frost in Dark mode, accent-tinted
        // frost in Light mode so the filament stays crisp over #ffffff windows.
        let wash = if is_dark {
            NSColor::whiteColor().colorWithAlphaComponent(0.24)
        } else {
            accent.colorWithAlphaComponent(0.22)
        };
        wash.setFill();
        NSBezierPath::bezierPathWithRoundedRect_xRadius_yRadius(bounds, radius, radius).fill();
    }

    // Crisp specular rim: white in Dark mode, accent-tinted in Light mode,
    // thickened under Increase Contrast.
    let stroke_width: CGFloat = if a11y.increase_contrast { 1.5 } else { 1.0 };
    let rim_rect = NSRect::new(
        NSPoint::new(
            bounds.origin.x + stroke_width / 2.0,
            bounds.origin.y + stroke_width / 2.0,
        ),
        NSSize::new(
            (bounds.size.width - stroke_width).max(1.0),
            (bounds.size.height - stroke_width).max(1.0),
        ),
    );
    let rim_radius = rim_rect.size.width.min(rim_rect.size.height) / 2.0;
    let rim_path =
        NSBezierPath::bezierPathWithRoundedRect_xRadius_yRadius(rim_rect, rim_radius, rim_radius);
    rim_path.setLineWidth(stroke_width);
    let rim_color = if is_dark {
        NSColor::whiteColor().colorWithAlphaComponent(if a11y.increase_contrast {
            0.96
        } else {
            0.72
        })
    } else {
        accent.colorWithAlphaComponent(if a11y.increase_contrast { 0.96 } else { 0.56 })
    };
    rim_color.setStroke();
    rim_path.stroke();
}

/// Draws the circular refusal medallion rim, opaque fallback, and centered
/// `nosign` SF Symbol inside the refusal `NSGlassEffectView`.
fn draw_refusal_medallion_details(
    bounds: NSRect,
    symbol: Option<&NSImage>,
    is_dark: bool,
    a11y: AccessibilityDisplay,
) {
    let radius = bounds.size.width.min(bounds.size.height) / 2.0;
    if a11y.reduce_transparency {
        let solid = if is_dark {
            NSColor::colorWithSRGBRed_green_blue_alpha(0.14, 0.16, 0.21, 0.96)
        } else {
            NSColor::colorWithSRGBRed_green_blue_alpha(0.98, 0.96, 0.96, 0.96)
        };
        solid.setFill();
        NSBezierPath::bezierPathWithRoundedRect_xRadius_yRadius(bounds, radius, radius).fill();
    }

    let stroke_width: CGFloat = if a11y.increase_contrast { 2.0 } else { 1.0 };
    let rim_rect = NSRect::new(
        NSPoint::new(
            bounds.origin.x + stroke_width / 2.0,
            bounds.origin.y + stroke_width / 2.0,
        ),
        NSSize::new(
            (bounds.size.width - stroke_width).max(1.0),
            (bounds.size.height - stroke_width).max(1.0),
        ),
    );
    let rim_radius = rim_rect.size.width.min(rim_rect.size.height) / 2.0;
    let rim_path =
        NSBezierPath::bezierPathWithRoundedRect_xRadius_yRadius(rim_rect, rim_radius, rim_radius);
    rim_path.setLineWidth(stroke_width);
    NSColor::systemRedColor()
        .colorWithAlphaComponent(if a11y.increase_contrast { 0.95 } else { 0.72 })
        .setStroke();
    rim_path.stroke();

    if let Some(symbol) = symbol {
        let size = symbol.size();
        let draw_w = size.width.min(bounds.size.width - 8.0).max(1.0);
        let draw_h = size.height.min(bounds.size.height - 8.0).max(1.0);
        let rect = NSRect::new(
            NSPoint::new(
                bounds.origin.x + (bounds.size.width - draw_w) / 2.0,
                bounds.origin.y + (bounds.size.height - draw_h) / 2.0,
            ),
            NSSize::new(draw_w, draw_h),
        );
        symbol.drawInRect(rect);
    }
}

/// What one display's ambient edge-aura overlay draws, in that display's
/// local, flipped coordinates.
#[derive(Clone, Copy, Debug, PartialEq)]
struct DragAuraMark {
    glow: LocalEdgeGlow,
    color: (f64, f64, f64),
    a11y: AccessibilityDisplay,
}

#[derive(Debug)]
struct DragAuraViewIvars {
    mark: Cell<Option<DragAuraMark>>,
}

define_class!(
    #[unsafe(super(NSView))]
    #[thread_kind = MainThreadOnly]
    #[name = "PaneruDragAuraView"]
    #[ivars = DragAuraViewIvars]
    #[derive(Debug)]
    struct DragAuraView;

    impl DragAuraView {
        #[unsafe(method(drawRect:))]
        fn draw_rect(&self, _dirty_rect: NSRect) {
            if let Some(aura) = self.ivars().mark.get() {
                draw_ambient_aura(aura.glow, aura.color, aura.a11y);
            }
        }

        #[unsafe(method(isFlipped))]
        fn is_flipped(&self) -> bool {
            true
        }
    }
);

impl DragAuraView {
    fn new(mtm: MainThreadMarker, frame: NSRect) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(DragAuraViewIvars {
            mark: Cell::new(None),
        });
        // SAFETY: `this` is freshly allocated on the main thread with initialized ivars,
        // and `NSView`'s `initWithFrame:` takes `NSRect` and returns `Retained<Self>`.
        unsafe { msg_send![super(this), initWithFrame: frame] }
    }
}

/// Smoothstep easing on `0.0..=1.0` so the proximity aura enters silently from
/// zero and builds decisively right before the display edge.
fn smoothstep(t: f64) -> f64 {
    let t = t.clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

/// Picks the aura tint, shifting lighter when far (`depth` near 0) and
/// deeper/darker when near the edge (`depth` near 1). Matches the pure-white
/// default `(1.0, 1.0, 1.0)` exactly so configured near-white colors are kept.
fn aura_color(color: (f64, f64, f64), depth: f64, alpha: CGFloat) -> Retained<NSColor> {
    let depth = depth.clamp(0.0, 1.0);
    let base = resolved_accent_color(color);
    let tinted = if depth < 0.40 {
        let lift = (1.0 - depth / 0.40) * 0.36;
        base.blendedColorWithFraction_ofColor(lift, &NSColor::whiteColor())
            .unwrap_or(base)
    } else {
        let darken = ((depth - 0.40) / 0.60) * 0.50;
        base.blendedColorWithFraction_ofColor(darken, &NSColor::blackColor())
            .unwrap_or(base)
    };
    tinted.colorWithAlphaComponent(alpha)
}

/// Draws a tall, silky edge aura feathering inward from the left or right side
/// of the display, lighter when far and darker/deeper as the drag nears the edge.
fn draw_ambient_aura(glow: LocalEdgeGlow, color: (f64, f64, f64), a11y: AccessibilityDisplay) {
    let depth = smoothstep(f64::from(glow.intensity));
    let spread: CGFloat = 22.0 + 74.0 * depth;
    let peak_alpha: CGFloat = if a11y.reduce_transparency {
        0.56 * depth
    } else {
        0.38 * depth
    };
    if peak_alpha <= 0.002 {
        return;
    }
    let edge_x = glow.edge.origin.x + glow.edge.size.width / 2.0;
    let (clip_x, clip_w, rx) = match glow.side {
        GlowSide::Left => (glow.edge.origin.x, spread, spread),
        GlowSide::Right => (
            glow.edge.origin.x + glow.edge.size.width - spread,
            spread,
            spread,
        ),
    };
    let clip = NSRect::new(
        NSPoint::new(clip_x, glow.edge.origin.y),
        NSSize::new(clip_w, glow.edge.size.height),
    );
    let c0 = aura_color(color, depth, peak_alpha);
    let c1 = aura_color(color, depth * 0.85, peak_alpha * 0.36);
    let c2 = aura_color(color, depth * 0.5, 0.0);
    let colors = NSArray::from_retained_slice(&[c0, c1, c2]);
    let Some(wash) = NSGradient::initWithColors(NSGradient::alloc(), &colors) else {
        return;
    };

    let Some(ctx) = NSGraphicsContext::currentContext() else {
        return;
    };
    ctx.saveGraphicsState();
    NSBezierPath::clipRect(clip);

    // Full-height silky linear edge wash.
    match glow.side {
        GlowSide::Left => wash.drawInRect_angle(clip, 0.0),
        GlowSide::Right => wash.drawInRect_angle(clip, 180.0),
    }

    // Subtle pointer-centered bloom so the aura stays anchored to cursor height.
    if !a11y.reduce_transparency {
        let bloom_alpha = peak_alpha * 0.24;
        let b0 = aura_color(color, depth, bloom_alpha);
        let b1 = aura_color(color, depth * 0.8, bloom_alpha * 0.30);
        let b2 = aura_color(color, depth * 0.5, 0.0);
        let bloom_colors = NSArray::from_retained_slice(&[b0, b1, b2]);
        if let Some(bloom) = NSGradient::initWithColors(NSGradient::alloc(), &bloom_colors) {
            ctx.saveGraphicsState();
            let vertical_radius: CGFloat = (glow.edge.size.height * 0.34).clamp(150.0, 320.0);
            let transform = NSAffineTransform::transform();
            transform.translateXBy_yBy(edge_x, glow.focus_y);
            transform.scaleXBy_yBy(rx / vertical_radius, 1.0);
            transform.concat();
            bloom.drawFromCenter_radius_toCenter_radius_options(
                NSPoint::new(0.0, 0.0),
                0.0,
                NSPoint::new(0.0, 0.0),
                vertical_radius,
                NSGradientDrawingOptions::empty(),
            );
            ctx.restoreGraphicsState();
        }
    }

    // Crisp edge hairline when Reduce Transparency or Increase Contrast is on.
    if a11y.reduce_transparency || a11y.increase_contrast {
        let bar_w: CGFloat = 3.0;
        let bar_x = match glow.side {
            GlowSide::Left => glow.edge.origin.x,
            GlowSide::Right => glow.edge.origin.x + glow.edge.size.width - bar_w,
        };
        let bar = NSRect::new(
            NSPoint::new(bar_x, glow.edge.origin.y),
            NSSize::new(bar_w, glow.edge.size.height),
        );
        aura_color(color, depth, (0.85 * depth).clamp(0.0, 1.0)).setFill();
        NSBezierPath::fillRect(bar);
    }

    ctx.restoreGraphicsState();
}

/// Per-display overlay window for insertion/refusal marks. Uses
/// `NSGlassEffectView` on macOS 26+ and falls back to drawing directly in
/// `content` on macOS 15.
struct GlassOverlaySlot {
    window: Retained<NSWindow>,
    glass: Option<Retained<NSGlassEffectView>>,
    content: Retained<DragGlassContentView>,
    showing: bool,
}

impl GlassOverlaySlot {
    fn mark_view(&self) -> &NSView {
        self.glass.as_deref().map_or(&*self.content, |glass| glass)
    }
}

/// The feedback drawn while a window is dragged by its title bar: a native
/// Liquid Glass vertical ribbon (new column) or horizontal bar (stack
/// insertion), a display-edge proximity aura when off-screen columns exist on
/// that side, or a circular Liquid Glass `nosign` medallion beside the pointer
/// where a release would be refused.
///
/// Keeps separate click-through windows per display for the glass mark and for
/// the display-edge aura, so the aura fades in and out smoothly even while an
/// insertion ribbon/bar or refusal medallion remains visible.
pub struct DragOverlay {
    mtm: MainThreadMarker,
    symbol: Option<Retained<NSImage>>,
    /// Indexed in lockstep with `NSScreen::screens`.
    overlays: Vec<GlassOverlaySlot>,
    /// Independent per-display windows for the display-edge proximity aura:
    /// `(window, view, showing)`.
    auras: Vec<(Retained<NSWindow>, Retained<DragAuraView>, bool)>,
    /// Whether the refusal medallion shows, so hiding fades it out.
    refusing: bool,
}

impl DragOverlay {
    pub fn new(mtm: MainThreadMarker) -> Self {
        Self {
            mtm,
            symbol: refusal_symbol(),
            overlays: Vec::new(),
            auras: Vec::new(),
            refusing: false,
        }
    }

    fn show_glass(
        &mut self,
        hit_rect: IRect,
        shape: IRect,
        enter_duration: f64,
        configure: impl Fn(
            NSRect,
            NSRect,
            bool,
            AccessibilityDisplay,
        ) -> (NSRect, GlassMark, Retained<NSColor>),
    ) {
        let screens = NSScreen::screens(self.mtm);
        if self.overlays.len() != screens.len() {
            for slot in self.overlays.drain(..) {
                slot.window.orderOut(None::<&AnyObject>);
            }
        }
        let hit_cocoa = cocoa_frame(self.mtm, hit_rect);
        let cocoa = cocoa_frame(self.mtm, shape);
        let a11y = AccessibilityDisplay::current();
        let has_glass = glass_effect_available();

        for (i, screen) in (&screens).into_iter().enumerate() {
            let frame = screen.frame();
            if i == self.overlays.len() {
                let window = make_overlay_window(self.mtm, frame, OverlayLevel::DimOverlay);
                let root_bounds = NSRect::new(NSPoint::new(0.0, 0.0), frame.size);
                let root = NSView::initWithFrame(NSView::alloc(self.mtm), root_bounds);
                let content = DragGlassContentView::new(
                    self.mtm,
                    NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(1.0, 1.0)),
                    self.symbol.clone(),
                );
                let glass = if has_glass {
                    let glass = NSGlassEffectView::initWithFrame(
                        NSGlassEffectView::alloc(self.mtm),
                        NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(1.0, 1.0)),
                    );
                    glass.setStyle(NSGlassEffectViewStyle::Regular);
                    glass.setContentView(Some(&content));
                    root.addSubview(&glass);
                    Some(glass)
                } else {
                    root.addSubview(&content);
                    None
                };
                window.setContentView(Some(&root));
                window.setAlphaValue(0.0);
                self.overlays.push(GlassOverlaySlot {
                    window,
                    glass,
                    content,
                    showing: false,
                });
            }
            let slot = &mut self.overlays[i];
            if slot.window.frame() != frame {
                slot.window.setFrame_display(frame, false);
            }
            if !rects_intersect(hit_cocoa, frame) {
                slot.content.ivars().mark.set(None);
                slot.window.orderOut(None::<&AnyObject>);
                slot.showing = false;
                continue;
            }
            let local_flipped = cocoa_to_local_flipped(cocoa, frame);
            let local_bounds = NSRect::new(NSPoint::new(0.0, 0.0), frame.size);
            let is_dark = is_dark_appearance(&slot.window);
            let draw_a11y = AccessibilityDisplay {
                reduce_transparency: a11y.reduce_transparency || slot.glass.is_none(),
                ..a11y
            };
            let (glass_flipped, mark, tint) =
                configure(local_flipped, local_bounds, is_dark, draw_a11y);
            let target_frame = flipped_to_cocoa_local(glass_flipped, frame.size.height);
            let radius = target_frame.size.width.min(target_frame.size.height) / 2.0;

            if let Some(glass) = &slot.glass {
                glass.setCornerRadius(radius);
                glass.setTintColor(Some(&tint));
            }
            slot.content.ivars().mark.set(Some(mark));
            slot.content.setNeedsDisplay(true);

            if slot.showing {
                // Already visible: retarget the frame without cutting off an
                // in-flight entrance opacity animation.
                slot.mark_view().setFrame(target_frame);
                slot.window.orderFront(None::<&AnyObject>);
            } else {
                // First appearance on this display: materialize smoothly from
                // scale(0.95) + opacity 0, or pure opacity fade under Reduce Motion.
                slot.window.setAlphaValue(0.0);
                if a11y.reduce_motion {
                    slot.mark_view().setFrame(target_frame);
                    slot.window.orderFront(None::<&AnyObject>);
                    fade_eased(&slot.window, REDUCED_MOTION_FADE, 1.0, None);
                } else {
                    slot.mark_view()
                        .setFrame(centered_scaled_rect(target_frame, MATERIALIZE_START_SCALE));
                    slot.window.orderFront(None::<&AnyObject>);
                    animate_glass_materialize(
                        &slot.window,
                        slot.mark_view(),
                        target_frame,
                        enter_duration,
                    );
                }
                slot.showing = true;
            }
        }
    }

    /// Idempotent aura fade-out so repeated `set_glow(None, _)` calls never
    /// cut off an in-flight 120 ms fade.
    fn fade_out_auras(&mut self) {
        for (window, _, showing) in &mut self.auras {
            if *showing {
                fade_aura(window, AURA_FADE_OUT, 0.0);
                *showing = false;
            }
        }
    }
}

impl DragOverlayApi for DragOverlay {
    fn show_line(&mut self, line: IRect, color: (f64, f64, f64)) {
        self.show_glass(
            line,
            line,
            INSERTION_MATERIALIZE,
            |local, bounds, is_dark, a11y| {
                let rect = insertion_glass_rect(local, bounds);
                let accent = resolved_accent_color(color);
                let tint = accent.colorWithAlphaComponent(if is_dark { 0.18 } else { 0.20 });
                (
                    rect,
                    GlassMark::Insertion {
                        color,
                        is_dark,
                        a11y,
                    },
                    tint,
                )
            },
        );
        self.refusing = false;
    }

    fn set_glow(&mut self, glow: Option<EdgeGlow>, color: (f64, f64, f64)) {
        let Some(glow) = glow else {
            self.fade_out_auras();
            return;
        };
        let screens = NSScreen::screens(self.mtm);
        if self.auras.len() != screens.len() {
            for (window, _, _) in self.auras.drain(..) {
                window.orderOut(None::<&AnyObject>);
            }
        }
        let edge_cocoa = cocoa_frame(self.mtm, glow.edge);
        let focus_cocoa = cocoa_frame(
            self.mtm,
            IRect::new(
                glow.edge.min.x,
                glow.focus_y,
                glow.edge.min.x + 1,
                glow.focus_y + 1,
            ),
        );
        let a11y = AccessibilityDisplay::current();

        for (i, screen) in (&screens).into_iter().enumerate() {
            let frame = screen.frame();
            if i == self.auras.len() {
                let window = make_overlay_window(self.mtm, frame, OverlayLevel::DimOverlay);
                let view = DragAuraView::new(self.mtm, frame);
                window.setContentView(Some(&view));
                window.setAlphaValue(0.0);
                self.auras.push((window, view, false));
            }
            let (window, view, showing) = &mut self.auras[i];
            if window.frame() != frame {
                window.setFrame_display(frame, false);
            }
            if !rects_intersect(edge_cocoa, frame) {
                if *showing {
                    fade_aura(window, AURA_FADE_OUT, 0.0);
                    *showing = false;
                }
                continue;
            }
            let edge = cocoa_to_local_flipped(edge_cocoa, frame);
            let focus = cocoa_to_local_flipped(focus_cocoa, frame);
            view.ivars().mark.set(Some(DragAuraMark {
                glow: LocalEdgeGlow {
                    edge,
                    focus_y: focus.origin.y,
                    side: glow.side,
                    intensity: glow.intensity,
                },
                color,
                a11y,
            }));
            view.setNeedsDisplay(true);
            if !*showing {
                window.orderFront(None::<&AnyObject>);
                // Keep any visible insertion ribbon or refusal medallion above the aura.
                if let Some(slot) = self.overlays.get(i)
                    && slot.window.isVisible()
                {
                    slot.window.orderFront(None::<&AnyObject>);
                }
                fade_aura(window, AURA_FADE_IN, 1.0);
                *showing = true;
            }
        }
    }

    fn show_refusal(&mut self, square: IRect) {
        let pointer = refusal_pointer_rect(square);
        self.show_glass(
            pointer,
            square,
            REFUSAL_ENTER,
            |local, bounds, is_dark, a11y| {
                let rect = refusal_medallion_rect(local, bounds);
                let tint = NSColor::systemRedColor().colorWithAlphaComponent(if is_dark {
                    0.22
                } else {
                    0.18
                });
                (rect, GlassMark::Refusal { is_dark, a11y }, tint)
            },
        );
        self.refusing = true;
    }

    /// The refusal medallion fades out while the window returns; an insertion
    /// ribbon/bar goes at once.
    fn hide(&mut self) {
        for slot in &mut self.overlays {
            if self.refusing && slot.window.isVisible() {
                fade_eased(
                    &slot.window,
                    REFUSAL_FADE,
                    0.0,
                    Some((0.23, 1.0, 0.32, 1.0)),
                );
            } else {
                slot.content.ivars().mark.set(None);
                slot.window.orderOut(None::<&AnyObject>);
            }
            slot.showing = false;
        }
        self.refusing = false;
    }

    fn remove(&mut self) {
        for slot in self.overlays.drain(..) {
            slot.window.orderOut(None::<&AnyObject>);
        }
        for (window, _, _) in self.auras.drain(..) {
            window.orderOut(None::<&AnyObject>);
        }
        self.refusing = false;
    }
}

/// Animates `window`'s opacity with an optional custom cubic-bezier curve.
fn fade_eased(window: &NSWindow, duration: f64, alpha: f64, bezier: Option<(f32, f32, f32, f32)>) {
    NSAnimationContext::beginGrouping();
    let ctx = NSAnimationContext::currentContext();
    ctx.setDuration(duration);
    if duration > 0.0
        && let Some((c1x, c1y, c2x, c2y)) = bezier
    {
        let curve = CAMediaTimingFunction::functionWithControlPoints(c1x, c1y, c2x, c2y);
        ctx.setTimingFunction(Some(&curve));
    }
    window.animator().setAlphaValue(alpha);
    NSAnimationContext::endGrouping();
}

/// Animates the overlay mark view materializing from its inset `scale(0.95)`
/// frame to `target_frame` alongside opacity `0 -> 1` using the strong ease-out
/// curve `cubic-bezier(0.23, 1.0, 0.32, 1.0)`.
fn animate_glass_materialize(
    window: &NSWindow,
    mark_view: &NSView,
    target_frame: NSRect,
    duration: f64,
) {
    NSAnimationContext::beginGrouping();
    let ctx = NSAnimationContext::currentContext();
    ctx.setDuration(duration);
    let curve = CAMediaTimingFunction::functionWithControlPoints(0.23, 1.0, 0.32, 1.0);
    ctx.setTimingFunction(Some(&curve));
    window.animator().setAlphaValue(1.0);
    mark_view.animator().setFrame(target_frame);
    NSAnimationContext::endGrouping();
}

/// Animates an aura window's opacity over `duration` seconds using the
/// `cubic-bezier(0.23, 1.0, 0.32, 1.0)` ease-out curve.
fn fade_aura(window: &NSWindow, duration: f64, alpha: f64) {
    fade_eased(window, duration, alpha, Some((0.23, 1.0, 0.32, 1.0)));
}

/// The `nosign` SF Symbol sized for the circular Liquid Glass refusal
/// medallion, in system red.
fn refusal_symbol() -> Option<Retained<NSImage>> {
    let symbol = NSImage::imageWithSystemSymbolName_accessibilityDescription(
        &NSString::from_str("nosign"),
        Some(&NSString::from_str("Drop refused")),
    )?;
    // SAFETY: an AppKit constant, read-only for the life of the process.
    let weight = unsafe { NSFontWeightSemibold };
    let configuration =
        NSImageSymbolConfiguration::configurationWithPointSize_weight(REFUSAL_GLYPH_SIZE, weight)
            .configurationByApplyingConfiguration(
                &NSImageSymbolConfiguration::configurationWithHierarchicalColor(
                    &NSColor::systemRedColor(),
                ),
            );
    symbol.imageWithSymbolConfiguration(&configuration)
}

// ── FlashMessage ────────────────────────────────────────────────────────

const FLASH_TEXT_FONT_SIZE: f64 = 30.0;

#[derive(Debug, Clone)]
struct FlashState {
    message: Retained<NSString>,
    is_badge: bool,
}

#[derive(Debug)]
struct FlashMessageViewIvars {
    state: RefCell<FlashState>,
}

define_class!(
    #[unsafe(super(NSView))]
    #[thread_kind = MainThreadOnly]
    #[name = "PaneruFlashMessageView"]
    #[ivars = FlashMessageViewIvars]
    #[derive(Debug)]
    struct FlashMessageView;

    impl FlashMessageView {
        #[unsafe(method(drawRect:))]
        fn draw_rect(&self, _dirty_rect: NSRect) {
            let state = self.ivars().state.borrow();
            let bounds = self.bounds();
            let is_badge = state.is_badge;

            // Draw at full opacity; fade-out is driven on the GPU via `NSWindow::setAlphaValue`.
            let bezel_color = NSColor::colorWithSRGBRed_green_blue_alpha(0.12, 0.12, 0.12, 0.88);
            bezel_color.setFill();
            let radius = if is_badge {
                24.0
            } else {
                bounds.size.height / 2.0
            };
            let path = NSBezierPath::bezierPathWithRoundedRect_xRadius_yRadius(
                bounds, radius, radius,
            );
            path.fill();

            let border_color = NSColor::colorWithSRGBRed_green_blue_alpha(1.0, 1.0, 1.0, 0.15);
            border_color.setStroke();
            path.setLineWidth(1.0);
            path.stroke();

            let font = if is_badge {
                NSFont::boldSystemFontOfSize(bounds.size.height * 0.62)
            } else {
                NSFont::systemFontOfSize(FLASH_TEXT_FONT_SIZE)
            };
            let color = NSColor::colorWithSRGBRed_green_blue_alpha(1.0, 1.0, 1.0, 0.95);

            // SAFETY: `defaultParagraphStyle().mutableCopy()` returns an
            // `NSMutableParagraphStyle`, which implements `setAlignment:` and
            // `setLineBreakMode:` taking `NSInteger` (`isize`) on the main thread.
            let paragraph_style = unsafe {
                let style = NSParagraphStyle::defaultParagraphStyle().mutableCopy();
                let _: () = msg_send![&style, setAlignment: 1isize]; // NSTextAlignmentCenter
                let _: () = msg_send![&style, setLineBreakMode: 4isize]; // NSLineBreakByTruncatingTail
                style
            };

            // SAFETY: `initWithString:attributes:` initializes the freshly allocated
            // `NSAttributedString` with a valid `NSString` and AppKit attribute dictionary.
            let attr_str: Retained<NSAttributedString> = unsafe {
                let font_key = NSString::from_str("NSFont");
                let color_key = NSString::from_str("NSColor");
                let para_key = NSString::from_str("NSParagraphStyle");

                let keys = [&*font_key, &*color_key, &*para_key];
                let objects = [
                    &*font as &AnyObject,
                    &*color as &AnyObject,
                    &*paragraph_style as &AnyObject,
                ];

                let attributes = NSDictionary::from_slices(&keys, &objects);
                let alloc = NSAttributedString::alloc();
                msg_send![alloc, initWithString: &*state.message, attributes: &*attributes]
            };

            // SAFETY: AppKit's `NSStringDrawing` category adds `-[NSAttributedString size]`
            // returning `NSSize`; called on the main thread during `drawRect:`.
            let text_size: NSSize = unsafe { msg_send![&attr_str, size] };

            let text_rect = if is_badge {
                NSRect::new(
                    NSPoint::new(
                        bounds.origin.x + (bounds.size.width - text_size.width) / 2.0,
                        bounds.origin.y + (bounds.size.height - text_size.height) / 2.0,
                    ),
                    text_size,
                )
            } else {
                let h_pad = 24.0;
                let available_width = (bounds.size.width - (2.0 * h_pad)).max(1.0);
                NSRect::new(
                    NSPoint::new(
                        bounds.origin.x + h_pad,
                        bounds.origin.y + (bounds.size.height - text_size.height) / 2.0,
                    ),
                    NSSize::new(available_width, text_size.height),
                )
            };

            // SAFETY: AppKit's `NSStringDrawing` category adds `-[NSAttributedString drawInRect:]`
            // taking `NSRect`; called on the main thread with an active graphics context.
            unsafe {
                let _: () = msg_send![&attr_str, drawInRect: text_rect];
            };
        }
    }
);

impl FlashMessageView {
    fn new(mtm: MainThreadMarker, frame: NSRect, state: FlashState) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(FlashMessageViewIvars {
            state: RefCell::new(state),
        });
        // SAFETY: `this` is freshly allocated on the main thread with initialized ivars,
        // and `NSView`'s `initWithFrame:` takes `NSRect` and returns `Retained<Self>`.
        unsafe { msg_send![super(this), initWithFrame: frame] }
    }

    fn set_state(&self, state: FlashState) {
        *self.ivars().state.borrow_mut() = state;
        self.setNeedsDisplay(true);
    }
}

struct FlashWindowState {
    window: Retained<NSWindow>,
    view: Retained<FlashMessageView>,
    message: String,
    top_right: NSPoint,
    size: NSSize,
}

pub struct FlashMessageManager {
    mtm: MainThreadMarker,
    active: Option<FlashWindowState>,
}

impl FlashMessageManager {
    pub fn new(mtm: MainThreadMarker) -> Self {
        Self { mtm, active: None }
    }

    pub fn show(&mut self, message: &str, opacity: f32, top_right_abs_cg: IVec2) {
        const PADDING: CGFloat = 20.0;
        let top_right_abs_cg =
            NSPoint::new(f64::from(top_right_abs_cg.x), f64::from(top_right_abs_cg.y));
        let alpha = CGFloat::from(opacity.clamp(0.0, 1.0));

        // Fast path: fade-out ticks for an unchanged message only update the
        // window's compositor alpha (no text re-measurement or view redraw).
        if let Some(state) = &mut self.active
            && state.message == message
        {
            if state.top_right != top_right_abs_cg {
                let screen_h = primary_screen_height(self.mtm);
                let frame = NSRect::new(
                    NSPoint::new(
                        top_right_abs_cg.x - state.size.width - PADDING,
                        screen_h - (top_right_abs_cg.y + state.size.height + PADDING),
                    ),
                    state.size,
                );
                state.window.setFrame_display(frame, false);
                state.top_right = top_right_abs_cg;
            }
            state.window.setAlphaValue(alpha);
            return;
        }

        let is_badge = message.chars().count() <= 2;
        let screen_h = primary_screen_height(self.mtm);
        let msg_ns = NSString::from_str(message);

        let size = if is_badge {
            NSSize::new(150.0, 150.0)
        } else {
            let font = NSFont::systemFontOfSize(FLASH_TEXT_FONT_SIZE);
            let font_key = NSString::from_str("NSFont");
            let keys = [&*font_key];
            let objects = [&*font as &AnyObject];
            let attributes = NSDictionary::from_slices(&keys, &objects);
            // SAFETY: `initWithString:attributes:` initializes the freshly allocated
            // `NSAttributedString` with a valid `NSString` and `NSFont` attribute dictionary.
            let attr_str: Retained<NSAttributedString> = unsafe {
                let alloc = NSAttributedString::alloc();
                msg_send![alloc, initWithString: &*msg_ns, attributes: &*attributes]
            };
            // SAFETY: AppKit's `NSStringDrawing` category adds `-[NSAttributedString size]`
            // returning `NSSize`; `FlashMessageManager` holds `MainThreadMarker`.
            let text_size: NSSize = unsafe { msg_send![&attr_str, size] };
            let width = (text_size.width + 48.0).clamp(140.0, 780.0);
            NSSize::new(width, 64.0)
        };

        let frame = NSRect::new(
            NSPoint::new(
                top_right_abs_cg.x - size.width - PADDING,
                screen_h - (top_right_abs_cg.y + size.height + PADDING),
            ),
            size,
        );
        let flash_state = FlashState {
            message: msg_ns,
            is_badge,
        };

        if let Some(state) = &mut self.active {
            state.view.set_state(flash_state);
            if state.window.frame() != frame {
                state.window.setFrame_display(frame, true);
            }
            state.window.setAlphaValue(alpha);
            state.window.orderFront(None::<&AnyObject>);
            state.message.clear();
            state.message.push_str(message);
            state.top_right = top_right_abs_cg;
            state.size = size;
        } else {
            let window = make_overlay_window(self.mtm, frame, OverlayLevel::FlashMessage);
            let view = FlashMessageView::new(
                self.mtm,
                NSRect::new(NSPoint::new(0.0, 0.0), size),
                flash_state,
            );
            window.setContentView(Some(&view));
            window.setAlphaValue(alpha);
            window.orderFront(None::<&AnyObject>);
            self.active = Some(FlashWindowState {
                window,
                view,
                message: message.to_string(),
                top_right: top_right_abs_cg,
                size,
            });
        }
    }

    pub fn remove(&mut self) {
        if let Some(state) = self.active.take() {
            state.window.orderOut(None::<&AnyObject>);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rect(x: CGFloat, y: CGFloat, w: CGFloat, h: CGFloat) -> NSRect {
        NSRect::new(NSPoint::new(x, y), NSSize::new(w, h))
    }

    #[test]
    fn vertical_seam_expands_into_centered_7pt_glass_filament() {
        let bounds = rect(0.0, 0.0, 1440.0, 900.0);
        let seam = rect(499.0, 32.0, 3.0, 868.0);
        let glass = insertion_glass_rect(seam, bounds);
        assert_eq!(glass.size.width, INSERTION_GLASS_THICKNESS);
        // Centered on 499 + 1.5 = 500.5 -> origin 497.0
        assert!((glass.origin.x - 497.0).abs() < 1e-6);
        assert_eq!(glass.origin.y, 32.0 + GLASS_LENGTH_INSET);
        assert_eq!(glass.size.height, 868.0 - GLASS_LENGTH_INSET * 2.0);
    }

    #[test]
    fn vertical_seam_at_left_and_right_edges_clamps_inside_display() {
        let bounds = rect(0.0, 0.0, 1440.0, 900.0);
        let left = insertion_glass_rect(rect(0.0, 32.0, 3.0, 868.0), bounds);
        assert_eq!(left.origin.x, 0.0);
        assert_eq!(left.size.width, INSERTION_GLASS_THICKNESS);

        let right = insertion_glass_rect(rect(1437.0, 32.0, 3.0, 868.0), bounds);
        assert_eq!(right.origin.x + right.size.width, 1440.0);
        assert_eq!(right.size.width, INSERTION_GLASS_THICKNESS);
    }

    #[test]
    fn horizontal_seam_expands_into_centered_7pt_glass_filament() {
        let bounds = rect(0.0, 0.0, 1440.0, 900.0);
        let seam = rect(400.0, 450.0, 500.0, 3.0);
        let glass = insertion_glass_rect(seam, bounds);
        assert_eq!(glass.size.height, INSERTION_GLASS_THICKNESS);
        // Centered on 450 + 1.5 = 451.5 -> origin 448.0
        assert!((glass.origin.y - 448.0).abs() < 1e-6);
        assert_eq!(glass.origin.x, 400.0 + GLASS_LENGTH_INSET);
        assert_eq!(glass.size.width, 500.0 - GLASS_LENGTH_INSET * 2.0);
    }

    #[test]
    fn refusal_pointer_rect_stays_on_pointers_display_within_14pt_of_edge() {
        let pointer = bevy::math::IVec2::new(1436, 896);
        let offset = crate::ecs::drag::REFUSAL_OFFSET;
        let square = IRect::from_corners(
            pointer + offset,
            pointer + offset + bevy::math::IVec2::splat(22),
        );
        // Offset square lies completely past (1440, 900), while pointer hit rect stays inside.
        assert!(square.min.x >= 1440 && square.min.y >= 900);
        let hit = refusal_pointer_rect(square);
        assert_eq!(hit, IRect::new(1436, 896, 1437, 897));
    }

    #[test]
    fn refusal_medallion_flips_above_left_at_bottom_right_corner() {
        let bounds = rect(0.0, 0.0, 1440.0, 900.0);
        let offset_x = CGFloat::from(crate::ecs::drag::REFUSAL_OFFSET.x);
        let offset_y = CGFloat::from(crate::ecs::drag::REFUSAL_OFFSET.y);

        // Interior pointer at (500, 400): stays at (+14, +14).
        let interior =
            refusal_medallion_rect(rect(500.0 + offset_x, 400.0 + offset_y, 22.0, 22.0), bounds);
        assert_eq!(interior.origin.x, 500.0 + offset_x);
        assert_eq!(interior.origin.y, 400.0 + offset_y);
        assert_eq!(interior.size.width, REFUSAL_BADGE_DIAMETER);
        assert_eq!(interior.size.height, REFUSAL_BADGE_DIAMETER);

        // Corner pointer at (1436, 896): flips above and to the left of pointer.
        let corner = refusal_medallion_rect(
            rect(1436.0 + offset_x, 896.0 + offset_y, 22.0, 22.0),
            bounds,
        );
        assert_eq!(corner.origin.x, 1436.0 - offset_x - REFUSAL_BADGE_DIAMETER);
        assert_eq!(corner.origin.y, 896.0 - offset_y - REFUSAL_BADGE_DIAMETER);
        assert!(corner.origin.x + corner.size.width <= 1440.0);
        assert!(corner.origin.y + corner.size.height <= 900.0);
    }

    #[test]
    fn flipped_to_cocoa_local_and_centered_scale_preserve_geometry() {
        let flipped = rect(100.0, 40.0, 18.0, 800.0);
        let cocoa = flipped_to_cocoa_local(flipped, 900.0);
        assert_eq!(cocoa.origin.x, 100.0);
        assert_eq!(cocoa.origin.y, 60.0);
        assert_eq!(cocoa.size, flipped.size);

        let scaled = centered_scaled_rect(cocoa, MATERIALIZE_START_SCALE);
        let orig_mid_x = cocoa.origin.x + cocoa.size.width / 2.0;
        let orig_mid_y = cocoa.origin.y + cocoa.size.height / 2.0;
        let scaled_mid_x = scaled.origin.x + scaled.size.width / 2.0;
        let scaled_mid_y = scaled.origin.y + scaled.size.height / 2.0;
        assert!((orig_mid_x - scaled_mid_x).abs() < 1e-6);
        assert!((orig_mid_y - scaled_mid_y).abs() < 1e-6);
        assert!((scaled.size.width - 18.0 * MATERIALIZE_START_SCALE).abs() < 1e-6);
    }
}
