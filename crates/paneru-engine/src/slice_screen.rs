//! The panels that show photos of hidden windows on shared display edges.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use bevy::math::IVec2;
use objc2::MainThreadMarker;
use objc2::rc::Retained;
use objc2::runtime::AnyObject;
use objc2_app_kit::{NSColor, NSPanel, NSWindowOcclusionState};
use objc2_core_foundation::{CGPoint, CGRect, CGSize};
use objc2_quartz_core::CATransaction;
use tracing::debug;

use crate::ecs::shared_edge::EdgeSlice;
use crate::ecs::slice_photos::{Lookup, Photo, PhotoError, SliceScreen, Ticket};
use crate::events::{Event, EventSender};
use crate::platform::WinID;
use crate::platform::cocoa_ui::{OverlayLevel, cocoa_frame, make_layer_panel, scale_at};
use crate::platform::slice_tap::{SlicePanel, set_slice_panels};
use crate::screen_capture::{
    CaptureOptions, CaptureTarget, WindowFilterCache, invalidate_shareable_content,
    preflight_screen_capture_access,
};

/// Minimum age before a periodic background edge-slice refresh (`photograph_refresh`)
/// asks `ScreenCaptureKit` for a fresh capture of the same `(window, size, scale)`.
/// Interactive captures (`photograph`, used on focus/swipe/resize transitions)
/// always capture live immediately; 30 s keeps idle `tccd` / GPU traffic low
/// while preserving `slice_photos::REFRESH = 6 s` scheduling and tests.
const BACKGROUND_REFRESH_TTL: Duration = Duration::from_secs(30);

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
        let image = photo.image.contents();
        // SAFETY: `Picture::contents` is live, and what `CALayer::setContents`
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

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use bevy::math::IVec2;

    use super::{BACKGROUND_REFRESH_TTL, RecentPhotoCache};

    #[test]
    fn recent_photo_cache_throttles_background_refreshes_until_ttl_or_geometry_change() {
        let mut cache = RecentPhotoCache::<u64>::new();
        let t0 = Instant::now();
        let size = IVec2::new(1280, 900);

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
