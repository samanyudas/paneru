//! Panels that show photos of the slices on shared display edges, and the
//! photos themselves: one panel per showing slice, a photo when it first
//! shows, and one every [`REFRESH`] while someone can see it.

use std::collections::{BTreeMap, VecDeque};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use bevy::app::{App, PostUpdate, Update};
use bevy::ecs::change_detection::DetectChangesMut as _;
use bevy::ecs::entity::Entity;
use bevy::ecs::hierarchy::ChildOf;
use bevy::ecs::message::MessageReader;
use bevy::ecs::query::{Has, With, Without};
use bevy::ecs::resource::Resource;
use bevy::ecs::schedule::common_conditions::{any_with_component, resource_changed};
use bevy::ecs::schedule::{IntoScheduleConfigs as _, SystemCondition as _};
use bevy::ecs::system::{
    Commands, In, IntoSystem as _, Local, NonSend, NonSendMut, Query, Res, ResMut, SystemParam,
};
use bevy::ecs::world::Mut;
use bevy::math::{IRect, IVec2};
use bevy::time::Time;
use bevy::time::common_conditions::on_timer;
use objc2_core_foundation::{CFRetained, CFType};
use objc2_core_graphics::{CGColorSpace, CGImage};
use objc2_io_surface::IOSurfaceRef;
use tracing::{debug, warn};

use crate::config::Config;
use crate::ecs::ease::SlideEase;
use crate::ecs::focus::FocusHistory;
use crate::ecs::layout::{DisplayFootprint, LayoutStrip, lies_mostly_elsewhere};
use crate::ecs::pacing::{self, SlideHolds};
use crate::ecs::shared_edge::{
    EdgeSlice, Hold, PhotoWait, Slide, showing_edge_slices, showing_may_change, shown_in,
};
use crate::ecs::systems::{self, ease_step};
use crate::ecs::{
    DockPosition, Position, PostUpdateSet, PresentedOrigin, RepositionMarker, Scrolling,
    SelectedVirtualMarker, UpdateSet,
};
use crate::events::Event;
use crate::manager::window_writer::LANDING_TIMEOUT;
use crate::manager::{Display, Window, WindowManager};
use crate::platform::WinID;
use crate::types::commands::Side;

/// Whether `present_slices` has anything to show or tear down. Skipping the
/// piped `showing_edge_slices` query while `SliceAccess` is off and no panels
/// or caches remain avoids per-frame `SkyLight` space lookups when shared edge
/// slices are disabled.
fn slices_presentable(access: Res<SliceAccess>, slices: Res<Slices>) -> bool {
    *access == SliceAccess::ON
        || !slices.showing.is_empty()
        || !slices.kept.is_empty()
        || !slices.renewing.is_empty()
}

/// How often shown slices are scheduled for refresh and permission checks.
/// Live [`SliceScreenOS`](crate::slice_screen::SliceScreenOS) captures may
/// serve a cached photo within its background TTL while keeping this cadence.
pub const REFRESH: Duration = Duration::from_secs(6);

/// Minimum spacing between starting consecutive queued refresh photos so
/// background refreshes do not flood macOS `tccd` with bursts of
/// `ScreenCaptureKit` authorization checks.
pub const QUEUED_SPACING: Duration = Duration::from_millis(500);

/// How long a window heading for a tuck waits for its photo before it tucks
/// without one. Most photos arrive within 150 ms, but the first photo after
/// the engine starts took a second on Sam's Mac, while the engine laid out
/// every window. A window that tucks without a photo leaves the desktop
/// showing on the edge, because some apps draw nothing once tucked.
const PHOTO_WAIT: Duration = Duration::from_millis(1500);

/// How long a window leaving the screen waits for a new photo before its
/// kept photo shows instead. A kept photo can show what the window looked
/// like before it came on screen, and a photo taken once the window tucks
/// comes back blank, so a late photo leaves the old one up (#451). On Sam's
/// Mac a new photo of a test window took 120 ms, and one of a Helium window
/// that needed a lookup took 256 to 276 ms.
const KEPT_WAIT: Duration = Duration::from_millis(750);

/// How long a refresh photo may stay on its way before the next one starts
/// anyway. A capture that has to look its window up first gives no answer
/// when it is called off, and the queue must not wait for it forever.
const QUEUED_TIMEOUT: Duration = Duration::from_millis(1000);

pub fn register(app: &mut App) {
    app.init_resource::<SliceAccess>()
        .init_resource::<Slices>()
        .add_systems(
            Update,
            reset_slice_config_epoch
                .run_if(resource_changed::<Config>)
                .in_set(UpdateSet::Events)
                .after(crate::ecs::triggers::refresh_configuration_trigger),
        )
        // Between the swipe's input and layout, which tucks a window that the
        // swipe's first step carries past the edge.
        .add_systems(
            Update,
            renew_kept_on_swipe
                .after(UpdateSet::Input)
                .after(reset_slice_config_epoch)
                .before(UpdateSet::Layout),
        )
        .add_systems(
            PostUpdate,
            (slide_photos, slide_photos_out)
                .in_set(PostUpdateSet::Animate)
                .after(pacing::pace_rows)
                .before(systems::commit_window_frame)
                .run_if(any_with_component::<Slide>),
        )
        // The panels take their places before the frame's window writes, so
        // a window ahead of a sliding photo never shows its move first.
        .add_systems(
            PostUpdate,
            (
                update_access.run_if(slice_config_reloaded.or_eager(on_timer(REFRESH))),
                receive_photos,
                show_kept_when_late,
                showing_edge_slices.pipe(present_slices).run_if(
                    slices_presentable
                        .and_then(showing_may_change.or_eager(resource_changed::<SliceAccess>)),
                ),
                refresh_slices.run_if(on_timer(REFRESH)),
                start_queued_photos,
            )
                .chain()
                .in_set(PostUpdateSet::Animate)
                .after(slide_photos)
                .after(slide_photos_out)
                .before(systems::commit_window_frame),
        );
}

/// Identifies a captured photo instance so reusing the same cached or kept
/// photo skips a repaint while every fresh live capture repaints the panel.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Digest(pub u64);

/// The pixels of a photo, as a layer shows them.
#[derive(Clone, Debug)]
pub enum Picture {
    /// Core Animation copies the pixels as a layer first shows them, which
    /// takes tens of milliseconds for a few windows that fill a display.
    Image(CFRetained<CGImage>),
    /// Memory the window server shares, which a layer shows with no copy.
    Shared(SharedPicture),
}

/// A photo in memory the window server shares, and its colour space.
#[derive(Clone, Debug)]
pub struct SharedPicture {
    surface: CFRetained<IOSurfaceRef>,
    space: CFRetained<CGColorSpace>,
}

// SAFETY: a surface and a colour space may be retained, released and read on
// any thread, and nothing writes to the surface once it is in here.
unsafe impl Send for SharedPicture {}
// SAFETY: as above.
unsafe impl Sync for SharedPicture {}

impl SharedPicture {
    /// The picture in `surface`, whose pixels are in `space` and which
    /// nothing writes to any more.
    pub(crate) fn new(surface: CFRetained<IOSurfaceRef>, space: CFRetained<CGColorSpace>) -> Self {
        Self { surface, space }
    }
}

impl Picture {
    /// What `CALayer::setContents` takes to show the picture.
    pub(crate) fn contents(&self) -> &CFType {
        match self {
            Self::Image(image) => image,
            Self::Shared(shared) => &shared.surface,
        }
    }

    pub(crate) fn color_space(&self) -> Option<CFRetained<CGColorSpace>> {
        match self {
            Self::Image(image) => CGImage::color_space(Some(image)),
            Self::Shared(shared) => Some(shared.space.clone()),
        }
    }
}

impl From<CFRetained<CGImage>> for Picture {
    fn from(image: CFRetained<CGImage>) -> Self {
        Self::Image(image)
    }
}

