//! Shared `ScreenCaptureKit` preflight/enumeration caches, window-filter
//! caching, and image post-processing used by edge slices, strip covers, and
//! overview previews.

use std::collections::HashMap;
use std::ptr::NonNull;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use bevy::math::IVec2;
use block2::RcBlock;
use objc2::AnyThread as _;
use objc2::rc::Retained;
use objc2_core_foundation::{CFData, CFDictionary, CFNumber, CFRetained, CGPoint, CGRect, CGSize};
use objc2_core_graphics::{
    CGBitmapContextCreate, CGBlendMode, CGColorSpace, CGColorSpaceModel, CGContext, CGDataProvider,
    CGDirectDisplayID, CGImage, CGImageAlphaInfo, CGImageByteOrderInfo, CGInterpolationQuality,
    CGPreflightScreenCaptureAccess,
};
use objc2_foundation::{NSArray, NSError};
use objc2_io_surface::{
    IOSurfaceLockOptions, IOSurfaceRef, kIOSurfaceBytesPerElement, kIOSurfaceColorSpace,
    kIOSurfaceHeight, kIOSurfacePixelFormat, kIOSurfaceWidth,
};
use objc2_screen_capture_kit::{
    SCContentFilter, SCScreenshotManager, SCShareableContent, SCStreamConfiguration,
    SCStreamErrorCode, SCWindow,
};
use tracing::debug;

use crate::ecs::slice_photos::{Digest, Photo, PhotoError, Picture, SharedPicture};
use crate::platform::WinID;

/// How long a positive `CGPreflightScreenCaptureAccess()` result stays cached.
/// If permission is revoked mid-session, macOS either restarts the process or
/// returns `SCStreamErrorCode::UserDeclined` on capture, which invalidates the
/// cache immediately via [`invalidate_capture_caches`].
const PREFLIGHT_GRANTED_TTL: Duration = Duration::from_secs(30);

/// How long a negative `CGPreflightScreenCaptureAccess()` result stays cached
/// across both `SliceScreenOS` and `CoverScreenOS` so denied polling does not
/// double-hit `tccd` while still detecting a newly granted permission quickly.
const PREFLIGHT_DENIED_TTL: Duration = Duration::from_secs(5);

/// How long a shared `SCShareableContent` snapshot is reused across window and
/// desktop capture lookups before re-enumerating with `ScreenCaptureKit`.
const SHAREABLE_CONTENT_TTL: Duration = Duration::from_secs(5);

/// Maximum width of the downsampled interior grid used for blank detection
/// (`128 * 96 * 4 = 48 KiB` instead of ~58 MiB on 5K).
const SAMPLE_GRID_MAX_WIDTH: usize = 128;

/// Maximum height of the downsampled interior grid used for blank detection.
const SAMPLE_GRID_MAX_HEIGHT: usize = 96;

/// Native 32-bit premultiplied BGRA bitmap info matching `ScreenCaptureKit`.
const BGRA8888_BITMAP_INFO: u32 =
    CGImageAlphaInfo::PremultipliedFirst.0 | CGImageByteOrderInfo::Order32Little.0;

static NEXT_PHOTO_DIGEST: AtomicU64 = AtomicU64::new(1);

fn next_photo_digest() -> Digest {
    let id = NEXT_PHOTO_DIGEST.fetch_add(1, Ordering::Relaxed);
    if id == 0 {
        Digest(NEXT_PHOTO_DIGEST.fetch_add(1, Ordering::Relaxed))
    } else {
        Digest(id)
    }
}

/// Caches `CGPreflightScreenCaptureAccess()` results across edge slices, strip
/// covers, and overview previews to avoid repeated `tccd` XPC checks.
struct PreflightCache {
    cached: Option<(bool, Instant)>,
}

impl PreflightCache {
    const fn new() -> Self {
        Self { cached: None }
    }

    fn check(&mut self, now: Instant, probe: impl FnOnce() -> bool) -> bool {
        if let Some((allowed, checked_at)) = self.cached {
            let ttl = if allowed {
                PREFLIGHT_GRANTED_TTL
            } else {
                PREFLIGHT_DENIED_TTL
            };
            if now.saturating_duration_since(checked_at) < ttl {
                return allowed;
            }
        }
        let allowed = probe();
        self.cached = Some((allowed, now));
        allowed
    }

    fn invalidate(&mut self) {
        self.cached = None;
    }
}

static PREFLIGHT_CACHE: Mutex<PreflightCache> = Mutex::new(PreflightCache::new());

fn query_screen_capture_access() -> bool {
    CGPreflightScreenCaptureAccess()
}

/// Checks whether macOS allows screen capture, sharing a TTL-bounded cache
/// across `SliceScreenOS`, `CoverScreenOS`, and `OverviewScreenOS`.
pub(crate) fn preflight_screen_capture_access() -> bool {
    let mut cache = PREFLIGHT_CACHE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    cache.check(Instant::now(), query_screen_capture_access)
}

/// An immutable `SCShareableContent` snapshot shared across capture lookups.
#[derive(Clone)]
pub(crate) struct ShareableSnapshot(Retained<SCShareableContent>);

impl ShareableSnapshot {
    pub(crate) fn content(&self) -> &SCShareableContent {
        &self.0
    }
}

// SAFETY: `SCShareableContent` is an immutable snapshot returned by
// ScreenCaptureKit's completion handler and safe to share across queues.
unsafe impl Send for ShareableSnapshot {}
// SAFETY: `SCShareableContent` is immutable after creation.
unsafe impl Sync for ShareableSnapshot {}

/// Returns the windows listed by a valid `SCShareableContent` snapshot.
pub(crate) fn shareable_windows(content: &SCShareableContent) -> Retained<NSArray<SCWindow>> {
    // SAFETY: `content` is a valid immutable `SCShareableContent` snapshot.
    unsafe { content.windows() }
}

/// Finds the `SCWindow` matching `window_id` inside `content`.
pub(crate) fn find_shareable_window(
    content: &SCShareableContent,
    window_id: WinID,
) -> Option<Retained<SCWindow>> {
    let target_id = window_id.cast_unsigned();
    shareable_windows(content).iter().find(|candidate| {
        // SAFETY: `candidate` is a valid `SCWindow` from `content.windows()`.
        (unsafe { candidate.windowID() }) == target_id
    })
}

/// Whether `content` lists an `SCWindow` with `window_id`.
pub(crate) fn has_shareable_window(content: &SCShareableContent, window_id: WinID) -> bool {
    find_shareable_window(content, window_id).is_some()
}

