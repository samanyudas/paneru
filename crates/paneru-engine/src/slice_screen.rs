//! The panels that show photos of hidden windows on shared display edges,
//! and the `ScreenCaptureKit` photos they show.

use std::collections::HashMap;
use std::ptr::NonNull;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use bevy::math::IVec2;
use block2::RcBlock;
use objc2::rc::Retained;
use objc2::runtime::AnyObject;
use objc2::{AnyThread as _, MainThreadMarker};
use objc2_app_kit::{NSColor, NSPanel, NSWindowOcclusionState};
use objc2_core_foundation::{CFData, CFRetained, CFType, CGPoint, CGRect, CGSize};
use objc2_core_graphics::{
    CGBitmapContextCreate, CGBlendMode, CGColorSpace, CGColorSpaceModel, CGContext, CGDataProvider,
    CGImage, CGImageAlphaInfo, CGImageByteOrderInfo, CGInterpolationQuality,
    CGPreflightScreenCaptureAccess,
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

/// Minimum age before a periodic background edge-slice refresh (`photograph_refresh`)
/// asks `ScreenCaptureKit` for a fresh capture of the same `(window, size, scale)`.
/// Interactive captures (`photograph`, used on focus/swipe/resize transitions)
/// always capture live immediately; 30 s keeps idle `tccd` / GPU traffic low
/// while preserving `slice_photos::REFRESH = 6 s` scheduling and tests.
const BACKGROUND_REFRESH_TTL: Duration = Duration::from_secs(30);

/// Maximum width of the downsampled interior grid used for blank detection and
/// change-detection digests (`128 * 96 * 4 = 48 KiB` instead of ~58 MiB on 5K).
const SAMPLE_GRID_MAX_WIDTH: usize = 128;

/// Maximum height of the downsampled interior grid used for blank detection
/// and change-detection digests.
const SAMPLE_GRID_MAX_HEIGHT: usize = 96;

/// Caches `CGPreflightScreenCaptureAccess()` results across both edge slices
/// and strip covers to avoid repeated `tccd` XPC checks.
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

/// Checks whether macOS allows screen capture, sharing a TTL-bounded cache
/// between `SliceScreenOS` and `CoverScreenOS`.
pub(crate) fn preflight_screen_capture_access() -> bool {
    let mut cache = PREFLIGHT_CACHE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    cache.check(Instant::now(), || CGPreflightScreenCaptureAccess())
}

/// An immutable `SCShareableContent` snapshot shared across `SliceScreenOS`
/// and `CoverScreenOS` lookups.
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

type ShareableWaiter<T, E> = Box<dyn FnOnce(Result<T, E>) + Send + 'static>;

/// Result of querying [`ShareableCache::request`]: either a cached snapshot
/// hit (returning the waiter to invoke outside the lock), a coalesced wait on
/// an already-in-flight fetch, or the duty to start a single OS fetch.
enum ShareableLookup<T, E> {
    Hit(T, ShareableWaiter<T, E>),
    Coalesced,
    StartFetch,
}

/// TTL-bounded cache with in-flight request coalescing so concurrent or
/// back-to-back window/desktop lookups trigger only one `SCShareableContent`
/// call (and one `tccd` authorization check).
struct ShareableCache<T, E> {
    snapshot: Option<(T, Instant)>,
    in_flight: bool,
    waiters: Vec<ShareableWaiter<T, E>>,
}

impl<T: Clone, E> ShareableCache<T, E> {
    const fn new() -> Self {
        Self {
            snapshot: None,
            in_flight: false,
            waiters: Vec::new(),
        }
    }

    fn request(
        &mut self,
        now: Instant,
        ttl: Duration,
        satisfies: impl FnOnce(&T) -> bool,
        waiter: ShareableWaiter<T, E>,
    ) -> ShareableLookup<T, E> {
        if let Some((snap, taken_at)) = &self.snapshot
            && now.saturating_duration_since(*taken_at) < ttl
            && satisfies(snap)
        {
            return ShareableLookup::Hit(snap.clone(), waiter);
        }
        self.waiters.push(waiter);
        if self.in_flight {
            ShareableLookup::Coalesced
        } else {
            self.in_flight = true;
            ShareableLookup::StartFetch
        }
    }

    fn complete(&mut self, now: Instant, result: &Result<T, E>) -> Vec<ShareableWaiter<T, E>> {
        self.in_flight = false;
        match result {
            Ok(snap) => self.snapshot = Some((snap.clone(), now)),
            Err(_) => self.snapshot = None,
        }
        std::mem::take(&mut self.waiters)
    }

    fn invalidate(&mut self) {
        self.snapshot = None;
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

/// Drops the cached `SCShareableContent` snapshot so the next lookup observes
/// newly created engine panels.
pub(crate) fn invalidate_shareable_content() {
    SHAREABLE_CONTENT
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .invalidate();
}

/// Provides a shared `SCShareableContent` snapshot satisfying `satisfies`,
/// reusing a recent snapshot or coalescing onto an in-flight enumeration when
/// possible. Always fetches with `excludeDesktopWindows = false` so both window
/// and desktop cover captures share the same snapshot.
pub(crate) fn with_shareable_content(
    satisfies: impl FnOnce(&SCShareableContent) -> bool,
    done: impl FnOnce(Result<ShareableSnapshot, PhotoError>) + Send + 'static,
) {
    let lookup = {
        let mut cache = SHAREABLE_CONTENT
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        cache.request(
            Instant::now(),
            SHAREABLE_CONTENT_TTL,
            |snap| satisfies(snap.content()),
            Box::new(done),
        )
    };
    match lookup {
        ShareableLookup::Hit(snap, waiter) => waiter(Ok(snap)),
        ShareableLookup::Coalesced => {}
        ShareableLookup::StartFetch => {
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
                    let waiters = {
                        let mut cache = SHAREABLE_CONTENT
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        cache.complete(Instant::now(), &result)
                    };
                    for waiter in waiters {
                        waiter(result.clone());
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
    }
}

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
        let target_id = window.cast_unsigned();
        with_shareable_content(
            move |content| {
                // SAFETY: `content` is a valid `SCShareableContent` snapshot.
                let windows = unsafe { content.windows() };
                windows.iter().any(|candidate| {
                    // SAFETY: `candidate` is a valid `SCWindow` from `content.windows()`.
                    let id = unsafe { candidate.windowID() };
                    id == target_id
                })
            },
            move |result| {
                let snapshot = match result {
                    Ok(snapshot) => snapshot,
                    Err(error) => {
                        done(Err(error));
                        return;
                    }
                };
                // SAFETY: `snapshot.content()` is a valid `SCShareableContent`.
                let windows = unsafe { snapshot.content().windows() };
                let target = windows.iter().find(|candidate| {
                    // SAFETY: `candidate` is a valid `SCWindow` from `content.windows()`.
                    let id = unsafe { candidate.windowID() };
                    id == target_id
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
    }
}

struct RecentPhotoEntry<P> {
    size: IVec2,
    scale_bits: u64,
    photo: P,
    taken_at: Instant,
}

/// Caches the most recent successful `SliceScreenOS` photo per window so
/// periodic background refreshes (`photograph_refresh`) skip redundant
/// `ScreenCaptureKit` / `tccd` captures while the photo is still fresh and the
/// window geometry has not changed.
struct RecentPhotoCache<P> {
    entries: HashMap<WinID, RecentPhotoEntry<P>>,
}

impl<P: Clone> RecentPhotoCache<P> {
    fn new() -> Self {
        Self {
            entries: HashMap::new(),
        }
    }

    fn record(&mut self, window: WinID, size: IVec2, scale: f64, photo: P, now: Instant) {
        self.entries.insert(
            window,
            RecentPhotoEntry {
                size,
                scale_bits: scale.to_bits(),
                photo,
                taken_at: now,
            },
        );
    }

    fn get_fresh(
        &self,
        window: WinID,
        size: IVec2,
        scale: f64,
        now: Instant,
        ttl: Duration,
    ) -> Option<P> {
        let entry = self.entries.get(&window)?;
        if entry.size == size
            && entry.scale_bits == scale.to_bits()
            && now.saturating_duration_since(entry.taken_at) < ttl
        {
            Some(entry.photo.clone())
        } else {
            None
        }
    }

    fn retain(&mut self, keep: impl FnMut(&WinID) -> bool) {
        let mut keep = keep;
        self.entries.retain(|id, _| keep(id));
    }

    fn clear(&mut self) {
        self.entries.clear();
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
    recent: Arc<Mutex<RecentPhotoCache<Photo>>>,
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
            recent: Arc::new(Mutex::new(RecentPhotoCache::new())),
        }
    }

    /// Brings the painted panels to the front in stack order, so each shows
    /// above the ones before it, unless they are in that order already.
    /// Returns `true` when panel z-order changed.
    fn restack(&mut self) -> bool {
        let painted = self
            .stack
            .iter()
            .copied()
            .filter(|id| self.panels.get(id).is_some_and(|panel| panel.painted))
            .collect::<Vec<_>>();
        if painted == self.fronted {
            return false;
        }
        for id in &painted {
            if let Some(panel) = self.panels.get(id) {
                panel.window.orderFrontRegardless();
            }
        }
        debug!("edge slice panels stacked: {painted:?}");
        self.fronted = painted;
        true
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
        preflight_screen_capture_access()
    }

    fn place(&mut self, slices: &[(WinID, EdgeSlice)], remembered: &[WinID]) {
        let keep_window =
            |id: &WinID| remembered.contains(id) || slices.iter().any(|(showing, _)| showing == id);
        self.filters.retain(keep_window);
        self.recent
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .retain(keep_window);
        let mut layout_changed = false;
        let before_panels = self.panels.len();
        self.panels.retain(|id, panel| {
            let keep = slices.iter().any(|(showing, _)| showing == id);
            if !keep {
                panel.window.orderOut(None::<&AnyObject>);
                debug!("edge slice panel closed: window {id}");
            }
            keep
        });
        if self.panels.len() != before_panels {
            layout_changed = true;
        }
        self.fronted.retain(|id| self.panels.contains_key(id));
        for (id, slice) in slices {
            let panel = match self.panels.get_mut(id) {
                Some(panel) if panel.slice == *slice => {
                    continue;
                }
                Some(panel) if panel.slice.on_screen == slice.on_screen => {
                    panel.slice = *slice;
                    panel.crop();
                    layout_changed = true;
                    continue;
                }
                Some(panel) => {
                    let frame = cocoa_frame(self.mtm, slice.on_screen);
                    panel.window.setFrame_display(frame, panel.painted);
                    panel.slice = *slice;
                    layout_changed = true;
                    panel
                }
                None => {
                    invalidate_shareable_content();
                    let frame = cocoa_frame(self.mtm, slice.on_screen);
                    let window = make_layer_panel(
                        self.mtm,
                        frame,
                        OverlayLevel::EdgeSlice,
                        false,
                        &NSColor::clearColor(),
                        false,
                    );
                    layout_changed = true;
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
        let next_stack: Vec<WinID> = slices.iter().map(|(id, _)| *id).collect();
        if next_stack != self.stack {
            self.stack = next_stack;
            layout_changed = true;
        }
        let restacked = self.restack();
        if layout_changed || restacked {
            // A layer-backed panel shows a new frame only once Core Animation
            // commits, which otherwise waits for the run loop in the next frame.
            CATransaction::flush();
            self.publish_panels();
        }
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
        let size = slice.size;
        let recent = self.recent.clone();
        if lookup != Lookup::Reuse || !self.filters.is_cached(window) {
            debug!("edge slice window looked up: window {window} generation {generation}");
        }
        self.filters.capture_window(
            CaptureTarget {
                window,
                size,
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
            move |result| {
                match &result {
                    Ok(photo) => {
                        recent
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .record(window, size, scale, photo.clone(), Instant::now());
                    }
                    Err(PhotoError::Refused) => {
                        recent
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .clear();
                    }
                    Err(_) => {}
                }
                reply.send(result);
            },
        );
    }

    fn photograph_refresh(
        &mut self,
        window: WinID,
        slice: &EdgeSlice,
        generation: u32,
        ticket: Ticket,
        lookup: Lookup,
    ) -> Option<Photo> {
        let scale = scale_at(self.mtm, slice.on_screen);
        let cached = self
            .recent
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get_fresh(
                window,
                slice.size,
                scale,
                Instant::now(),
                BACKGROUND_REFRESH_TTL,
            );
        if let Some(photo) = cached {
            debug!(
                "edge slice background refresh served from cache: window {window} generation {generation}"
            );
            return Some(photo);
        }
        self.photograph(window, slice, generation, ticket, lookup);
        None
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

/// Runs the requested CPU post-processing on a captured `CGImage`.
///
/// Skips `CGDataProviderCopyData` entirely when no post-processing option needs
/// raw pixels (for example, desktop wallpaper covers). For window captures,
/// samples a compact interior grid (`<= 128 x 96`, `<= 48 KiB`) and a `1 x 16`
/// right-edge strip directly via nearest-neighbor `CGContext::draw_image`
/// instead of reading back and hashing full 5K framebuffers (~58 MiB).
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
    let (is_blank, digest) = if options.check_blank || options.digest {
        if let Some(grid) = sample_interior_grid(&image) {
            let is_blank = options.check_blank && can_be_blank(&image) && grid_is_blank(&grid);
            if is_blank {
                debug!("photo is blank");
                return Err(PhotoError::Blank);
            }
            let digest = if options.digest {
                digest_bytes(
                    CGImage::width(Some(&image)),
                    CGImage::height(Some(&image)),
                    &grid,
                )
            } else {
                Digest(0)
            };
            (false, digest)
        } else {
            let data = pixels(&image);
            // SAFETY: the bytes stay put while `data` lives, and nothing writes
            // to an image ScreenCaptureKit handed over.
            let raw = data
                .as_deref()
                .map_or(&[][..], |data| unsafe { data.as_bytes_unchecked() });
            if options.check_blank && blank(&image, raw) {
                debug!("photo is blank");
                return Err(PhotoError::Blank);
            }
            let digest = if options.digest {
                digest_strided(&image, raw)
            } else {
                Digest(0)
            };
            (false, digest)
        }
    } else {
        (false, Digest(0))
    };
    let _ = is_blank;
    let edge_color = options
        .sample_edge_color
        .then(|| sample_right_edge_color_fast(&image))
        .flatten();
    Ok(Photo {
        digest,
        image,
        edge_color,
    })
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

/// Whether `image` has a premultiplied 32-bit pixel layout that can represent
/// a transparent off-screen window frame.
fn can_be_blank(image: &CGImage) -> bool {
    let alpha = CGImage::alpha_info(Some(image));
    (alpha == CGImageAlphaInfo::PremultipliedFirst || alpha == CGImageAlphaInfo::PremultipliedLast)
        && CGImage::bits_per_pixel(Some(image)) == 32
        && CGImage::bytes_per_row(Some(image)) >= CGImage::width(Some(image)) * 4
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
    let bytes_per_row = grid_w.checked_mul(4)?;
    let mut buf = vec![0_u8; bytes_per_row.checked_mul(grid_h)?];
    let info = CGImageAlphaInfo::PremultipliedFirst.0 | CGImageByteOrderInfo::Order32Little.0;
    // SAFETY: `buf` is valid and exclusively owned for the lifetime of `context`,
    // which is dropped before `buf` is read or returned.
    let context = unsafe {
        CGBitmapContextCreate(
            buf.as_mut_ptr().cast(),
            grid_w,
            grid_h,
            8,
            bytes_per_row,
            Some(&space),
            info,
        )
    }?;
    CGContext::set_interpolation_quality(Some(&context), CGInterpolationQuality::None);
    CGContext::set_blend_mode(Some(&context), CGBlendMode::Copy);
    CGContext::draw_image(Some(&context), dest, Some(image));
    drop(context);
    Some(buf)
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
/// instead of copying the full framebuffer.
fn sample_right_edge_color_fast(image: &CGImage) -> Option<[f64; 4]> {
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
        let info = CGImageAlphaInfo::PremultipliedFirst.0 | CGImageByteOrderInfo::Order32Little.0;
        // SAFETY: `buf` is a valid 64-byte stack buffer exclusively owned for
        // the lifetime of `context`, which is dropped before `buf` is read.
        if let Some(context) = unsafe {
            CGBitmapContextCreate(
                buf.as_mut_ptr().cast(),
                1,
                SAMPLES,
                8,
                4,
                Some(&space),
                info,
            )
        } {
            CGContext::set_interpolation_quality(Some(&context), CGInterpolationQuality::None);
            CGContext::set_blend_mode(Some(&context), CGBlendMode::Copy);
            let dest = CGRect::new(
                CGPoint::new(0.0, 0.0),
                CGSize::new(1.0, f64::from(u32::try_from(SAMPLES).unwrap_or(16))),
            );
            CGContext::draw_image(Some(&context), dest, Some(&column));
            drop(context);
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

/// Strided fallback digest when `sample_interior_grid` is unavailable (e.g.
/// non-RGB bitmap formats). Samples at most a `128 x 96` grid from `pixels`.
fn digest_strided(image: &CGImage, pixels: &[u8]) -> Digest {
    let width = CGImage::width(Some(image));
    let height = CGImage::height(Some(image));
    let row = CGImage::bytes_per_row(Some(image));
    if width == 0 || height == 0 || row < width * 4 {
        return digest_bytes(width, height, pixels);
    }
    let step_x = (width / SAMPLE_GRID_MAX_WIDTH).max(1);
    let step_y = (height / SAMPLE_GRID_MAX_HEIGHT).max(1);
    let mut sampled = Vec::with_capacity(width.div_ceil(step_x) * height.div_ceil(step_y) * 4);
    for line in pixels.chunks_exact(row).take(height).step_by(step_y) {
        for x in (0..width).step_by(step_x) {
            sampled.extend_from_slice(&line[x * 4..x * 4 + 4]);
        }
    }
    digest_bytes(width, height, &sampled)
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
#[cfg(test)]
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

#[cfg(test)]
mod tests {
    use objc2_core_foundation::{CFRetained, CGPoint, CGRect, CGSize};
    use objc2_core_graphics::{
        CGBitmapContextCreate, CGBitmapContextCreateImage, CGColorSpace, CGContext, CGImage,
        CGImageAlphaInfo, CGImageByteOrderInfo,
    };

    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    use bevy::math::IVec2;
    use objc2_screen_capture_kit::SCStreamConfiguration;

    use super::{
        BACKGROUND_REFRESH_TTL, CaptureOptions, PREFLIGHT_DENIED_TTL, PREFLIGHT_GRANTED_TTL,
        PixelFormat, PreflightCache, RecentPhotoCache, SHAREABLE_CONTENT_TTL, ShareableCache,
        ShareableLookup, blank, configuration, digest_bytes, edge_color, pixels,
        process_captured_image, sample_right_edge_color, sample_right_edge_color_fast,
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

    #[test]
    fn fast_edge_color_matches_full_pixel_sampling_across_formats() {
        let rgba_img = edge_photo(CGImageAlphaInfo::PremultipliedLast.0, [0.2, 0.4, 0.6, 1.0]);
        assert_color(
            sample_right_edge_color_fast(&rgba_img),
            [0.2, 0.4, 0.6, 1.0],
        );

        let bgra_img = edge_photo(
            CGImageAlphaInfo::PremultipliedFirst.0 | CGImageByteOrderInfo::Order32Little.0,
            [0.8, 0.3, 0.1, 1.0],
        );
        assert_color(
            sample_right_edge_color_fast(&bgra_img),
            [0.8, 0.3, 0.1, 1.0],
        );

        let clear_img = edge_photo(CGImageAlphaInfo::PremultipliedLast.0, [0.0, 0.0, 0.0, 0.0]);
        assert_eq!(sample_right_edge_color_fast(&clear_img), None);

        let translucent_img =
            edge_photo(CGImageAlphaInfo::PremultipliedLast.0, [1.0, 1.0, 1.0, 0.5]);
        assert_eq!(sample_right_edge_color_fast(&translucent_img), None);
    }

    /// Creates a 5K Retina (5120x2820, ~57.75 MiB) BGRA `CGImage` with an
    /// optional opaque rectangle drawn inside it.
    fn retina_5k_photo(rect: Option<CGRect>, rgba: [f64; 4]) -> CFRetained<CGImage> {
        let space = CGColorSpace::new_device_rgb();
        let info = CGImageAlphaInfo::PremultipliedFirst.0 | CGImageByteOrderInfo::Order32Little.0;
        // SAFETY: a null buffer asks Core Graphics to allocate a clear 5K buffer.
        let context = unsafe {
            CGBitmapContextCreate(
                std::ptr::null_mut(),
                5120,
                2820,
                8,
                5120 * 4,
                space.as_deref(),
                info,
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
        // Off-screen app showing only a 2px border at 5K is still rejected as blank.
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
        let changed_window = retina_5k_photo(
            Some(CGRect::new(
                CGPoint::new(0.0, 0.0),
                CGSize::new(5120.0, 2820.0),
            )),
            [0.35, 0.5, 0.75, 1.0],
        );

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

        // Measure legacy full-framebuffer CGDataProviderCopyData + full digest_bytes.
        let legacy_start = Instant::now();
        let legacy_data = pixels(&full_window).expect("5K pixel data");
        // SAFETY: test image is immutable while `legacy_data` lives.
        let legacy_bytes = unsafe { legacy_data.as_bytes_unchecked() };
        let legacy_digest = digest_bytes(5120, 2820, legacy_bytes);
        let legacy_elapsed = legacy_start.elapsed();
        assert_ne!(legacy_digest, Digest(0));
        drop(legacy_data);

        // Measure new compact-grid process_captured_image path for edge slices and covers.
        let fast_start = Instant::now();
        let photo_a =
            process_captured_image(full_window.clone(), slice_opts).expect("5K slice capture");
        let fast_elapsed = fast_start.elapsed();

        let photo_a2 =
            process_captured_image(full_window.clone(), slice_opts).expect("5K slice capture 2");
        let photo_b =
            process_captured_image(changed_window, slice_opts).expect("5K changed capture");
        assert_eq!(photo_a.digest, photo_a2.digest);
        assert_ne!(photo_a.digest, photo_b.digest);

        let cover_start = Instant::now();
        let cover = process_captured_image(full_window, cover_opts).expect("5K cover capture");
        let cover_elapsed = cover_start.elapsed();
        assert_color(cover.edge_color, [0.25, 0.5, 0.75, 1.0]);

        let speedup = legacy_elapsed.as_secs_f64() / fast_elapsed.as_secs_f64().max(1e-9);
        eprintln!(
            "5K capture post-processing: legacy_full={legacy_elapsed:?}, fast_slice={fast_elapsed:?} ({speedup:.1}x faster), fast_cover={cover_elapsed:?}"
        );
        // Compact grid must stay comfortably faster than full-5K readback + hash.
        assert!(
            fast_elapsed < legacy_elapsed,
            "fast_slice ({fast_elapsed:?}) should beat legacy full-5K readback+digest ({legacy_elapsed:?})"
        );
    }

    #[test]
    fn preflight_cache_deduplicates_tccd_probes_across_ttls_and_invalidates_on_refusal() {
        let mut cache = PreflightCache::new();
        let probes = AtomicUsize::new(0);
        let t0 = Instant::now();

        // Repeated checks while granted (simulating SliceScreenOS + CoverScreenOS polling)
        // invoke the OS preflight probe only once within PREFLIGHT_GRANTED_TTL.
        for sec in [0_u64, 2, 4, 6, 12, 20, 29] {
            let allowed = cache.check(t0 + Duration::from_secs(sec), || {
                probes.fetch_add(1, Ordering::Relaxed);
                true
            });
            assert!(allowed);
        }
        assert_eq!(probes.load(Ordering::Relaxed), 1);

        // Once PREFLIGHT_GRANTED_TTL elapses, the cache re-probes once.
        let allowed = cache.check(t0 + PREFLIGHT_GRANTED_TTL, || {
            probes.fetch_add(1, Ordering::Relaxed);
            false
        });
        assert!(!allowed);
        assert_eq!(probes.load(Ordering::Relaxed), 2);

        // Denied results share a shorter PREFLIGHT_DENIED_TTL so both screens do not
        // double-poll while still noticing a newly granted permission promptly.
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

        // Refusal invalidates immediately so a post-reload check queries macOS fresh.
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

        // Three concurrent misses (e.g. two windows + desktop cover) coalesce into ONE OS fetch.
        assert!(matches!(
            cache.request(
                t0,
                SHAREABLE_CONTENT_TTL,
                |snap| snap.contains(&1),
                push_waiter(&delivered),
            ),
            ShareableLookup::StartFetch
        ));
        assert!(matches!(
            cache.request(
                t0,
                SHAREABLE_CONTENT_TTL,
                |snap| snap.contains(&2),
                push_waiter(&delivered),
            ),
            ShareableLookup::Coalesced
        ));
        assert!(matches!(
            cache.request(
                t0,
                SHAREABLE_CONTENT_TTL,
                |snap| snap.contains(&1) && snap.contains(&2),
                push_waiter(&delivered),
            ),
            ShareableLookup::Coalesced
        ));

        let waiters = cache.complete(t0, &Ok(vec![1, 2]));
        assert_eq!(waiters.len(), 3);
        for waiter in waiters {
            waiter(Ok(vec![1, 2]));
        }
        assert_eq!(delivered.lock().expect("lock").len(), 3);

        // Within TTL and predicate satisfied -> immediate cache hit (zero OS fetches).
        let hit = cache.request(
            t0 + SHAREABLE_CONTENT_TTL.saturating_sub(Duration::from_secs(1)),
            SHAREABLE_CONTENT_TTL,
            |snap| snap.contains(&2),
            push_waiter(&delivered),
        );
        assert!(matches!(hit, ShareableLookup::Hit(ref snap, _) if snap == &[1, 2]));

        // Within TTL but missing a newly spawned window -> bypasses cache and starts a fetch.
        assert!(matches!(
            cache.request(
                t0 + Duration::from_secs(1),
                SHAREABLE_CONTENT_TTL,
                |snap| snap.contains(&3),
                push_waiter(&delivered),
            ),
            ShareableLookup::StartFetch
        ));

        // Refusal clears cached snapshot so errors are never cached.
        let err_waiters = cache.complete(t0 + Duration::from_secs(1), &Err(PhotoError::Refused));
        assert_eq!(err_waiters.len(), 1);
        for waiter in err_waiters {
            waiter(Err(PhotoError::Refused));
        }
        assert!(matches!(
            cache.request(
                t0 + Duration::from_secs(1),
                SHAREABLE_CONTENT_TTL,
                |snap| snap.contains(&1),
                push_waiter(&delivered),
            ),
            ShareableLookup::StartFetch
        ));
        let waiters = cache.complete(t0 + Duration::from_secs(1), &Ok(vec![1, 2, 3]));
        for waiter in waiters {
            waiter(Ok(vec![1, 2, 3]));
        }

        // After TTL expiry -> refreshes.
        assert!(matches!(
            cache.request(
                t0 + Duration::from_secs(1) + SHAREABLE_CONTENT_TTL,
                SHAREABLE_CONTENT_TTL,
                |snap| snap.contains(&3),
                push_waiter(&delivered),
            ),
            ShareableLookup::StartFetch
        ));
        let _ = cache.complete(
            t0 + Duration::from_secs(1) + SHAREABLE_CONTENT_TTL,
            &Ok(vec![1, 2, 3]),
        );

        // Explicit invalidation (e.g. new engine panel created) forces fresh lookup.
        cache.invalidate();
        assert!(matches!(
            cache.request(
                t0 + Duration::from_secs(1) + SHAREABLE_CONTENT_TTL,
                SHAREABLE_CONTENT_TTL,
                |snap| snap.contains(&3),
                push_waiter(&delivered),
            ),
            ShareableLookup::StartFetch
        ));
    }

    #[test]
    fn recent_photo_cache_throttles_background_refreshes_until_ttl_or_geometry_change() {
        let mut cache = RecentPhotoCache::<u64>::new();
        let t0 = Instant::now();
        let size = IVec2::new(1280, 900);

        // Fresh photo recorded at t0 serves all 6s background refreshes until BACKGROUND_REFRESH_TTL.
        cache.record(42, size, 2.0, 100, t0);
        for sec in [6_u64, 12, 18, 24] {
            assert_eq!(
                cache.get_fresh(
                    42,
                    size,
                    2.0,
                    t0 + Duration::from_secs(sec),
                    BACKGROUND_REFRESH_TTL,
                ),
                Some(100),
                "background refresh at +{sec}s should hit recent photo cache"
            );
        }

        // Size change or scale change misses immediately so resized windows capture live.
        assert_eq!(
            cache.get_fresh(
                42,
                IVec2::new(1440, 900),
                2.0,
                t0 + Duration::from_secs(6),
                BACKGROUND_REFRESH_TTL,
            ),
            None
        );
        assert_eq!(
            cache.get_fresh(
                42,
                size,
                1.0,
                t0 + Duration::from_secs(6),
                BACKGROUND_REFRESH_TTL,
            ),
            None
        );

        // Expiry at BACKGROUND_REFRESH_TTL triggers a fresh capture.
        assert_eq!(
            cache.get_fresh(
                42,
                size,
                2.0,
                t0 + BACKGROUND_REFRESH_TTL,
                BACKGROUND_REFRESH_TTL,
            ),
            None
        );

        // Window removal / refusal cleanup drops cached entries.
        cache.record(43, size, 2.0, 200, t0);
        cache.retain(|id| *id == 43);
        assert_eq!(
            cache.get_fresh(42, size, 2.0, t0, BACKGROUND_REFRESH_TTL),
            None
        );
        assert_eq!(
            cache.get_fresh(43, size, 2.0, t0, BACKGROUND_REFRESH_TTL),
            Some(200)
        );
        cache.clear();
        assert_eq!(
            cache.get_fresh(43, size, 2.0, t0, BACKGROUND_REFRESH_TTL),
            None
        );
    }
}
