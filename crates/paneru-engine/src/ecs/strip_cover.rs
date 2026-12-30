//! The picture cover for strip moves (miri#509).
//!
//! Apps take the positions the engine writes on their own time, so the
//! windows of one strip move out of step and the motion looks choppy. With
//! `slide_window_pictures` on, a keyboard strip move instead slides pictures
//! of the strip's windows on a cover over the display, along the same curve
//! the windows would follow, while the real windows stay put. Once the
//! pictures land, the real windows move to their places in one step under
//! the cover, and the cover comes off when they are there, or after
//! [`LANDING_TIMEOUT`]. A swipe that starts with every picture of its strip
//! ready goes under the cover too: the pictures follow the fingers and the
//! settle, and the real windows land once it settles. A press on a picture
//! is held and reaches its window once the window is in place.
//!
//! The engine keeps a picture of every window of each display's active strip
//! and one of each display's desktop without those windows, refreshed one at
//! a time in the background, so a move never waits for a capture. A move
//! that lacks a picture it would show, or that the cover would get wrong,
//! moves the real windows as before.

use std::collections::{HashMap, HashSet};
use std::hash::{DefaultHasher, Hash as _, Hasher as _};
use std::time::Duration;

use bevy::app::{App, PostUpdate, Update};
use bevy::ecs::change_detection::{DetectChanges, DetectChangesMut as _};
use bevy::ecs::entity::Entity;
use bevy::ecs::hierarchy::ChildOf;
use bevy::ecs::message::MessageReader;
use bevy::ecs::query::{Added, Has, Or, With, Without};
use bevy::ecs::resource::Resource;
use bevy::ecs::schedule::common_conditions::{on_message, resource_changed};
use bevy::ecs::schedule::{IntoScheduleConfigs as _, SystemCondition as _};
use bevy::ecs::system::{Commands, NonSend, NonSendMut, Query, Res, ResMut, SystemParam};
use bevy::ecs::world::Ref;
use bevy::math::{IRect, IVec2};
use bevy::time::Time;
use bevy::time::common_conditions::on_timer;
use objc2_core_graphics::CGDirectDisplayID;
use tracing::debug;

use crate::config::Config;
use crate::ecs::display::shown_strip;
use crate::ecs::drag::DragState;
use crate::ecs::focus::FocusHistory;
use crate::ecs::layout::{LayoutStrip, ensure_visible_in_strip, position_layout_strips};
use crate::ecs::scroll;
use crate::ecs::shared_edge::EdgeSlice;
use crate::ecs::slice_photos::{CaptureAccess, CaptureEpoch, Photo, PhotoError};
use crate::ecs::systems::AnimationStep;
use crate::ecs::workspace::spawn_snap_strip_guard;
use crate::ecs::{
    ActiveWorkspaceMarker, Bounds, DockPosition, FocusedMarker, LayoutPosition,
    MissionControlActive, NativeFullscreenMarker, Position, PostUpdateSet, RepositionMarker,
    ResizeMarker, ScrollInput, Scrolling, SelectedVirtualMarker, SpawnCommandsExt as _, Unmanaged,
    UpdateSet, WidthLimits, ease, systems,
};
use crate::events::Event;
use crate::manager::{Display, Window, WindowManager};
use crate::platform::WinID;
use crate::util::round_px;

mod resize;

pub use resize::CoverMorph;
pub(crate) use resize::StackTurn;

/// How long the cover stays up after the pictures land, at most, for windows
/// whose apps are slow to take their places.
const LANDING_TIMEOUT: Duration = Duration::from_millis(350);

/// How many frames in a row the windows must have taken their writes before
/// the cover comes off: the window server shows a moved window a frame later.
const LANDED_FRAMES: u8 = 2;

/// How often the focused window's picture is refreshed, so typing shows.
const FOCUSED_REFRESH: Duration = Duration::from_secs(1);

/// How long a window's picture at the size it had before is kept. A window
/// that returns to that size, as a maximized window that is restored does,
/// shows it while it gets there. An older one shows too little of what the
/// window holds now.
const PREVIOUS_KEEP: Duration = Duration::from_mins(10);

/// How long that picture is kept for a window that shrinks back to its size,
/// as a restored window does. It lies over the window's larger picture, so
/// content that changed since without a new title, as a page that scrolled,
/// shows a seam between the two.
const PREVIOUS_SHRINK_KEEP: Duration = Duration::from_mins(1);

/// How often every other window's picture is refreshed.
const WINDOW_REFRESH: Duration = Duration::from_secs(6);

/// How often each display's desktop picture is refreshed.
const DESKTOP_REFRESH: Duration = Duration::from_secs(20);

/// How long a capture may take before the engine asks for the next one.
const ASK_TIMEOUT: Duration = Duration::from_secs(2);

/// How long a window whose picture came out blank waits before another try.
const BLANK_RETRY: Duration = Duration::from_secs(6);

/// How long a subject whose capture failed or timed out waits before another try.
const FAILED_RETRY: Duration = Duration::from_secs(6);

/// How often the engine looks for a picture to refresh.
const REFRESH_TICK: Duration = Duration::from_millis(100);

/// How long past its length a slide waits for Core Animation to show it
/// landed before the windows land anyway.
const SHOWN_GRACE: f64 = 0.5;

/// The longest slide the cover plays. A slower `animation_speed` moves the
/// real windows as before.
const LONGEST_SLIDE: f64 = 1.0;

/// How often the engine asks macOS whether it may still take pictures.
const ACCESS_CHECK: Duration = Duration::from_secs(2);

/// The step between the points of a slide's path, in seconds: twice a
/// 60 Hz frame, so a 120 Hz display still gets a point per frame.
const PATH_STEP: f64 = 1.0 / 120.0;

/// What a picture shows: one window, or one display's desktop without the
/// windows of its active strip.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum CoverSubject {
    Window(WinID),
    Desktop(CGDirectDisplayID),
}

/// What a cover shows when it goes up.
pub struct CoverScene<'a> {
    pub display: CGDirectDisplayID,
    /// The whole display, in global points, where the desktop picture goes.
    pub display_bounds: IRect,
    /// The part of the display the cover covers: its visible area, where
    /// the strip and its edge padding show.
    pub viewport: IRect,
    pub desktop: &'a Photo,
    /// Where the strip's origin is, in global points.
    pub strip: IVec2,
    /// Each window's picture and the frame it shows, from the strip's origin.
    pub pictures: Vec<(WinID, IRect, &'a Photo)>,
}

/// Shows the covers and takes their pictures.
/// [`CoverScreenOS`](crate::cover_screen::CoverScreenOS) does it on screen,
/// and tests record the calls.
pub trait CoverScreen {
    /// Whether macOS lets the engine take pictures of other apps' windows.
    /// Never asks the user.
    fn may_photograph(&self) -> bool;
    /// Whether a modifier key is held, as before a shortcut.
    fn shortcut_held(&self) -> bool {
        false
    }
    /// Starts a picture of the whole of `window`, which shows `size` points,
    /// at the scale of `display`. It arrives as [`Event::CoverPhoto`].
    fn photograph_window(
        &mut self,
        window: WinID,
        size: IVec2,
        display: CGDirectDisplayID,
        generation: u32,
    );
    /// Starts a picture of `display` without the windows `excluding` and
    /// without the engine's own windows. It arrives as [`Event::CoverPhoto`].
    fn photograph_desktop(
        &mut self,
        display: CGDirectDisplayID,
        excluding: &[WinID],
        generation: u32,
    );
    /// Puts up the cover of `scene.display`, or replaces what it shows.
    fn show(&mut self, scene: &CoverScene);
    /// Moves the strip on the cover of `display` along `path`, one strip x
    /// in global points every `step` seconds from now. It rests at the last.
    fn slide(&mut self, display: CGDirectDisplayID, path: &[f64], step: f64);
    /// Shows the strip on the cover of `display` at strip x `x` at once, as
    /// a swipe moves it.
    fn place(&mut self, display: CGDirectDisplayID, x: f64);
    /// Moves each window's frame on the cover of `display` from one frame
    /// to another, in global points, along `shares`: the share of the way
    /// it has gone every `step` seconds from now. The picture in a frame
    /// never stretches: it stays at its own size from the frame's top left
    /// corner, a frame narrower than it crops it, and a wider one fills the
    /// strip it opens with the picture's edge colour. Each rests at its last
    /// frame, and the event tap takes a press there. Replaces any morph
    /// before it.
    fn morph(
        &mut self,
        display: CGDirectDisplayID,
        frames: &[(WinID, IRect, IRect)],
        shares: &[f64],
        step: f64,
    );
    /// Puts `photo`, a picture of `window` at `size` points, into the
    /// window's frame on the cover of `display` at once, at its own size,
    /// in place of the picture there. Returns `false` if the live layer's
    /// presented width is still wider than `size` (leaving the old picture
    /// and fill untouched so the caller keeps the swap pending).
    fn replace_picture(
        &mut self,
        display: CGDirectDisplayID,
        window: WinID,
        size: IVec2,
        photo: &Photo,
    ) -> bool;
    /// Makes the frame of `window` on the cover of `display` open onto the
    /// window itself in the next [`CoverScreen::morph`]: the cover shows
    /// nothing inside that frame, so the window below it shows through as
    /// the frame grows. For a window that already has its final frame.
    fn open(&mut self, display: CGDirectDisplayID, window: WinID);
    /// Makes the next [`CoverScreen::morph`] of the cover of `display` show
    /// `photo`, a picture of `window` at the `size` its frame heads to, from
    /// the morph's start and in the same transaction: in place of the
    /// picture there when the frame grows to that size, and over that
    /// picture's top left corner when the frame shrinks to it. The window
    /// then shows as it will be laid out while its frame gets there. The
    /// morph leaves the picture out when the frame heads to another size.
    /// Returns `false`, and keeps nothing, when the cover has no frame of
    /// `window`.
    fn head_picture(
        &mut self,
        display: CGDirectDisplayID,
        window: WinID,
        size: IVec2,
        photo: &Photo,
    ) -> bool;
    /// How far along its morph the cover of `display` shows its pictures
    /// now, as Core Animation draws them, from 0 to 1. `None` when it
    /// cannot tell.
    fn morph_share(&self, display: CGDirectDisplayID) -> Option<f64>;
    /// Where the strip on the cover of `display` shows now, as Core
    /// Animation draws it. `None` when it cannot tell.
    fn showing(&self, display: CGDirectDisplayID) -> Option<f64>;
    /// The displays whose cover is up.
    fn shown(&self) -> Vec<CGDirectDisplayID>;
    /// Takes the cover of `display` down.
    fn hide(&mut self, display: CGDirectDisplayID);
    /// Lets go of what the screen keeps to find `window`, or every window,
    /// so a stale lookup never sticks.
    fn forget(&mut self, window: Option<WinID>);
}

/// The cover screen the engine draws with, as a non-send resource.
pub struct CoverScreenHandle(pub Box<dyn CoverScreen>);

/// A picture the engine keeps.
#[derive(Debug)]
struct Kept {
    photo: Photo,
    /// The size the window showed, or the display's size.
    size: IVec2,
    taken: Duration,
    /// For a desktop, the windows it leaves out.
    excluding: Vec<WinID>,
    /// For a window, its title epoch when the picture was asked for: see
    /// [`CoverPhotos::title_epoch`]. 0 for a desktop.
    title_epoch: u64,
    /// Whether the window had focus when the picture was asked for: its
    /// buttons and title look another way without it.
    focused: bool,
}

/// A picture on its way.
#[derive(Debug)]
struct Asked {
    subject: CoverSubject,
    generation: u32,
    at: Duration,
    size: IVec2,
    excluding: Vec<WinID>,
    /// For a window, its title epoch when it was asked for, and whether it
    /// had focus then.
    title_epoch: u64,
    focused: bool,
}