/// Builds an immutable `SCContentFilter` targeting a single desktop-independent
/// `SCWindow`.
pub(crate) fn desktop_independent_filter(window: &SCWindow) -> Retained<SCContentFilter> {
    // SAFETY: `window` is a valid `SCWindow` and `SCContentFilter::alloc()`
    // provides a freshly allocated receiver.
    unsafe { SCContentFilter::initWithDesktopIndependentWindow(SCContentFilter::alloc(), window) }
}

type ShareableWaiter<T, E> = Box<dyn FnOnce(Result<T, E>) + Send + 'static>;

/// Wraps a coalesced waiter so that if the shared in-flight snapshot does not
/// satisfy its predicate (for example, a window created after that enumeration
/// started), it runs one fresh direct fetch before delivering the result.
fn coalesced_waiter<T, E>(
    satisfies: impl FnOnce(&T) -> bool + Send + 'static,
    done: impl FnOnce(Result<T, E>) + Send + 'static,
    refetch: impl FnOnce(Box<dyn FnOnce(Result<T, E>) + Send + 'static>) + Send + 'static,
) -> ShareableWaiter<T, E>
where
    T: 'static,
    E: 'static,
{
    Box::new(move |result| {
        if let Ok(ref snap) = result
            && !satisfies(snap)
        {
            refetch(Box::new(done));
        } else {
            done(result);
        }
    })
}

/// TTL-bounded cache with epoch invalidation and in-flight request coalescing
/// so concurrent or back-to-back window lookups trigger only one
/// `SCShareableContent` call (and one `tccd` authorization check).
struct ShareableCache<T, E> {
    snapshot: Option<(T, Instant)>,
    epoch: u64,
    in_flight_epoch: Option<u64>,
    waiters: Vec<(u64, ShareableWaiter<T, E>)>,
}

impl<T: Clone, E> ShareableCache<T, E> {
    const fn new() -> Self {
        Self {
            snapshot: None,
            epoch: 0,
            in_flight_epoch: None,
            waiters: Vec::new(),
        }
    }

    fn try_hit(
        &self,
        now: Instant,
        ttl: Duration,
        satisfies: impl FnOnce(&T) -> bool,
    ) -> Option<T> {
        let (snap, taken_at) = self.snapshot.as_ref()?;
        (now.saturating_duration_since(*taken_at) < ttl && satisfies(snap)).then(|| snap.clone())
    }

    fn has_in_flight_current(&self) -> bool {
        self.in_flight_epoch == Some(self.epoch)
    }

    fn enqueue(&mut self, waiter: ShareableWaiter<T, E>) -> Option<u64> {
        let epoch = self.epoch;
        self.waiters.push((epoch, waiter));
        if self.in_flight_epoch == Some(epoch) {
            None
        } else {
            self.in_flight_epoch = Some(epoch);
            Some(epoch)
        }
    }

    fn complete(
        &mut self,
        fetch_epoch: u64,
        now: Instant,
        result: &Result<T, E>,
    ) -> Vec<ShareableWaiter<T, E>> {
        if self.in_flight_epoch == Some(fetch_epoch) {
            self.in_flight_epoch = None;
        }
        if fetch_epoch == self.epoch {
            match result {
                Ok(snap) => self.snapshot = Some((snap.clone(), now)),
                Err(_) => self.snapshot = None,
            }
        }
        let mut ready = Vec::new();
        let mut remaining = Vec::new();
        for (epoch, waiter) in std::mem::take(&mut self.waiters) {
            if epoch == fetch_epoch {
                ready.push(waiter);
            } else {
                remaining.push((epoch, waiter));
            }
        }
        self.waiters = remaining;
        ready
    }

    fn invalidate(&mut self) {
        self.snapshot = None;
        self.epoch = self.epoch.wrapping_add(1);
    }
}

static SHAREABLE_CONTENT: Mutex<ShareableCache<ShareableSnapshot, PhotoError>> =
    Mutex::new(ShareableCache::new());

/// Drops cached preflight and `SCShareableContent` state (for example on a
/// `UserDeclined` refusal so a subsequent config reload queries macOS fresh).
pub(crate) fn invalidate_capture_caches() {
    PREFLIGHT_CACHE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .invalidate();
    invalidate_shareable_content();
}

/// Drops the cached `SCShareableContent` snapshot and advances the epoch so an
/// in-flight enumeration from before a newly created engine panel cannot
/// populate the cache or capture later lookups.
pub(crate) fn invalidate_shareable_content() {
    SHAREABLE_CONTENT
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .invalidate();
}

/// Enumerates a fresh `SCShareableContent` snapshot directly from
/// `ScreenCaptureKit`, bypassing [`SHAREABLE_CONTENT`].
pub(crate) fn fetch_shareable_content(
    done: impl FnOnce(Result<ShareableSnapshot, PhotoError>) + Send + 'static,
) {
    let done = Mutex::new(Some(done));
    let found = RcBlock::new(
        move |content: *mut SCShareableContent, error: *mut NSError| {
            let result = if let Some(content) = NonNull::new(content) {
                // SAFETY: ScreenCaptureKit lends a valid non-null
                // `SCShareableContent` object for the duration of the callback.
                let retained = unsafe { Retained::retain(content.as_ptr()) };
                retained.map(ShareableSnapshot).ok_or(PhotoError::Failed)
            } else {
                Err(photo_error(error))
            };
            if let Some(done) = done
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .take()
            {
                done(result);
            }
        },
    );
    // SAFETY: `found` is an `RcBlock` whose Objective-C copy keeps its captured
    // state alive until ScreenCaptureKit invokes the completion handler.
    unsafe {
        SCShareableContent::getShareableContentExcludingDesktopWindows_onScreenWindowsOnly_completionHandler(
            false, false, &found,
        );
    }
}

/// Provides a shared `SCShareableContent` snapshot satisfying `satisfies`,
/// reusing a recent snapshot or coalescing onto an in-flight enumeration of the
/// current epoch when possible.
pub(crate) fn with_shareable_content(
    satisfies: impl Fn(&SCShareableContent) -> bool + Send + 'static,
    done: impl FnOnce(Result<ShareableSnapshot, PhotoError>) + Send + 'static,
) {
    let start_epoch = {
        let mut cache = SHAREABLE_CONTENT
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(snap) = cache.try_hit(Instant::now(), SHAREABLE_CONTENT_TTL, |snap| {
            satisfies(snap.content())
        }) {
            drop(cache);
            done(Ok(snap));
            return;
        }
        let waiter: ShareableWaiter<ShareableSnapshot, PhotoError> =
            if cache.has_in_flight_current() {
                coalesced_waiter(
                    move |snap: &ShareableSnapshot| satisfies(snap.content()),
                    done,
                    fetch_shareable_content,
                )
            } else {
                Box::new(done)
            };
        cache.enqueue(waiter)
    };
    if let Some(fetch_epoch) = start_epoch {
        fetch_shareable_content(move |result| {
            let waiters = {
                let mut cache = SHAREABLE_CONTENT
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                cache.complete(fetch_epoch, Instant::now(), &result)
            };
            for waiter in waiters {
                waiter(result.clone());
            }
        });
    }
}

/// Options controlling post-processing on a `ScreenCaptureKit` capture.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct CaptureOptions {
    /// Reject nearly transparent frames (off-screen windows that stopped drawing).
    pub check_blank: bool,
    /// Stamp a fresh non-zero capture digest so live captures always repaint
    /// the panel while cached/kept photo clones retain their original digest.
    pub digest: bool,
    /// Sample opaque right-edge surface color (used by strip cover resize fill).
    pub sample_edge_color: bool,
}

