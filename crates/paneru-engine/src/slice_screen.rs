//! The panels that show photos of hidden windows on shared display edges,
//! and the `ScreenCaptureKit` photos they show.

use std::collections::HashMap;
use std::ptr::NonNull;
use std::sync::{Arc, OnceLock};

use bevy::math::IVec2;
use block2::RcBlock;
use objc2::rc::Retained;
use objc2::runtime::AnyObject;
use objc2::{AnyThread as _, MainThreadMarker};
use objc2_app_kit::{NSColor, NSPanel, NSWindowOcclusionState};
use objc2_core_foundation::{CFData, CFRetained, CFType, CGPoint, CGRect, CGSize};
use objc2_core_graphics::{
    CGDataProvider, CGImage, CGImageAlphaInfo, CGImageByteOrderInfo, CGPreflightScreenCaptureAccess,
};
use objc2_foundation::NSError;
use objc2_quartz_core::CATransaction;
use objc2_screen_capture_kit::{
    SCContentFilter, SCScreenshotManager, SCShareableContent, SCStreamConfiguration,
    SCStreamErrorCode,
};
use tracing::debug;

use crate::ecs::shared_edge::EdgeSlice;
use crate::ecs::slice_photos::{Digest, Lookup, Photo, PhotoError, SliceScreen, Ticket};
use crate::events::{Event, EventSender};
use crate::platform::WinID;
use crate::platform::cocoa_ui::{OverlayLevel, cocoa_frame, make_layer_panel, scale_at};
use crate::platform::slice_tap::{SlicePanel, set_slice_panels};

/// Options controlling post-processing on a `ScreenCaptureKit` capture.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct CaptureOptions {
    /// Reject nearly transparent frames (off-screen windows that stopped drawing).
    pub check_blank: bool,
    /// Compute pixel digest (used by edge slices to detect unchanged frames).
    pub digest: bool,
    /// Sample opaque right-edge surface color (used by strip cover resize fill).
    pub sample_edge_color: bool,
}

impl CaptureOptions {
    /// Whether any requested post-processing step needs CPU pixel access via
    /// `CGDataProviderCopyData`.
    pub(crate) const fn needs_pixels(self) -> bool {
        self.check_blank || self.digest || self.sample_edge_color
    }
}

/// Window capture geometry and filter-cache policy.
#[derive(Clone, Copy)]
pub(crate) struct CaptureTarget {
    pub window: WinID,
    pub size: IVec2,
    pub scale: f64,
    pub reuse_filter: bool,
}

/// Caches per-window `SCContentFilter` instances so repeated captures skip
/// `SCShareableContent` enumeration.
#[derive(Default)]
pub(crate) struct WindowFilterCache {
    filters: HashMap<WinID, Arc<OnceLock<Filter>>>,
}

impl WindowFilterCache {
    pub(crate) fn retain(&mut self, keep: impl FnMut(&WinID) -> bool) {
        let mut keep = keep;
        self.filters.retain(|id, _| keep(id));
    }

    pub(crate) fn is_cached(&self, window: WinID) -> bool {
        self.filters
            .get(&window)
            .and_then(|found| found.get())
            .is_some()
    }

    pub(crate) fn forget(&mut self, window: Option<WinID>) {
        match window {
            Some(window) => {
                self.filters.remove(&window);
            }
            None => self.filters.clear(),
        }
    }

    /// Captures `target.window` at `target.size` points and `target.scale`,
    /// reusing a cached filter when `target.reuse_filter` is true and one is
    /// ready. `canceled` is checked after the asynchronous shareable-content
    /// lookup returns.
    pub(crate) fn capture_window(
        &mut self,
        target: CaptureTarget,
        options: CaptureOptions,
        canceled: impl Fn() -> bool + 'static,
        done: impl Fn(Result<Photo, PhotoError>) + Clone + 'static,
    ) {
        let CaptureTarget {
            window,
            size,
            scale,
            reuse_filter,
        } = target;
        if reuse_filter
            && let Some(filter) = self.filters.get(&window).and_then(|found| found.get())
        {
            capture(&filter.0, size, scale, options, done);
            return;
        }
        let filter = Arc::new(OnceLock::new());
        self.filters.insert(window, filter.clone());
        let found = RcBlock::new(
            move |content: *mut SCShareableContent, error: *mut NSError| {
                // SAFETY: ScreenCaptureKit passes a valid content object or null.
                let Some(content) = (unsafe { content.as_ref() }) else {
                    done(Err(photo_error(error)));
                    return;
                };
                // SAFETY: `content` is a valid `SCShareableContent` from the callback.
                let windows = unsafe { content.windows() };
                let target = windows.iter().find(|candidate| {
                    // SAFETY: `candidate` is a valid `SCWindow` from `content.windows()`.
                    let id = unsafe { candidate.windowID() };
                    id == window.cast_unsigned()
                });
                let Some(target) = target else {
                    done(Err(PhotoError::WindowGone));
                    return;
                };
                if canceled() {
                    return;
                }
                let filter = filter.get_or_init(|| {
                    // SAFETY: `target` is a valid `SCWindow` from `content.windows()`,
                    // and `SCContentFilter::alloc()` provides a freshly allocated receiver.
                    Filter(unsafe {
                        SCContentFilter::initWithDesktopIndependentWindow(
                            SCContentFilter::alloc(),
                            &target,
                        )
                    })
                });
                capture(&filter.0, size, scale, options, done.clone());
            },
        );
        // SAFETY: `found` is an `RcBlock` whose Objective-C copy keeps its captured
        // state alive until ScreenCaptureKit invokes the completion handler.
        unsafe {
            SCShareableContent::getShareableContentExcludingDesktopWindows_onScreenWindowsOnly_completionHandler(
                true, false, &found,
            );
        }
    }
}