/// A morph capture reply waiting for the frame's resize layout to resolve
/// before touching the cache or unveiling on a morph cover.
#[derive(Debug)]
struct MorphReply {
    id: WinID,
    size: IVec2,
    generation: u32,
    result: Result<Photo, PhotoError>,
    taken: Duration,
    /// The window's title epoch when the picture was asked for, and whether
    /// it had focus then.
    title_epoch: u64,
    focused: bool,
}

/// A background capture reply waiting for [`resize::apply_morph_replies`] to
/// apply onto an active [`CoverMorph`] after [`resize::cover_resizes`] resolves
/// this frame's turns, aborts, and presented morph progress.
#[derive(Debug)]
pub(super) struct BackgroundCoverUpdate {
    pub(super) display: CGDirectDisplayID,
    pub(super) id: WinID,
    pub(super) size: IVec2,
    pub(super) photo: Photo,
    pub(super) title_epoch: u64,
    pub(super) focused: bool,
}

/// The pictures the engine keeps for the cover.
#[derive(Resource, Debug)]
pub struct CoverPhotos {
    windows: HashMap<WinID, Kept>,
    /// Each window's last picture at the size it had before its current one.
    /// A maximize and its restore go between two sizes, so the picture of
    /// the size a window heads to is here, and the cover shows the window as
    /// it will be laid out, rather than its old layout cropped or padded.
    previous: HashMap<WinID, Kept>,
    /// How many times each window's title has changed, in the order the
    /// changes arrived. A picture asked for at an earlier epoch shows
    /// another tab or document: it is retaken first, and never shown as
    /// the window heads to its size. Counting in event order, not by time,
    /// holds even for a picture that arrives in the frame the title changes,
    /// or after.
    title_epoch: HashMap<WinID, u64>,
    desktops: HashMap<CGDirectDisplayID, Kept>,
    /// Windows whose last picture came out blank, and when to try again.
    blank_until: HashMap<WinID, Duration>,
    /// Subjects that timed out once without a reply and are deprioritized before retry.
    timed_out: HashSet<CoverSubject>,
    /// Subjects whose capture failed or timed out repeatedly, and when to try again.
    failed_until: HashMap<CoverSubject, Duration>,
    /// The background refresh's one picture on its way.
    asked: Option<Asked>,
    /// The fresh pictures a resize's cover asked for, apart from the
    /// background refresh so neither drops the other's answer.
    morph_asked: Vec<Asked>,
    /// Morph replies received in this frame's `Focus` pass, validated and
    /// applied once `cover_resizes` resolves the frame's turns and aborts.
    morph_replies: Vec<MorphReply>,
    /// Background replies for displays covered by a [`CoverMorph`], validated
    /// and applied in `Layout` after `cover_resizes` and `start_waiting_morphs`.
    cover_updates: Vec<BackgroundCoverUpdate>,
    epoch: CaptureEpoch,
    access: CaptureAccess,
    checked_at: Option<Duration>,
}

impl Default for CoverPhotos {
    fn default() -> Self {
        Self {
            windows: HashMap::new(),
            previous: HashMap::new(),
            title_epoch: HashMap::new(),
            desktops: HashMap::new(),
            blank_until: HashMap::new(),
            timed_out: HashSet::new(),
            failed_until: HashMap::new(),
            asked: None,
            morph_asked: Vec::new(),
            morph_replies: Vec::new(),
            cover_updates: Vec::new(),
            epoch: CaptureEpoch::default(),
            access: CaptureAccess::Unchecked,
            checked_at: None,
        }
    }
}

impl CoverPhotos {
    fn window(&self, id: WinID, size: IVec2) -> Option<&Photo> {
        self.windows
            .get(&id)
            .filter(|kept| close(kept.size, size))
            .map(|kept| &kept.photo)
    }

    /// Window `id`'s title epoch: how many title changes of it have
    /// arrived.
    fn title_epoch(&self, id: WinID) -> u64 {
        self.title_epoch.get(&id).copied().unwrap_or(0)
    }

    /// Whether `kept`, a picture of window `id`, was asked for before the
    /// window's title last changed, so it shows another tab or document.
    fn is_retitled(&self, id: WinID, kept: &Kept) -> bool {
        kept.title_epoch < self.title_epoch(id)
    }

    /// A kept picture of window `id` at `size`, the size it heads to, if it
    /// is recent enough: younger than [`PREVIOUS_KEEP`] when it `replaces`
    /// the window's picture on the cover, being no smaller, and than
    /// [`PREVIOUS_SHRINK_KEEP`] when it lies over that larger picture. The
    /// picture of the size it had before its current one comes first, then
    /// its current one, which a turn back to where a resize began finds
    /// before a fresh picture of the new size replaces it. Neither may be
    /// from before the window's title last changed.
    fn heading(&self, id: WinID, size: IVec2, replaces: bool, now: Duration) -> Option<&Photo> {
        let keep = if replaces {
            PREVIOUS_KEEP
        } else {
            PREVIOUS_SHRINK_KEEP
        };
        let epoch = self.title_epoch(id);
        let usable = |kept: &&Kept| {
            close(kept.size, size)
                && now.saturating_sub(kept.taken) < keep
                && kept.title_epoch == epoch
        };
        self.previous
            .get(&id)
            .filter(usable)
            .or_else(|| self.windows.get(&id).filter(usable))
            .map(|kept| &kept.photo)
    }

    /// Keeps `kept` as the picture of window `id`. A picture of another
    /// size that it replaces stays as the window's previous one, unless it
    /// was asked for before the window's title last changed: it shows
    /// another tab or document. Such a picture is never kept at all.
    fn keep_window(&mut self, id: WinID, kept: Kept) {
        let epoch = self.title_epoch(id);
        if kept.title_epoch < epoch {
            return;
        }
        if let Some(old) = self.windows.insert(id, kept)
            && old.title_epoch == epoch
            && self
                .windows
                .get(&id)
                .is_some_and(|new| !close(old.size, new.size))
        {
            self.previous.insert(id, old);
        }
    }

    /// Forgets every picture and retry state of window `id`.
    fn forget_window(&mut self, id: WinID) {
        self.windows.remove(&id);
        self.previous.remove(&id);
        self.blank_until.remove(&id);
        self.title_epoch.remove(&id);
        self.timed_out.remove(&CoverSubject::Window(id));
        self.failed_until.remove(&CoverSubject::Window(id));
    }

    /// Notes that window `id` changed its title: its previous picture shows
    /// what it held before, its current one is retaken, and a picture on
    /// its way shows the old title too, so it is dropped.
    fn retitle(&mut self, id: WinID) {
        *self.title_epoch.entry(id).or_insert(0) += 1;
        self.previous.remove(&id);
        self.supersede(CoverSubject::Window(id));
    }

    fn desktop(
        &self,
        display: CGDirectDisplayID,
        size: IVec2,
        excluding: &[WinID],
    ) -> Option<&Photo> {
        self.desktops
            .get(&display)
            .filter(|kept| {
                kept.size == size && excluding.iter().all(|id| kept.excluding.contains(id))
            })
            .map(|kept| &kept.photo)
    }

    /// Invalidates any pending background or morph ask (and queued morph
    /// reply) for `subject` before issuing a replacement, so an obsolete
    /// request neither blocks the background queue nor lands out of order.
    fn supersede(&mut self, subject: CoverSubject) {
        if self
            .asked
            .as_ref()
            .is_some_and(|asked| asked.subject == subject)
        {
            self.asked = None;
        }
        self.morph_asked.retain(|asked| asked.subject != subject);
        if let CoverSubject::Window(id) = subject {
            self.morph_replies.retain(|reply| reply.id != id);
            self.cover_updates.retain(|update| update.id != id);
        }
    }

    fn clear(&mut self) {
        self.windows.clear();
        self.previous.clear();
        self.title_epoch.clear();
        self.desktops.clear();
        self.blank_until.clear();
        self.timed_out.clear();
        self.failed_until.clear();
        self.asked = None;
        self.morph_asked.clear();
        self.morph_replies.clear();
        self.cover_updates.clear();
    }

    /// Whether the engine may take pictures, as a test sees it.
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub fn allows(&self) -> bool {
        self.access == CaptureAccess::Allowed
    }

    /// Stops allowing pictures until the next check, as a test asks, with
    /// nothing else forgotten yet.
    #[cfg(any(test, feature = "test-support"))]
    pub fn switch_off(&mut self) {
        self.access = CaptureAccess::Off;
    }

    /// Whether the engine keeps no picture and asks for none, as a test
    /// sees it.
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub fn kept_nothing(&self) -> bool {
        self.is_clear()
    }

    /// Whether the engine keeps a picture of window `id` at `size`, as a
    /// test sees it.
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub fn keeps(&self, id: WinID, size: IVec2) -> bool {
        self.window(id, size).is_some()
    }

    fn is_clear(&self) -> bool {
        self.windows.is_empty()
            && self.previous.is_empty()
            && self.title_epoch.is_empty()
            && self.desktops.is_empty()
            && self.blank_until.is_empty()
            && self.timed_out.is_empty()
            && self.failed_until.is_empty()
            && self.asked.is_none()
            && self.morph_asked.is_empty()
            && self.morph_replies.is_empty()
            && self.cover_updates.is_empty()
    }
}

/// Whether two sizes match to within the rounding of a capture.
fn close(a: IVec2, b: IVec2) -> bool {
    (a - b).abs().max_element() <= 2
}

/// Shared spring-curve clock for [`CoverSlide`] and [`resize::CoverMorph`].
#[derive(Clone, Copy, Debug)]
pub(super) struct CoverClock {
    /// Where the animation entered the curve, as a share of its time.
    pub(super) entry: f64,
    /// How long the animation has run in animation time.
    pub(super) elapsed: f64,
    /// How long the whole curve lasts.
    pub(super) duration: f64,
    /// How long the animation has run by the engine's count, for when Core
    /// Animation cannot report presented progress.
    pub(super) counted: f64,
}

impl CoverClock {
    pub(super) const fn new(entry: f64, duration: f64) -> Self {
        Self {
            entry,
            elapsed: 0.0,
            duration,
            counted: 0.0,
        }
    }

    pub(super) const fn zero() -> Self {
        Self::new(0.0, 0.0)
    }

    pub(super) fn restart(&mut self, entry: f64, duration: f64) {
        *self = Self::new(entry, duration);
    }

    pub(super) fn reset_elapsed(&mut self) {
        self.counted = 0.0;
        self.elapsed = 0.0;
    }

    pub(super) fn length(&self) -> f64 {
        self.duration * (1.0 - self.entry)
    }

    pub(super) fn is_done(&self) -> bool {
        self.elapsed >= self.length()
    }

    pub(super) fn share_at(&self, at: f64) -> f64 {
        if self.duration <= 0.0 {
            return 1.0;
        }
        ease::share(self.entry, self.entry + (at / self.duration).max(0.0))
    }

    pub(super) fn share_rate(&self, at: f64) -> f64 {
        ease::Curve::Spring.share_rate(self.entry, at, self.duration)
    }

    pub(super) fn phase_of(&self, share: f64) -> f64 {
        let (mut low, mut high) = (0.0, self.length());
        for _ in 0..40 {
            let mid = f64::midpoint(low, high);
            if self.share_at(mid) < share {
                low = mid;
            } else {
                high = mid;
            }
        }
        high
    }

    pub(super) fn sample_steps(&self, sample: impl Fn(f64) -> f64, end: f64) -> Vec<f64> {
        #[expect(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "bounded non-negative pixel cast"
        )]
        let steps = (self.length() / PATH_STEP).ceil().max(1.0) as usize;
        let mut values = (0..steps)
            .map(|step| {
                #[expect(
                    clippy::cast_precision_loss,
                    reason = "screen coordinates and counts fit well within floating-point precision"
                )]
                let at = step as f64 * PATH_STEP;
                sample(at)
            })
            .collect::<Vec<_>>();
        values.push(end);
        values
    }

    pub(super) fn shares(&self) -> Vec<f64> {
        self.sample_steps(|at| self.share_at(at), 1.0)
    }

    pub(super) fn advance_by_share(&mut self, step: f64, presented: Option<f64>) {
        self.counted += step;
        self.elapsed = match presented {
            Some(share) if self.counted < self.length() + SHOWN_GRACE => {
                if share >= 1.0 {
                    self.length()
                } else {
                    self.phase_of(share)
                }
            }
            _ => self.counted,
        };
    }
}

