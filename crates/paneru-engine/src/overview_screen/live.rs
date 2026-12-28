//! Live pictures for the cards of the window overview: one
//! `ScreenCaptureKit` stream for each window, whose frames go straight to the
//! layer that shows them.

use std::collections::HashMap;
use std::sync::mpsc::{Receiver, Sender, channel};

use bevy::math::IVec2;
use block2::RcBlock;
use dispatch2::DispatchQueue;
use objc2::rc::Retained;
use objc2::runtime::{NSObject, NSObjectProtocol, ProtocolObject};
use objc2::{
    AllocAnyThread as _, DefinedClass as _, MainThreadMarker, MainThreadOnly, define_class,
    msg_send,
};
use objc2_core_foundation::{CFPropertyList, CFRetained};
use objc2_core_graphics::{CGColorSpace, kCGColorSpaceDisplayP3};
use objc2_core_media::{CMSampleBuffer, CMTime};
use objc2_core_video::CVPixelBufferGetIOSurface;
use objc2_foundation::NSError;
use objc2_io_surface::kIOSurfaceColorSpace;
use objc2_quartz_core::{CALayer, CATransaction};
use objc2_screen_capture_kit::{
    SCStream, SCStreamConfiguration, SCStreamOutput, SCStreamOutputType, SCWindow,
};
use tracing::{debug, warn};

use crate::ecs::slice_photos::PhotoError;
use crate::events::{Event, EventSender};
use crate::platform::WinID;
use crate::screen_capture::{
    ShareableSnapshot, desktop_independent_filter, find_shareable_window, has_shareable_window,
    photo_error, with_shareable_content,
};

const FRAMES_PER_SECOND: i32 = 30;

struct OutputIvars {
    layer: Retained<CALayer>,
    /// Told once the first frame shows.
    started: std::cell::Cell<bool>,
    stopped: std::cell::Cell<bool>,
    /// Whether the stream runs. `ScreenCaptureKit` refuses to stop one that
    /// is still starting, and then goes on to run it.
    running: std::cell::Cell<bool>,
    on_first: Box<dyn Fn()>,
    /// The colour space of the frames, as an `IOSurface` takes it.
    profile: Option<CFRetained<CFPropertyList>>,
}

define_class!(
    // SAFETY: `NSObject` has no subclassing requirements, and the class does
    // not implement `Drop`.
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "PaneruOverviewLiveOutput"]
    #[ivars = OutputIvars]
    struct LiveOutput;

    // SAFETY: `NSObjectProtocol` has no safety requirements.
    unsafe impl NSObjectProtocol for LiveOutput {}

    // SAFETY: the signature matches the protocol's, and the stream calls it on
    // the main queue, which `Live::start` gives it.
    unsafe impl SCStreamOutput for LiveOutput {
        #[unsafe(method(stream:didOutputSampleBuffer:ofType:))]
        fn did_output(
            &self,
            _stream: &SCStream,
            sample: &CMSampleBuffer,
            kind: SCStreamOutputType,
        ) {
            if kind == SCStreamOutputType::Screen {
                self.show(sample);
            }
        }
    }
);

impl LiveOutput {
    fn new(
        mtm: MainThreadMarker,
        layer: Retained<CALayer>,
        on_first: Box<dyn Fn()>,
    ) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(OutputIvars {
            layer,
            started: std::cell::Cell::new(false),
            stopped: std::cell::Cell::new(false),
            running: std::cell::Cell::new(false),
            on_first,
            // SAFETY: a plain read of a constant.
            profile: CGColorSpace::with_name(Some(unsafe { kCGColorSpaceDisplayP3 }))
                .and_then(|space| CGColorSpace::property_list(&space)),
        });
        // SAFETY: `NSObject`'s `init` takes a freshly allocated object.
        unsafe { msg_send![super(this), init] }
    }

    fn show(&self, sample: &CMSampleBuffer) {
        let ivars = self.ivars();
        if ivars.stopped.get() {
            return;
        }
        // A frame in which nothing changed carries no picture.
        // SAFETY: a plain read of a buffer ScreenCaptureKit lends to this call.
        let Some(surface) = (unsafe { sample.image_buffer() })
            .and_then(|buffer| CVPixelBufferGetIOSurface(Some(&buffer)))
        else {
            return;
        };
        // Frames come with no profile, and the layer would take one for sRGB.
        if let Some(profile) = &ivars.profile {
            // SAFETY: a colour space's property list is what this key takes.
            unsafe { surface.set_value(kIOSurfaceColorSpace, profile) };
        }
        CATransaction::begin();
        CATransaction::setDisableActions(true);
        // SAFETY: a layer takes an `IOSurface` as its contents.
        unsafe { ivars.layer.setContents(Some((*surface).as_ref())) };
        if !ivars.started.replace(true) {
            (ivars.on_first)();
        }
        CATransaction::commit();
    }
}