pub struct SliceScreenOS {
    mtm: MainThreadMarker,
    events: EventSender,
    panels: HashMap<WinID, Panel>,
    /// The placed windows, their panels back to front.
    stack: Vec<WinID>,
    /// The painted panels in the order they were last brought to the front.
    fronted: Vec<WinID>,
    filters: WindowFilterCache,
}

/// A filter that `ScreenCaptureKit`'s queue makes and the main thread reuses.
struct Filter(Retained<SCContentFilter>);

// SAFETY: no one changes a filter after making it, and Apple's own samples
// share one filter across queues.
unsafe impl Send for Filter {}
// SAFETY: `SCContentFilter` is immutable once constructed and safe to share across queues.
unsafe impl Sync for Filter {}

struct Panel {
    window: Retained<NSPanel>,
    slice: EdgeSlice,
    painted: bool,
}

impl Panel {
    /// Shows the slice's part of the photo of the whole window. The layer's
    /// unit space starts at the bottom of the photo.
    fn crop(&self) {
        let Some(layer) = self.window.contentView().and_then(|view| view.layer()) else {
            return;
        };
        let (min, max) = (
            self.slice.in_window.min.as_dvec2(),
            self.slice.in_window.max.as_dvec2(),
        );
        let size = self.slice.size.as_dvec2();
        if size.x <= 0.0 || size.y <= 0.0 {
            return;
        }
        layer.setContentsRect(CGRect::new(
            CGPoint::new(min.x / size.x, 1.0 - max.y / size.y),
            CGSize::new((max.x - min.x) / size.x, (max.y - min.y) / size.y),
        ));
    }
}

impl SliceScreenOS {
    pub fn new(mtm: MainThreadMarker, events: EventSender) -> Self {
        Self {
            mtm,
            events,
            panels: HashMap::new(),
            stack: Vec::new(),
            fronted: Vec::new(),
            filters: WindowFilterCache::default(),
        }
    }

    /// Brings the painted panels to the front in stack order, so each shows
    /// above the ones before it, unless they are in that order already.
    fn restack(&mut self) {
        let painted = self
            .stack
            .iter()
            .copied()
            .filter(|id| self.panels.get(id).is_some_and(|panel| panel.painted))
            .collect::<Vec<_>>();
        if painted == self.fronted {
            return;
        }
        for id in &painted {
            if let Some(panel) = self.panels.get(id) {
                panel.window.orderFrontRegardless();
            }
        }
        debug!("edge slice panels stacked: {painted:?}");
        self.fronted = painted;
    }

    /// Tells the event tap and the window lookups where the painted panels
    /// are, the front one first.
    fn publish_panels(&self) {
        set_slice_panels(
            self.stack
                .iter()
                .rev()
                .filter_map(|window| Some((window, self.panels.get(window)?)))
                .filter(|(_, panel)| panel.painted)
                .filter_map(|(window, panel)| {
                    Some(SlicePanel {
                        panel: WinID::try_from(panel.window.windowNumber()).ok()?,
                        window: *window,
                        on_screen: panel.slice.on_screen,
                        in_window: panel.slice.in_window,
                        side: panel.slice.side,
                        cover: false,
                    })
                })
                .collect(),
        );
    }
}

impl SliceScreen for SliceScreenOS {
    fn may_photograph(&self) -> bool {
        CGPreflightScreenCaptureAccess()
    }