/// Shared eligibility/abort guard state checked by slide, swipe, and resize covers.
pub(super) struct CoverGuardState<'a> {
    pub(super) config: &'a Config,
    pub(super) photos: &'a CoverPhotos,
    pub(super) dragging: bool,
    pub(super) mission_control: bool,
}

impl CoverGuardState<'_> {
    pub(super) fn block_reason(&self, shown_here: bool, same_place: bool) -> Option<&'static str> {
        if !cover_enabled(self.config) {
            Some("switched off")
        } else if !has_access(self.photos) {
            Some("capture access lost")
        } else if !shown_here {
            Some("strip not shown")
        } else if !same_place {
            Some("display or viewport changed")
        } else if self.dragging {
            Some("drag")
        } else if self.mission_control {
            Some("Mission Control")
        } else {
            None
        }
    }
}

/// A strip move under the cover.
#[derive(bevy::ecs::component::Component, Clone, Debug)]
pub struct CoverSlide {
    display: CGDirectDisplayID,
    /// Where the strip origin starts, in global points, and where it heads.
    from: f64,
    target: IVec2,
    clock: CoverClock,
    /// Once the pictures land: when the cover comes off at the latest, and
    /// for how many frames in a row the windows have been in place.
    landing: Option<(Duration, u8)>,
    /// The snap guard the landing spawned, which ends when the cover lifts.
    guard: Option<Entity>,
    /// The display's bounds and the strip's viewport when the slide began.
    /// A display or a Dock that changed since has placed the strip anew.
    bounds: IRect,
    viewport: IRect,
    /// The part of the display the cover hides: the visible area, with its
    /// edge padding.
    area: IRect,
    /// Every window whose frame met `area` where it showed or where it
    /// lands, at any start, turn, or landing of the slide: the window server
    /// may still show it there.
    hid: Vec<Entity>,
    /// Whether a swipe already caught the pictures mid-way and rebased its
    /// scroll state to where they showed.
    caught: bool,
    /// The strip x the real windows are laid out at: where the slide began,
    /// until they land at its target. A swipe or a move that the cover
    /// gives way to puts the strip back here, so no window takes a place
    /// the pictures never showed.
    rest: i32,
    /// Where the pictures show in this frame, as of when: a frame samples
    /// them once, however many systems look.
    sampled: Option<(Duration, f64)>,
    /// The strip's layout when the slide began, as [`layout_print`] gives it.
    layout: u64,
}

impl CoverSlide {
    /// Where the strip heads while its pictures slide. Once they land, the
    /// strip is there already.
    pub fn heading(&self) -> Option<IVec2> {
        self.landing.is_none().then_some(self.target)
    }

    /// Whether the real windows land under the cover.
    fn lands(&self) -> bool {
        self.landing.is_some()
    }

    /// The windows the slide hid, as a test sees them.
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub fn hid(&self) -> &[Entity] {
        &self.hid
    }

    /// Where the slide currently shows along x, as a test reads it.
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub fn shown_x(&self) -> f64 {
        self.x_at(self.clock.elapsed)
    }

    /// Where the strip shows `at` seconds into the slide.
    fn x_at(&self, at: f64) -> f64 {
        let to = f64::from(self.target.x);
        if self.clock.duration <= 0.0 {
            return to;
        }
        self.from + (to - self.from) * self.clock.share_at(at)
    }

    /// How fast the strip moves `at` seconds into the slide, in points per
    /// second.
    fn speed_at(&self, at: f64) -> f64 {
        (f64::from(self.target.x) - self.from) * self.clock.share_rate(at)
    }

    /// How far into the slide the strip shows at strip x `x`, in seconds:
    /// the slide moves one way only, so each place has one time.
    fn phase_of(&self, x: f64) -> f64 {
        let to = f64::from(self.target.x);
        if (to - self.from).abs() < f64::EPSILON {
            return self.clock.length();
        }
        let share = ((x - self.from) / (to - self.from)).clamp(0.0, 1.0);
        self.clock.phase_of(share)
    }

    /// The strip x at each [`PATH_STEP`] of the slide, ending on its target.
    fn path(&self) -> Vec<f64> {
        self.clock
            .sample_steps(|at| self.x_at(at), f64::from(self.target.x))
    }
}

/// A swipe under the cover: the pictures follow the strip, and its real
/// windows wait where they are until the swipe lands. The landing is a
/// [`CoverSlide`] that has landed.
#[derive(bevy::ecs::component::Component, Clone, Debug)]
pub struct CoverSwipe {
    display: CGDirectDisplayID,
    /// The strip x the cover shows.
    shown: i32,
    /// The display's bounds and the strip's viewport when the swipe began.
    bounds: IRect,
    viewport: IRect,
    /// The part of the display the cover hides, as [`CoverSlide::area`].
    area: IRect,
    /// Every window the cover hid since the slide or swipe that put it up,
    /// as [`CoverSlide::hid`]: the window server may still show one where
    /// the engine no longer has it, as a window tucked at an edge.
    hid: Vec<Entity>,
    /// The strip x the real windows wait at until the swipe lands, as
    /// [`CoverSlide::rest`].
    rest: i32,
    /// The strip's layout when the swipe began, as [`layout_print`] gives it.
    layout: u64,
}

impl CoverSwipe {
    /// The windows the swipe's cover hid, as a test sees them.
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub fn hid(&self) -> &[Entity] {
        &self.hid
    }
}

/// Displays on which a cover started during this frame's `UpdateSet::Layout`
/// pass, shared across `cover_resizes`, `cover_strip_moves`, and
/// `cover_swipes` so an aborting strip on the same display never hides a
/// cover another strip just put up.
#[derive(Resource, Debug, Default)]
pub(super) struct StartedCovers(pub(super) Vec<CGDirectDisplayID>);

pub fn register(app: &mut App) {
    app.init_resource::<CoverPhotos>()
        .init_resource::<StripLayouts>()
        .init_resource::<StartedCovers>()
        .init_resource::<resize::RestingStrips>()
        .add_systems(
            Update,
            reset_cover_config_epoch
                .run_if(resource_changed::<Config>)
                .in_set(UpdateSet::Events)
                .after(crate::ecs::triggers::refresh_configuration_trigger),
        )
        .add_systems(
            Update,
            // A picture goes by the focus macOS reports in the same frame.
            keep_cover_photos
                .run_if(on_message::<Event>)
                .in_set(UpdateSet::Focus)
                .after(crate::ecs::triggers::window_focused_trigger),
        )
        .add_systems(
            Update,
            catch_slides
                .in_set(UpdateSet::Input)
                .after(scroll::swipe_gesture)
                .before(scroll::apply_inertia),
        )
        .add_systems(
            Update,
            (
                resize::drop_stale_stack_turns,
                resize::cover_resizes,
                resize::focus_stack_turns,
                resize::start_waiting_morphs,
                resize::apply_morph_replies,
                cover_strip_moves,
                cover_swipes,
                remember_layouts,
            )
                .chain()
                .in_set(UpdateSet::Layout)
                .after(ensure_visible_in_strip)
                .before(position_layout_strips),
        )
        .add_systems(
            PostUpdate,
            (
                lift_covers,
                resize::lift_morphs,
                resize::refresh_morph_pictures,
                drop_orphan_covers,
                resize::remember_resting,
                refresh_cover_photos.run_if(on_timer(REFRESH_TICK).or_eager(under_cover)),
            )
                .chain()
                .in_set(PostUpdateSet::Animate)
                .after(systems::commit_window_frame),
        );
}

/// Whether the cover may show at all: the switch is on and windows
/// animate, no slower than [`LONGEST_SLIDE`].
pub(crate) fn cover_enabled(config: &Config) -> bool {
    let duration = ease::duration(config);
    config.slide_window_pictures()
        && config.has_animation_speed()
        && duration.is_finite()
        && duration <= LONGEST_SLIDE
        && ease::animates(duration)
}

/// Whether the engine currently has capture access to take or show pictures.
pub(super) fn has_access(photos: &CoverPhotos) -> bool {
    photos.access == CaptureAccess::Allowed
}

/// Advances the cover config epoch on `Config` changes before `keep_cover_photos`
/// reads any replies on the same frame, so stale refusals from an earlier
/// config never poison a reloaded session.
fn reset_cover_config_epoch(config: Res<Config>, mut photos: ResMut<CoverPhotos>) {
    photos.epoch.on_config_reload();
    if !cover_enabled(&config) {
        photos.access = CaptureAccess::Off;
    }
    photos.checked_at = None;
}

/// Windows with their committed bounds and any pending resize target, used to
/// reject stale-size cover capture replies.
pub(super) type SizedWindows<'w, 's> = Query<
    'w,
    's,
    (
        &'static Window,
        &'static Bounds,
        Option<&'static ResizeMarker>,
    ),
>;

/// Keeps each background picture that arrives for the ask it answers, and
/// stages morph replies for [`resize::apply_morph_replies`] so they are
/// validated against the frame's resolved turns and aborts before touching
/// the cache.
fn keep_cover_photos(
    mut messages: MessageReader<Event>,
    mut photos: ResMut<CoverPhotos>,
    mut morphs: Query<&mut CoverMorph>,
    mut screen: Option<NonSendMut<CoverScreenHandle>>,
    (history, windows): (Res<FocusHistory>, SizedWindows),
    config: Res<Config>,
    time: Res<Time>,
) {
    let enabled = cover_enabled(&config);
    // A picture that arrives after the switch or the permission went, or
    // after a refusal in this batch, is dropped, never kept.
    let allowed = |photos: &CoverPhotos| enabled && has_access(photos);
    let now = time.elapsed();
    // Replies wait until every event of this batch is read, so a title
    // change that comes after a reply in the same batch still counts.
    let mut replies = Vec::new();
    for event in messages.read() {
        if let Event::WindowTitleChanged { window_id } = event {
            if allowed(&photos) {
                photos.retitle(*window_id);
            } else {
                // No epoch counts while pictures are off, so a picture on
                // its way, or kept from before, goes, whatever comes for
                // it later.
                photos.supersede(CoverSubject::Window(*window_id));
                photos.forget_window(*window_id);
            }
            // A resize's cover asks for a picture of the new title, and
            // shows none it asked for before, even while it may take none.
            for mut morph in &mut morphs {
                morph.invalidate_title(*window_id);
            }
            continue;
        }
        let Event::CoverPhoto {
            subject,
            generation,
            result,
            excluded,
        } = event
        else {
            continue;
        };
        let answers = |asked: &Asked| asked.generation == *generation && asked.subject == *subject;
        if matches!(result, Err(PhotoError::Refused)) {
            // Accept refusals from captures started under the current config
            // even if a transient `may_photograph() == false` check flipped
            // access to `Off` before this reply arrived.
            if photos
                .epoch
                .should_latch_refusal(enabled, photos.access, *generation)
            {
                debug!("cover pictures refused by macOS");
                photos.access = CaptureAccess::Refused;
                photos.epoch.clear_config_reloaded();
                photos.clear();
                if let Some(screen) = screen.as_deref_mut() {
                    screen.0.forget(None);
                }
                replies.clear();
                for mut morph in &mut morphs {
                    morph.clear_pending();
                }
            } else {
                // Retire a matching pre-reload ask without latching Refused.
                let _ = photos.asked.take_if(|asked| answers(asked));
                if let Some(index) = photos.morph_asked.iter().position(answers) {
                    photos.morph_asked.swap_remove(index);
                    for mut morph in &mut morphs {
                        morph.retire_ask(*generation);
                    }
                }
            }
            continue;
        }
        if !allowed(&photos) {
            continue;
        }
        // The background refresh's ask, or a resize's cover's.
        let (asked, background) = if let Some(asked) = photos.asked.take_if(|asked| answers(asked))
        {
            (asked, true)
        } else if let Some(index) = photos.morph_asked.iter().position(answers) {
            (photos.morph_asked.swap_remove(index), false)
        } else {
            continue;
        };
        if background {
            replies.push((asked, result.clone(), excluded.clone()));
        } else if let CoverSubject::Window(id) = *subject {
            photos.morph_replies.push(MorphReply {
                id,
                size: asked.size,
                generation: *generation,
                result: result.clone(),
                taken: now,
                title_epoch: asked.title_epoch,
                focused: asked.focused,
            });
        }
    }
    if !allowed(&photos) {
        return;
    }
    let confirmed = history
        .confirmed()
        .and_then(|it| windows.get(it).ok())
        .map(|(window, ..)| window.id());
    let morph_displays = morphs.iter().map(CoverMorph::display).collect::<Vec<_>>();
    apply_background_replies(
        replies,
        &mut photos,
        screen.as_deref_mut(),
        &windows,
        &morph_displays,
        confirmed,
        now,
    );
}