#[derive(Clone, Debug)]
pub struct Photo {
    pub digest: Digest,
    pub image: Picture,
    /// The colour of the photo's opaque surface near its right edge, as red,
    /// green, blue and alpha from 0 to 1 in the image's colour space. A
    /// resize's cover fills the strip it opens right of a picture with it.
    /// `None` when the photo shows no opaque surface there.
    pub edge_color: Option<[f64; 4]>,
}

/// Why a photo did not arrive.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PhotoError {
    /// The window is no longer there to photograph.
    WindowGone,
    /// macOS refused to photograph windows for the engine.
    Refused,
    Failed,
    /// The photo shows almost nothing, as the window of an app that stops
    /// drawing off screen does.
    Blank,
}

/// Tells the capture of one photo whether the engine still wants it. The
/// engine calls the photo off when it stops waiting for it.
#[derive(Clone, Debug, Default)]
pub struct Ticket(Arc<AtomicBool>);

impl Ticket {
    pub fn called_off(&self) -> bool {
        self.0.load(Ordering::Relaxed)
    }
}

/// The engine's hold on a photo on its way. Dropping it calls the photo off.
#[derive(Debug)]
struct Wanted(Ticket);

impl Drop for Wanted {
    fn drop(&mut self) {
        self.0.0.store(true, Ordering::Relaxed);
    }
}

/// How a photo finds the window it photographs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Lookup {
    /// Looks the window up among the windows macOS can photograph, which
    /// costs more than the photo itself.
    Fresh,
    /// Reuses the window's last lookup, and looks up only when it has none.
    Reuse,
}

/// Shows the slice panels and photographs the windows behind them.
/// [`SliceScreenOS`](crate::slice_screen::SliceScreenOS) does it on screen,
/// and tests record the calls.
pub trait SliceScreen {
    /// Whether macOS lets the engine photograph other apps' windows. Never
    /// asks the user.
    fn may_photograph(&self) -> bool;
    /// Gives each of `slices` a panel at its place on screen, showing the
    /// slice's part of the window's photo, and closes every other panel.
    /// Each panel shows above the ones before it. A panel stays out of sight
    /// until its first paint. Forgets the lookups of windows that get no
    /// slice and are not `remembered`.
    fn place(&mut self, slices: &[(WinID, EdgeSlice)], remembered: &[WinID]);
    /// Starts a photo of the whole of `window`, which shows a frame of
    /// `slice.size` and gives the panel `slice`, unless `ticket` is called off
    /// before the capture. The result arrives as [`Event::SlicePhoto`]
    /// carrying `generation`. `Lookup::Reuse` reuses the window's last
    /// lookup that `place` still remembers.
    fn photograph(
        &mut self,
        window: WinID,
        slice: &EdgeSlice,
        generation: u32,
        ticket: Ticket,
        lookup: Lookup,
    );
    /// Starts a background refresh photo of `window` from the periodic refresh
    /// queue. Defaults to [`Self::photograph`] and returns `None` when an
    /// asynchronous capture was started. The OS implementation may return
    /// `Some(photo)` synchronously when a recently captured photo of the same
    /// window geometry is still fresh, avoiding redundant `ScreenCaptureKit` /
    /// `tccd` traffic and avoiding waking the main event loop with a synthetic
    /// `Event::SlicePhoto`.
    fn photograph_refresh(
        &mut self,
        window: WinID,
        slice: &EdgeSlice,
        generation: u32,
        ticket: Ticket,
        lookup: Lookup,
    ) -> Option<Photo> {
        self.photograph(window, slice, generation, ticket, lookup);
        None
    }
    /// Shows `photo` in the panel of `window`.
    fn paint(&mut self, window: WinID, photo: &Photo);
    /// Whether anyone can see the panel of `window` now.
    fn seen(&self, window: WinID) -> bool;
}

/// The slice screen the engine draws with, as a non-send resource.
pub struct SliceScreenHandle(pub Box<dyn SliceScreen>);

/// Shared capture-permission state machine used by edge slices and strip covers.
///
/// [`SliceAccess`] wraps this in its own Bevy `Resource` so
/// `resource_changed::<SliceAccess>` stays independent of `Slices` mutations.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum CaptureAccess {
    /// Unknown until the first preflight check (used by strip covers).
    Unchecked,
    /// The feature switch is off or macOS does not allow screen capture.
    #[default]
    Off,
    /// Screen capture is allowed.
    Allowed,
    /// macOS refused a capture in the current config epoch; stays latched until
    /// the next config reload so transient failures cannot repeat prompts.
    Refused,
}

/// Shared config-epoch generation tracking for `ScreenCaptureKit` refusal latching.
#[derive(Debug, Default)]
pub(crate) struct CaptureEpoch {
    generation: u32,
    config_epoch_generation: u32,
    config_reloaded: bool,
}

impl CaptureEpoch {
    pub(crate) fn next_generation(&mut self) -> u32 {
        self.generation = self.generation.wrapping_add(1);
        self.generation
    }

    pub(crate) fn is_current_epoch(&self, generation: u32) -> bool {
        let issued = self.generation.wrapping_sub(self.config_epoch_generation);
        let offset = generation.wrapping_sub(self.config_epoch_generation);
        offset > 0 && offset <= issued
    }

    pub(crate) fn on_config_reload(&mut self) {
        self.config_epoch_generation = self.generation;
        self.config_reloaded = true;
    }

    pub(crate) fn is_config_reloaded(&self) -> bool {
        self.config_reloaded
    }

    pub(crate) fn take_config_reloaded(&mut self) -> bool {
        std::mem::take(&mut self.config_reloaded)
    }

    pub(crate) fn clear_config_reloaded(&mut self) {
        self.config_reloaded = false;
    }

    pub(crate) fn should_latch_refusal(
        &self,
        enabled: bool,
        access: CaptureAccess,
        generation: u32,
    ) -> bool {
        enabled && access != CaptureAccess::Refused && self.is_current_epoch(generation)
    }

    pub(crate) fn resolve_access(
        access: CaptureAccess,
        enabled: bool,
        config_changed: bool,
        may_photograph: impl FnOnce() -> bool,
    ) -> CaptureAccess {
        if !enabled {
            return CaptureAccess::Off;
        }
        if access == CaptureAccess::Refused && !config_changed {
            return CaptureAccess::Refused;
        }
        if may_photograph() {
            CaptureAccess::Allowed
        } else {
            CaptureAccess::Off
        }
    }
}

/// Whether shared edges show slices. Kept as its own Bevy `Resource` so
/// `resource_changed::<SliceAccess>` only fires on permission transitions.
#[derive(Resource, Clone, Copy, Debug, Default, PartialEq, Eq)]
struct SliceAccess(CaptureAccess);

impl SliceAccess {
    const OFF: Self = Self(CaptureAccess::Off);
    const ON: Self = Self(CaptureAccess::Allowed);
    const REFUSED: Self = Self(CaptureAccess::Refused);
}

/// The photo of one slice with a panel.
#[derive(Debug)]
enum SlicePhoto {
    /// A photo is on its way. `last` is the photo the panel shows now. A
    /// window leaving the screen shows its kept photo once `kept_wait` ends
    /// if the new one has not arrived.
    Asked {
        generation: u32,
        last: Option<Digest>,
        kept_wait: Option<PhotoWait>,
        _wanted: Wanted,
    },
    /// The panel shows the photo with this digest.
    Shown { digest: Digest },
    /// A photo failed. The slice keeps no panel and gets no photo until it
    /// stops showing.
    Ended,
}

impl SlicePhoto {
    fn shown(&self) -> Option<Digest> {
        match *self {
            SlicePhoto::Asked { last, .. } => last,
            SlicePhoto::Shown { digest } => Some(digest),
            SlicePhoto::Ended => None,
        }
    }
}

/// A new photo on its way for a window's kept photo, of the window at the
/// size it has now.
#[derive(Debug)]
struct Renewal {
    generation: u32,
    slice: EdgeSlice,
    /// A swipe asked for it, at once. Such a photo always answers, which
    /// ends the renewal.
    swiped: bool,
    _wanted: Wanted,
}