    fn place(&mut self, slices: &[(WinID, EdgeSlice)], remembered: &[WinID]) {
        self.filters.retain(|id| {
            remembered.contains(id) || slices.iter().any(|(showing, _)| showing == id)
        });
        self.panels.retain(|id, panel| {
            let keep = slices.iter().any(|(showing, _)| showing == id);
            if !keep {
                panel.window.orderOut(None::<&AnyObject>);
                debug!("edge slice panel closed: window {id}");
            }
            keep
        });
        self.fronted.retain(|id| self.panels.contains_key(id));
        for (id, slice) in slices {
            let frame = cocoa_frame(self.mtm, slice.on_screen);
            let panel = match self.panels.get_mut(id) {
                Some(panel) if panel.slice.on_screen == slice.on_screen => {
                    panel.slice = *slice;
                    panel.crop();
                    continue;
                }
                Some(panel) => {
                    panel.window.setFrame_display(frame, panel.painted);
                    panel.slice = *slice;
                    panel
                }
                None => {
                    let window = make_layer_panel(
                        self.mtm,
                        frame,
                        OverlayLevel::EdgeSlice,
                        false,
                        &NSColor::clearColor(),
                        false,
                    );
                    self.panels.entry(*id).or_insert(Panel {
                        window,
                        slice: *slice,
                        painted: false,
                    })
                }
            };
            panel.crop();
            let on = slice.on_screen;
            debug!(
                "edge slice panel placed: window {id} at ({},{})-({},{})",
                on.min.x, on.min.y, on.max.x, on.max.y
            );
        }
        self.stack = slices.iter().map(|(id, _)| *id).collect();
        self.restack();
        // A layer-backed panel shows a new frame only once Core Animation
        // commits, which otherwise waits for the run loop in the next frame.
        CATransaction::flush();
        self.publish_panels();
    }

    fn photograph(
        &mut self,
        window: WinID,
        slice: &EdgeSlice,
        generation: u32,
        ticket: Ticket,
        lookup: Lookup,
    ) {
        let reply = Reply {
            events: self.events.clone(),
            window,
            generation,
        };
        let scale = scale_at(self.mtm, slice.on_screen);
        if lookup != Lookup::Reuse || !self.filters.is_cached(window) {
            debug!("edge slice window looked up: window {window} generation {generation}");
        }
        self.filters.capture_window(
            CaptureTarget {
                window,
                size: slice.size,
                scale,
                reuse_filter: lookup == Lookup::Reuse,
            },
            CaptureOptions {
                check_blank: true,
                digest: true,
                sample_edge_color: false,
            },
            move || {
                let called_off = ticket.called_off();
                if called_off {
                    debug!("edge slice photo called off: window {window} generation {generation}");
                }
                called_off
            },
            move |result| reply.send(result),
        );
    }

    fn paint(&mut self, window: WinID, photo: &Photo) {
        let Some(panel) = self.panels.get_mut(&window) else {
            return;
        };
        let Some(layer) = panel.window.contentView().and_then(|view| view.layer()) else {
            return;
        };
        let image: &CFType = &photo.image;
        // SAFETY: `photo.image` is a live `CGImage`, which `CALayer::setContents`
        // accepts as layer contents.
        unsafe { layer.setContents(Some(image.as_ref())) };
        panel.crop();
        if !panel.painted {
            panel.painted = true;
            debug!("edge slice panel shown: window {window}");
            self.restack();
            self.publish_panels();
        }
    }

    fn seen(&self, window: WinID) -> bool {
        self.panels.get(&window).is_some_and(|panel| {
            panel
                .window
                .occlusionState()
                .contains(NSWindowOcclusionState::Visible)
        })
    }
}

/// Where the photo of one ask goes. `ScreenCaptureKit` calls back on its own
/// queue, so the photo travels to the main thread as an [`Event`].
#[derive(Clone)]
struct Reply {
    events: EventSender,
    window: WinID,
    generation: u32,
}

impl Reply {
    fn send(&self, result: Result<Photo, PhotoError>) {
        _ = self.events.send(Event::SlicePhoto {
            window_id: self.window,
            generation: self.generation,
            result,
        });
    }
}

/// Why `ScreenCaptureKit` gave no photo, from the error it passed.
pub(crate) fn photo_error(error: *mut NSError) -> PhotoError {
    // SAFETY: ScreenCaptureKit passes a valid error or null.
    let error = unsafe { error.as_ref() };
    debug!("photo failed: {error:?}");
    if error.is_some_and(|error| error.code() == SCStreamErrorCode::UserDeclined.0) {
        PhotoError::Refused
    } else {
        PhotoError::Failed
    }
}