/// Whether window `id` still exists and its resolved target size matches `size`.
pub(super) fn window_matches_size(windows: &SizedWindows, id: WinID, size: IVec2) -> bool {
    windows
        .iter()
        .find(|(window, ..)| window.id() == id)
        .is_some_and(|(window, bounds, resize)| {
            let cell = resize.map_or(bounds.0, |marker| marker.0);
            let shown_target = window
                .margins()
                .shown(IRect::from_corners(IVec2::ZERO, cell))
                .size();
            close(shown_target, size)
        })
}

/// A background picture that arrived, for the ask it answers, and the windows
/// a desktop one leaves out.
type BackgroundReply = (Asked, Result<Photo, PhotoError>, Option<Vec<WinID>>);

/// Applies the background pictures of one batch of events, in the order they
/// arrived, with macOS's focus on window `confirmed`.
fn apply_background_replies(
    replies: Vec<BackgroundReply>,
    photos: &mut CoverPhotos,
    mut screen: Option<&mut CoverScreenHandle>,
    windows: &SizedWindows,
    morph_displays: &[CGDirectDisplayID],
    confirmed: Option<WinID>,
    now: Duration,
) {
    for (asked, result, excluded) in replies {
        // A picture of a window whose title changed since it was asked for
        // shows the old title, and neither it nor its failure counts. A
        // window gone is gone.
        if let CoverSubject::Window(id) = asked.subject
            && asked.title_epoch < photos.title_epoch(id)
            && !matches!(result, Err(PhotoError::WindowGone))
        {
            continue;
        }
        // Drop a stale-size background capture (for example after an uncovered
        // resize) before it can overwrite the cache or install on a cover.
        if let CoverSubject::Window(id) = asked.subject
            && result.is_ok()
            && !window_matches_size(windows, id, asked.size)
        {
            continue;
        }
        if let (Some(screen), Ok(photo)) = (screen.as_deref_mut(), &result) {
            show_on_covers(
                screen.0.as_mut(),
                &asked,
                photo,
                morph_displays,
                &mut photos.cover_updates,
                confirmed,
            );
        }
        apply_cover_reply(
            photos,
            screen.as_deref_mut(),
            asked,
            &result,
            excluded.as_deref(),
            now,
        );
    }
}

/// Shows `photo`, the picture of the window that `asked` asked for, on each
/// cover that is up: the window gained or lost focus and looks another way.
/// Focus that moved on since, to window `confirmed`, makes the picture stale:
/// the cover keeps the one it shows until the refresh has another.
/// Displays owned by a [`CoverMorph`] stage their update until `Layout` so
/// `Stage::Waiting` and shrinking presented-width gates hold.
fn show_on_covers(
    screen: &mut dyn CoverScreen,
    asked: &Asked,
    photo: &Photo,
    morph_displays: &[CGDirectDisplayID],
    cover_updates: &mut Vec<BackgroundCoverUpdate>,
    confirmed: Option<WinID>,
) {
    if let CoverSubject::Window(id) = asked.subject
        && asked.focused == (confirmed == Some(id))
    {
        for display in screen.shown() {
            if morph_displays.contains(&display) {
                cover_updates.retain(|update| !(update.display == display && update.id == id));
                cover_updates.push(BackgroundCoverUpdate {
                    display,
                    id,
                    size: asked.size,
                    photo: photo.clone(),
                    title_epoch: asked.title_epoch,
                    focused: asked.focused,
                });
            } else {
                screen.replace_picture(display, id, asked.size, photo);
            }
        }
    }
}

/// Applies one accepted capture reply, to the ask `asked`, to `photos` and
/// `screen`.
fn apply_cover_reply(
    photos: &mut CoverPhotos,
    screen: Option<&mut CoverScreenHandle>,
    asked: Asked,
    result: &Result<Photo, PhotoError>,
    excluded: Option<&[WinID]>,
    now: Duration,
) {
    let subject = asked.subject;
    match result {
        Ok(photo) => {
            photos.timed_out.remove(&subject);
            photos.failed_until.remove(&subject);
            let kept = Kept {
                photo: photo.clone(),
                size: asked.size,
                taken: now,
                excluding: excluded.map_or(asked.excluding, <[WinID]>::to_vec),
                title_epoch: asked.title_epoch,
                focused: asked.focused,
            };
            match subject {
                CoverSubject::Window(id) => {
                    photos.blank_until.remove(&id);
                    photos.keep_window(id, kept);
                }
                CoverSubject::Desktop(display) => {
                    photos.desktops.insert(display, kept);
                }
            }
        }
        Err(PhotoError::Blank) => {
            if let CoverSubject::Window(id) = subject {
                debug!("cover picture of window {id} is blank");
                photos.blank_until.insert(id, now + BLANK_RETRY);
            }
        }
        Err(PhotoError::WindowGone) => {
            photos.timed_out.remove(&subject);
            photos.failed_until.remove(&subject);
            if let CoverSubject::Window(id) = subject {
                photos.forget_window(id);
                photos.failed_until.insert(subject, now + FAILED_RETRY);
                if let Some(screen) = screen {
                    screen.0.forget(Some(id));
                }
            }
        }
        Err(PhotoError::Failed) => {
            // Back off repeated failures so a stuck app does not block the desktop
            // or other windows from being photographed.
            photos.timed_out.remove(&subject);
            photos.failed_until.insert(subject, now + FAILED_RETRY);
            if let CoverSubject::Window(id) = subject
                && let Some(screen) = screen
            {
                screen.0.forget(Some(id));
            }
        }
        Err(PhotoError::Refused) => {
            // Refusals are epoch-checked and latched in `keep_cover_photos`.
        }
    }
}

/// How a window shares one frame with others, only one of which shows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Shares {
    /// It is a tab of a native tab group.
    Tabs,
    /// It is a row of a full-height stack.
    FullHeight,
}

/// A tiled window of a strip, with the frame it shows from the strip's
/// origin.
struct StripWindow {
    id: WinID,
    entity: Entity,
    frame: IRect,
    /// The frame it heads to: a window being resized shows its new width.
    heading: IRect,
    /// Its cell's size, and the size a resize on its way asks for.
    size: IVec2,
    resize: Option<IVec2>,
    /// The widths the window was found to accept, if it refused one.
    limits: Option<WidthLimits>,
    at_rest: bool,
    shares: Option<Shares>,
    focused: bool,
}

type CoverWindows<'w, 's> = Query<
    'w,
    's,
    (
        &'static Window,
        &'static LayoutPosition,
        &'static Bounds,
        Option<&'static Unmanaged>,
        Has<RepositionMarker>,
        Option<&'static ResizeMarker>,
        Has<FocusedMarker>,
        Option<&'static WidthLimits>,
        Has<EdgeSlice>,
    ),
>;

/// The tiled windows of `strip`.
fn strip_windows(strip: &LayoutStrip, windows: &CoverWindows, config: &Config) -> Vec<StripWindow> {
    strip
        .all_windows()
        .into_iter()
        .filter_map(|entity| {
            let (window, layout, bounds, unmanaged, moving, resize, focused, limits, _) =
                windows.get(entity).ok()?;
            if unmanaged.is_some() {
                return None;
            }
            let cell = IRect::from_corners(layout.0, layout.0 + bounds.0);
            // A width change reserves its final slot in the layout at once,
            // as `position_layout_windows` places it.
            let resize_to = resize.map(|resize| bounds.0.with_x(resize.0.x));
            let heading = IRect::from_corners(layout.0, layout.0 + resize_to.unwrap_or(bounds.0));
            Some(StripWindow {
                id: window.id(),
                entity,
                frame: window.margins().shown(cell),
                heading: window.margins().shown(heading),
                size: bounds.0,
                resize: resize.map(|resize| resize.0),
                limits: limits.copied(),
                at_rest: !moving && resize.is_none() && !window.write_pending(),
                shares: if strip.tab_group(entity).is_some() {
                    Some(Shares::Tabs)
                } else {
                    (strip.is_full_height_stack(entity, config)).then_some(Shares::FullHeight)
                },
                focused,
            })
        })
        .collect()
}

impl StripWindow {
    /// The size the window's cell heads to: a resize on its way sets its
    /// width, and the layout eases its height on its own.
    fn resize_to(&self) -> Option<IVec2> {
        self.resize.map(|resize| self.size.with_x(resize.x))
    }

    /// Whether it is a tab of a native tab group, of which only the front one
    /// can be photographed.
    fn is_tab(&self) -> bool {
        self.shares == Some(Shares::Tabs)
    }

    /// Heads to the whole size its resize asks for, height and all, for a
    /// change the cover shows in both directions.
    fn head_to_full_size(&mut self) {
        if let Some(resize) = self.resize {
            self.heading.max.y += resize.y - self.size.y;
            self.size.y = resize.y;
        }
    }

    /// Whether a resize on its way changes the window's height.
    fn turns_height(&self) -> bool {
        self.resize.is_some_and(|resize| resize.y != self.size.y)
    }

    /// Whether a resize on its way asks for a width the window already
    /// refused: the layout clamps it a pass later and moves the strip again.
    fn asks_refused_width(&self) -> bool {
        let (Some(resize), Some(limits)) = (self.resize, self.limits) else {
            return false;
        };
        limits.min.is_some_and(|min| resize.x < min) || limits.max.is_some_and(|max| resize.x > max)
    }
}

/// Every strip, and whether it is the selected strip of its Space, to find
/// the strip each display shows.
type ShownStrips<'w, 's> =
    Query<'w, 's, (Entity, &'static LayoutStrip, Has<SelectedVirtualMarker>)>;

/// Whether `entity` is the strip that `display` shows. A swipe over a
/// display drives its shown strip, which need not be the active one.
fn shows(
    window_manager: &WindowManager,
    display: CGDirectDisplayID,
    strips: &ShownStrips,
    entity: Entity,
) -> bool {
    shown_strip(window_manager, display, strips.iter()) == Some(entity)
}

/// What a cover over `area` of `strip`'s display, the display's visible
/// area with its edge padding, at strip origin `at`, would show, or why it
/// cannot: it needs a picture of every window of the strip, so a move that
/// turns, or a swipe, shows each window wherever it goes. The focused window
/// comes last, over any window it overlaps.
fn cover_scene<'a>(
    strip: &LayoutStrip,
    display: &Display,
    area: IRect,
    at: IVec2,
    env: &'a CoverMoveEnv,
) -> Result<CoverScene<'a>, &'static str> {
    let row = strip_windows(strip, &env.windows, &env.config);
    if row.is_empty() {
        return Err("no windows");
    }
    if row.iter().any(|window| !window.at_rest) {
        return Err("a window moves");
    }
    let fronts = column_fronts(strip, &env.history);
    scene_of(row, &fronts, display, area, at, &env.floating, &env.photos)
}