/// Whether a queued refresh photo is for a showing slice or a kept-photo renewal.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum QueuedKind {
    Slice,
    Renewal,
}

/// A refresh photo waiting for the one before it.
#[derive(Debug)]
struct Queued {
    window: WinID,
    slice: EdgeSlice,
    generation: u32,
    ticket: Ticket,
    kind: QueuedKind,
}

/// The showing slices, back to front, each with the slice its photo is of.
#[derive(Resource, Default)]
struct Slices {
    showing: Vec<(WinID, EdgeSlice, SlicePhoto)>,
    /// The latest photo of each window, with the size of the frame it shows,
    /// kept after its slice stops showing. A slice that shows again for a
    /// window still past the edge shows it at once, rather than waiting for a
    /// new photo that can take 700 ms. A window leaving the screen gets a new
    /// photo instead, because it may have changed while on screen, and macOS
    /// photographs a tucked window blank, so no later refresh could repair it.
    kept: BTreeMap<WinID, (EdgeSlice, Photo)>,
    /// New photos on their way of windows in view. A swipe tucks a window
    /// the moment it crosses the edge, with no time for a photo, so its kept
    /// photo is renewed, or its first one taken, while it is in view: when a
    /// swipe starts, and every [`REFRESH`].
    renewing: BTreeMap<WinID, Renewal>,
    /// Generation and config-epoch state for refusal latching.
    epoch: CaptureEpoch,
    /// The refresh's photos, started one at a time. `ScreenCaptureKit`
    /// answers one capture at a time, so a photo the engine waits for, such
    /// as a window's leaving the screen, would otherwise queue behind every
    /// refresh photo (miri#502).
    queued: VecDeque<Queued>,
    /// The generation of the refresh photo on its way, and the engine time
    /// of the frame after it started, as [`PhotoWait`] explains.
    in_flight: Option<(u32, Option<Duration>)>,
    /// When the last queued refresh photo started, to pace consecutive asks.
    last_queued_start: Option<Duration>,
}

impl Slices {
    fn placed(&self) -> Vec<(WinID, EdgeSlice)> {
        self.showing
            .iter()
            .filter(|(_, _, photo)| !matches!(photo, SlicePhoto::Ended))
            .map(|(id, slice, _)| (*id, *slice))
            .collect()
    }

    /// The windows with a kept photo, whose lookups the screen remembers so
    /// their next photo can skip the lookup.
    fn remembered(&self) -> Vec<WinID> {
        self.kept.keys().copied().collect()
    }

    fn photo(&self, window: WinID) -> Option<&SlicePhoto> {
        self.showing
            .iter()
            .find(|(id, _, _)| *id == window)
            .map(|(_, _, photo)| photo)
    }

    /// Whether a photo of `window` that shows `size` can show now: its panel
    /// shows one, or it has no panel and one is kept.
    fn has_photo(&self, window: WinID, size: IVec2) -> bool {
        match self.photo(window) {
            Some(photo) => photo.shown().is_some(),
            None => self
                .kept
                .get(&window)
                .is_some_and(|(kept, _)| kept.size == size),
        }
    }
}

/// The kept photo of `window`, if it shows a frame of `size`.
fn kept_photo(
    kept: &BTreeMap<WinID, (EdgeSlice, Photo)>,
    window: WinID,
    size: IVec2,
) -> Option<&Photo> {
    kept.get(&window)
        .filter(|(kept, _)| kept.size == size)
        .map(|(_, photo)| photo)
}

fn ask(
    screen: &mut dyn SliceScreen,
    epoch: &mut CaptureEpoch,
    window: WinID,
    slice: &EdgeSlice,
    last: Option<Digest>,
    lookup: Lookup,
) -> SlicePhoto {
    let generation = epoch.next_generation();
    let ticket = Ticket::default();
    screen.photograph(window, slice, generation, ticket.clone(), lookup);
    debug!("edge slice photo asked: window {window} generation {generation}");
    SlicePhoto::Asked {
        generation,
        last,
        kept_wait: None,
        _wanted: Wanted(ticket),
    }
}

/// `ask`, for the refresh: the photo starts once the refresh photos before
/// it have answered.
fn ask_queued(
    queued: &mut VecDeque<Queued>,
    epoch: &mut CaptureEpoch,
    window: WinID,
    slice: &EdgeSlice,
    last: Option<Digest>,
) -> SlicePhoto {
    let generation = epoch.next_generation();
    let ticket = Ticket::default();
    queued.push_back(Queued {
        window,
        slice: *slice,
        generation,
        ticket: ticket.clone(),
        kind: QueuedKind::Slice,
    });
    debug!("edge slice photo queued: window {window} generation {generation}");
    SlicePhoto::Asked {
        generation,
        last,
        kept_wait: None,
        _wanted: Wanted(ticket),
    }
}

/// Starts the next refresh photo unless one is on its way, once the panels
/// have their places for the frame. A queued photo that the engine no longer
/// wants (including a queued renewal whose window is no longer eligible) is
/// dropped, and with slices off the queue empties.
fn start_queued_photos(
    mut slices: ResMut<Slices>,
    access: Res<SliceAccess>,
    time: Res<Time>,
    in_view: InView,
    next_to_cross: NextToCross,
    screen: Option<NonSendMut<SliceScreenHandle>>,
) {
    let Some(mut screen) = screen else {
        return;
    };
    if *access != SliceAccess::ON {
        slices.queued.clear();
        slices.in_flight = None;
        slices.last_queued_start = None;
        return;
    }
    let now = time.elapsed();
    match &mut slices.in_flight {
        // The frame that started it can end with a long wait for events,
        // so the timeout counts from the frame after.
        Some((_, since @ None)) => {
            *since = Some(now);
            return;
        }
        Some((_, Some(since))) if now < *since + QUEUED_TIMEOUT => return,
        _ => slices.in_flight = None,
    }
    if slices
        .last_queued_start
        .is_some_and(|started| now < started + QUEUED_SPACING)
    {
        return;
    }
    let mut eligible = None;
    while let Some(mut next) = slices.queued.pop_front() {
        if next.ticket.called_off() {
            continue;
        }
        if next.kind == QueuedKind::Renewal {
            let (visible, cross) = eligible.get_or_insert_with(|| next_to_cross.find(&in_view));
            let still_eligible = visible.contains(&next.window)
                && !slices.showing.iter().any(|(id, _, _)| *id == next.window)
                && (slices.kept.contains_key(&next.window)
                    || cross.iter().any(|(id, _)| *id == next.window));
            if !still_eligible {
                if slices
                    .renewing
                    .get(&next.window)
                    .is_some_and(|renewal| renewal.generation == next.generation)
                {
                    slices.renewing.remove(&next.window);
                }
                debug!(
                    "edge slice queued renewal dropped, no longer eligible: window {} generation {}",
                    next.window, next.generation
                );
                continue;
            }
        }
        refresh_queued_epoch(&mut slices, &mut next);
        if let Some(cached) = screen.0.photograph_refresh(
            next.window,
            &next.slice,
            next.generation,
            next.ticket,
            Lookup::Reuse,
        ) {
            apply_cached_refresh_photo(
                next.window,
                next.generation,
                next.kind,
                cached,
                &mut slices,
                screen.0.as_mut(),
            );
            continue;
        }
        debug!(
            "edge slice queued photo started: window {} generation {}",
            next.window, next.generation
        );
        slices.in_flight = Some((next.generation, None));
        slices.last_queued_start = Some(now);
        return;
    }
}

/// Re-stamps a queued photo whose generation predates the current config epoch
/// so its answer is not dropped as stale.
fn refresh_queued_epoch(slices: &mut Slices, next: &mut Queued) {
    if slices.epoch.is_current_epoch(next.generation) {
        return;
    }
    let fresh = slices.epoch.next_generation();
    match next.kind {
        QueuedKind::Slice => {
            if let Some((_, _, SlicePhoto::Asked { generation, .. })) =
                slices.showing.iter_mut().find(|(id, _, photo)| {
                    *id == next.window
                        && matches!(
                            photo,
                            SlicePhoto::Asked { generation, .. }
                                if *generation == next.generation
                        )
                })
            {
                *generation = fresh;
            }
        }
        QueuedKind::Renewal => {
            if let Some(renewal) = slices.renewing.get_mut(&next.window)
                && renewal.generation == next.generation
            {
                renewal.generation = fresh;
            }
        }
    }
    next.generation = fresh;
}