/// Photographs what `filter` shows, at `size` points and `scale` pixels per
/// point, and hands the photo, or why there is none, to `done`.
pub(crate) fn capture(
    filter: &SCContentFilter,
    size: IVec2,
    scale: f64,
    options: CaptureOptions,
    done: impl Fn(Result<Photo, PhotoError>) + 'static,
) {
    let configuration = configuration(size, scale);
    let taken = RcBlock::new(move |image: *mut CGImage, error: *mut NSError| {
        let Some(image) = NonNull::new(image) else {
            done(Err(photo_error(error)));
            return;
        };
        // SAFETY: a non-null image that ScreenCaptureKit lends to this call.
        let image = unsafe { CFRetained::retain(image) };
        done(process_captured_image(image, options));
    });
    // SAFETY: `filter` and `configuration` are valid ScreenCaptureKit objects, and
    // `taken` is an `RcBlock` whose Objective-C copy keeps its captures alive until invoked.
    unsafe {
        SCScreenshotManager::captureImageWithFilter_configuration_completionHandler(
            filter,
            &configuration,
            Some(&taken),
        );
    }
}

/// Runs the requested CPU post-processing on a captured `CGImage`.
///
/// Skips `CGDataProviderCopyData` entirely when no post-processing option needs
/// raw pixels (for example, desktop wallpaper covers).
fn process_captured_image(
    image: CFRetained<CGImage>,
    options: CaptureOptions,
) -> Result<Photo, PhotoError> {
    if !options.needs_pixels() {
        return Ok(Photo {
            digest: Digest(0),
            image,
            edge_color: None,
        });
    }
    let data = pixels(&image);
    // SAFETY: the bytes stay put while `data` lives, and nothing writes
    // to an image ScreenCaptureKit handed over.
    let pixels = data
        .as_deref()
        .map_or(&[][..], |data| unsafe { data.as_bytes_unchecked() });
    if options.check_blank && blank(&image, pixels) {
        debug!("photo is blank");
        return Err(PhotoError::Blank);
    }
    let digest = if options.digest {
        digest(&image, pixels)
    } else {
        Digest(0)
    };
    let edge_color = options
        .sample_edge_color
        .then(|| sample_right_edge_color(&image, pixels))
        .flatten();
    Ok(Photo {
        digest,
        image,
        edge_color,
    })
}

/// Photographs the whole window, `size` in points, at `scale` pixels per
/// point, with no cursor and no shadow. It sets no source rectangle: one
/// makes `ScreenCaptureKit` leave out the part of the window off screen, so a
/// tucked window, which shows 1 point, photographed blank (#451).
fn configuration(size: IVec2, scale: f64) -> Retained<SCStreamConfiguration> {
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "bounded non-negative pixel cast"
    )]
    let pixels = |points: i32| (f64::from(points) * scale).round().max(1.0) as usize;
    // SAFETY: `SCStreamConfiguration::new` takes no arguments and allocates a valid
    // configuration object.
    let configuration = unsafe { SCStreamConfiguration::new() };
    // SAFETY: `configuration` is exclusively owned here and `pixels(...)` clamps both
    // dimensions to at least 1 pixel.
    unsafe {
        configuration.setWidth(pixels(size.x));
        configuration.setHeight(pixels(size.y));
        configuration.setShowsCursor(false);
        configuration.setIgnoreShadowsSingleWindow(true);
    }
    configuration
}

/// The bytes of `image`, when Core Graphics can give them.
fn pixels(image: &CGImage) -> Option<CFRetained<CFData>> {
    CGImage::data_provider(Some(image)).and_then(|provider| CGDataProvider::data(Some(&provider)))
}

/// Whether nearly all of `image` is clear. Some apps, such as Notion, stop
/// drawing while their window is off screen, and their photo then shows
/// only a 1-pixel border. The samples start inside the edges to skip it.
fn blank(image: &CGImage, pixels: &[u8]) -> bool {
    const STEP: usize = 8;
    let alpha = CGImage::alpha_info(Some(image));
    let width = CGImage::width(Some(image));
    let row = CGImage::bytes_per_row(Some(image));
    if (alpha != CGImageAlphaInfo::PremultipliedFirst
        && alpha != CGImageAlphaInfo::PremultipliedLast)
        || CGImage::bits_per_pixel(Some(image)) != 32
        || row < width * 4
    {
        return false;
    }
    let (mut clear, mut sampled) = (0_usize, 0_usize);
    for line in pixels.chunks_exact(row).skip(STEP / 2).step_by(STEP) {
        for x in (STEP / 2..width).step_by(STEP) {
            sampled += 1;
            // A premultiplied pixel with no alpha has no colour either.
            if line[x * 4..x * 4 + 4] == [0; 4] {
                clear += 1;
            }
        }
    }
    sampled > 0 && clear * 100 >= sampled * 99
}

/// How the bytes of one 32-bit pixel hold its channels: where red, green,
/// blue and alpha sit, and whether the colour is premultiplied by alpha.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PixelFormat {
    width: usize,
    height: usize,
    row: usize,
    /// The byte of red, green and blue, and of alpha if the pixel has one.
    rgb: [usize; 3],
    alpha: Option<usize>,
    premultiplied: bool,
}