/// The window in front of each column of `strip`: the windows of a
/// full-height stack share one frame, and only this one shows.
fn column_fronts(strip: &LayoutStrip, history: &FocusHistory) -> Vec<Entity> {
    strip
        .columns()
        .filter_map(|column| history.last_focused_in(column))
        .collect()
}

/// What a cover over `area` would show of the windows in `row`, each at its
/// `frame` from the strip origin `at`. The windows of `fronts` come after the
/// rest, over the windows of their stack.
fn scene_of<'a>(
    mut row: Vec<StripWindow>,
    fronts: &[Entity],
    display: &Display,
    area: IRect,
    at: IVec2,
    floating: &Query<(&Window, &Unmanaged)>,
    photos: &'a CoverPhotos,
) -> Result<CoverScene<'a>, &'static str> {
    if row.iter().any(StripWindow::is_tab) {
        return Err("tabbed windows");
    }
    let floats_over = floating.iter().any(|(window, unmanaged)| {
        matches!(unmanaged, Unmanaged::Floating) && !window.shown_frame().intersect(area).is_empty()
    });
    if floats_over {
        return Err("a floating window over the strip");
    }
    let excluding = row.iter().map(|window| window.id).collect::<Vec<_>>();
    let desktop = photos
        .desktop(display.id(), display.physical_bounds().size(), &excluding)
        .ok_or("no desktop picture")?;
    row.sort_by_key(|window| (window.focused, fronts.contains(&window.entity)));
    let pictures = row
        .iter()
        .map(|window| {
            photos
                .window(window.id, window.frame.size())
                .map(|photo| (window.id, window.frame, photo))
        })
        .collect::<Option<Vec<_>>>()
        .ok_or("a window has no picture")?;
    Ok(CoverScene {
        display: display.id(),
        display_bounds: display.physical_bounds(),
        viewport: area,
        desktop,
        strip: at,
        pictures,
    })
}

/// A digest of `strip`'s layout: its tiled windows and the frames they show
/// from the strip's origin. Two prints differ when a window joins, leaves,
/// moves, or resizes in the layout, not when a system only touches the
/// strip.
fn layout_print(strip: &LayoutStrip, windows: &CoverWindows, config: &Config) -> u64 {
    let mut hasher = DefaultHasher::new();
    for window in strip_windows(strip, windows, config) {
        window.entity.to_bits().hash(&mut hasher);
        // Where it heads too: a resize on its way changes the layout before
        // the window's own size does.
        (window.frame.min, window.frame.max).hash(&mut hasher);
        (window.heading.min, window.heading.max).hash(&mut hasher);
    }
    hasher.finish()
}

/// Pixel tolerance when matching a parked horizontal sliver against the
/// display edge after macOS `WindowServer` edge clamping.
pub(super) const SLIVER_TOLERANCE: i32 = 8;

/// Which horizontal edge of the display viewport a parked sliver sits on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum SliverSide {
    Left,
    Right,
}

/// Which horizontal edge of `area` `rect` rests on as a parked sliver, if any.
pub(super) fn horizontal_sliver_side(rect: IRect, area: IRect, sliver: i32) -> Option<SliverSide> {
    if rect.max.x <= area.min.x + sliver + SLIVER_TOLERANCE {
        Some(SliverSide::Left)
    } else if rect.min.x >= area.max.x - sliver - SLIVER_TOLERANCE {
        Some(SliverSide::Right)
    } else {
        None
    }
}

/// Whether `rect` lies at the left or right edge of `area` as a parked
/// off-screen sliver, including up to a few points of macOS `WindowServer` edge
/// clamping.
pub(super) fn is_horizontal_sliver(rect: IRect, area: IRect, sliver: i32) -> bool {
    horizontal_sliver_side(rect, area, sliver).is_some()
}

/// Adds to `hid` each tiled window of `strip` whose frame meets `area`
/// where the window shows now, or where it lands with the strip origin at
/// `at`: a cover over `area` hides it there, and the window server may
/// still show it there as the cover comes down.
fn note_hidden(
    hid: &mut Vec<Entity>,
    strip: &LayoutStrip,
    windows: &CoverWindows,
    area: IRect,
    at: IVec2,
    config: &Config,
) {
    let sliver = config.sliver_width();
    let meets = |rect: IRect| !rect.intersect(area).is_empty();
    for window in strip_windows(strip, windows, config) {
        let lands = IRect::from_corners(window.frame.min + at, window.frame.max + at);
        let lands_side = horizontal_sliver_side(lands, area, sliver);
        let shows = windows.get(window.entity).is_ok_and(|(found, .., tucked)| {
            let shown = found.shown_frame();
            !tucked
                && meets(shown)
                && !horizontal_sliver_side(shown, area, sliver)
                    .is_some_and(|side| Some(side) == lands_side)
        });
        if (shows || meets(lands)) && !hid.contains(&window.entity) {
            hid.push(window.entity);
        }
    }
}

/// Each strip's [`layout_print`] at the end of the last pass, so a move can
/// tell whether its strip's layout changed in this pass.
#[derive(Resource, Debug, Default)]
pub struct StripLayouts(HashMap<Entity, u64>);

#[cfg(any(test, feature = "test-support"))]
impl StripLayouts {
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

/// Remembers each strip's layout for the next pass, or clears stored
/// snapshots when picture covers are disabled so re-enabling establishes a
/// clean baseline before covering a move.
fn remember_layouts(
    strips: Query<(Entity, &LayoutStrip)>,
    windows: CoverWindows,
    config: Res<Config>,
    mut layouts: ResMut<StripLayouts>,
) {
    if !cover_enabled(&config) {
        if !layouts.0.is_empty() {
            layouts.0.clear();
        }
        return;
    }
    layouts.0 = strips
        .iter()
        .map(|(entity, strip)| (entity, layout_print(strip, &windows, &config)))
        .collect();
}

/// Ends a snap guard that a landing spawned, once the cover lifts, so a
/// later layout change animates again.
fn end_guard(guard: Option<Entity>, commands: &mut Commands) {
    if let Some(mut entity_commands) = guard.and_then(|guard| commands.get_entity(guard).ok()) {
        entity_commands.try_despawn();
    }
}

type CoveredStrips<'w, 's> = Query<
    'w,
    's,
    (
        Entity,
        Ref<'static, LayoutStrip>,
        &'static mut Position,
        Option<Ref<'static, RepositionMarker>>,
        Option<&'static mut CoverSlide>,
        &'static ChildOf,
        Has<ActiveWorkspaceMarker>,
        Option<&'static mut Scrolling>,
        Has<NativeFullscreenMarker>,
        Has<CoverMorph>,
    ),
    (With<LayoutStrip>, Without<Window>),
>;

#[derive(SystemParam)]
pub(super) struct CoverMoveEnv<'w, 's> {
    shown_strips: ShownStrips<'w, 's>,
    windows: CoverWindows<'w, 's>,
    floating: Query<'w, 's, (&'static Window, &'static Unmanaged)>,
    photos: Res<'w, CoverPhotos>,
    history: Res<'w, FocusHistory>,
    drag: Option<Res<'w, DragState>>,
    window_manager: Res<'w, WindowManager>,
    config: Res<'w, Config>,
    time: Res<'w, Time>,
    mission_control: Res<'w, MissionControlActive>,
    layouts: Res<'w, StripLayouts>,
    started: ResMut<'w, StartedCovers>,
}

impl CoverMoveEnv<'_, '_> {
    fn is_dragging(&self) -> bool {
        self.drag
            .as_ref()
            .is_some_and(|drag| drag.held_window().is_some())
    }

    fn guards(&self) -> CoverGuardState<'_> {
        CoverGuardState {
            config: &self.config,
            photos: &self.photos,
            dragging: self.is_dragging(),
            mission_control: self.mission_control.0,
        }
    }
}

struct SlideStripCtx<'a> {
    entity: Entity,
    strip: &'a LayoutStrip,
    display: &'a Display,
    dock: Option<&'a DockPosition>,
    viewport: IRect,
    target: Option<IVec2>,
    fresh: bool,
    shown_here: bool,
    fullscreen: bool,
}

fn handoff_slide_to_swipe(
    entity: Entity,
    slide: &mut CoverSlide,
    position: &mut bevy::ecs::world::Mut<'_, Position>,
    scroll: &mut Scrolling,
    showing: f64,
    screen: &mut dyn CoverScreen,
    commands: &mut Commands,
) {
    // A swipe that starts while the pictures slide or land takes
    // them over where they show, on the same cover. Taking the
    // cover down there showed the real windows at the slide's
    // target, then jumped them to where the fingers had moved
    // the strip.
    end_guard(slide.guard.take(), commands);
    if slide.landing.is_none() && !slide.caught {
        // The swipe began from the real windows' place, but the
        // pictures show the strip elsewhere: the fingers move it
        // on from there, and it rests where the slide headed.
        // [`catch_slides`] does this before the scroll systems
        // run, unless the swipe started without it.
        rebase(scroll, showing, slide.target.x);
        position.0.x = round_px(scroll.position);
    }
    screen.place(slide.display, f64::from(position.0.x));
    debug!(
        "cover over strip {entity} carries on under a swipe from {}",
        position.0.x
    );
    commands
        .entity(entity)
        .remove::<(CoverSlide, RepositionMarker)>()
        .insert(CoverSwipe {
            display: slide.display,
            shown: position.0.x,
            bounds: slide.bounds,
            viewport: slide.viewport,
            area: slide.area,
            hid: std::mem::take(&mut slide.hid),
            rest: slide.rest,
            layout: slide.layout,
        });
}

fn turn_active_slide(
    ctx: &SlideStripCtx<'_>,
    slide: &mut CoverSlide,
    position: &mut bevy::ecs::world::Mut<'_, Position>,
    has_scrolling: bool,
    (showing, target): (f64, IVec2),
    env: &CoverMoveEnv,
    (screen, commands): (&mut dyn CoverScreen, &mut Commands),
) {
    // A new target while the pictures slide: the slide turns
    // there from where it shows, at the speed it has. After
    // they land, the strip already rests at the old target.
    // A slide shown landed has no speed left to carry on. A
    // swipe that starts with it gives way to it, as a strip
    // move during a covered swipe does.
    let speed = if slide.landing.is_none() && !slide.clock.is_done() {
        slide.speed_at(slide.clock.elapsed)
    } else {
        0.0
    };
    let (guard, layout) = (slide.guard, slide.layout);
    let mut hid = std::mem::take(&mut slide.hid);
    note_hidden(
        &mut hid,
        ctx.strip,
        &env.windows,
        slide.area,
        target,
        &env.config,
    );
    let rest = slide.rest;
    *slide = start_slide(
        slide.display,
        (slide.bounds, slide.viewport, slide.area),
        showing,
        speed,
        target,
        &env.config,
    );
    slide.guard = guard;
    slide.layout = layout;
    slide.hid = hid;
    slide.rest = rest;
    screen.slide(slide.display, &slide.path(), PATH_STEP);
    debug!("cover over strip {} turned to {}", ctx.entity, target.x);
    let mut entity_commands = commands.entity(ctx.entity);
    entity_commands.remove::<RepositionMarker>();
    if has_scrolling {
        // The swipe that started with the move gives way, and
        // the real windows stay where they are laid out, not
        // where its first frame moved the strip.
        entity_commands.remove::<Scrolling>();
        position.0.x = rest;
    }
}