/// Window capture geometry and filter-cache policy.
#[derive(Clone, Copy)]
pub(crate) struct CaptureTarget {
    pub window: WinID,
    pub size: IVec2,
    pub scale: f64,
    pub reuse_filter: bool,
}

/// A filter that `ScreenCaptureKit`'s queue makes and the main thread reuses.
struct Filter(Retained<SCContentFilter>);

// SAFETY: no one changes a filter after making it, and Apple's own samples
// share one filter across queues.
unsafe impl Send for Filter {}
// SAFETY: `SCContentFilter` is immutable once constructed and safe to share across queues.
unsafe impl Sync for Filter {}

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
        canceled: impl Fn() -> bool + Send + 'static,
        done: impl Fn(Result<Photo, PhotoError>) + Clone + Send + 'static,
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
        with_shareable_content(
            move |content| has_shareable_window(content, window),
            move |result| {
                let snapshot = match result {
                    Ok(snapshot) => snapshot,
                    Err(error) => {
                        done(Err(error));
                        return;
                    }
                };
                let Some(target) = find_shareable_window(snapshot.content(), window) else {
                    done(Err(PhotoError::WindowGone));
                    return;
                };
                if canceled() {
                    return;
                }
                let filter = filter.get_or_init(|| Filter(desktop_independent_filter(&target)));
                capture(&filter.0, size, scale, options, done.clone());
            },
        );
    }
}

/// Photographs the wallpaper of `display` with the icons on it, at `size` points
/// and `scale`, and no window: those are on layer 0 and above. It looks the
/// windows up anew, so that none that has just opened is in the picture.
pub(crate) fn capture_wallpaper(
    display: CGDirectDisplayID,
    size: IVec2,
    scale: f64,
    canceled: impl Fn() -> bool + Send + 'static,
    done: impl Fn(Result<Photo, PhotoError>) + Send + 'static,
) {
    fetch_shareable_content(move |result| {
        if canceled() {
            return;
        }
        let snapshot = match result {
            Ok(snapshot) => snapshot,
            Err(error) => {
                done(Err(error));
                return;
            }
        };
        let content = snapshot.content();
        // SAFETY: `content` is a valid immutable `SCShareableContent` snapshot.
        let displays = unsafe { content.displays() };
        let Some(screen) = displays.iter().find(|screen| {
            // SAFETY: a plain property read of a valid `SCDisplay`.
            unsafe { screen.displayID() == display }
        }) else {
            done(Err(PhotoError::Failed));
            return;
        };
        let windows = shareable_windows(content);
        let windows = windows.iter().filter(|window| {
            // SAFETY: a plain property read of a valid `SCWindow`.
            unsafe { window.windowLayer() >= 0 }
        });
        let windows = NSArray::from_retained_slice(&windows.collect::<Vec<_>>());
        // SAFETY: `screen` and `windows` are valid objects of `content`.
        let filter = unsafe {
            SCContentFilter::initWithDisplay_excludingWindows(
                SCContentFilter::alloc(),
                &screen,
                &windows,
            )
        };
        let options = CaptureOptions {
            check_blank: false,
            digest: false,
            sample_edge_color: false,
        };
        capture(&filter, size, scale, options, done);
    });
}