impl PixelFormat {
    /// The format of `image`, if its pixels are 8-bit channels packed in 32
    /// bits, the format `ScreenCaptureKit` gives.
    fn of(image: &CGImage) -> Option<Self> {
        if CGImage::bits_per_pixel(Some(image)) != 32
            || CGImage::bits_per_component(Some(image)) != 8
        {
            return None;
        }
        let alpha = CGImage::alpha_info(Some(image));
        // Where alpha sits in the pixel as a 32-bit word: first is its high
        // byte. A word in the default or big byte order keeps that order in
        // memory, and a little-endian one turns it around.
        let (first, premultiplied, skip) = match alpha {
            CGImageAlphaInfo::PremultipliedFirst => (true, true, false),
            CGImageAlphaInfo::PremultipliedLast => (false, true, false),
            CGImageAlphaInfo::First => (true, false, false),
            CGImageAlphaInfo::Last => (false, false, false),
            CGImageAlphaInfo::NoneSkipFirst => (true, false, true),
            CGImageAlphaInfo::NoneSkipLast => (false, false, true),
            _ => return None,
        };
        let little = match CGImage::byte_order_info(Some(image)) {
            CGImageByteOrderInfo::OrderDefault | CGImageByteOrderInfo::Order32Big => false,
            CGImageByteOrderInfo::Order32Little => true,
            _ => return None,
        };
        // The word's bytes from high to low: alpha, then red, green, blue,
        // or red, green, blue, then alpha.
        let (rgb, a) = if first {
            ([1, 2, 3], 0)
        } else {
            ([0, 1, 2], 3)
        };
        let place = |byte: usize| if little { 3 - byte } else { byte };
        Some(Self {
            width: CGImage::width(Some(image)),
            height: CGImage::height(Some(image)),
            row: CGImage::bytes_per_row(Some(image)),
            rgb: rgb.map(place),
            alpha: (!skip).then_some(place(a)),
            premultiplied,
        })
    }
}

/// The colour of the opaque surface of `image` near its right edge, as red,
/// green, blue and alpha from 0 to 1 in the image's colour space: the
/// average of 16 points from 20% to 80% of its height, on a column inside
/// the edge that skips a window's border and rounded corners. `None` when
/// no point there is opaque, or the pixels are in another format.
pub(crate) fn sample_right_edge_color(image: &CGImage, pixels: &[u8]) -> Option<[f64; 4]> {
    edge_color(PixelFormat::of(image)?, pixels)
}

/// The colour [`sample_right_edge_color`] samples, from pixels in `format`.
fn edge_color(format: PixelFormat, pixels: &[u8]) -> Option<[f64; 4]> {
    /// How many points are sampled down the column.
    const SAMPLES: usize = 16;
    /// The least alpha of a point that counts as opaque surface.
    const OPAQUE: u8 = 200;
    let PixelFormat {
        width, height, row, ..
    } = format;
    if width == 0 || height == 0 || row < width * 4 {
        return None;
    }
    let x = width.saturating_sub((width / 20).clamp(12, 48));
    let (top, span) = (height / 5, height * 3 / 5);
    let (mut sum, mut count) = ([0.0_f64; 3], 0_u32);
    for sample in 0..SAMPLES {
        let y = top + span * sample / (SAMPLES - 1);
        let start = y.min(height - 1) * row + x * 4;
        let Some(pixel) = pixels.get(start..start + 4) else {
            continue;
        };
        let alpha = format.alpha.map_or(u8::MAX, |byte| pixel[byte]);
        if alpha < OPAQUE {
            continue;
        }
        let scale = if format.premultiplied {
            f64::from(alpha)
        } else {
            f64::from(u8::MAX)
        };
        for (total, byte) in sum.iter_mut().zip(format.rgb) {
            *total += (f64::from(pixel[byte]) / scale).min(1.0);
        }
        count += 1;
    }
    if count == 0 {
        return None;
    }
    let [r, g, b] = sum.map(|total| total / f64::from(count));
    Some([r, g, b, 1.0])
}

#[inline]
#[expect(
    clippy::cast_possible_truncation,
    reason = "explicit low/high 64-bit split of a 128-bit product"
)]
const fn folded_mul(a: u64, b: u64) -> u64 {
    let prod = (a as u128).wrapping_mul(b as u128);
    (prod as u64) ^ ((prod >> 64) as u64)
}