#[derive(Clone)]
struct Stream {
    capture: Retained<SCStream>,
    output: Retained<LiveOutput>,
}

thread_local! {
    /// Streams kept alive on the main thread while a `ScreenCaptureKit`
    /// start or stop completion handler is in flight on a background queue.
    static IN_FLIGHT: std::cell::RefCell<HashMap<u64, Stream>> =
        std::cell::RefCell::new(HashMap::new());
}

static NEXT_FLIGHT_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

/// Safe `Send + Sync` token referencing a main-thread [`Stream`] in [`IN_FLIGHT`].
/// If `ScreenCaptureKit` drops a completion block on a background queue without
/// invoking it, `Drop` bounces the token back to the main queue so the
/// `MainThreadOnly` `LiveOutput` never drops off the main thread.
struct FlightToken(std::sync::atomic::AtomicU64);

impl FlightToken {
    fn new(stream: Stream) -> Self {
        let id = NEXT_FLIGHT_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        IN_FLIGHT.with(|map| map.borrow_mut().insert(id, stream));
        Self(std::sync::atomic::AtomicU64::new(id))
    }

    fn take_id(&self) -> u64 {
        self.0.swap(0, std::sync::atomic::Ordering::AcqRel)
    }
}

impl Drop for FlightToken {
    fn drop(&mut self) {
        let id = self.take_id();
        if id != 0 {
            if MainThreadMarker::new().is_some() {
                IN_FLIGHT.with(|map| map.borrow_mut().remove(&id));
            } else {
                DispatchQueue::main().exec_async(move || {
                    IN_FLIGHT.with(|map| map.borrow_mut().remove(&id));
                });
            }
        }
    }
}

impl Stream {
    /// A completion handler that hands the stream to `then` on the main
    /// thread, with whether the call worked. It keeps the stream until then,
    /// and so until the main queue has run past the last frame it was handed.
    fn afterwards(
        &self,
        then: impl Fn(Stream, bool) + Copy + Send + 'static,
    ) -> RcBlock<dyn Fn(*mut NSError)> {
        let token = FlightToken::new(self.clone());
        RcBlock::new(move |error: *mut NSError| {
            let worked = error.is_null();
            if !worked {
                photo_error(error);
            }
            let id = token.take_id();
            if id != 0 {
                DispatchQueue::main().exec_async(move || {
                    if let Some(stream) = IN_FLIGHT.with(|map| map.borrow_mut().remove(&id)) {
                        then(stream, worked);
                    }
                });
            }
        })
    }

    fn start(&self) {
        let started = self.afterwards(|stream, worked| {
            stream.output.ivars().running.set(worked);
            if worked && stream.output.ivars().stopped.get() {
                stream.halt();
            }
        });
        // SAFETY: `started` takes the error or null that the method passes.
        unsafe {
            self.capture
                .startCaptureWithCompletionHandler(Some(&started));
        }
    }

    /// Shows no more frames, and stops the stream, once it runs if it is still
    /// starting.
    fn stop(&self) {
        self.output.ivars().stopped.set(true);
        if self.output.ivars().running.get() {
            self.halt();
        }
    }

    fn halt(&self) {
        let stopped = self.afterwards(|stream, _| drop(stream));
        // SAFETY: `stopped` takes the error or null that the method passes.
        unsafe {
            self.capture
                .stopCaptureWithCompletionHandler(Some(&stopped));
        }
    }
}

/// A card that wants a live picture.
pub(super) struct Wanted {
    pub(super) window: WinID,
    /// The layer the frames go to.
    pub(super) layer: Retained<CALayer>,
    /// The size of the frames in pixels.
    pub(super) pixels: IVec2,
    /// Runs on the main thread as the first frame shows.
    pub(super) on_first: Box<dyn Fn()>,
}

/// The answer to a lookup, with the number it was given.
type Found = (u64, Result<ShareableSnapshot, PhotoError>);

/// The live pictures of the open overview.
pub(super) struct Live {
    mtm: MainThreadMarker,
    events: EventSender,
    streams: HashMap<WinID, Stream>,
    /// Cards whose window `ScreenCaptureKit` is still looking up.
    pending: Vec<Wanted>,
    /// Names the last lookup, so the answer of an older one is dropped.
    lookup: u64,
    found: (Sender<Found>, Receiver<Found>),
}