/// Records a successful photo for a showing slice: repaints the panel if its
/// digest changed, updates `kept`, clears any pending renewal, and returns the
/// new [`SlicePhoto::Shown`] state.
fn commit_shown_photo(
    window_id: WinID,
    slice: EdgeSlice,
    taken: &Photo,
    last: Option<Digest>,
    kept: &mut BTreeMap<WinID, (EdgeSlice, Photo)>,
    renewing: &mut BTreeMap<WinID, Renewal>,
    screen: &mut dyn SliceScreen,
) -> SlicePhoto {
    if Some(taken.digest) == last {
        debug!("edge slice unchanged: window {window_id}");
    } else {
        screen.paint(window_id, taken);
        debug!("edge slice repainted: window {window_id}");
    }
    kept.insert(window_id, (slice, taken.clone()));
    renewing.remove(&window_id);
    SlicePhoto::Shown {
        digest: taken.digest,
    }
}

/// Settles a queued background refresh whose photo was returned synchronously
/// from cache, without pushing a synthetic `Event::SlicePhoto` through the
/// main event loop (which would wake the run loop and reset idle backoff).
fn apply_cached_refresh_photo(
    window_id: WinID,
    generation: u32,
    kind: QueuedKind,
    photo: Photo,
    slices: &mut Slices,
    screen: &mut dyn SliceScreen,
) {
    match kind {
        QueuedKind::Renewal => {
            receive_renewal(window_id, generation, &Ok(photo), slices, screen);
        }
        QueuedKind::Slice => {
            let Slices {
                showing,
                kept,
                renewing,
                ..
            } = slices;
            let asked = showing
                .iter_mut()
                .find(|(id, _, _)| *id == window_id)
                .and_then(|(_, slice, current)| match *current {
                    SlicePhoto::Asked {
                        generation: asked,
                        last,
                        ..
                    } if asked == generation => Some((*slice, current, last)),
                    _ => None,
                });
            let Some((slice, current, last)) = asked else {
                return;
            };
            *current = commit_shown_photo(window_id, slice, &photo, last, kept, renewing, screen);
        }
    }
}

fn slice_config_reloaded(slices: Res<Slices>) -> bool {
    slices.epoch.is_config_reloaded()
}

/// Advances the slice config epoch on every `Config` change before
/// `renew_kept_on_swipe` can start a post-reload capture, so pre-reload
/// refusals never poison the reloaded session and post-reload swipe captures
/// belong to the new epoch.
fn reset_slice_config_epoch(
    config: Res<Config>,
    mut access: ResMut<SliceAccess>,
    mut slices: ResMut<Slices>,
) {
    slices.epoch.on_config_reload();
    if !config.shared_edge_slices() {
        access.set_if_neq(SliceAccess::OFF);
    }
}

fn update_access(
    config: Res<Config>,
    mut access: ResMut<SliceAccess>,
    mut slices: ResMut<Slices>,
    screen: Option<NonSend<SliceScreenHandle>>,
) {
    let config_changed = slices.epoch.take_config_reloaded();
    let next = SliceAccess(CaptureEpoch::resolve_access(
        access.0,
        config.shared_edge_slices(),
        config_changed,
        || screen.is_some_and(|screen| screen.0.may_photograph()),
    ));
    access.set_if_neq(next);
}

/// Gives each showing slice a panel, photographs the slices that are new or
/// whose window changed size after looking their windows up, and closes the
/// panels of slices that stopped showing. A photo shows the whole window, so
/// a slice that only moved keeps it, and a new slice shows its window's kept
/// photo of the same size at once. A window leaving the screen may have
/// changed while on screen, so it waits for a new photo first, for at most
/// [`KEPT_WAIT`]. A slice whose painted panel no one can
/// see waits for the next refresh that sees it. A panel never painted is out
/// of sight, so its first photo never waits.
fn present_slices(
    In(showing): In<Vec<(WinID, EdgeSlice)>>,
    access: Res<SliceAccess>,
    mut slices: ResMut<Slices>,
    windows: Query<(&Window, Option<&Slide>)>,
    screen: Option<NonSendMut<SliceScreenHandle>>,
) {
    let Some(mut screen) = screen else {
        return;
    };
    let leaving = |id: WinID| {
        windows.iter().any(|(window, slide)| {
            window.id() == id && matches!(slide, Some(Slide::Leaving { .. }))
        })
    };
    let Slices {
        showing: shown,
        kept,
        renewing,
        epoch,
        ..
    } = &mut *slices;
    let showing = if *access == SliceAccess::ON {
        kept.retain(|id, _| windows.iter().any(|(window, _)| window.id() == *id));
        showing
    } else {
        kept.clear();
        Vec::new()
    };
    // A first photo is on its way for a window with none kept yet.
    if *access == SliceAccess::ON {
        renewing.retain(|id, _| windows.iter().any(|(window, _)| window.id() == *id));
    } else {
        renewing.clear();
    }
    let mut before = std::mem::take(shown)
        .into_iter()
        .map(|(id, slice, photo)| (id, (slice, photo)))
        .collect::<BTreeMap<_, _>>();
    let mut from_kept = Vec::new();
    for (id, slice) in showing {
        let photo = match before.remove(&id) {
            Some((was, photo)) if was.size == slice.size || matches!(photo, SlicePhoto::Ended) => {
                photo
            }
            was => match was.and_then(|(_, photo)| photo.shown()) {
                Some(digest) if !screen.0.seen(id) => {
                    debug!("edge slice photo deferred, panel unseen: window {id}");
                    SlicePhoto::Shown { digest }
                }
                last => match kept_photo(kept, id, slice.size) {
                    Some(_) if leaving(id) => {
                        let mut asked =
                            ask(screen.0.as_mut(), epoch, id, &slice, None, Lookup::Reuse);
                        if let SlicePhoto::Asked { kept_wait, .. } = &mut asked {
                            *kept_wait = Some(PhotoWait::Asked);
                        }
                        asked
                    }
                    Some(photo) => {
                        from_kept.push(id);
                        SlicePhoto::Shown {
                            digest: photo.digest,
                        }
                    }
                    None => ask(screen.0.as_mut(), epoch, id, &slice, last, Lookup::Fresh),
                },
            },
        };
        shown.push((id, slice, photo));
    }
    screen.0.place(&slices.placed(), &slices.remembered());
    for id in from_kept {
        if let Some((_, photo)) = slices.kept.get(&id) {
            screen.0.paint(id, photo);
            debug!("edge slice photo kept: window {id}");
        }
    }
}

/// Photographs each shown slice again with its last lookup, unless no one
/// can see its panel, and renews the kept photos of the windows in view,
/// one photo at a time.
fn refresh_slices(
    mut slices: ResMut<Slices>,
    in_view: InView,
    next: NextToCross,
    access: Res<SliceAccess>,
    screen: Option<NonSendMut<SliceScreenHandle>>,
) {
    let Some(screen) = screen else {
        return;
    };
    let Slices {
        showing,
        epoch,
        queued,
        ..
    } = &mut *slices;
    for (id, slice, photo) in showing.iter_mut() {
        let SlicePhoto::Shown { digest } = *photo else {
            continue;
        };
        if !screen.0.seen(*id) {
            debug!("edge slice photo skipped, panel unseen: window {id}");
            continue;
        }
        *photo = ask_queued(queued, epoch, *id, slice, Some(digest));
    }
    // The panels someone sees go before the kept photos of windows in view.
    if *access == SliceAccess::ON {
        let (visible, next) = next.find(&in_view);
        renew_kept(None, &mut slices, &in_view, &visible, &next);
    }
}