/// Fast non-cryptographic 64-bit fingerprint over image dimensions and every
/// pixel byte, using 8 independent folded-multiply lanes to saturate memory
/// bandwidth on Retina framebuffers without `SipHash` overhead.
fn digest_bytes(width: usize, height: usize, pixels: &[u8]) -> Digest {
    const P1: u64 = 0x9E37_79B1_85EB_CA87;
    const P2: u64 = 0xC2B2_AE3D_27D4_EB4F;
    const P3: u64 = 0x1656_67B1_9E37_79F9;
    const P4: u64 = 0x85EB_CA77_C2B2_AE63;
    const P5: u64 = 0x27D4_EB2F_1656_67C5;

    let mut s0 = folded_mul(width as u64, P1) ^ P5;
    let mut s1 = folded_mul(height as u64, P2) ^ P1;
    let mut s2 = folded_mul(pixels.len() as u64, P3) ^ P2;
    let mut s3 = P4;
    let mut s4 = P5;
    let mut s5 = P1 ^ P3;
    let mut s6 = P2 ^ P4;
    let mut s7 = P3 ^ P5;

    let (chunks, rem) = pixels.as_chunks::<64>();
    for chunk in chunks {
        let (words, _) = chunk.as_chunks::<8>();
        s0 = folded_mul(s0 ^ u64::from_le_bytes(words[0]), P1);
        s1 = folded_mul(s1 ^ u64::from_le_bytes(words[1]), P2);
        s2 = folded_mul(s2 ^ u64::from_le_bytes(words[2]), P3);
        s3 = folded_mul(s3 ^ u64::from_le_bytes(words[3]), P4);
        s4 = folded_mul(s4 ^ u64::from_le_bytes(words[4]), P5);
        s5 = folded_mul(s5 ^ u64::from_le_bytes(words[5]), P1);
        s6 = folded_mul(s6 ^ u64::from_le_bytes(words[6]), P2);
        s7 = folded_mul(s7 ^ u64::from_le_bytes(words[7]), P3);
    }

    let mut acc = folded_mul(s0 ^ P2, P1)
        ^ folded_mul(s1 ^ P3, P2)
        ^ folded_mul(s2 ^ P4, P3)
        ^ folded_mul(s3 ^ P5, P4)
        ^ folded_mul(s4 ^ P1, P5)
        ^ folded_mul(s5 ^ P2, P3)
        ^ folded_mul(s6 ^ P3, P4)
        ^ folded_mul(s7 ^ P4, P1);

    let (words, tail) = rem.as_chunks::<8>();
    for &word in words {
        acc = folded_mul(acc ^ u64::from_le_bytes(word), P1);
    }
    if !tail.is_empty() {
        let mut last = [0_u8; 8];
        last[..tail.len()].copy_from_slice(tail);
        acc = folded_mul(acc ^ u64::from_le_bytes(last), P2);
        acc = folded_mul(acc ^ (tail.len() as u64), P3);
    }
    Digest(folded_mul(acc ^ (pixels.len() as u64), P5))
}

fn digest(image: &CGImage, pixels: &[u8]) -> Digest {
    digest_bytes(
        CGImage::width(Some(image)),
        CGImage::height(Some(image)),
        pixels,
    )
}

#[cfg(test)]
mod tests {
    use objc2_core_foundation::{CFRetained, CGPoint, CGRect, CGSize};
    use objc2_core_graphics::{
        CGBitmapContextCreate, CGBitmapContextCreateImage, CGColorSpace, CGContext, CGImage,
        CGImageAlphaInfo, CGImageByteOrderInfo,
    };

    use bevy::math::IVec2;
    use objc2_screen_capture_kit::SCStreamConfiguration;

    use super::{
        CaptureOptions, PixelFormat, blank, configuration, digest_bytes, edge_color, pixels,
        process_captured_image, sample_right_edge_color,
    };
    use crate::ecs::slice_photos::{Digest, PhotoError};

    /// A source rectangle makes `ScreenCaptureKit` leave out the part of a
    /// window off screen, so every photo of a tucked window, which shows 1
    /// point, came back blank (#451).
    #[test]
    fn a_photo_asks_for_the_whole_window_with_no_source_rectangle() {
        let asked = configuration(IVec2::new(2560, 1410), 2.0);
        // SAFETY: plain property reads of configurations this test owns.
        let (rect, default, width, height) = unsafe {
            (
                asked.sourceRect(),
                SCStreamConfiguration::new().sourceRect(),
                asked.width(),
                asked.height(),
            )
        };
        assert_eq!(rect, default, "the source rectangle is left at its default");
        assert_eq!(
            (width, height),
            (5120, 2820),
            "the whole window at 2 pixels per point"
        );
    }