fn active_slide_end_reason(
    ctx: &SlideStripCtx<'_>,
    slide: &CoverSlide,
    same_place: bool,
    (has_scrolling, has_turn, turns_height): (bool, bool, bool),
    env: &CoverMoveEnv,
) -> Option<&'static str> {
    if let Some(reason) = env.guards().block_reason(ctx.shown_here, same_place) {
        Some(reason)
    } else if has_scrolling && !has_turn && !turns_height {
        Some("scroll")
    } else if turns_height {
        Some("vertical move")
    } else if layout_print(ctx.strip, &env.windows, &env.config) != slide.layout {
        Some("layout changed")
    } else {
        None
    }
}

fn update_active_slide(
    ctx: &SlideStripCtx<'_>,
    slide: &mut CoverSlide,
    mut position: bevy::ecs::world::Mut<'_, Position>,
    mut scrolling: Option<bevy::ecs::world::Mut<'_, Scrolling>>,
    (step_secs, env): (f64, &CoverMoveEnv),
    screen: &mut dyn CoverScreen,
    commands: &mut Commands,
) {
    // Where the pictures show, as Core Animation draws them, which
    // runs on while the engine stalls.
    let showing = if slide.landing.is_none() {
        sample(slide, screen, step_secs, env.time.elapsed())
    } else {
        // Landed, the pictures rest at the slide's target, where a
        // swipe that starts with this frame may have moved `Position`.
        f64::from(slide.target.x)
    };
    let same_place = ctx.display.id() == slide.display
        && ctx.display.bounds() == slide.bounds
        && ctx.viewport == slide.viewport;
    let mut fresh = ctx.fresh;
    if fresh && ctx.target == Some(slide.target) {
        // The same target set again, as a Snap can, leaves the slide
        // as it is, and a swipe that starts with it takes it over.
        commands.entity(ctx.entity).remove::<RepositionMarker>();
        fresh = false;
    }
    let turns_height = ctx
        .target
        .is_some_and(|target| fresh && target.y != position.0.y);
    let turn = ctx.target.filter(|_| fresh && !turns_height);
    let keeps = env
        .guards()
        .block_reason(ctx.shown_here, same_place)
        .is_none()
        && layout_print(ctx.strip, &env.windows, &env.config) == slide.layout;
    // Only a swipe with no strip move of its own this frame takes the
    // pictures over: a move goes to its turn or ends the cover.
    if keeps
        && !fresh
        && scrolling
            .as_deref()
            .is_some_and(|scroll| scroll.input == ScrollInput::Gesture)
        && let Some(scroll) = scrolling.as_deref_mut()
    {
        handoff_slide_to_swipe(
            ctx.entity,
            slide,
            &mut position,
            scroll,
            showing,
            screen,
            commands,
        );
        return;
    }
    if let Some(reason) = active_slide_end_reason(
        ctx,
        slide,
        same_place,
        (scrolling.is_some(), turn.is_some(), turns_height),
        env,
    ) {
        debug!("cover over strip {} ended early: {reason}", ctx.entity);
        // A strip moved to another display keeps where that display put it.
        if slide.landing.is_none() && ctx.shown_here {
            if same_place {
                position.0 = slide.target;
                spawn_snap_strip_guard(ctx.entity, commands);
            } else if let Some(focused) = strip_windows(ctx.strip, &env.windows, &env.config)
                .iter()
                .find(|window| window.focused)
            {
                // The display or the Dock changed under the slide:
                // its target is stale, so the layout shows the
                // focused window again where it now fits.
                commands.ensure_visible(focused.entity);
            }
        }
        end_guard(slide.guard.take(), commands);
        if !env.started.0.contains(&slide.display) {
            screen.hide(slide.display);
        }
        commands.entity(ctx.entity).remove::<CoverSlide>();
        return;
    }
    if let Some(target) = turn {
        turn_active_slide(
            ctx,
            slide,
            &mut position,
            scrolling.is_some(),
            (showing, target),
            env,
            (screen, commands),
        );
        return;
    }
    if slide.landing.is_none() && slide.clock.is_done() {
        // The pictures have landed: the real windows follow in one
        // step under the cover.
        let (area, target) = (slide.area, slide.target);
        note_hidden(
            &mut slide.hid,
            ctx.strip,
            &env.windows,
            area,
            target,
            &env.config,
        );
        position.0 = slide.target;
        slide.rest = slide.target.x;
        end_guard(slide.guard.take(), commands);
        slide.guard = Some(spawn_snap_strip_guard(ctx.entity, commands));
        slide.landing = Some((env.time.elapsed() + LANDING_TIMEOUT, 0));
        debug!(
            "cover over strip {} landed at {}",
            ctx.entity, slide.target.x
        );
    }
}

fn start_new_slide(
    ctx: &SlideStripCtx<'_>,
    position: IVec2,
    has_scrolling: bool,
    env: &mut CoverMoveEnv,
    screen: &mut dyn CoverScreen,
    commands: &mut Commands,
) {
    let Some(target) = ctx.target else {
        return;
    };
    let from = position.x;
    if target.x == from {
        // A target where the strip rests moves nothing to cover.
        return;
    }
    let refused = env.guards().block_reason(ctx.shown_here, true).or_else(|| {
        if has_scrolling {
            Some("swipe")
        } else if ctx.fullscreen {
            Some("fullscreen")
        } else if target.y != position.y {
            Some("vertical move")
        } else if env.layouts.0.get(&ctx.entity)
            != Some(&layout_print(ctx.strip, &env.windows, &env.config))
        {
            // A layout that changed in this pass shows its windows where
            // they were, not where the pictures would put them.
            Some("layout changed")
        } else {
            None
        }
    });
    if let Some(reason) = refused {
        debug!("cover skipped over strip {}: {reason}", ctx.entity);
        return;
    }
    let scene = match cover_scene(
        ctx.strip,
        ctx.display,
        ctx.display.visible_bounds(ctx.dock),
        position,
        env,
    ) {
        Ok(scene) => scene,
        Err(reason) => {
            debug!("cover skipped over strip {}: {reason}", ctx.entity);
            return;
        }
    };
    let (pictures, area) = (scene.pictures.len(), scene.viewport);
    screen.show(&scene);
    env.started.0.push(ctx.display.id());
    let mut slide = start_slide(
        ctx.display.id(),
        (ctx.display.bounds(), ctx.viewport, area),
        f64::from(from),
        0.0,
        target,
        &env.config,
    );
    slide.layout = layout_print(ctx.strip, &env.windows, &env.config);
    note_hidden(
        &mut slide.hid,
        ctx.strip,
        &env.windows,
        area,
        target,
        &env.config,
    );
    screen.slide(ctx.display.id(), &slide.path(), PATH_STEP);
    debug!(
        "cover over strip {}: {pictures} pictures, {from} to {}",
        ctx.entity, target.x
    );
    commands
        .entity(ctx.entity)
        .insert(slide)
        .remove::<RepositionMarker>();
}

/// Starts a cover for each eligible strip move, steers a cover whose strip
/// gets a new target, and lands the real windows once the pictures do. A
/// trackpad swipe that starts while the pictures slide or land takes them
/// over where they show, on the same cover.
fn cover_strip_moves(
    mut strips: CoveredStrips,
    displays: Query<(&Display, Option<&DockPosition>)>,
    mut env: CoverMoveEnv,
    step: Res<AnimationStep>,
    screen: Option<NonSendMut<CoverScreenHandle>>,
    mut commands: Commands,
) {
    let Some(mut screen) = screen else {
        return;
    };
    for (entity, strip, position, marker, slide, child, active, scrolling, fullscreen, morphing) in
        &mut strips
    {
        let target = marker.as_ref().map(|marker| marker.0);
        let fresh = marker.as_ref().is_some_and(DetectChanges::is_changed);
        // A strip under a resize's cover moves with that cover.
        if morphing || slide.is_none() && (!fresh || !cover_enabled(&env.config)) {
            continue;
        }
        let Ok((display, dock)) = displays.get(child.parent()) else {
            continue;
        };
        let viewport = display.actual_display_bounds(dock, &env.config);
        let shown_here =
            active || shows(&env.window_manager, display.id(), &env.shown_strips, entity);
        let ctx = SlideStripCtx {
            entity,
            strip: &strip,
            display,
            dock,
            viewport,
            target,
            fresh,
            shown_here,
            fullscreen,
        };
        if let Some(mut slide) = slide {
            update_active_slide(
                &ctx,
                &mut slide,
                position,
                scrolling,
                (step.secs(), &env),
                &mut *screen.0,
                &mut commands,
            );
        } else {
            start_new_slide(
                &ctx,
                position.0,
                scrolling.is_some(),
                &mut env,
                &mut *screen.0,
                &mut commands,
            );
        }
    }
}

/// Where the pictures of `slide` show now, as Core Animation draws them,
/// which runs on while the engine stalls, advancing the slide's clock by
/// this frame's animation `step` at `now`. The first look in a frame
/// samples them, and later looks in the same frame get the same answer.
fn sample(slide: &mut CoverSlide, screen: &dyn CoverScreen, step: f64, now: Duration) -> f64 {
    if let Some((at, showing)) = slide.sampled
        && at == now
    {
        return showing;
    }
    slide.clock.counted += step;
    let showing = match screen.showing(slide.display) {
        // Core Animation runs on while the engine stalls, and the engine's
        // count can run ahead of it, so the slide's clock is where the
        // screen shows it: a turn and the landing follow the screen.
        Some(showing) if slide.clock.counted < slide.clock.length() + SHOWN_GRACE => {
            // Within half a point of the target, the slide shows landed,
            // whatever rounding is left in the sample.
            slide.clock.elapsed = if (showing - f64::from(slide.target.x)).abs() < 0.5 {
                slide.clock.length()
            } else {
                slide.phase_of(showing)
            };
            showing
        }
        _ => {
            slide.clock.elapsed = slide.clock.counted;
            slide.x_at(slide.clock.elapsed)
        }
    };
    slide.sampled = Some((now, showing));
    showing
}

/// Moves the scroll state of a swipe that catches a slide's pictures
/// mid-way to where they show: the swipe began from the real windows'
/// place, but the fingers move the strip on from `showing`, and it rests at
/// strip x `target`, where the slide headed.
fn rebase(scroll: &mut Scrolling, showing: f64, target: i32) {
    let travel = scroll.position - scroll.origin;
    scroll.origin = showing;
    scroll.position = showing + travel;
    scroll.anchor = f64::from(target);
    // The pictures may show the strip stretched past an end or a column:
    // the scroll systems turn `showing` into the finger travel that shows
    // it there, rather than stretch it again.
    scroll.caught = Some(showing);
}

/// Moves each trackpad swipe that starts while a slide's pictures move or
/// rest landed to where they show, before the scroll systems hold the strip
/// to its ends and columns and pick its landing column from where it rests.
/// [`cover_strip_moves`] then hands the cover over to the swipe as it is.
fn catch_slides(
    mut strips: Query<(&mut CoverSlide, &mut Scrolling), Added<Scrolling>>,
    time: Res<Time>,
    step: Res<AnimationStep>,
    screen: Option<NonSend<CoverScreenHandle>>,
) {
    let Some(screen) = screen else {
        return;
    };
    for (mut slide, mut scroll) in &mut strips {
        if scroll.input != ScrollInput::Gesture {
            continue;
        }
        // Landed pictures rest at the slide's target, which may lie past an
        // end, as a centered strip does, while the real windows catch up.
        let showing = if slide.landing.is_none() {
            sample(&mut slide, screen.0.as_ref(), step.secs(), time.elapsed())
        } else {
            f64::from(slide.target.x)
        };
        rebase(&mut scroll, showing, slide.target.x);
        slide.caught = true;
    }
}

/// A slide from strip x `from`, moving at `speed` points per second, to
/// `target`, under a cover that hides `area`.
fn start_slide(
    display: CGDirectDisplayID,
    (bounds, viewport, area): (IRect, IRect, IRect),
    from: f64,
    speed: f64,
    target: IVec2,
    config: &Config,
) -> CoverSlide {
    let duration = ease::duration(config);
    let entry = ease::entry_for_speed(speed, f64::from(target.x) - from, duration);
    CoverSlide {
        display,
        from,
        target,
        clock: CoverClock::new(entry, duration),
        landing: None,
        guard: None,
        bounds,
        viewport,
        area,
        hid: Vec::new(),
        caught: false,
        rest: round_px(from),
        sampled: None,
        layout: 0,
    }
}