/// Latches a Screen Recording refusal and drops every queued or kept capture
/// so no further screenshot requests go to macOS until the config changes.
fn refuse_slice_access(window_id: WinID, access: &mut ResMut<SliceAccess>, slices: &mut Slices) {
    if **access != SliceAccess::REFUSED {
        warn!(
            "macOS refused a photo of window {window_id}: shared edges show nothing until the config changes"
        );
    }
    access.set_if_neq(SliceAccess::REFUSED);
    slices.epoch.clear_config_reloaded();
    slices.queued.clear();
    slices.in_flight = None;
    slices.last_queued_start = None;
    slices.kept.clear();
    slices.renewing.clear();
}

/// Paints each photo that differs from the one its panel shows, and keeps it.
/// A blank photo leaves the panel with the photo it shows, or paints the
/// window's kept photo if the panel shows none. A blank photo of a window
/// that still waits in view for its first photo asks for another, as an app
/// that is still starting may not have drawn yet. A failed photo, or another
/// blank one for a panel that shows none, closes its panel, and a refused one
/// closes them all.
fn handle_refused_photo(
    window_id: WinID,
    generation: u32,
    slices: &mut Slices,
    access: &mut ResMut<SliceAccess>,
    config: &Config,
    screen: &mut dyn SliceScreen,
) -> bool {
    if slices
        .epoch
        .should_latch_refusal(config.shared_edge_slices(), access.0, generation)
    {
        refuse_slice_access(window_id, access, slices);
        return false;
    }
    // Retire a matching pre-reload ask without latching Refused.
    if slices
        .renewing
        .get(&window_id)
        .is_some_and(|renewal| renewal.generation == generation)
    {
        slices.renewing.remove(&window_id);
    }
    let Slices {
        showing,
        kept,
        epoch,
        queued,
        ..
    } = slices;
    let Some((_, slice, photo)) = showing.iter_mut().find(|(id, _, photo)| {
        *id == window_id
            && matches!(
                photo,
                SlicePhoto::Asked { generation: asked, .. } if *asked == generation
            )
    }) else {
        return false;
    };
    if **access == SliceAccess::ON {
        let last = if let SlicePhoto::Asked { last, .. } = *photo {
            last
        } else {
            None
        };
        let fallback = last.or_else(|| {
            let kept = kept_photo(kept, window_id, slice.size)?;
            screen.paint(window_id, kept);
            Some(kept.digest)
        });
        *photo = ask_queued(queued, epoch, window_id, slice, fallback);
        false
    } else if let SlicePhoto::Asked {
        last: Some(digest), ..
    } = *photo
    {
        *photo = SlicePhoto::Shown { digest };
        false
    } else {
        *photo = SlicePhoto::Ended;
        true
    }
}

fn resolve_asked_photo(
    window_id: WinID,
    generation: u32,
    result: &Result<Photo, PhotoError>,
    slices: &mut Slices,
    sliding: &Query<(&Window, &Slide)>,
    screen: &mut dyn SliceScreen,
) -> bool {
    let Slices {
        showing,
        kept,
        renewing,
        epoch,
        ..
    } = slices;
    let asked = showing
        .iter_mut()
        .find(|(id, _, _)| *id == window_id)
        .and_then(|(_, slice, photo)| match *photo {
            SlicePhoto::Asked {
                generation: asked,
                last,
                ..
            } if asked == generation => Some((*slice, photo, last)),
            _ => None,
        });
    let Some((slice, photo, last)) = asked else {
        debug!("edge slice photo dropped as stale: window {window_id} generation {generation}");
        return false;
    };
    if result
        .as_ref()
        .is_err_and(|error| *error != PhotoError::Blank)
    {
        kept.remove(&window_id);
        renewing.remove(&window_id);
    }
    let mut ended = false;
    *photo = match (result, last) {
        (Ok(taken), _) => commit_shown_photo(window_id, slice, taken, last, kept, renewing, screen),
        (Err(PhotoError::Blank), Some(digest)) => {
            debug!("edge slice photo blank: window {window_id} keeps the photo it shows");
            SlicePhoto::Shown { digest }
        }
        (Err(PhotoError::Blank), None)
            if let Some(kept) = kept_photo(kept, window_id, slice.size) =>
        {
            screen.paint(window_id, kept);
            debug!("edge slice photo blank: window {window_id} shows its kept photo");
            SlicePhoto::Shown {
                digest: kept.digest,
            }
        }
        (Err(PhotoError::Blank), None)
            if sliding.iter().any(|(window, slide)| {
                window.id() == window_id && matches!(slide, Slide::Leaving { .. })
            }) =>
        {
            debug!("edge slice photo blank: window {window_id} still shows, asking again");
            ask(screen, epoch, window_id, &slice, None, Lookup::Reuse)
        }
        (Err(error), _) => {
            debug!("edge slice photo failed: window {window_id}: {error:?}, closing its panel");
            ended = true;
            SlicePhoto::Ended
        }
    };
    ended
}

fn receive_photos(
    mut messages: MessageReader<Event>,
    mut slices: ResMut<Slices>,
    mut access: ResMut<SliceAccess>,
    config: Res<Config>,
    sliding: Query<(&Window, &Slide)>,
    screen: Option<NonSendMut<SliceScreenHandle>>,
) {
    let Some(mut screen) = screen else {
        return;
    };
    let mut ended = false;
    for event in messages.read() {
        let Event::SlicePhoto {
            window_id,
            generation,
            result,
        } = event
        else {
            continue;
        };
        if slices
            .in_flight
            .is_some_and(|(in_flight, _)| in_flight == *generation)
        {
            slices.in_flight = None;
        }
        if matches!(result, Err(PhotoError::Refused)) {
            ended |= handle_refused_photo(
                *window_id,
                *generation,
                &mut slices,
                &mut access,
                &config,
                screen.0.as_mut(),
            );
            continue;
        }
        if *access != SliceAccess::ON {
            continue;
        }
        if receive_renewal(
            *window_id,
            *generation,
            result,
            &mut slices,
            screen.0.as_mut(),
        ) {
            continue;
        }
        ended |= resolve_asked_photo(
            *window_id,
            *generation,
            result,
            &mut slices,
            &sliding,
            screen.0.as_mut(),
        );
    }
    if ended && *access == SliceAccess::ON {
        screen.0.place(&slices.placed(), &slices.remembered());
    }
}

/// The windows that show themselves rather than a slice, and are not on
/// their way to or from one.
type InView<'w, 's> = Query<'w, 's, &'static Window, (Without<EdgeSlice>, Without<Slide>)>;

/// Asks for a new photo of each window in view with a kept photo, unless the
/// window shows a slice. A new ask calls off one still on its way. A window
/// in `next`, which a swipe would carry past a shared edge first, gets its
/// first photo if it has none, as after the engine starts with it tucked:
/// past the edge it photographs blank.
/// Asks for each photo at once on `screen`, or queues it behind the other
/// refresh photos when `screen` is `None`.
fn renew_kept(
    mut screen: Option<&mut dyn SliceScreen>,
    slices: &mut Slices,
    in_view: &InView,
    visible: &[WinID],
    next: &[(WinID, EdgeSlice)],
) {
    let Slices {
        showing,
        kept,
        renewing,
        epoch,
        queued,
        ..
    } = slices;
    for window in in_view {
        let id = window.id();
        if !visible.contains(&id) || showing.iter().any(|(showing, _, _)| *showing == id) {
            continue;
        }
        // A photo a swipe asked for is on its way, and a queued one would
        // replace it with one that starts later.
        if screen.is_none() && renewing.get(&id).is_some_and(|renewal| renewal.swiped) {
            continue;
        }
        // A window resized in view, as by maximizing, would otherwise keep
        // a photo whose size no later slice of it matches.
        let slice = match kept.get(&id) {
            Some((kept, _)) => EdgeSlice {
                size: window.shown_frame().size(),
                ..*kept
            },
            None => match next.iter().find(|(next, _)| *next == id) {
                Some((_, slice)) => *slice,
                None => continue,
            },
        };
        let generation = epoch.next_generation();
        let ticket = Ticket::default();
        match screen.as_deref_mut() {
            Some(screen) => {
                screen.photograph(id, &slice, generation, ticket.clone(), Lookup::Reuse);
            }
            None => queued.push_back(Queued {
                window: id,
                slice,
                generation,
                ticket: ticket.clone(),
                kind: QueuedKind::Renewal,
            }),
        }
        debug!("edge slice kept photo renewing: window {id} generation {generation}");
        renewing.insert(
            id,
            Renewal {
                generation,
                slice,
                swiped: screen.is_some(),
                _wanted: Wanted(ticket),
            },
        );
    }
}