    /// A clear 64 by 48 photo with `width` by `height` pixels drawn opaque
    /// from its corner.
    fn photo(width: f64, height: f64) -> CFRetained<CGImage> {
        let space = CGColorSpace::new_device_rgb();
        // SAFETY: a null buffer asks Core Graphics to allocate a clear one.
        let context = unsafe {
            CGBitmapContextCreate(
                std::ptr::null_mut(),
                64,
                48,
                8,
                0,
                space.as_deref(),
                CGImageAlphaInfo::PremultipliedLast.0,
            )
        }
        .expect("a bitmap context");
        CGContext::set_rgb_fill_color(Some(&context), 1.0, 1.0, 1.0, 1.0);
        CGContext::fill_rect(
            Some(&context),
            CGRect::new(CGPoint::new(0.0, 0.0), CGSize::new(width, height)),
        );
        CGBitmapContextCreateImage(Some(&context)).expect("an image")
    }

    fn is_blank(image: &CGImage) -> bool {
        let data = pixels(image);
        // SAFETY: a test image nothing writes to.
        blank(
            image,
            data.as_deref()
                .map_or(&[][..], |data| unsafe { data.as_bytes_unchecked() }),
        )
    }

    #[test]
    fn a_photo_that_shows_only_a_border_is_blank() {
        assert!(is_blank(&photo(1.0, 48.0)));
    }

    #[test]
    fn a_photo_with_a_little_drawn_is_not_blank() {
        assert!(!is_blank(&photo(16.0, 16.0)));
    }

    /// A clear 200 by 100 photo, in the pixel layout `info` gives, with its
    /// right part from x 150 filled with `rgba`.
    fn edge_photo(info: u32, rgba: [f64; 4]) -> CFRetained<CGImage> {
        let space = CGColorSpace::new_device_rgb();
        // SAFETY: a null buffer asks Core Graphics to allocate a clear one.
        let context = unsafe {
            CGBitmapContextCreate(std::ptr::null_mut(), 200, 100, 8, 0, space.as_deref(), info)
        }
        .expect("a bitmap context");
        let [r, g, b, a] = rgba;
        CGContext::set_rgb_fill_color(Some(&context), r, g, b, a);
        CGContext::fill_rect(
            Some(&context),
            CGRect::new(CGPoint::new(150.0, 0.0), CGSize::new(50.0, 100.0)),
        );
        CGBitmapContextCreateImage(Some(&context)).expect("an image")
    }

    fn edge_of(image: &CGImage) -> Option<[f64; 4]> {
        let data = pixels(image);
        // SAFETY: a test image nothing writes to.
        sample_right_edge_color(
            image,
            data.as_deref()
                .map_or(&[][..], |data| unsafe { data.as_bytes_unchecked() }),
        )
    }

    fn assert_color(found: Option<[f64; 4]>, want: [f64; 4]) {
        let found = found.expect("an edge colour");
        assert!(
            found
                .iter()
                .zip(want)
                .all(|(found, want)| (found - want).abs() < 2.0 / 255.0),
            "found {found:?}, want {want:?}"
        );
    }

    #[test]
    fn the_edge_colour_of_an_rgba_photo() {
        let image = edge_photo(CGImageAlphaInfo::PremultipliedLast.0, [0.2, 0.4, 0.6, 1.0]);
        assert_color(edge_of(&image), [0.2, 0.4, 0.6, 1.0]);
    }

    /// `ScreenCaptureKit` hands over BGRA pixels: alpha first in a
    /// little-endian word.
    #[test]
    fn the_edge_colour_of_a_bgra_photo() {
        let image = edge_photo(
            CGImageAlphaInfo::PremultipliedFirst.0 | CGImageByteOrderInfo::Order32Little.0,
            [0.8, 0.3, 0.1, 1.0],
        );
        assert_color(edge_of(&image), [0.8, 0.3, 0.1, 1.0]);
    }

    #[test]
    fn a_photo_clear_at_its_right_edge_has_no_edge_colour() {
        let image = edge_photo(CGImageAlphaInfo::PremultipliedLast.0, [0.0, 0.0, 0.0, 0.0]);
        assert_eq!(edge_of(&image), None);
    }

    /// A translucent surface is no opaque surface to fill with.
    #[test]
    fn a_translucent_right_edge_has_no_edge_colour() {
        let image = edge_photo(CGImageAlphaInfo::PremultipliedLast.0, [1.0, 1.0, 1.0, 0.5]);
        assert_eq!(edge_of(&image), None);
    }

    fn rgba(width: usize, height: usize) -> PixelFormat {
        PixelFormat {
            width,
            height,
            row: width * 4,
            rgb: [0, 1, 2],
            alpha: Some(3),
            premultiplied: true,
        }
    }

    #[test]
    fn an_empty_or_short_photo_has_no_edge_colour() {
        assert_eq!(edge_color(rgba(0, 10), &[]), None);
        assert_eq!(edge_color(rgba(10, 0), &[]), None);
        // Fewer bytes than the format says: no sample reads past them.
        assert_eq!(edge_color(rgba(64, 64), &[255; 64]), None);
    }