impl Live {
    pub(super) fn new(mtm: MainThreadMarker, events: EventSender) -> Self {
        Self {
            mtm,
            events,
            streams: HashMap::new(),
            pending: Vec::new(),
            lookup: 0,
            found: channel(),
        }
    }

    pub(super) fn is_live(&self, window: WinID) -> bool {
        self.streams
            .get(&window)
            .is_some_and(|stream| stream.output.ivars().started.get())
    }

    /// Whether `window` has a stream, or will once it is looked up.
    pub(super) fn has(&self, window: WinID) -> bool {
        self.streams.contains_key(&window)
            || self.pending.iter().any(|wanted| wanted.window == window)
    }

    /// Stops the streams of windows that `keep` leaves out.
    pub(super) fn retain(&mut self, keep: impl Fn(WinID) -> bool) {
        self.pending.retain(|wanted| keep(wanted.window));
        for (_, stream) in self.streams.extract_if(|window, _| !keep(*window)) {
            stream.stop();
        }
    }

    /// Starts a stream for each card in `wanted`, once `ScreenCaptureKit` has
    /// found its window. [`Self::poll`] picks up the answer.
    pub(super) fn start(&mut self, wanted: Vec<Wanted>) {
        if wanted.is_empty() {
            return;
        }
        self.pending.extend(wanted);
        self.lookup += 1;
        let lookup = self.lookup;
        let windows = self
            .pending
            .iter()
            .map(|wanted| wanted.window)
            .collect::<Vec<_>>();
        let found = self.found.0.clone();
        let events = self.events.clone();
        with_shareable_content(
            move |content| {
                windows
                    .iter()
                    .all(|wanted| has_shareable_window(content, *wanted))
            },
            move |result| {
                if found.send((lookup, result)).is_ok() {
                    _ = events.send(Event::OverviewReady);
                }
            },
        );
    }

    /// Starts the streams whose windows were found.
    pub(super) fn poll(&mut self) {
        while let Ok((lookup, result)) = self.found.1.try_recv() {
            if lookup != self.lookup {
                continue;
            }
            let Ok(snapshot) = result else {
                // The next step of the selection asks again.
                self.pending.clear();
                continue;
            };
            for wanted in std::mem::take(&mut self.pending) {
                let Some(window) = find_shareable_window(snapshot.content(), wanted.window) else {
                    debug!("window {} has no live picture", wanted.window);
                    continue;
                };
                let id = wanted.window;
                if let Some(stream) = self.stream(&window, wanted) {
                    self.streams.insert(id, stream);
                }
            }
        }
    }

    fn stream(&self, window: &SCWindow, wanted: Wanted) -> Option<Stream> {
        let id = wanted.window;
        let pixels = wanted.pixels.max(IVec2::ONE).as_uvec2();
        let filter = desktop_independent_filter(window);
        // SAFETY: the configuration is a freshly allocated object owned here.
        let configuration = unsafe {
            let configuration = SCStreamConfiguration::new();
            configuration.setWidth(pixels.x as usize);
            configuration.setHeight(pixels.y as usize);
            configuration.setMinimumFrameInterval(CMTime::new(1, FRAMES_PER_SECOND));
            configuration.setShowsCursor(false);
            configuration.setColorSpaceName(kCGColorSpaceDisplayP3);
            configuration.setIgnoreShadowsSingleWindow(true);
            configuration
        };
        // SAFETY: both arguments are valid, and there is no delegate.
        let capture = unsafe {
            SCStream::initWithFilter_configuration_delegate(
                SCStream::alloc(),
                &filter,
                &configuration,
                None,
            )
        };
        let output = LiveOutput::new(self.mtm, wanted.layer, wanted.on_first);
        // SAFETY: the main queue is where the main-thread-only output lives,
        // and `Stream` keeps it for as long as the stream can call it.
        let added = unsafe {
            capture.addStreamOutput_type_sampleHandlerQueue_error(
                ProtocolObject::from_ref(&*output),
                SCStreamOutputType::Screen,
                Some(DispatchQueue::main()),
            )
        };
        if let Err(error) = added {
            warn!("window {id} has no live picture: {error}");
            return None;
        }
        let stream = Stream { capture, output };
        stream.start();
        Some(stream)
    }

    pub(super) fn stop_all(&mut self) {
        self.lookup += 1;
        self.retain(|_| false);
    }
}