/// Finds the windows in view that a swipe would carry past a shared edge
/// first.
#[derive(SystemParam)]
struct NextToCross<'w, 's> {
    strips: Query<'w, 's, (&'static LayoutStrip, &'static ChildOf), With<SelectedVirtualMarker>>,
    displays: Query<'w, 's, (Entity, &'static Display)>,
    window_manager: Res<'w, WindowManager>,
    history: Res<'w, FocusHistory>,
    config: Res<'w, Config>,
}

impl NextToCross<'_, '_> {
    /// On the strip each display shows, returns:
    /// - every visible front-tab window on displays that share a vertical edge,
    /// - the windows of the column immediately beside each shared edge, each
    ///   with the slice a first photo of it is for.
    ///
    /// Until a window crosses, only the slice's size and display matter: a
    /// photo shows the whole window.
    fn find(&self, in_view: &InView) -> (Vec<WinID>, Vec<(WinID, EdgeSlice)>) {
        let mut visible = Vec::new();
        let mut found = Vec::new();
        for (strip, child_of) in &self.strips {
            let Ok((display, own)) = self.displays.get(child_of.parent()) else {
                continue;
            };
            if !self
                .window_manager
                .active_display_space(own.id())
                .is_ok_and(|space| space == strip.id())
            {
                continue;
            }
            let bounds = own.bounds();
            let shares = |touches: fn(IRect, IRect) -> bool| {
                self.displays.iter().any(|(other, other_display)| {
                    let other_bounds = other_display.bounds();
                    other != display
                        && touches(bounds, other_bounds)
                        && other_bounds.min.y < bounds.max.y
                        && other_bounds.max.y > bounds.min.y
                })
            };
            let east = shares(|own, other| other.min.x == own.max.x);
            let west = shares(|own, other| other.max.x == own.min.x);
            if !east && !west {
                continue;
            }
            let columns = strip
                .columns()
                .filter_map(|column| {
                    let windows = shown_in(strip, column, &self.history, &self.config)
                        .into_iter()
                        .map(|entity| in_view.get(entity).ok())
                        .collect::<Option<Vec<_>>>()?;
                    windows
                        .iter()
                        .any(|window| !window.shown_frame().intersect(bounds).is_empty())
                        .then_some(windows)
                })
                .collect::<Vec<_>>();
            for window in columns.iter().flatten() {
                if !visible.contains(&window.id()) {
                    visible.push(window.id());
                }
            }
            let ends = [
                west.then(|| columns.first()).flatten(),
                east.then(|| columns.last()).flatten(),
            ];
            for window in ends.into_iter().flatten().flatten() {
                if found.iter().any(|(id, _)| *id == window.id()) {
                    continue;
                }
                if let Some(slice) = EdgeSlice::new(window.shown_frame(), bounds, display) {
                    found.push((window.id(), slice));
                }
            }
        }
        (visible, found)
    }
}

/// Renews the kept photos of the windows in view as a swipe or scroll
/// starts, before it carries any of them past the edge.
fn renew_kept_on_swipe(
    scrolls: Query<&Scrolling>,
    mut was_swiping: Local<bool>,
    mut slices: ResMut<Slices>,
    in_view: InView,
    next: NextToCross,
    access: Res<SliceAccess>,
    screen: Option<NonSendMut<SliceScreenHandle>>,
) {
    let swiping = scrolls.iter().any(|scrolling| scrolling.is_user_swiping);
    if swiping
        && !*was_swiping
        && *access == SliceAccess::ON
        && let Some(mut screen) = screen
    {
        let (visible, next) = next.find(&in_view);
        renew_kept(
            Some(screen.0.as_mut()),
            &mut slices,
            &in_view,
            &visible,
            &next,
        );
    }
    *was_swiping = swiping;
}

/// Takes the answer to a renewal of `window`'s kept photo, and returns
/// whether it was one. A new photo replaces the kept one, and repaints the
/// window's slice if the slice shows the kept photo, as when the window
/// crossed the edge before the photo arrived. A blank or failed one leaves the
/// kept photo as it is.
fn receive_renewal(
    window: WinID,
    generation: u32,
    result: &Result<Photo, PhotoError>,
    slices: &mut Slices,
    screen: &mut dyn SliceScreen,
) -> bool {
    if slices
        .renewing
        .get(&window)
        .is_none_or(|renewal| renewal.generation != generation)
    {
        return false;
    }
    let Some(renewal) = slices.renewing.remove(&window) else {
        return true;
    };
    let Ok(taken) = result else {
        debug!("edge slice kept photo not renewed: window {window}");
        return true;
    };
    let old = slices
        .kept
        .insert(window, (renewal.slice, taken.clone()))
        .map(|(_, photo)| photo.digest);
    debug!("edge slice kept photo renewed: window {window}");
    // A slice still showing the old photo, or a swiped one still waiting for
    // its first, or closed because that photo came back blank, as a tucked
    // window's photo does. A window leaving the screen waits for its own
    // newer photo instead.
    let replaces = |photo: &SlicePhoto| match *photo {
        SlicePhoto::Shown { digest } => Some(digest) == old && digest != taken.digest,
        SlicePhoto::Asked {
            last: Some(last), ..
        } => Some(last) == old && last != taken.digest,
        SlicePhoto::Asked {
            last: None,
            kept_wait,
            ..
        } => kept_wait.is_none(),
        SlicePhoto::Ended => true,
    };
    let Some((_, _, photo)) = slices.showing.iter_mut().find(|(id, slice, photo)| {
        *id == window && slice.size == renewal.slice.size && replaces(photo)
    }) else {
        return true;
    };
    let reopened = matches!(photo, SlicePhoto::Ended);
    match photo {
        SlicePhoto::Asked { last, .. } => *last = Some(taken.digest),
        _ => {
            *photo = SlicePhoto::Shown {
                digest: taken.digest,
            };
        }
    }
    if reopened {
        screen.place(&slices.placed(), &slices.remembered());
    }
    screen.paint(window, taken);
    debug!("edge slice repainted with the renewed photo: window {window}");
    true
}

/// Paints the kept photo of each window leaving the screen whose new photo
/// is later than [`KEPT_WAIT`], so it can tuck, and keeps the new photo on
/// its way to replace it. The wait counts from the frame after the ask, as
/// [`PhotoWait`] explains.
fn show_kept_when_late(
    mut slices: ResMut<Slices>,
    time: Res<Time>,
    screen: Option<NonSendMut<SliceScreenHandle>>,
) {
    let Some(mut screen) = screen else {
        return;
    };
    let Slices { showing, kept, .. } = &mut *slices;
    for (id, slice, photo) in showing.iter_mut() {
        let SlicePhoto::Asked {
            last: last @ None,
            kept_wait: kept_wait @ Some(_),
            ..
        } = photo
        else {
            continue;
        };
        let now = time.elapsed();
        match *kept_wait {
            Some(PhotoWait::Until(until)) if now >= until => *kept_wait = None,
            Some(PhotoWait::Until(_)) => continue,
            _ => {
                *kept_wait = Some(PhotoWait::Until(now + KEPT_WAIT));
                continue;
            }
        }
        if let Some(photo) = kept_photo(kept, *id, slice.size) {
            screen.0.paint(*id, photo);
            *last = Some(photo.digest);
            debug!("edge slice photo late: window {id} shows its kept photo");
        }
    }
}

/// The windows whose photo slides: where each one's photo is, its `Position`,
/// where layout puts it, and whether it still has a slice.
type Sliding<'w, 's> = Query<
    'w,
    's,
    (
        Entity,
        &'static Window,
        &'static mut Slide,
        &'static mut Position,
        &'static PresentedOrigin,
        Has<EdgeSlice>,
        &'static mut SlideEase,
    ),
>;

/// Moves each sliding photo one step of its slide's ease toward where layout
/// puts its window. Once the photo arrives, the window moves there under it,
/// and the photo closes when the window server shows the window there, or
/// after [`LANDING_TIMEOUT`] if it does not. Until then the window holds
/// under the photo, and then it moves on to where layout puts it. A window
/// whose photo does not show moves at once.
fn slide_photos(
    mut sliding: Sliding,
    displays: Query<&Display>,
    slices: Res<Slices>,
    holds: Res<SlideHolds>,
    time: Res<Time>,
    mut commands: Commands,
) {
    for (entity, window, mut slide, mut position, presented, tucked, mut ease) in &mut sliding {
        // The slide's ease has stepped this frame, before pacing.
        let t = ease.0.t();
        let id = window.id();
        let Ok(mut entity_commands) = commands.get_entity(entity) else {
            continue;
        };
        match *slide {
            Slide::Moving { at, from } => {
                let shows = slices.has_photo(id, from.slice.size);
                let (stepped, arrived) = ease_step(at, presented.0, t);
                let next = holds.limit(entity, at, stepped);
                let arrived = arrived && next == presented.0;
                if stepped != at && next == at && !arrived {
                    ease.0.restart();
                }
                let moved = displays
                    .get(from.slice.display)
                    .ok()
                    .and_then(|own| from.photo(next, own.bounds()))
                    .filter(|_| shows);
                let Some(moved) = moved else {
                    debug!("edge slice photo not shown: window {id} moves at once");
                    position.0 = presented.0;
                    entity_commands.try_remove::<(Slide, EdgeSlice, RepositionMarker)>();
                    continue;
                };
                entity_commands.try_insert(moved);
                if arrived {
                    position.0 = presented.0;
                    entity_commands.try_remove::<RepositionMarker>();
                    *slide = Slide::Landing {
                        until: time.elapsed() + LANDING_TIMEOUT,
                    };
                    debug!(
                        "edge slice photo arrived: window {id} at ({}, {})",
                        next.x, next.y
                    );
                } else {
                    *slide = Slide::Moving { at: next, from };
                    debug!(
                        "edge slice photo sliding: window {id} at ({}, {})",
                        next.x, next.y
                    );
                }
            }
            Slide::Landing { .. } if !tucked => {
                entity_commands.try_remove::<Slide>();
            }
            Slide::Landing { until } if holds.landed(entity) || time.elapsed() >= until => {
                entity_commands.try_remove::<EdgeSlice>();
                if position.0 != presented.0 {
                    entity_commands.try_insert(RepositionMarker(presented.0));
                }
                debug!("edge slice photo handed over: window {id}");
            }
            Slide::Landing { .. } | Slide::Leaving { .. } | Slide::Tucking { .. } => {}
        }
    }
}

/// Moves each window heading for a tuck with the row while most of it stays
/// on its display, until its photo shows in its place. Then the window tucks
/// under the photo, and once macOS has taken that, the photo slides on to
/// the slice. A window whose photo does not show within [`PHOTO_WAIT`] of
/// the frame after it was asked for tucks at once. With the switch off, the
/// window tucks once its next step would put most of it on another display.
/// A photo never slides further past the edge than its place in the row
/// beside a nearer window that waits, so no wallpaper shows between them, or
/// further than a window of its own column that waits, so a stack leaves as
/// one column (#503).
#[derive(SystemParam)]
struct SlideOutEnv<'w, 's> {
    displays: Query<'w, 's, (&'static Display, Option<&'static DockPosition>)>,
    slices: Res<'w, Slices>,
    holds: Res<'w, SlideHolds>,
    access: Res<'w, SliceAccess>,
    time: Res<'w, Time>,
    config: Res<'w, Config>,
}

struct LeavingStep {
    at: IVec2,
    to: IVec2,
    slice: Hold,
    wait: PhotoWait,
}

/// Steps a `Slide::Leaving` window for one frame. Returns `true` when the
/// window still contributes a live `Slide` entry to `moved_out`, and `false`
/// on both instant-tuck fallback paths (where `Slide` removal was queued).
fn step_leaving_photo(
    (entity, id, t): (Entity, WinID, f32),
    step: LeavingStep,
    (slide, position, presented, ease): (
        &mut Mut<'_, Slide>,
        &mut Mut<'_, Position>,
        IVec2,
        &mut Mut<'_, SlideEase>,
    ),
    moved_out: &[Out],
    env: &SlideOutEnv,
    entity_commands: &mut bevy::ecs::system::EntityCommands,
) -> bool {
    let LeavingStep {
        at,
        to,
        slice,
        wait,
    } = step;
    let now = env.time.elapsed();
    let photo = env.slices.photo(id);
    if photo.is_some_and(|photo| photo.shown().is_some()) {
        position.0 = presented;
        if ease.0.is_finished() {
            ease.0.restart();
        }
        **slide = Slide::Tucking {
            at,
            to,
            hold: slice,
            slice: slice.slice,
            until: now + LANDING_TIMEOUT,
        };
        debug!("edge slice photo covers: window {id} tucks under it");
        return true;
    }
    let on_its_way = photo.is_some_and(|photo| !matches!(photo, SlicePhoto::Ended));
    let no_photos = !env.config.shared_edge_slices();
    let waits = no_photos
        || *env.access == SliceAccess::ON
            && match wait {
                PhotoWait::Unasked => true,
                PhotoWait::Asked => on_its_way,
                PhotoWait::Until(until) => now < until && on_its_way,
            };
    let own_display = env.displays.get(slice.slice.display);
    let (true, Ok((own_display, own_dock))) = (waits, own_display) else {
        let waited = match wait {
            PhotoWait::Until(until) => Some((now + PHOTO_WAIT).saturating_sub(until)),
            PhotoWait::Unasked | PhotoWait::Asked => None,
        };
        debug!(
            "edge slice photo not shown: window {id} tucks at once after {waited:?}, photo {photo:?}, access {:?}",
            *env.access
        );
        position.0 = presented;
        entity_commands
            .try_insert(slice.slice)
            .try_remove::<Slide>();
        return false;
    };
    let own = own_display.bounds();
    let own_footprint = DisplayFootprint::of(own_display, own_dock);
    let others = env
        .displays
        .iter()
        .filter(|(other, _)| {
            other.id() != own_display.id() && other.physical_bounds() != own_footprint.bounds
        })
        .map(|(other, dock)| DisplayFootprint::of(other, dock))
        .collect::<Vec<_>>();
    let out = Out::of(slide);
    let view = ViewStepContext {
        own,
        own_footprint,
        others: &others,
    };
    let (at, moved, stopped) = step_in_view(&slice, (at, to), t, &view, |next| {
        let next = out.map_or(next, |out| out.beside(moved_out, next, true));
        env.holds.limit(entity, at, next)
    });
    if no_photos && stopped {
        debug!("edge slice: window {id} reached the edge with no photo and tucks");
        position.0 = presented;
        entity_commands
            .try_insert(slice.slice)
            .try_remove::<Slide>();
        return false;
    }
    if position.0 != at {
        position.0 = at;
    }
    entity_commands.try_insert(moved);
    **slide = Slide::Leaving {
        at,
        to,
        slice,
        wait: match wait {
            PhotoWait::Unasked => PhotoWait::Asked,
            PhotoWait::Asked => PhotoWait::Until(now + PHOTO_WAIT),
            until @ PhotoWait::Until(_) => until,
        },
    };
    debug!(
        "edge slice photo awaited: window {id} shows at ({}, {})",
        at.x, at.y
    );
    true
}

struct TuckingStep {
    at: IVec2,
    to: IVec2,
    hold: Hold,
    slice: EdgeSlice,
    until: Duration,
}

fn step_tucking_photo(
    (entity, id, t): (Entity, WinID, f32),
    step: TuckingStep,
    (slide, position, presented, ease): (
        &mut Mut<'_, Slide>,
        &mut Mut<'_, Position>,
        IVec2,
        &mut Mut<'_, SlideEase>,
    ),
    moved_out: &[Out],
    env: &SlideOutEnv,
    entity_commands: &mut bevy::ecs::system::EntityCommands,
) {
    let TuckingStep {
        at,
        to,
        hold,
        slice,
        until,
    } = step;
    if position.0 != presented {
        position.0 = presented;
    }
    let (stepped, arrived) = ease_step(at, to, t);
    let next = Out::of(slide).map_or(stepped, |out| out.beside(moved_out, stepped, false));
    let next = env.holds.limit(entity, at, next);
    let arrived = arrived && next == to;
    if stepped != at && next == at && !arrived {
        ease.0.restart();
    }
    let moved = env
        .displays
        .get(slice.display)
        .ok()
        .and_then(|(own, _)| hold.photo(next, own.bounds()))
        .filter(|moved| !arrived && *moved != slice);
    if let Some(moved) = moved {
        entity_commands.try_insert(moved);
        **slide = Slide::Tucking {
            at: next,
            to,
            hold,
            slice,
            until,
        };
        debug!(
            "edge slice photo sliding out: window {id} at ({}, {})",
            next.x, next.y
        );
    } else {
        // The photo rests as the slice, so a window held beside it goes on from there.
        **slide = Slide::Tucking {
            at: to,
            to,
            hold,
            slice,
            until,
        };
        entity_commands.try_insert(slice).try_remove::<Slide>();
        debug!("edge slice photo tucked: window {id}");
    }
}

fn slide_photos_out(mut sliding: Sliding, env: SlideOutEnv, mut commands: Commands) {
    let mut moved_out = Vec::<Out>::new();
    for (entity, waits) in Out::nearest_first(&sliding, &env.slices) {
        let Ok((entity, window, mut slide, mut position, presented, _, mut ease)) =
            sliding.get_mut(entity)
        else {
            continue;
        };
        // The slide's ease has stepped this frame, before pacing.
        let t = ease.0.t();
        let id = window.id();
        let Ok(mut entity_commands) = commands.get_entity(entity) else {
            continue;
        };
        let contributes_to_moved_out = match *slide {
            Slide::Leaving {
                at,
                to,
                slice,
                wait,
            } => step_leaving_photo(
                (entity, id, t),
                LeavingStep {
                    at,
                    to,
                    slice,
                    wait,
                },
                (&mut slide, &mut position, presented.0, &mut ease),
                &moved_out,
                &env,
                &mut entity_commands,
            ),
            Slide::Tucking { .. } if waits => true,
            Slide::Tucking {
                at,
                to,
                hold,
                slice,
                until,
            } => {
                step_tucking_photo(
                    (entity, id, t),
                    TuckingStep {
                        at,
                        to,
                        hold,
                        slice,
                        until,
                    },
                    (&mut slide, &mut position, presented.0, &mut ease),
                    &moved_out,
                    &env,
                    &mut entity_commands,
                );
                true
            }
            Slide::Moving { .. } | Slide::Landing { .. } => true,
        };
        if contributes_to_moved_out {
            moved_out.extend(Out::of(&slide));
        }
    }
}

/// A window heading for a tuck on `side` of `display`: the origin `to` of
/// its place in the row, and the origin `at` it or its photo shows at.
#[derive(Clone, Copy, Debug)]
struct Out {
    display: Entity,
    side: Side,
    to: IVec2,
    at: IVec2,
}

impl Out {
    fn of(state: &Slide) -> Option<Self> {
        let (slice, to, at) = match *state {
            Slide::Leaving { at, to, slice, .. } => (slice.slice, to, at),
            Slide::Tucking { at, to, slice, .. } => (slice, to, at),
            Slide::Moving { .. } | Slide::Landing { .. } => return None,
        };
        Some(Self {
            display: slice.display,
            side: slice.side,
            to,
            at,
        })
    }