/// Why `ScreenCaptureKit` gave no photo, from the error it passed.
pub(crate) fn photo_error(error: *mut NSError) -> PhotoError {
    // SAFETY: ScreenCaptureKit passes a valid error or null.
    let error = unsafe { error.as_ref() };
    debug!("photo failed: {error:?}");
    if error.is_some_and(|error| error.code() == SCStreamErrorCode::UserDeclined.0) {
        invalidate_capture_caches();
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

/// Runs the requested CPU post-processing on a captured `CGImage`.
///
/// Skips pixel reads entirely when neither `check_blank` nor
/// `sample_edge_color` is set (for example, desktop wallpaper covers). For
/// window captures, samples a compact interior grid (`<= 128 x 96`, `<= 48 KiB`)
/// for blank detection and a `1 x 16` right-edge strip directly via
/// nearest-neighbor `CGContext::draw_image` instead of reading back full 5K
/// framebuffers (~58 MiB).
fn process_captured_image(
    image: CFRetained<CGImage>,
    options: CaptureOptions,
) -> Result<Photo, PhotoError> {
    if options.check_blank && image_is_blank(&image, sample_interior_grid) {
        debug!("photo is blank");
        return Err(PhotoError::Blank);
    }
    let digest = if options.digest {
        next_photo_digest()
    } else {
        Digest(0)
    };
    let edge_color = options
        .sample_edge_color
        .then(|| sample_right_edge_color(&image))
        .flatten();
    Ok(Photo {
        digest,
        image: Picture::Image(image),
        edge_color,
    })
}

/// `photo` in memory the window server shares, so a layer shows it at once,
/// however large it is, or as it was if that memory cannot hold it.
pub(crate) fn share(mut photo: Photo) -> Photo {
    if let Picture::Image(image) = &photo.image
        && let Some(shared) = shared_picture(image)
    {
        photo.image = Picture::Shared(shared);
    }
    photo
}

/// Copies `image` to memory the window server shares, in the image's own
/// colour space, so it looks the same there. `None` for an image that 8 bits
/// a colour cannot hold. Runs on the capture's queue: a picture of a whole
/// display takes about 10 ms.
fn shared_picture(image: &CGImage) -> Option<SharedPicture> {
    let space = CGImage::color_space(Some(image)).filter(|space| {
        CGColorSpace::model(Some(space)) == CGColorSpaceModel::RGB
            && CGColorSpace::number_of_components(Some(space)) == 3
    })?;
    if CGImage::bits_per_component(Some(image)) != 8 {
        return None;
    }
    let width = CGImage::width(Some(image));
    let height = CGImage::height(Some(image));
    // SAFETY: plain reads of constant property keys.
    let keys = unsafe {
        [
            kIOSurfaceWidth,
            kIOSurfaceHeight,
            kIOSurfaceBytesPerElement,
            kIOSurfacePixelFormat,
        ]
    };
    let values = [
        i64::try_from(width).ok()?,
        i64::try_from(height).ok()?,
        4,
        i64::from(u32::from_be_bytes(*b"BGRA")),
    ]
    .map(CFNumber::new_i64);
    let properties = CFDictionary::from_slices(&keys, &values.each_ref().map(|value| &**value));
    // SAFETY: each key has a value of the type it asks for.
    let surface = unsafe { IOSurfaceRef::new(properties.as_opaque()) }?;
    let profile = CGColorSpace::property_list(&space)?;
    // SAFETY: a colour space's property list is what this key takes.
    unsafe { surface.set_value(kIOSurfaceColorSpace, &profile) };
    let options = IOSurfaceLockOptions::empty();
    // SAFETY: a null seed is allowed.
    if unsafe { surface.lock(options, std::ptr::null_mut()) } != 0 {
        return None;
    }
    // SAFETY: the surface holds `height` rows of `bytes_per_row` bytes, and
    // stays locked until the context, its only writer, is gone.
    let context = unsafe {
        CGBitmapContextCreate(
            surface.base_address().as_ptr(),
            width,
            height,
            8,
            surface.bytes_per_row(),
            Some(&space),
            BGRA8888_BITMAP_INFO,
        )
    };
    if let Some(context) = &context {
        #[expect(
            clippy::cast_precision_loss,
            reason = "a picture is no wider than a few displays"
        )]
        let whole = CGRect::new(CGPoint::ZERO, CGSize::new(width as f64, height as f64));
        CGContext::set_interpolation_quality(Some(context), CGInterpolationQuality::None);
        CGContext::set_blend_mode(Some(context), CGBlendMode::Copy);
        CGContext::draw_image(Some(context), whole, Some(image));
    }
    let drawn = context.is_some();
    drop(context);
    // SAFETY: a null seed is allowed.
    unsafe { surface.unlock(options, std::ptr::null_mut()) };
    drawn.then(|| SharedPicture::new(surface, space))
}

/// RGB color space suitable for creating an 8-bit `CGBitmapContext` matching
/// `image` without color-space conversion.
fn bitmap_rgb_space(image: &CGImage) -> Option<CFRetained<CGColorSpace>> {
    CGImage::color_space(Some(image))
        .filter(|space| {
            CGColorSpace::model(Some(space)) == CGColorSpaceModel::RGB
                && CGColorSpace::number_of_components(Some(space)) == 3
        })
        .or_else(CGColorSpace::new_device_rgb)
}

/// Draws `image` into a caller-owned packed 32-bit BGRA buffer using
/// nearest-neighbor copy blending.
fn draw_bgra_bitmap(
    buf: &mut [u8],
    width: usize,
    height: usize,
    space: &CGColorSpace,
    image: &CGImage,
    dest: CGRect,
) -> bool {
    let Some(bytes_per_row) = width.checked_mul(4) else {
        return false;
    };
    if bytes_per_row
        .checked_mul(height)
        .is_none_or(|needed| buf.len() < needed)
    {
        return false;
    }
    // SAFETY: `buf` has at least `bytes_per_row * height` exclusively owned bytes,
    // and `context` is dropped before returning.
    let Some(context) = (unsafe {
        CGBitmapContextCreate(
            buf.as_mut_ptr().cast(),
            width,
            height,
            8,
            bytes_per_row,
            Some(space),
            BGRA8888_BITMAP_INFO,
        )
    }) else {
        return false;
    };
    CGContext::set_interpolation_quality(Some(&context), CGInterpolationQuality::None);
    CGContext::set_blend_mode(Some(&context), CGBlendMode::Copy);
    CGContext::draw_image(Some(&context), dest, Some(image));
    drop(context);
    true
}

/// Whether `image` has a premultiplied 32-bit pixel layout that can represent
/// a transparent off-screen window frame.
fn can_be_blank(image: &CGImage) -> bool {
    let alpha = CGImage::alpha_info(Some(image));
    (alpha == CGImageAlphaInfo::PremultipliedFirst || alpha == CGImageAlphaInfo::PremultipliedLast)
        && CGImage::bits_per_pixel(Some(image)) == 32
        && CGImage::bytes_per_row(Some(image)) >= CGImage::width(Some(image)) * 4
}

/// The bytes of `image`, when Core Graphics can give them.
fn pixels(image: &CGImage) -> Option<CFRetained<CFData>> {
    CGImage::data_provider(Some(image)).and_then(|provider| CGDataProvider::data(Some(&provider)))
}

/// Whether nearly all of `image` is clear, reading raw provider bytes as a
/// fallback when compact bitmap sampling cannot run.
fn blank(image: &CGImage, pixels: &[u8]) -> bool {
    const STEP: usize = 8;
    let width = CGImage::width(Some(image));
    let row = CGImage::bytes_per_row(Some(image));
    if !can_be_blank(image) {
        return false;
    }
    let (mut clear, mut sampled) = (0_usize, 0_usize);
    for line in pixels.chunks_exact(row).skip(STEP / 2).step_by(STEP) {
        for x in (STEP / 2..width).step_by(STEP) {
            sampled += 1;
            if line[x * 4..x * 4 + 4] == [0; 4] {
                clear += 1;
            }
        }
    }
    sampled > 0 && clear * 100 >= sampled * 99
}

/// How the bytes of one 32-bit pixel hold its channels, used as a provider
/// fallback when compact BGRA bitmap sampling fails.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PixelFormat {
    width: usize,
    height: usize,
    row: usize,
    rgb: [usize; 3],
    alpha: Option<usize>,
    premultiplied: bool,
}