    /// A photo narrower than the column inside the edge samples its left
    /// column.
    #[test]
    fn a_narrow_photo_samples_its_first_column() {
        let found = edge_color(rgba(4, 4), &[51, 102, 153, 255].repeat(16));
        assert_color(found, [0.2, 0.4, 0.6, 1.0]);
    }

    /// Pixels in a format other than 8-bit channels in 32 bits, such as 16
    /// bits a channel, give no edge colour rather than a wrong one.
    #[test]
    fn a_photo_of_another_pixel_format_has_no_edge_colour() {
        let space = CGColorSpace::new_device_rgb();
        // SAFETY: a null buffer asks Core Graphics to allocate a clear one.
        let context = unsafe {
            CGBitmapContextCreate(
                std::ptr::null_mut(),
                32,
                32,
                16,
                0,
                space.as_deref(),
                CGImageAlphaInfo::PremultipliedLast.0,
            )
        }
        .expect("a bitmap context");
        CGContext::set_rgb_fill_color(Some(&context), 1.0, 1.0, 1.0, 1.0);
        CGContext::fill_rect(
            Some(&context),
            CGRect::new(CGPoint::new(0.0, 0.0), CGSize::new(32.0, 32.0)),
        );
        let image = CGBitmapContextCreateImage(Some(&context)).expect("an image");
        assert_eq!(PixelFormat::of(&image), None);
        assert_eq!(edge_of(&image), None);
    }

    #[test]
    fn capture_options_skip_pixel_readback_only_when_all_post_processing_is_off() {
        let desktop = CaptureOptions {
            check_blank: false,
            digest: false,
            sample_edge_color: false,
        };
        assert!(!desktop.needs_pixels());
        assert!(
            CaptureOptions {
                check_blank: true,
                digest: false,
                sample_edge_color: false,
            }
            .needs_pixels()
        );
        assert!(
            CaptureOptions {
                check_blank: false,
                digest: true,
                sample_edge_color: false,
            }
            .needs_pixels()
        );
        assert!(
            CaptureOptions {
                check_blank: false,
                digest: false,
                sample_edge_color: true,
            }
            .needs_pixels()
        );
    }

    #[test]
    fn process_captured_image_respects_check_blank_and_digest_options() {
        let blank_image = photo(1.0, 48.0);
        assert!(matches!(
            process_captured_image(
                blank_image.clone(),
                CaptureOptions {
                    check_blank: true,
                    digest: true,
                    sample_edge_color: false,
                },
            ),
            Err(PhotoError::Blank)
        ));
        let desktop = process_captured_image(
            blank_image,
            CaptureOptions {
                check_blank: false,
                digest: false,
                sample_edge_color: false,
            },
        )
        .expect("desktop capture bypasses blank check and pixel readback");
        assert_eq!(desktop.digest, Digest(0));
        assert_eq!(desktop.edge_color, None);

        let drawn = process_captured_image(
            photo(16.0, 16.0),
            CaptureOptions {
                check_blank: true,
                digest: true,
                sample_edge_color: false,
            },
        )
        .expect("drawn window capture succeeds");
        let drawn_again = process_captured_image(
            photo(16.0, 16.0),
            CaptureOptions {
                check_blank: true,
                digest: true,
                sample_edge_color: false,
            },
        )
        .expect("second identical capture succeeds");
        let different = process_captured_image(
            photo(24.0, 16.0),
            CaptureOptions {
                check_blank: true,
                digest: true,
                sample_edge_color: false,
            },
        )
        .expect("changed capture succeeds");
        assert_eq!(drawn.digest, drawn_again.digest);
        assert_ne!(drawn.digest, different.digest);
    }

    #[test]
    fn digest_bytes_detects_dimension_length_and_every_single_byte_change() {
        assert_ne!(
            digest_bytes(64, 48, &[0; 16]),
            digest_bytes(48, 64, &[0; 16])
        );
        assert_ne!(
            digest_bytes(64, 48, &[1, 2, 3]),
            digest_bytes(64, 48, &[1, 2, 3, 0])
        );
        assert_ne!(digest_bytes(64, 48, &[]), digest_bytes(64, 48, &[0]));

        // Cover 2 full 64-byte blocks (all 8 lanes) + 8-byte remainder + 7-byte tail.
        let base: Vec<u8> = (0_u8..143)
            .map(|i| i.wrapping_mul(37).wrapping_add(11))
            .collect();
        let expected = digest_bytes(143, 1, &base);
        assert_eq!(digest_bytes(143, 1, &base), expected);
        for index in 0..base.len() {
            let mut mutated = base.clone();
            mutated[index] ^= 1;
            assert_ne!(
                digest_bytes(143, 1, &mutated),
                expected,
                "single-bit flip at byte {index} must change digest"
            );
        }
    }
}