/// Takes each cover down once the real windows under it have taken their
/// places, and the window server shows each window the cover hid at the
/// frame the layout committed it to, or once it has waited
/// [`LANDING_TIMEOUT`]. A write can return before its app shows the new
/// frame, so the cover came down over a window still where it was.
fn lift_covers(
    mut strips: Query<(Entity, &LayoutStrip, &mut CoverSlide)>,
    env: resize::LiftCoverEnv,
    screen: Option<NonSendMut<CoverScreenHandle>>,
    mut commands: Commands,
) {
    let Some(mut screen) = screen else {
        return;
    };
    for (entity, strip, mut slide) in &mut strips {
        let Some((deadline, settled)) = slide.landing else {
            continue;
        };
        let check = resize::LandingCheck {
            label: "cover over strip",
            entity,
            strip,
            area: slide.area,
            hid: &slide.hid,
            fronts: &[],
            deadline,
            settled,
        };
        if let Some(settled) = resize::check_landing(check, &env) {
            slide.landing = Some((deadline, settled));
        } else {
            screen.0.hide(slide.display);
            end_guard(slide.guard, &mut commands);
            commands.entity(entity).remove::<CoverSlide>();
        }
    }
}

/// Takes down any cover that no strip move or swipe holds up any more, as
/// when its strip or display went away mid-move. A move whose strip left
/// the cover's display ends there too.
fn drop_orphan_covers(
    slides: Query<(Entity, &CoverSlide, Option<&ChildOf>)>,
    mut swipes: Query<(Entity, &CoverSwipe, Option<&ChildOf>, &mut Position)>,
    morphs: Query<(Entity, &CoverMorph, Option<&ChildOf>)>,
    displays: Query<&Display>,
    screen: Option<NonSendMut<CoverScreenHandle>>,
    mut commands: Commands,
) {
    let Some(mut screen) = screen else {
        return;
    };
    let on = |child: Option<&ChildOf>, display: CGDirectDisplayID| {
        child
            .and_then(|child| displays.get(child.parent()).ok())
            .is_some_and(|parent| parent.id() == display)
    };
    let mut held = Vec::new();
    for (entity, slide, child) in &slides {
        if on(child, slide.display) {
            held.push(slide.display);
        } else {
            end_guard(slide.guard, &mut commands);
            commands.entity(entity).remove::<CoverSlide>();
        }
    }
    for (entity, swipe, child, mut position) in &mut swipes {
        if on(child, swipe.display) {
            held.push(swipe.display);
        } else {
            position.set_changed();
            commands.entity(entity).remove::<CoverSwipe>();
        }
    }
    for (entity, morph, child) in &morphs {
        if on(child, morph.display()) {
            held.push(morph.display());
        } else {
            end_guard(morph.guard(), &mut commands);
            commands.entity(entity).remove::<CoverMorph>();
        }
    }
    for id in screen.0.shown() {
        if !held.contains(&id) {
            debug!("cover on display {id} had no move, taken down");
            screen.0.hide(id);
        }
    }
}

type SwipedStrips<'w, 's> = Query<
    'w,
    's,
    (
        Entity,
        Ref<'static, LayoutStrip>,
        &'static mut Position,
        Option<Ref<'static, Scrolling>>,
        Option<&'static mut CoverSwipe>,
        Option<Ref<'static, RepositionMarker>>,
        Has<CoverSlide>,
        Has<CoverMorph>,
        &'static ChildOf,
        Has<ActiveWorkspaceMarker>,
        Has<NativeFullscreenMarker>,
        Has<crate::ecs::ManualStripOffset>,
    ),
    (With<LayoutStrip>, Without<Window>),
>;

struct SwipeStripCtx<'a> {
    entity: Entity,
    strip: &'a LayoutStrip,
    display: &'a Display,
    dock: Option<&'a DockPosition>,
    shown_here: bool,
    blocked_start: bool,
    has_manual: bool,
}

fn handoff_swipe_to_slide(
    ctx: &SwipeStripCtx<'_>,
    swipe: &mut CoverSwipe,
    position: &mut Position,
    scrolling: Option<&Scrolling>,
    target: IVec2,
    env: &CoverMoveEnv,
    (screen, commands): (&mut dyn CoverScreen, &mut Commands),
) {
    let from = f64::from(position.0.x);
    let viewport = ctx.display.actual_display_bounds(ctx.dock, &env.config);
    // The pictures carry on at the speed the strip had, so the
    // slide does not start from rest.
    let speed = scrolling.map_or(0.0, |scrolling| {
        scroll::strip_speed(
            scrolling,
            f64::from(ctx.display.bounds().width()),
            &env.config,
        )
    });
    let mut slide = start_slide(
        swipe.display,
        (ctx.display.bounds(), viewport, swipe.area),
        from,
        speed,
        target,
        &env.config,
    );
    slide.layout = swipe.layout;
    slide.hid = std::mem::take(&mut swipe.hid);
    note_hidden(
        &mut slide.hid,
        ctx.strip,
        &env.windows,
        swipe.area,
        target,
        &env.config,
    );
    // The real windows wait where the swipe found them until the
    // slide lands, not where the fingers last took the strip.
    slide.rest = swipe.rest;
    position.0.x = swipe.rest;
    screen.slide(swipe.display, &slide.path(), PATH_STEP);
    debug!(
        "cover over swiped strip {} slides on from {from} to {}",
        ctx.entity, target.x
    );
    commands
        .entity(ctx.entity)
        .remove::<(CoverSwipe, RepositionMarker, Scrolling)>()
        .insert(slide);
}

fn finish_or_abort_swipe(
    ctx: &SwipeStripCtx<'_>,
    swipe: &mut CoverSwipe,
    mut position: bevy::ecs::world::Mut<'_, Position>,
    ended: Option<&'static str>,
    stopped: bool,
    env: &CoverMoveEnv,
    (screen, commands): (&mut dyn CoverScreen, &mut Commands),
) {
    // The swipe has landed, or the cover cannot stay: the real
    // windows take their places in one step.
    let guard = spawn_snap_strip_guard(ctx.entity, commands);
    position.set_changed();
    let mut entity_commands = commands.entity(ctx.entity);
    entity_commands.remove::<CoverSwipe>();
    if stopped {
        entity_commands.remove::<Scrolling>();
    }
    if let Some(reason) = ended {
        debug!(
            "cover over swiped strip {} ended early: {reason}",
            ctx.entity
        );
        if !env.started.0.contains(&swipe.display) {
            screen.hide(swipe.display);
        }
        return;
    }
    screen.place(swipe.display, f64::from(position.0.x));
    let mut hid = std::mem::take(&mut swipe.hid);
    note_hidden(
        &mut hid,
        ctx.strip,
        &env.windows,
        swipe.area,
        position.0,
        &env.config,
    );
    entity_commands.insert(CoverSlide {
        display: swipe.display,
        from: f64::from(position.0.x),
        target: position.0,
        clock: CoverClock::zero(),
        landing: Some((env.time.elapsed() + LANDING_TIMEOUT, 0)),
        guard: Some(guard),
        bounds: ctx.display.bounds(),
        viewport: ctx.display.actual_display_bounds(ctx.dock, &env.config),
        area: swipe.area,
        hid,
        caught: false,
        rest: position.0.x,
        sampled: None,
        layout: swipe.layout,
    });
    debug!(
        "cover over swiped strip {} landed at {}",
        ctx.entity, position.0.x
    );
}

fn update_active_swipe(
    ctx: &SwipeStripCtx<'_>,
    swipe: &mut CoverSwipe,
    mut position: bevy::ecs::world::Mut<'_, Position>,
    scrolling: Option<&Scrolling>,
    marker: Option<Ref<'_, RepositionMarker>>,
    env: &CoverMoveEnv,
    (screen, commands): (&mut dyn CoverScreen, &mut Commands),
) {
    let has_marker = marker.as_ref().is_some_and(DetectChanges::is_changed);
    let moved = has_marker && marker.as_ref().is_some_and(|marker| marker.0 != position.0);
    let goes_on = !ctx.has_manual
        && scrolling.is_some_and(|scrolling| {
            scrolling.is_user_swiping
                || scrolling
                    .settle
                    .is_some_and(|target| round_px(target) == position.0.x)
        });
    let stopped = has_marker && !moved && !goes_on;
    if has_marker && !moved {
        commands.entity(ctx.entity).remove::<RepositionMarker>();
    }
    let same_place = ctx.display.bounds() == swipe.bounds
        && ctx.display.actual_display_bounds(ctx.dock, &env.config) == swipe.viewport;
    let ended = env
        .guards()
        .block_reason(ctx.shown_here, same_place)
        .or_else(|| {
            if layout_print(ctx.strip, &env.windows, &env.config) != swipe.layout {
                Some("layout changed")
            } else if moved {
                Some("strip move")
            } else {
                None
            }
        });
    if ended == Some("strip move")
        && let Some(marker) = marker.as_ref()
        && marker.0.y == position.0.y
    {
        handoff_swipe_to_slide(
            ctx,
            swipe,
            &mut position,
            scrolling,
            marker.0,
            env,
            (screen, commands),
        );
        return;
    }
    if ended.is_some() || scrolling.is_none() || stopped {
        finish_or_abort_swipe(
            ctx,
            swipe,
            position,
            ended,
            stopped,
            env,
            (screen, commands),
        );
        return;
    }
    if swipe.shown != position.0.x {
        swipe.shown = position.0.x;
        screen.place(swipe.display, f64::from(position.0.x));
    }
}

fn start_new_swipe(
    ctx: &SwipeStripCtx<'_>,
    position: IVec2,
    scrolling: Option<&Scrolling>,
    env: &mut CoverMoveEnv,
    screen: &mut dyn CoverScreen,
    commands: &mut Commands,
) {
    if ctx.blocked_start
        || env.guards().block_reason(ctx.shown_here, true).is_some()
        || env.layouts.0.get(&ctx.entity)
            != Some(&layout_print(ctx.strip, &env.windows, &env.config))
    {
        return;
    }
    let scene = match cover_scene(
        ctx.strip,
        ctx.display,
        ctx.display.visible_bounds(ctx.dock),
        position,
        env,
    ) {
        Ok(scene) => scene,
        Err(reason) => {
            debug!("cover skipped over swiped strip {}: {reason}", ctx.entity);
            return;
        }
    };
    let (pictures, area) = (scene.pictures.len(), scene.viewport);
    screen.show(&scene);
    env.started.0.push(ctx.display.id());
    debug!(
        "cover over swiped strip {}: {pictures} pictures",
        ctx.entity
    );
    let mut hid = Vec::new();
    note_hidden(
        &mut hid,
        ctx.strip,
        &env.windows,
        area,
        position,
        &env.config,
    );
    commands.entity(ctx.entity).insert(CoverSwipe {
        display: ctx.display.id(),
        shown: position.x,
        bounds: ctx.display.bounds(),
        viewport: ctx.display.actual_display_bounds(ctx.dock, &env.config),
        area,
        hid,
        // Where the strip was when the fingers moved it first.
        rest: scrolling.map_or(position.x, |scrolling| round_px(scrolling.origin)),
        layout: layout_print(ctx.strip, &env.windows, &env.config),
    });
}