    /// The windows of `sliding` heading for a tuck, each display's nearest
    /// its edge first, so each one steps after the windows nearer the edge.
    /// In one column, the windows that hold still this frame come first, then
    /// the windows that wait for their photos, then the photos that slide, so
    /// that each steps no further than the ones before it (#503). A window
    /// holds still as its photo, in `slices`, takes over from it, or while
    /// `step_slides` holds its ease, as macOS has yet to take its tuck under
    /// the photo. An app can take the tuck later in the same frame, so asking
    /// it again here would let the rest of the column step without the photo.
    /// Each comes with whether it holds still.
    fn nearest_first(sliding: &Sliding, slices: &Slices) -> Vec<(Entity, bool)> {
        let mut order = sliding
            .iter()
            .filter_map(|(entity, window, slide, _, _, _, ease)| {
                let rank = match *slide {
                    Slide::Leaving { .. }
                        if slices
                            .photo(window.id())
                            .is_some_and(|photo| photo.shown().is_some()) =>
                    {
                        0
                    }
                    Slide::Tucking { .. } if ease.0.holds() => 0,
                    Slide::Leaving { .. } => 1,
                    Slide::Tucking { .. } | Slide::Moving { .. } | Slide::Landing { .. } => 2,
                };
                Some((Self::of(slide)?.outwards(), rank, entity))
            })
            .collect::<Vec<_>>();
        order.sort_unstable();
        order
            .into_iter()
            .map(|(_, rank, entity)| (entity, rank == 0))
            .collect()
    }