impl PixelFormat {
    fn of(image: &CGImage) -> Option<Self> {
        if CGImage::bits_per_pixel(Some(image)) != 32
            || CGImage::bits_per_component(Some(image)) != 8
        {
            return None;
        }
        let alpha = CGImage::alpha_info(Some(image));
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

fn image_is_blank(image: &CGImage, sample_grid: impl FnOnce(&CGImage) -> Option<Vec<u8>>) -> bool {
    if !can_be_blank(image) {
        return false;
    }
    if let Some(grid) = sample_grid(image) {
        return grid_is_blank(&grid);
    }
    let data = pixels(image);
    // SAFETY: the bytes stay put while `data` lives, and nothing writes
    // to an image ScreenCaptureKit handed over.
    let raw = data
        .as_deref()
        .map_or(&[][..], |data| unsafe { data.as_bytes_unchecked() });
    blank(image, raw)
}

/// Nearest-neighbor samples the interior of `image` (insetting 4 px on each
/// side when large enough to skip 1-pixel borders of off-screen apps) into a
/// compact BGRA8888 buffer (`<= 128 x 96`, `<= 48 KiB`), avoiding a full-frame
/// `CGDataProviderCopyData` GPU->CPU readback.
fn sample_interior_grid(image: &CGImage) -> Option<Vec<u8>> {
    let width = CGImage::width(Some(image));
    let height = CGImage::height(Some(image));
    if width == 0 || height == 0 {
        return None;
    }
    let border_inset = |len: usize| {
        if len > 8 { 4 } else { usize::from(len > 2) }
    };
    let inset_left = border_inset(width);
    let inset_top = border_inset(height);
    let inner_w = width - 2 * inset_left;
    let inner_h = height - 2 * inset_top;
    let grid_w = inner_w.min(SAMPLE_GRID_MAX_WIDTH);
    let grid_h = inner_h.min(SAMPLE_GRID_MAX_HEIGHT);

    let to_f64 = |n: usize| u32::try_from(n).ok().map(f64::from);
    let scale_x = to_f64(grid_w)? / to_f64(inner_w)?;
    let scale_y = to_f64(grid_h)? / to_f64(inner_h)?;
    let dest = CGRect::new(
        CGPoint::new(
            -to_f64(inset_left)? * scale_x,
            -to_f64(inset_top)? * scale_y,
        ),
        CGSize::new(to_f64(width)? * scale_x, to_f64(height)? * scale_y),
    );

    let space = bitmap_rgb_space(image)?;
    let mut buf = vec![0_u8; grid_w.checked_mul(4)?.checked_mul(grid_h)?];
    draw_bgra_bitmap(&mut buf, grid_w, grid_h, &space, image, dest).then_some(buf)
}

/// Whether at least 99% of pixels in a packed 32-bit sample grid are fully
/// transparent (`[0, 0, 0, 0]`).
fn grid_is_blank(pixels: &[u8]) -> bool {
    let (chunks, _) = pixels.as_chunks::<4>();
    let mut clear = 0_usize;
    for &px in chunks {
        if px == [0; 4] {
            clear += 1;
        }
    }
    !chunks.is_empty() && clear * 100 >= chunks.len() * 99
}

/// Samples the right-edge surface color of `image` using a tiny `1 x 16`
/// (64-byte) native BGRA `CGBitmapContext` over a 1-pixel-wide cropped column
/// instead of copying the full framebuffer, falling back to the image data
/// provider if bitmap sampling fails.
fn sample_right_edge_color(image: &CGImage) -> Option<[f64; 4]> {
    const SAMPLES: usize = 16;
    let format = PixelFormat::of(image)?;
    if format.width == 0 || format.height == 0 || format.row < format.width * 4 {
        return None;
    }
    let x = format
        .width
        .saturating_sub((format.width / 20).clamp(12, 48));
    let top = format.height / 5;
    let span = (format.height * 3 / 5).max(1);

    if let (Some(xf), Some(top_f), Some(span_f), Some(space)) = (
        u32::try_from(x).ok().map(f64::from),
        u32::try_from(top).ok().map(f64::from),
        u32::try_from(span).ok().map(f64::from),
        bitmap_rgb_space(image),
    ) && let Some(column) = CGImage::with_image_in_rect(
        Some(image),
        CGRect::new(CGPoint::new(xf, top_f), CGSize::new(1.0, span_f)),
    ) {
        let mut buf = [0_u8; SAMPLES * 4];
        let dest = CGRect::new(
            CGPoint::ZERO,
            CGSize::new(1.0, f64::from(u32::try_from(SAMPLES).unwrap_or(16))),
        );
        if draw_bgra_bitmap(&mut buf, 1, SAMPLES, &space, &column, dest) {
            return edge_color_bgra_column(&buf);
        }
    }

    let data = pixels(image);
    // SAFETY: the bytes stay put while `data` lives, and nothing writes
    // to an image ScreenCaptureKit handed over.
    let raw = data
        .as_deref()
        .map_or(&[][..], |data| unsafe { data.as_bytes_unchecked() });
    edge_color(format, raw)
}

/// Samples the right-edge color directly from raw image provider bytes.
fn edge_color(format: PixelFormat, pixels: &[u8]) -> Option<[f64; 4]> {
    const SAMPLES: usize = 16;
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

/// Averages opaque (`alpha >= 200`) premultiplied BGRA pixels from a 1-column
/// edge sample buffer.
fn edge_color_bgra_column(pixels: &[u8]) -> Option<[f64; 4]> {
    const OPAQUE: u8 = 200;
    let (chunks, _) = pixels.as_chunks::<4>();
    let (mut sum, mut count) = ([0.0_f64; 3], 0_u32);
    for &px in chunks {
        let alpha = px[3];
        if alpha < OPAQUE {
            continue;
        }
        let scale = f64::from(alpha);
        for (total, channel) in sum.iter_mut().zip([px[2], px[1], px[0]]) {
            *total += (f64::from(channel) / scale).min(1.0);
        }
        count += 1;
    }
    if count == 0 {
        return None;
    }
    let [r, g, b] = sum.map(|total| total / f64::from(count));
    Some([r, g, b, 1.0])
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    use bevy::math::IVec2;
    use objc2_core_foundation::{CFRetained, CGPoint, CGRect, CGSize};
    use objc2_core_graphics::{
        CGBitmapContextCreate, CGBitmapContextCreateImage, CGColorSpace, CGContext, CGImage,
        CGImageAlphaInfo, CGImageByteOrderInfo, kCGColorSpaceDisplayP3,
    };
    use objc2_io_surface::{IOSurfaceRef, kIOSurfaceColorSpace};
    use objc2_screen_capture_kit::SCStreamConfiguration;

    use super::{
        BGRA8888_BITMAP_INFO, CaptureOptions, PREFLIGHT_DENIED_TTL, PREFLIGHT_GRANTED_TTL,
        PixelFormat, PreflightCache, SHAREABLE_CONTENT_TTL, ShareableCache, coalesced_waiter,
        configuration, edge_color, image_is_blank, pixels, process_captured_image,
        sample_interior_grid, sample_right_edge_color, shared_picture,
    };
    use crate::ecs::slice_photos::{Digest, PhotoError, Picture};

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

    #[test]
    fn a_shared_picture_holds_the_pixels_and_the_colours_of_its_photo() {
        // SAFETY: a plain read of a constant name.
        let space = CGColorSpace::with_name(Some(unsafe { kCGColorSpaceDisplayP3 }));
        // SAFETY: a null buffer asks Core Graphics to allocate a clear one.
        let context = unsafe {
            CGBitmapContextCreate(
                std::ptr::null_mut(),
                65,
                48,
                8,
                0,
                space.as_deref(),
                BGRA8888_BITMAP_INFO,
            )
        }
        .expect("a bitmap context");
        for (corner, alpha) in [(0.0, 1.0), (24.0, 0.5)] {
            CGContext::set_rgb_fill_color(Some(&context), 0.9, 0.3, 0.1, alpha);
            CGContext::fill_rect(
                Some(&context),
                CGRect::new(CGPoint::new(corner, corner), CGSize::new(20.0, 10.0)),
            );
        }
        let image = CGBitmapContextCreateImage(Some(&context)).expect("an image");

        let picture = Picture::Shared(shared_picture(&image).expect("a shared picture"));
        assert_eq!(picture.color_space(), CGImage::color_space(Some(&image)));
        let surface = picture
            .contents()
            .downcast_ref::<IOSurfaceRef>()
            .expect("a surface");
        // SAFETY: a plain read of a constant key.
        let profile = surface.value(unsafe { kIOSurfaceColorSpace });
        assert_eq!(
            profile.as_deref(),
            CGColorSpace::property_list(space.as_deref().expect("a colour space")).as_deref()
        );
        let (width, height) = (surface.width(), surface.height());
        assert_eq!((width, height), (65, 48));
        let data = pixels(&image).expect("the photo's pixels");
        let (wide, stride) = (
            CGImage::bytes_per_row(Some(&image)),
            surface.bytes_per_row(),
        );
        // SAFETY: a test image, and the rows of a surface, nothing writes to.
        let (photo, shared) = unsafe {
            (
                data.as_bytes_unchecked(),
                std::slice::from_raw_parts(
                    surface.base_address().cast::<u8>().as_ptr(),
                    stride * height,
                ),
            )
        };
        for row in 0..height {
            assert_eq!(
                photo[row * wide..][..width * 4],
                shared[row * stride..][..width * 4],
                "row {row}"
            );
        }
    }

    #[test]
    fn a_photo_that_shows_only_a_border_is_blank() {
        assert!(image_is_blank(&photo(1.0, 48.0), sample_interior_grid));
    }

    #[test]
    fn a_photo_with_a_little_drawn_is_not_blank() {
        assert!(!image_is_blank(&photo(16.0, 16.0), sample_interior_grid));
    }

    fn edge_photo(width: u32, height: u32, info: u32, rgba: [f64; 4]) -> CFRetained<CGImage> {
        let space = CGColorSpace::new_device_rgb();
        // SAFETY: a null buffer asks Core Graphics to allocate a clear one.
        let context = unsafe {
            CGBitmapContextCreate(
                std::ptr::null_mut(),
                width as usize,
                height as usize,
                8,
                0,
                space.as_deref(),
                info,
            )
        }
        .expect("a bitmap context");
        let [r, g, b, a] = rgba;
        let fill_x = width.saturating_sub(50);
        CGContext::set_rgb_fill_color(Some(&context), r, g, b, a);
        CGContext::fill_rect(
            Some(&context),
            CGRect::new(
                CGPoint::new(f64::from(fill_x), 0.0),
                CGSize::new(f64::from(width - fill_x), f64::from(height)),
            ),
        );
        CGBitmapContextCreateImage(Some(&context)).expect("an image")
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
    fn edge_color_sampling_handles_formats_transparency_and_narrow_images() {
        let rgba_img = edge_photo(
            200,
            100,
            CGImageAlphaInfo::PremultipliedLast.0,
            [0.2, 0.4, 0.6, 1.0],
        );
        assert_color(sample_right_edge_color(&rgba_img), [0.2, 0.4, 0.6, 1.0]);

        let bgra_img = edge_photo(200, 100, BGRA8888_BITMAP_INFO, [0.8, 0.3, 0.1, 1.0]);
        assert_color(sample_right_edge_color(&bgra_img), [0.8, 0.3, 0.1, 1.0]);

        let clear_img = edge_photo(
            200,
            100,
            CGImageAlphaInfo::PremultipliedLast.0,
            [0.0, 0.0, 0.0, 0.0],
        );
        assert_eq!(sample_right_edge_color(&clear_img), None);

        let translucent_img = edge_photo(
            200,
            100,
            CGImageAlphaInfo::PremultipliedLast.0,
            [1.0, 1.0, 1.0, 0.5],
        );
        assert_eq!(sample_right_edge_color(&translucent_img), None);

        let narrow_img = edge_photo(
            4,
            4,
            CGImageAlphaInfo::PremultipliedLast.0,
            [0.2, 0.4, 0.6, 1.0],
        );
        assert_color(sample_right_edge_color(&narrow_img), [0.2, 0.4, 0.6, 1.0]);
    }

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
        assert_eq!(sample_right_edge_color(&image), None);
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
        .expect("second live capture succeeds");
        assert_ne!(drawn.digest, Digest(0));
        assert_ne!(drawn_again.digest, Digest(0));
        assert_ne!(
            drawn.digest, drawn_again.digest,
            "every live capture stamps a fresh digest so small edits always repaint"
        );
    }

    fn retina_5k_photo(rect: Option<CGRect>, rgba: [f64; 4]) -> CFRetained<CGImage> {
        let space = CGColorSpace::new_device_rgb();
        // SAFETY: a null buffer asks Core Graphics to allocate a clear 5K buffer.
        let context = unsafe {
            CGBitmapContextCreate(
                std::ptr::null_mut(),
                5120,
                2820,
                8,
                5120 * 4,
                space.as_deref(),
                BGRA8888_BITMAP_INFO,
            )
        }
        .expect("a 5K bitmap context");
        if let Some(rect) = rect {
            let [r, g, b, a] = rgba;
            CGContext::set_rgb_fill_color(Some(&context), r, g, b, a);
            CGContext::fill_rect(Some(&context), rect);
        }
        CGBitmapContextCreateImage(Some(&context)).expect("a 5K image")
    }

    #[test]
    fn process_captured_image_5k_retina_detects_blank_changes_and_cuts_cpu_work() {
        let border_only = retina_5k_photo(
            Some(CGRect::new(
                CGPoint::new(0.0, 0.0),
                CGSize::new(2.0, 2820.0),
            )),
            [1.0, 1.0, 1.0, 1.0],
        );
        assert!(matches!(
            process_captured_image(
                border_only,
                CaptureOptions {
                    check_blank: true,
                    digest: true,
                    sample_edge_color: false,
                },
            ),
            Err(PhotoError::Blank)
        ));

        let full_window = retina_5k_photo(
            Some(CGRect::new(
                CGPoint::new(0.0, 0.0),
                CGSize::new(5120.0, 2820.0),
            )),
            [0.25, 0.5, 0.75, 1.0],
        );

        let space = CGColorSpace::new_device_rgb();
        // SAFETY: a null buffer asks Core Graphics to allocate a 5K buffer.
        let badge_ctx = unsafe {
            CGBitmapContextCreate(
                std::ptr::null_mut(),
                5120,
                2820,
                8,
                5120 * 4,
                space.as_deref(),
                BGRA8888_BITMAP_INFO,
            )
        }
        .expect("a 5K bitmap context");
        CGContext::set_rgb_fill_color(Some(&badge_ctx), 0.25, 0.5, 0.75, 1.0);
        CGContext::fill_rect(
            Some(&badge_ctx),
            CGRect::new(CGPoint::new(0.0, 0.0), CGSize::new(5120.0, 2820.0)),
        );
        CGContext::set_rgb_fill_color(Some(&badge_ctx), 1.0, 0.2, 0.2, 1.0);
        CGContext::fill_rect(
            Some(&badge_ctx),
            CGRect::new(CGPoint::new(21.0, 15.0), CGSize::new(4.0, 4.0)),
        );
        let small_change_window =
            CGBitmapContextCreateImage(Some(&badge_ctx)).expect("a 5K image with small badge");

        let slice_opts = CaptureOptions {
            check_blank: true,
            digest: true,
            sample_edge_color: false,
        };
        let cover_opts = CaptureOptions {
            check_blank: true,
            digest: false,
            sample_edge_color: true,
        };

        let photo_a =
            process_captured_image(full_window.clone(), slice_opts).expect("5K slice capture");
        let photo_small_edit =
            process_captured_image(small_change_window, slice_opts).expect("5K small-edit capture");
        assert_ne!(
            photo_a.digest, photo_small_edit.digest,
            "a tiny 4x4 change between grid points must still trigger repaint"
        );

        let cover = process_captured_image(full_window, cover_opts).expect("5K cover capture");
        assert_color(cover.edge_color, [0.25, 0.5, 0.75, 1.0]);
    }

    #[test]
    fn preflight_cache_deduplicates_tccd_probes_across_ttls_and_invalidates_on_refusal() {
        let mut cache = PreflightCache::new();
        let probes = AtomicUsize::new(0);
        let t0 = Instant::now();

        for sec in [0_u64, 2, 4, 6, 12, 20, 29] {
            let allowed = cache.check(t0 + Duration::from_secs(sec), || {
                probes.fetch_add(1, Ordering::Relaxed);
                true
            });
            assert!(allowed);
        }
        assert_eq!(probes.load(Ordering::Relaxed), 1);

        let allowed = cache.check(t0 + PREFLIGHT_GRANTED_TTL, || {
            probes.fetch_add(1, Ordering::Relaxed);
            false
        });
        assert!(!allowed);
        assert_eq!(probes.load(Ordering::Relaxed), 2);

        let denied_still = cache.check(
            t0 + PREFLIGHT_GRANTED_TTL
                + PREFLIGHT_DENIED_TTL.saturating_sub(Duration::from_secs(1)),
            || {
                probes.fetch_add(1, Ordering::Relaxed);
                true
            },
        );
        assert!(!denied_still);
        assert_eq!(probes.load(Ordering::Relaxed), 2);

        let granted_now = cache.check(t0 + PREFLIGHT_GRANTED_TTL + PREFLIGHT_DENIED_TTL, || {
            probes.fetch_add(1, Ordering::Relaxed);
            true
        });
        assert!(granted_now);
        assert_eq!(probes.load(Ordering::Relaxed), 3);

        cache.invalidate();
        let after_invalidation =
            cache.check(t0 + PREFLIGHT_GRANTED_TTL + PREFLIGHT_DENIED_TTL, || {
                probes.fetch_add(1, Ordering::Relaxed);
                false
            });
        assert!(!after_invalidation);
        assert_eq!(probes.load(Ordering::Relaxed), 4);
    }

    #[test]
    fn shareable_cache_reuses_snapshots_coalesces_misses_and_clears_on_error() {
        type DeliveryLog = Arc<Mutex<Vec<Result<Vec<u32>, PhotoError>>>>;

        let mut cache = ShareableCache::<Vec<u32>, PhotoError>::new();
        let t0 = Instant::now();
        let delivered: DeliveryLog = Arc::new(Mutex::new(Vec::new()));

        let push_waiter = |delivered: &DeliveryLog| {
            let delivered = delivered.clone();
            Box::new(move |res| delivered.lock().expect("lock").push(res))
        };

        let epoch0 = cache
            .enqueue(push_waiter(&delivered))
            .expect("first miss starts fetch");
        assert!(cache.has_in_flight_current());
        assert_eq!(cache.enqueue(push_waiter(&delivered)), None);
        assert_eq!(cache.enqueue(push_waiter(&delivered)), None);

        let waiters = cache.complete(epoch0, t0, &Ok(vec![1, 2]));
        assert_eq!(waiters.len(), 3);
        for waiter in waiters {
            waiter(Ok(vec![1, 2]));
        }
        assert_eq!(delivered.lock().expect("lock").len(), 3);

        assert_eq!(
            cache.try_hit(
                t0 + SHAREABLE_CONTENT_TTL.saturating_sub(Duration::from_secs(1)),
                SHAREABLE_CONTENT_TTL,
                |snap| snap.contains(&2),
            ),
            Some(vec![1, 2])
        );

        assert_eq!(
            cache.try_hit(t0 + Duration::from_secs(1), SHAREABLE_CONTENT_TTL, |snap| {
                snap.contains(&3)
            },),
            None
        );
        let epoch_err = cache
            .enqueue(push_waiter(&delivered))
            .expect("miss starts fetch");

        let err_waiters = cache.complete(
            epoch_err,
            t0 + Duration::from_secs(1),
            &Err(PhotoError::Refused),
        );
        assert_eq!(err_waiters.len(), 1);
        for waiter in err_waiters {
            waiter(Err(PhotoError::Refused));
        }
        assert_eq!(
            cache.try_hit(t0 + Duration::from_secs(1), SHAREABLE_CONTENT_TTL, |snap| {
                snap.contains(&1)
            },),
            None
        );
        let epoch_ok = cache
            .enqueue(push_waiter(&delivered))
            .expect("post-error miss starts fetch");
        let waiters = cache.complete(epoch_ok, t0 + Duration::from_secs(1), &Ok(vec![1, 2, 3]));
        for waiter in waiters {
            waiter(Ok(vec![1, 2, 3]));
        }

        assert_eq!(
            cache.try_hit(
                t0 + Duration::from_secs(1) + SHAREABLE_CONTENT_TTL,
                SHAREABLE_CONTENT_TTL,
                |snap| snap.contains(&3),
            ),
            None
        );
    }

    #[test]
    fn shareable_cache_invalidation_prevents_stale_in_flight_caching_and_coalesced_miss_refetches()
    {
        type DeliveryLog = Arc<Mutex<Vec<Result<Vec<u32>, PhotoError>>>>;

        let mut cache = ShareableCache::<Vec<u32>, PhotoError>::new();
        let t0 = Instant::now();
        let delivered_old: DeliveryLog = Arc::new(Mutex::new(Vec::new()));
        let delivered_new: DeliveryLog = Arc::new(Mutex::new(Vec::new()));

        let push = |log: &DeliveryLog| {
            let log = log.clone();
            Box::new(move |res| log.lock().expect("lock").push(res))
        };

        let epoch0 = cache
            .enqueue(push(&delivered_old))
            .expect("starts fetch on epoch 0");

        cache.invalidate();
        assert!(!cache.has_in_flight_current());

        let epoch1 = cache
            .enqueue(push(&delivered_new))
            .expect("starts fresh fetch on epoch 1");
        assert_ne!(epoch0, epoch1);

        let old_waiters = cache.complete(epoch0, t0, &Ok(vec![1]));
        assert_eq!(old_waiters.len(), 1);
        for waiter in old_waiters {
            waiter(Ok(vec![1]));
        }
        assert_eq!(*delivered_old.lock().expect("lock"), vec![Ok(vec![1])]);
        assert!(delivered_new.lock().expect("lock").is_empty());
        assert_eq!(
            cache.try_hit(t0, SHAREABLE_CONTENT_TTL, |snap| snap.contains(&1)),
            None,
            "invalidated in-flight fetch must never populate the cache"
        );
        assert!(cache.has_in_flight_current());

        let new_waiters = cache.complete(epoch1, t0, &Ok(vec![1, 2]));
        assert_eq!(new_waiters.len(), 1);
        for waiter in new_waiters {
            waiter(Ok(vec![1, 2]));
        }
        assert_eq!(*delivered_new.lock().expect("lock"), vec![Ok(vec![1, 2])]);
        assert_eq!(
            cache.try_hit(t0, SHAREABLE_CONTENT_TTL, |snap| snap.contains(&2)),
            Some(vec![1, 2])
        );

        let retried = Arc::new(AtomicUsize::new(0));
        let final_out: DeliveryLog = Arc::new(Mutex::new(Vec::new()));
        let retried_flag = retried.clone();
        let out_clone = final_out.clone();
        let waiter = coalesced_waiter(
            |snap: &Vec<u32>| snap.contains(&99),
            move |res| out_clone.lock().expect("lock").push(res),
            move |retry_done| {
                retried_flag.fetch_add(1, Ordering::Relaxed);
                retry_done(Ok(vec![1, 2, 99]));
            },
        );
        waiter(Ok(vec![1, 2]));
        assert_eq!(retried.load(Ordering::Relaxed), 1);
        assert_eq!(*final_out.lock().expect("lock"), vec![Ok(vec![1, 2, 99])]);
    }

    #[test]
    fn opaque_image_skips_interior_grid_sampling() {
        let space = CGColorSpace::new_device_rgb();
        let opaque_info = CGImageAlphaInfo::NoneSkipFirst.0 | CGImageByteOrderInfo::Order32Little.0;
        // SAFETY: a null buffer asks Core Graphics to allocate a zeroed 32-bit opaque buffer.
        let ctx = unsafe {
            CGBitmapContextCreate(
                std::ptr::null_mut(),
                64,
                64,
                8,
                64 * 4,
                space.as_deref(),
                opaque_info,
            )
        }
        .expect("an opaque bitmap context");
        let opaque = CGBitmapContextCreateImage(Some(&ctx)).expect("an opaque CGImage");
        assert!(
            !image_is_blank(&opaque, |_| {
                panic!("opaque image must not run sample_interior_grid")
            }),
            "opaque black image must not be rejected as blank"
        );
    }

    #[test]
    fn failed_bitmap_sampling_falls_back_to_image_provider() {
        let blank_img = photo(0.0, 0.0);
        assert!(
            image_is_blank(&blank_img, |_| None),
            "transparent image must still be detected as blank when bitmap sampling fails"
        );
        let painted_img = photo(64.0, 48.0);
        assert!(
            !image_is_blank(&painted_img, |_| None),
            "painted image must stay non-blank when bitmap sampling falls back to provider"
        );
        let format = PixelFormat::of(&painted_img).expect("8-bit 32bpp format");
        let data = pixels(&painted_img).expect("provider data");
        // SAFETY: `data` stays alive across the slice borrow.
        let raw = unsafe { data.as_bytes_unchecked() };
        assert_eq!(edge_color(format, raw), Some([1.0, 1.0, 1.0, 1.0]));
    }
}