/// Puts a trackpad swipe under the cover when it starts with every picture
/// of its strip ready, moves the pictures with the strip, and lands the
/// real windows in one step once the swipe settles. Modifier-scroll stays
/// uncovered: the wheel scrolls in steps that real windows follow well.
pub(super) fn cover_swipes(
    mut strips: SwipedStrips,
    displays: Query<(&Display, Option<&DockPosition>)>,
    mut env: CoverMoveEnv,
    screen: Option<NonSendMut<CoverScreenHandle>>,
    mut commands: Commands,
) {
    let Some(mut screen) = screen else {
        return;
    };
    for (
        entity,
        strip,
        position,
        scrolling,
        swipe,
        marker,
        sliding,
        morphing,
        child,
        active,
        fullscreen,
        has_manual,
    ) in &mut strips
    {
        let starts = scrolling.as_ref().is_some_and(|scrolling| {
            scrolling.is_added() && scrolling.input == ScrollInput::Gesture
        });
        if swipe.is_none() && !starts {
            continue;
        }
        let Ok((display, dock)) = displays.get(child.parent()) else {
            continue;
        };
        let shown_here =
            active || shows(&env.window_manager, display.id(), &env.shown_strips, entity);
        let moving = marker.as_ref().is_some_and(|marker| marker.0 != position.0);
        let ctx = SwipeStripCtx {
            entity,
            strip: &strip,
            display,
            dock,
            shown_here,
            blocked_start: sliding || morphing || moving || fullscreen,
            has_manual,
        };
        if let Some(mut swipe) = swipe {
            update_active_swipe(
                &ctx,
                &mut swipe,
                position,
                scrolling.as_deref(),
                marker,
                &env,
                (&mut *screen.0, &mut commands),
            );
        } else {
            start_new_swipe(
                &ctx,
                position.0,
                scrolling.as_deref(),
                &mut env,
                &mut *screen.0,
                &mut commands,
            );
        }
    }
}

/// A strip under a cover, by a move or a swipe.
pub type UnderCover = Or<(With<CoverSlide>, With<CoverSwipe>, With<CoverMorph>)>;

/// Whether any strip is under a cover.
fn under_cover(strips: Query<(), UnderCover>) -> bool {
    !strips.is_empty()
}

/// Every strip under a cover that a move or a swipe put up.
type MovingCovers<'w, 's> = Query<'w, 's, (), Or<(With<CoverSlide>, With<CoverSwipe>)>>;

#[derive(SystemParam)]
struct RefreshCoverEnv<'w, 's> {
    shown_strips: ShownStrips<'w, 's>,
    windows: CoverWindows<'w, 's>,
    all_windows: Query<'w, 's, &'static Window>,
    displays: Query<'w, 's, &'static Display>,
    window_manager: Res<'w, WindowManager>,
    photos: ResMut<'w, CoverPhotos>,
    history: Res<'w, FocusHistory>,
    config: Res<'w, Config>,
    time: Res<'w, Time>,
}

/// Asks for the next picture the cover needs, one at a time: a missing or
/// outgrown one first, then the desktop, then the focused window, then the
/// oldest. While a cover is up, it asks only for a picture of a window that
/// gained or lost focus, which then shows on the cover.
fn refresh_cover_photos(
    moves: MovingCovers,
    mut morphs: Query<&mut resize::CoverMorph>,
    mut env: RefreshCoverEnv,
    screen: Option<NonSendMut<CoverScreenHandle>>,
) {
    let Some(mut screen) = screen else {
        return;
    };
    let now = env.time.elapsed();
    let config_changed = env.photos.epoch.take_config_reloaded();
    if config_changed {
        env.photos.checked_at = None;
    }
    check_access(
        &mut env.photos,
        &env.config,
        config_changed,
        screen.0.as_ref(),
        now,
    );
    if !has_access(&env.photos) || !cover_enabled(&env.config) {
        // A resize's cover forgets the fresh pictures it asked for or holds
        // until its frame fits, as the kept ones go.
        for mut morph in &mut morphs {
            morph.clear_pending();
        }
        if !env.photos.is_clear() {
            env.photos.clear();
            screen.0.forget(None);
        }
        return;
    }
    // Every other capture now would cost the slide frames.
    let under_cover = !moves.is_empty() || !morphs.is_empty();
    let resizing = morphs
        .iter()
        .flat_map(CoverMorph::awaits_pictures)
        .collect::<Vec<_>>();
    if let Some(asked) = &env.photos.asked {
        if now.saturating_sub(asked.at) < ASK_TIMEOUT {
            return;
        }
        let subject = asked.subject;
        if !env.photos.timed_out.insert(subject) {
            env.photos.timed_out.remove(&subject);
            env.photos.failed_until.insert(subject, now + FAILED_RETRY);
        }
    }
    env.photos.asked = None;
    let alive = env
        .all_windows
        .iter()
        .map(|window| window.id())
        .collect::<Vec<_>>();
    forget_closed_windows(&alive, &mut env.photos, screen.0.as_mut());

    // The strip each display shows, so every display's next move is ready.
    let rows = env
        .displays
        .iter()
        .filter_map(|display| {
            let entity = shown_strip(&env.window_manager, display.id(), env.shown_strips.iter())?;
            let (_, strip, _) = env.shown_strips.get(entity).ok()?;
            Some((display, strip))
        })
        .collect::<Vec<_>>();
    // A picture the window server takes just before a cover goes up can hold
    // the cover up for 40 to 100 ms. A held key may be the start of a
    // shortcut that puts one up, so a picture that is only getting old waits.
    let routine = !screen.0.shortcut_held();
    let resizing = under_cover.then_some(&resizing);
    let Some(want) = next_picture(&rows, &env, resizing, routine, now) else {
        return;
    };
    let generation = env.photos.epoch.next_generation();
    env.photos.supersede(want.subject);
    match want.subject {
        CoverSubject::Window(id) => {
            screen
                .0
                .photograph_window(id, want.size, want.display, generation);
        }
        CoverSubject::Desktop(display) => {
            screen
                .0
                .photograph_desktop(display, &want.excluding, generation);
        }
    }
    let title_epoch = match want.subject {
        CoverSubject::Window(id) => env.photos.title_epoch(id),
        CoverSubject::Desktop(_) => 0,
    };
    env.photos.asked = Some(Asked {
        subject: want.subject,
        generation,
        at: now,
        size: want.size,
        excluding: want.excluding,
        title_epoch,
        focused: want.focused,
    });
}

/// Forgets cached pictures, retry timers, and screen panels for closed windows.
fn forget_closed_windows(alive: &[WinID], photos: &mut CoverPhotos, screen: &mut dyn CoverScreen) {
    let mut gone = photos
        .windows
        .keys()
        .chain(photos.previous.keys())
        .chain(photos.blank_until.keys())
        .chain(photos.title_epoch.keys())
        .chain(photos.timed_out.iter().filter_map(|subject| match subject {
            CoverSubject::Window(id) => Some(id),
            CoverSubject::Desktop(_) => None,
        }))
        .chain(
            photos
                .failed_until
                .keys()
                .filter_map(|subject| match subject {
                    CoverSubject::Window(id) => Some(id),
                    CoverSubject::Desktop(_) => None,
                }),
        )
        .filter(|id| !alive.contains(id))
        .copied()
        .collect::<Vec<_>>();
    gone.sort_unstable();
    gone.dedup();
    for id in gone {
        photos.forget_window(id);
        screen.forget(Some(id));
    }
}

/// Asks macOS every [`ACCESS_CHECK`] whether the engine may take pictures.
fn check_access(
    photos: &mut CoverPhotos,
    config: &Config,
    config_changed: bool,
    screen: &dyn CoverScreen,
    now: Duration,
) {
    if !cover_enabled(config) {
        photos.access = CaptureAccess::Off;
        photos.checked_at = Some(now);
        return;
    }
    if photos.access == CaptureAccess::Refused && !config_changed {
        return;
    }
    if photos
        .checked_at
        .is_some_and(|checked| now.saturating_sub(checked) < ACCESS_CHECK)
    {
        return;
    }
    photos.checked_at = Some(now);
    photos.access = CaptureEpoch::resolve_access(photos.access, true, config_changed, || {
        screen.may_photograph()
    });
}

/// A picture the cover wants.
struct Want {
    /// Lower comes first.
    priority: u8,
    /// When the kept picture was taken, so the oldest comes first.
    taken: Duration,
    subject: CoverSubject,
    size: IVec2,
    display: CGDirectDisplayID,
    excluding: Vec<WinID>,
    focused: bool,
}

/// The picture the cover needs most. `under_cover`, only that of a window
/// that gained or lost focus since its kept one counts, and none of the
/// given windows, whose resize asks for its own. Without `routine`, a picture
/// that is only getting old does not count.
fn next_picture(
    rows: &[(&Display, &LayoutStrip)],
    env: &RefreshCoverEnv,
    under_cover: Option<&Vec<Entity>>,
    routine: bool,
    now: Duration,
) -> Option<Want> {
    let (windows, photos) = (&env.windows, &*env.photos);
    let mut wanted = Vec::new();
    for (display, strip) in rows {
        let row = strip_windows(strip, windows, &env.config);
        let excluding = row.iter().map(|window| window.id).collect::<Vec<_>>();
        let desktop_subject = CoverSubject::Desktop(display.id());
        let display_size = display.physical_bounds().size();
        if under_cover.is_none()
            && photos
                .failed_until
                .get(&desktop_subject)
                .is_none_or(|until| now >= *until)
        {
            match photos.desktops.get(&display.id()) {
                Some(kept)
                    if kept.size == display_size
                        && excluding.iter().all(|id| kept.excluding.contains(id))
                        && (!routine || now.saturating_sub(kept.taken) < DESKTOP_REFRESH) => {}
                kept => wanted.push(Want {
                    priority: if photos.timed_out.contains(&desktop_subject) {
                        5
                    } else if kept.is_none_or(|kept| kept.size != display_size) {
                        1
                    } else {
                        3
                    },
                    taken: kept.map_or(Duration::ZERO, |kept| kept.taken),
                    subject: desktop_subject,
                    size: display_size,
                    display: display.id(),
                    excluding: excluding.clone(),
                    focused: false,
                }),
            }
        }
        for window in row
            .iter()
            .filter(|window| window.at_rest && !window.is_tab())
            .filter(|window| under_cover.is_none_or(|resizing| !resizing.contains(&window.entity)))
        {
            let subject = CoverSubject::Window(window.id);
            if photos
                .blank_until
                .get(&window.id)
                .is_some_and(|until| now < *until)
                || photos
                    .failed_until
                    .get(&subject)
                    .is_some_and(|until| now < *until)
            {
                continue;
            }
            let focused = windows
                .get(window.entity)
                .is_ok_and(|(.., focused, _, _)| focused);
            let size = window.frame.size();
            let kept = photos.windows.get(&window.id);
            let age = kept.map_or(Duration::MAX, |kept| now.saturating_sub(kept.taken));
            let retitled = kept.is_some_and(|kept| photos.is_retitled(window.id, kept));
            // An app draws its buttons and title for the focus macOS gave
            // it, which can come after the engine asked for it.
            let confirmed = env.history.confirmed() == Some(window.entity);
            let priority = match kept {
                Some(kept) if kept.focused != confirmed && close(kept.size, size) => {
                    if confirmed {
                        1
                    } else {
                        2
                    }
                }
                _ if under_cover.is_some() => continue,
                None => 0,
                Some(kept) if !close(kept.size, size) => 0,
                // Its title changed since, so it shows another tab or
                // document.
                Some(_) if retitled => 1,
                Some(_) if !routine => continue,
                Some(_) if focused && age >= FOCUSED_REFRESH => 2,
                Some(_) if age >= WINDOW_REFRESH => 4,
                Some(_) => continue,
            };
            let priority = if photos.timed_out.contains(&subject) {
                5
            } else {
                priority
            };
            wanted.push(Want {
                priority,
                taken: kept.map_or(Duration::ZERO, |kept| kept.taken),
                subject,
                size,
                display: display.id(),
                excluding: Vec::new(),
                focused: confirmed,
            });
        }
    }
    wanted
        .into_iter()
        .min_by_key(|want| (want.priority, want.taken))
}