    /// How far past its edge the row places it, so that windows nearer the
    /// edge sort first.
    fn outwards(&self) -> (Entity, i32) {
        let x = match self.side {
            Side::West => -self.to.x,
            Side::East => self.to.x,
        };
        (self.display, x)
    }

    /// `next`, held where it would go further past the edge than its place
    /// in its column, or, unless `column_only`, beside any of `nearer` that
    /// the row puts between it and the display. Never moves it back toward
    /// the display from where it shows now.
    fn beside(&self, nearer: &[Out], next: IVec2, column_only: bool) -> IVec2 {
        let places = nearer
            .iter()
            .filter(|other| other.display == self.display && other.side == self.side)
            .filter(|other| match other.outwards().1.cmp(&self.outwards().1) {
                std::cmp::Ordering::Equal => true,
                std::cmp::Ordering::Less => !column_only,
                std::cmp::Ordering::Greater => false,
            })
            .map(|other| other.at.x + self.to.x - other.to.x);
        let x = match self.side {
            Side::West => places
                .max()
                .map_or(next.x, |held| next.x.max(held.min(self.at.x))),
            Side::East => places
                .min()
                .map_or(next.x, |held| next.x.min(held.max(self.at.x))),
        };
        next.with_x(x)
    }
}

struct ViewStepContext<'a> {
    own: IRect,
    own_footprint: DisplayFootprint,
    others: &'a [DisplayFootprint],
}

/// One step of the row's ease for a window at `at` heading for `to`, where
/// it shows `slice`, on the display described by `view`. Stays at `at` when
/// the step would put the window on another display by point area or
/// backing-pixel area. Returns where the window is, with its slice there,
/// and whether the step stopped because of that.
fn step_in_view(
    slice: &Hold,
    (at, to): (IVec2, IVec2),
    t: f32,
    view: &ViewStepContext<'_>,
    held: impl Fn(IVec2) -> IVec2,
) -> (IVec2, EdgeSlice, bool) {
    let shows_at = |origin: IVec2| {
        slice
            .photo(origin, view.own)
            .filter(|moved| !lies_mostly_elsewhere(moved.shown(), view.own_footprint, view.others))
    };
    let (next, _) = ease_step(at, to, t);
    let next = held(next);
    match shows_at(next) {
        Some(moved) => (next, moved, false),
        None => (at, shows_at(at).unwrap_or(slice.slice), true),
    }
}
