//! Column resizes under the picture cover (miri#509).
//!
//! A resize changes a column's width, and the columns beside it move to make
//! room. Apps take the new size and the new positions on their own time, so
//! live windows overlap, or show the desktop between them, while they
//! change. Under the cover, the real windows take their new frames at once,
//! out of sight, and each window's frame on the cover moves from the
//! window's old frame to its new one on the strip's ease, so the strip moves
//! as one sheet with its gaps kept.
//!
//! A picture never stretches. It stays at its own size from its frame's top
//! left corner: a frame that narrows crops it, and one that widens opens a
//! strip right of it in the colour of the window's surface there. Once the
//! window server shows a widened window at its new size, the engine takes a
//! fresh picture of it, which replaces the old one while the frame still
//! moves. Once the frames land and the windows rest at their new frames, the
//! cover comes down at once, with no fade, over the real windows.
//!
//! A change of `[options].stack_layout` goes the same way: the rows of each
//! stack grow to the column's height or shrink to their share of it, with
//! the window in front of each stack drawn over the rest.

use std::collections::HashMap;
use std::time::Duration;

use bevy::ecs::change_detection::DetectChangesMut as _;
use bevy::ecs::component::Component;
use bevy::ecs::entity::Entity;
use bevy::ecs::hierarchy::ChildOf;
use bevy::ecs::query::{Has, With, Without};
use bevy::ecs::resource::Resource;
use bevy::ecs::system::{Commands, Local, NonSendMut, Query, Res, ResMut, SystemParam};
use bevy::ecs::world::{Mut, Ref};
use bevy::math::{IRect, IVec2};
use bevy::time::Time;
use objc2_core_graphics::CGDirectDisplayID;
use tracing::debug;

use super::{
    ASK_TIMEOUT, Access, Asked, CoverPhotos, CoverScreen, CoverScreenHandle, CoverSlide,
    CoverSubject, CoverSwipe, CoverWindows, LANDED_FRAMES, LANDING_TIMEOUT, LONGEST_SLIDE,
    PATH_STEP, SHOWN_GRACE, SLIVER_TOLERANCE, Shares, ShownStrips, StartedCovers, StripWindow,
    apply_cover_reply, close, column_fronts, cover_enabled, end_guard, has_access,
    is_horizontal_sliver, scene_of, shows, strip_windows,
};
use crate::commands::{FocusSource, focus_with_verification};
use crate::config::Config;
use crate::ecs::drag::DragState;
use crate::ecs::focus::FocusHistory;
use crate::ecs::layout::{LayoutStrip, StackLayoutMorphs};
use crate::ecs::maximize::{MaximizeMorph, RefusingWidth};
use crate::ecs::pacing::ShownFrames;
use crate::ecs::shared_edge::EdgeSlice;
use crate::ecs::slice_photos::Photo;
use crate::ecs::systems::AnimationStep;
use crate::ecs::workspace::spawn_snap_strip_guard;
use crate::ecs::{
    ActiveWorkspaceMarker, Bounds, DockPosition, FocusedMarker, MissionControlActive,
    NativeFullscreenMarker, PlacedUnderCover, Position, RepositionMarker, ResizeMarker,
    ResizeMotion, Scrolling, SpawnCommandsExt as _, Unmanaged, ease,
};
use crate::manager::{Display, Window, WindowManager};
use crate::platform::WinID;

/// One window under a resize's cover: where its picture starts and where it
/// heads, in global points.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Reframe {
    entity: Entity,
    id: WinID,
    from: IRect,
    to: IRect,
}

impl Reframe {
    /// The frame the picture shows `share` of the way along.
    /// Whether the frame gets larger, and no smaller either way.
    fn grows(&self) -> bool {
        let (from, to) = (self.from.size(), self.to.size());
        to != from && to.x >= from.x && to.y >= from.y
    }

    fn at(&self, share: f64) -> IRect {
        #[expect(
            clippy::cast_possible_truncation,
            reason = "screen coordinates and pixel values are bounded within target integer range"
        )]
        let mix = |from: i32, to: i32| {
            (f64::from(from) + (f64::from(to) - f64::from(from)) * share).round() as i32
        };
        IRect {
            min: IVec2::new(
                mix(self.from.min.x, self.to.min.x),
                mix(self.from.min.y, self.to.min.y),
            ),
            max: IVec2::new(
                mix(self.from.max.x, self.to.max.x),
                mix(self.from.max.y, self.to.max.y),
            ),
        }
    }

    /// The continuous size Core Animation presents `share` of the way along
    /// (`bounds.size` interpolates independently of origin).
    fn size_at(&self, share: f64) -> (f64, f64) {
        let mix = |from: i32, to: i32| f64::from(from) + (f64::from(to) - f64::from(from)) * share;
        (
            mix(self.from.width(), self.to.width()),
            mix(self.from.height(), self.to.height()),
        )
    }
}

/// How long a maximize's cover waits at most for the window to take its new
/// frame before its pictures move, in seconds of animation steps. A browser
/// takes 50 to 140 ms to lay out and draw a window several times wider, and
/// the window server shows it a frame or two later.
const OPEN_WAIT: f64 = 0.25;

/// How long a maximize's cover waits at most once the window's app has
/// answered with a narrower frame than asked, in seconds of animation steps.
/// Such an app refuses the width, and the engine undoes the maximize within
/// a few frames, so the pictures never move toward a frame the window will
/// not take.
const REFUSED_WAIT: f64 = 0.8;

/// Where a resize's cover is.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Stage {
    /// The pictures rest while a window that a maximize grows takes its new
    /// frame, for [`OPEN_WAIT`] at the longest: `waited` counts the seconds
    /// so far. The cover then opens onto the window itself, so its frame
    /// never opens onto a fill.
    Waiting { waited: f64 },
    /// The pictures move.
    Moving,
    /// The pictures have landed: when the cover comes down at the latest,
    /// and for how many frames in a row the windows have been in place.
    Landing { deadline: Duration, settled: u8 },
}

/// An accepted fresh picture waiting to replace a window's picture on a
/// [`CoverMorph`] once the morph leaves [`Stage::Waiting`] and the presented
/// frame no longer exceeds `fits`.
#[derive(Clone, Debug)]
struct PendingUnveil {
    entity: Entity,
    id: WinID,
    fits: IVec2,
    photo: Photo,
    /// `Some(focused)` for a same-size background update (focus or pre-morph
    /// title refresh) that must still match `FocusHistory::confirmed()` when
    /// unveiled; `None` for a morph resize or retitle ask.
    require_focus: Option<bool>,
}

/// A resize under the cover, on its strip.
#[derive(Component, Clone, Debug)]
pub struct CoverMorph {
    display: CGDirectDisplayID,
    /// The display's bounds and the strip's viewport when the resize began.
    bounds: IRect,
    viewport: IRect,
    /// The part of the display the cover hides: the visible area, with its
    /// edge padding.
    area: IRect,
    frames: Vec<Reframe>,
    /// Every window whose frame met `area` at any start or turn of the
    /// morph: the window server may still show it there.
    hid: Vec<Entity>,
    /// The size each window's picture on the cover shows it at: where it
    /// rested, until a fresh picture replaces it.
    pictured: Vec<(Entity, IVec2)>,
    /// The size of the picture each window's frame on the cover holds:
    /// `pictured`, or that of a kept picture of the size the frame heads
    /// to that took its place. Only a fresh picture counts in `pictured`,
    /// so the cover still asks for one, while a turn goes by this.
    backed: Vec<(Entity, IVec2)>,
    /// Each window's active fresh-picture ask for its current target size,
    /// paired with that ask's generation. Cleared for a window whenever a
    /// turn changes its target size.
    refresh_ask: Vec<(Entity, IVec2, u32)>,
    /// Fresh pictures accepted for this turn whose presented frame is still
    /// wider than the new picture (for instance after a turn back from a
    /// wider frame) or while a maximize morph still rests in `Stage::Waiting`.
    /// Unveiled as soon as the morph moves and the presented width fits so
    /// neither a resting maximize nor a fill behind an old picture drops early.
    pending_unveil: Vec<PendingUnveil>,
    /// Windows whose installed picture became stale after a title change, so
    /// even a same-size target requests and unveils a fresh picture.
    stale_title: Vec<Entity>,
    /// Where the morph entered the curve, as a share of its time, how long it
    /// has run in animation time, and how long the whole curve lasts.
    entry: f64,
    elapsed: f64,
    duration: f64,
    /// How long the morph has run by the engine's count, for when Core
    /// Animation cannot tell how far it shows.
    counted: f64,
    stage: Stage,
    /// The windows whose frames open onto the windows themselves, not onto
    /// pictures: while [`Stage::Waiting`], the ones waited for.
    open: Vec<WinID>,
    /// The window that each full-height stack turned to, under this cover.
    turned_to: Vec<Entity>,
    /// The snap guard that holds the real windows to their places.
    guard: Option<Entity>,
}

impl CoverMorph {
    /// Adds each window whose frame, before or after, meets the cover's
    /// area to the ones it hid.
    fn note_hidden(&mut self) {
        for frame in &self.frames {
            let meets = |rect: IRect| !rect.intersect(self.area).is_empty();
            if (meets(frame.from) || meets(frame.to)) && !self.hid.contains(&frame.entity) {
                self.hid.push(frame.entity);
            }
        }
    }

    pub(super) fn display(&self) -> CGDirectDisplayID {
        self.display
    }

    pub(super) fn guard(&self) -> Option<Entity> {
        self.guard
    }

    /// Whether window `entity`'s installed picture needs a fresh capture at
    /// `target`: either it became stale on a title change or `target` exceeds
    /// the installed picture's size.
    fn needs_picture(&self, entity: Entity, target: IVec2) -> bool {
        self.stale_title.contains(&entity)
            || self
                .pictured(entity)
                .is_some_and(|size| target.x > size.x || target.y > size.y)
    }

    /// The windows whose picture on the cover is not yet, or not only, the
    /// one their frame ends on: the morph asks for a fresh one itself.
    pub(super) fn awaits_pictures(&self) -> impl Iterator<Item = Entity> + '_ {
        self.frames
            .iter()
            .filter(|frame| {
                self.pictured(frame.entity) != Some(frame.to.size())
                    || self.stale_title.contains(&frame.entity)
            })
            .map(|frame| frame.entity)
    }

    /// Each window whose frame needs a fresh picture on the cover (outgrown
    /// its picture or invalidated by a title change), with its frame, that has
    /// no fresh-picture ask for this target size yet.
    fn outgrown(&self) -> impl Iterator<Item = &Reframe> {
        self.frames.iter().filter(|frame| {
            self.needs_picture(frame.entity, frame.to.size())
                && !self
                    .refresh_ask
                    .iter()
                    .any(|&(entity, size, _)| entity == frame.entity && size == frame.to.size())
        })
    }

    /// The size window `entity`'s picture on the cover shows it at.
    fn pictured(&self, entity: Entity) -> Option<IVec2> {
        self.pictured
            .iter()
            .find(|(pictured, _)| *pictured == entity)
            .map(|(_, size)| *size)
    }

    /// The size of the picture window `entity`'s frame on the cover holds.
    fn backed(&self, entity: Entity) -> Option<IVec2> {
        self.backed
            .iter()
            .find(|(backed, _)| *backed == entity)
            .map(|(_, size)| *size)
    }

    /// Forgets every fresh picture of window `id` the morph asked for or
    /// holds to show: its title changed, so they show another tab or
    /// document, and the morph asks for a picture of the new one.
    pub(super) fn invalidate_title(&mut self, id: WinID) {
        let entities = self
            .frames
            .iter()
            .filter(|frame| frame.id == id)
            .map(|frame| frame.entity)
            .collect::<Vec<_>>();
        for &entity in &entities {
            if !self.stale_title.contains(&entity) {
                self.stale_title.push(entity);
            }
        }
        self.refresh_ask
            .retain(|(entity, ..)| !entities.contains(entity));
        self.pending_unveil.retain(|pending| pending.id != id);
    }

    /// Forgets every fresh picture the morph asked for or holds to show,
    /// as after macOS refused pictures.
    pub(super) fn clear_pending(&mut self) {
        self.refresh_ask.clear();
        self.pending_unveil.clear();
    }

    /// Drops a pending fresh-picture ask whose pre-reload refusal was retired
    /// without latching.
    pub(super) fn retire_ask(&mut self, generation: u32) {
        self.refresh_ask
            .retain(|&(_, _, ask_gen)| ask_gen != generation);
    }

    /// Notes that window `entity`'s frame on the cover holds a picture of
    /// `size` now.
    fn back(&mut self, entity: Entity, size: IVec2) {
        if let Some((_, backed)) = self.backed.iter_mut().find(|(backed, _)| *backed == entity) {
            *backed = size;
        }
    }

    /// How long the morph lasts.
    fn length(&self) -> f64 {
        self.duration * (1.0 - self.entry)
    }

    /// The share of the way the pictures have gone `at` seconds in.
    fn share_at(&self, at: f64) -> f64 {
        if self.duration <= 0.0 {
            return 1.0;
        }
        ease::share(self.entry, self.entry + (at / self.duration).max(0.0))
    }

    /// How far into the morph the pictures show `share` of the way along,
    /// in seconds: the share only grows, so each has one time.
    fn phase_of(&self, share: f64) -> f64 {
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

    /// The share at each [`PATH_STEP`] of the morph, ending on 1.
    fn shares(&self) -> Vec<f64> {
        #[expect(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "bounded non-negative pixel cast"
        )]
        let steps = (self.length() / PATH_STEP).ceil().max(1.0) as usize;
        let mut shares = (0..steps)
            .map(|step| {
                #[expect(clippy::cast_precision_loss, reason = "screen coordinates and counts fit well within floating-point precision")]
                let at = step as f64 * PATH_STEP;
                self.share_at(at)
            })
            .collect::<Vec<_>>();
        shares.push(1.0);
        shares
    }

    /// The share of the way the pictures show now, and how fast it grows,
    /// per second. Pictures that wait for a window rest where they started.
    fn progress(&self) -> (f64, f64) {
        match self.stage {
            Stage::Waiting { .. } => (0.0, 0.0),
            Stage::Landing { .. } => (1.0, 0.0),
            Stage::Moving if self.elapsed >= self.length() => (1.0, 0.0),
            Stage::Moving => (
                self.share_at(self.elapsed),
                ease::Curve::Spring.share_rate(self.entry, self.elapsed, self.duration),
            ),
        }
    }

    fn sent(&self) -> Vec<(WinID, IRect, IRect)> {
        self.frames
            .iter()
            .map(|frame| (frame.id, frame.from, frame.to))
            .collect()
    }
}

/// A strip whose windows rested at the end of the last pass: its origin, and
/// each tiled window's frame from that origin.
#[derive(Debug)]
struct Resting {
    origin: IVec2,
    frames: Vec<(Entity, IRect)>,
}

/// The strips that rested at the end of the last pass, so a resize can tell
/// where its windows showed before it.
#[derive(Resource, Debug, Default)]
pub(crate) struct RestingStrips(HashMap<Entity, Resting>);

type RestStrips<'w, 's> = Query<
    'w,
    's,
    (Entity, &'static LayoutStrip, &'static Position),
    (
        With<LayoutStrip>,
        Without<Window>,
        Without<RepositionMarker>,
        Without<Scrolling>,
        Without<CoverSlide>,
        Without<CoverSwipe>,
        Without<CoverMorph>,
    ),
>;

/// Remembers each strip whose windows rest, after the pass wrote them.
pub(super) fn remember_resting(
    strips: RestStrips,
    windows: CoverWindows,
    config: Res<Config>,
    mut resting: ResMut<RestingStrips>,
) {
    if !cover_enabled(&config) {
        resting.0.clear();
        return;
    }
    resting.0 = strips
        .iter()
        .filter_map(|(entity, strip, position)| {
            let row = strip_windows(strip, &windows, &config);
            row.iter().all(|window| window.at_rest).then(|| {
                let frames = row
                    .iter()
                    .map(|window| (window.entity, window.frame))
                    .collect();
                (
                    entity,
                    Resting {
                        origin: position.0,
                        frames,
                    },
                )
            })
        })
        .collect();
}

/// A focus move from one window of a full-height stack to another, on its
/// strip until [`focus_stack_turns`] makes it. The pictures of the stack turn
/// like a strip of rows, one display height apart, as a focus move between
/// columns slides the columns.
#[derive(Component, Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct StackTurn {
    pub(crate) from: Entity,
    pub(crate) to: Entity,
}

/// Makes the focus move of each [`StackTurn`], once the cover over it is up
/// or was skipped: a window raised before then would show at once.
pub(super) fn focus_stack_turns(turns: Query<(Entity, &StackTurn)>, mut commands: Commands) {
    for (strip, &StackTurn { from, to }) in &turns {
        commands.entity(strip).remove::<StackTurn>();
        focus_with_verification(to, Some(from), None, FocusSource::Command, &mut commands);
        commands.reshuffle_around(to);
    }
}

/// Drops each [`StackTurn`] whose window lost focus since the key that asked
/// for it, or whose windows no longer share a stack: a newer choice stands.
pub(super) fn drop_stale_stack_turns(
    turns: Query<(Entity, &LayoutStrip, &StackTurn)>,
    focused: Query<(), With<FocusedMarker>>,
    mut commands: Commands,
) {
    for (entity, strip, turn) in &turns {
        let column = |window| strip.index_of(window).ok();
        let stands = focused.contains(turn.from)
            && column(turn.from).is_some()
            && column(turn.from) == column(turn.to);
        if !stands {
            debug!("a turn of a stack in strip {entity} is stale");
            commands.entity(entity).remove::<StackTurn>();
        }
    }
}

/// The window each full-height stack of `strip` shows in front under its
/// cover: those the stacks turned to `before`, which keep their rows while
/// something else moves. A stack that turned goes on to the window `turn`
/// turns it to now, or else to the one that has `focus`, however it got it.
fn turned_stacks(
    strip: &LayoutStrip,
    before: &[Entity],
    turn: Option<&StackTurn>,
    focus: Option<Entity>,
) -> Vec<Entity> {
    let column = |window| strip.index_of(window).ok();
    let turned = |window: &Entity| before.iter().any(|&front| column(front) == column(*window));
    let now = turn.map(|turn| turn.to).or_else(|| focus.filter(turned));
    before
        .iter()
        .copied()
        .filter(|&front| now.is_none_or(|now| column(front) != column(now)))
        .chain(now)
        .collect()
}

/// How far below its place each window of `front`'s stack in `strip` shows
/// while the stack turns to `front`, with its rows `step` apart. Empty
/// without a `front`.
fn stack_rows(strip: &LayoutStrip, front: Option<Entity>, step: i32) -> Vec<(Entity, i32)> {
    let Some((front, column)) = front.and_then(|front| {
        let index = strip.index_of(front).ok()?;
        Some((front, strip.get(index).ok()?))
    }) else {
        return Vec::new();
    };
    let mates = column.window_iter().collect::<Vec<_>>();
    let row_of = |entity| {
        mates
            .iter()
            .position(|&mate| mate == entity)
            .and_then(|row| i32::try_from(row).ok())
            .unwrap_or_default()
    };
    mates
        .iter()
        .map(|&mate| (mate, (row_of(mate) - row_of(front)) * step))
        .collect()
}

/// Whether the window server shows `front` before every other window of its
/// column in `strip`.
fn shows_in_front(
    front: Entity,
    strip: &LayoutStrip,
    windows: &CoverWindows,
    window_manager: &WindowManager,
) -> bool {
    let Some(order) = window_manager.windows_on_screen() else {
        return true;
    };
    let depth = |entity: Entity| {
        let id = windows.get(entity).ok()?.0.id();
        order.iter().position(|&shown| shown == id)
    };
    let Some(own) = depth(front) else {
        return false;
    };
    stack_rows(strip, Some(front), 1)
        .into_iter()
        .filter(|&(mate, _)| mate != front)
        .all(|(mate, _)| depth(mate).is_none_or(|mate| own < mate))
}

type MorphStrips<'w, 's> = Query<
    'w,
    's,
    (
        Entity,
        &'static LayoutStrip,
        &'static mut Position,
        Option<Ref<'static, RepositionMarker>>,
        Option<&'static mut CoverMorph>,
        &'static ChildOf,
        Has<ActiveWorkspaceMarker>,
        Has<Scrolling>,
        Has<NativeFullscreenMarker>,
        Has<CoverSlide>,
        Has<CoverSwipe>,
        Option<&'static MaximizeMorph>,
        Option<&'static StackTurn>,
    ),
    (With<LayoutStrip>, Without<Window>),
>;

/// Where the picture of each window of the strip heads, in global points,
/// with the strip's origin at its target.
fn headings(ctx: &MorphStripCtx<'_>) -> Vec<(Entity, WinID, IRect)> {
    ctx.row
        .iter()
        .map(|window| {
            let to = IRect::from_corners(
                window.heading.min + ctx.target,
                window.heading.max + ctx.target,
            );
            let to = in_row(to, window.entity, &ctx.rows_after);
            (window.entity, window.id, to)
        })
        .collect()
}

/// Gives the real windows of a resized strip their new frames at once,
/// under the cover: the strip takes its target, each resizing window its
/// new size, and a fresh snap guard keeps the layout from easing them
/// there: the one before may have timed out.
fn snap(
    strip: Entity,
    position: &mut Mut<Position>,
    target: IVec2,
    row: &[StripWindow],
    guard: Option<Entity>,
    commands: &mut Commands,
) -> Entity {
    end_guard(guard, commands);
    position.0 = target;
    // Every window of the strip takes its place again, from the new origin.
    position.set_changed();
    // The pictures ease, so the real windows take no ease of their own.
    commands
        .entity(strip)
        .remove::<(RepositionMarker, ResizeMotion)>();
    for window in row {
        let Ok(mut entity_commands) = commands.get_entity(window.entity) else {
            continue;
        };
        // The layout places every window again from the new origin, so a
        // move asked for before, such as the resize's own, is spent.
        entity_commands.try_remove::<(RepositionMarker, ResizeMotion)>();
        // The cover hides how the window gets to its frame.
        entity_commands.try_insert(PlacedUnderCover);
        if let Some(size) = window.resize_to() {
            entity_commands
                .try_insert(Bounds(size))
                .try_remove::<ResizeMarker>();
        }
    }
    spawn_snap_strip_guard(strip, commands)
}

#[derive(SystemParam)]
pub(super) struct CoverResizeEnv<'w, 's> {
    shown_strips: ShownStrips<'w, 's>,
    windows: CoverWindows<'w, 's>,
    resizes: Query<'w, 's, (), With<ResizeMarker>>,
    floating: Query<'w, 's, (&'static Window, &'static Unmanaged)>,
    photos: ResMut<'w, CoverPhotos>,
    resting: Res<'w, RestingStrips>,
    drag: Option<Res<'w, DragState>>,
    window_manager: Res<'w, WindowManager>,
    config: Res<'w, Config>,
    time: Res<'w, Time>,
    step: Res<'w, AnimationStep>,
    mission_control: Res<'w, MissionControlActive>,
    history: Res<'w, FocusHistory>,
    stack_morphs: Option<Res<'w, StackLayoutMorphs>>,
    started: ResMut<'w, StartedCovers>,
}

impl CoverResizeEnv<'_, '_> {
    fn is_dragging(&self) -> bool {
        self.drag
            .as_ref()
            .is_some_and(|drag| drag.held_window().is_some())
    }

    /// Heads each window of `row` that a stack layout change resizes to its
    /// whole new size. Returns whether there is any.
    fn head_stack_layout(&self, row: &mut [StripWindow]) -> bool {
        let Some(morphs) = self.stack_morphs.as_deref() else {
            return false;
        };
        let mut any = false;
        for window in row {
            if window.resize.is_some() && morphs.eases(window.entity) {
                window.head_to_full_size();
                any = true;
            }
        }
        any
    }
}

struct MorphStripCtx<'a> {
    entity: Entity,
    display: &'a Display,
    dock: Option<&'a DockPosition>,
    viewport: IRect,
    target: IVec2,
    row: Vec<StripWindow>,
    maximize_target: Option<Entity>,
    /// Whether the change may move windows up or down, or change heights: a
    /// maximize or a stack layout change does.
    turns_rows: bool,
    /// How long the pictures take to get there, in seconds.
    duration: f64,
    /// The window each full-height stack turns to, or turned to under the
    /// cover that is up, how far below its place each window of the stack
    /// that turns now shows before, and each window of every such stack
    /// after, as [`stack_rows`] gives it.
    turned_to: Vec<Entity>,
    rows_before: Vec<(Entity, i32)>,
    rows_after: Vec<(Entity, i32)>,
    /// The window in front of each column.
    fronts: Vec<Entity>,
    shown_here: bool,
    scrolling: bool,
    blocked_start: Option<&'static str>,
}

/// `frame` of window `entity`, as far down as `rows` puts it.
fn in_row(frame: IRect, entity: Entity, rows: &[(Entity, i32)]) -> IRect {
    let below = rows
        .iter()
        .find(|(mate, _)| *mate == entity)
        .map_or(0, |&(_, below)| below);
    let by = IVec2::new(0, below);
    IRect::from_corners(frame.min + by, frame.max + by)
}

fn turn_active_morph(
    ctx: &MorphStripCtx<'_>,
    morph: &mut CoverMorph,
    position: &mut Mut<Position>,
    prev_frames: &[Reframe],
    heading: &[(Entity, WinID, IRect)],
    env: &mut CoverResizeEnv,
    (screen, commands): (&mut dyn CoverScreen, &mut Commands),
) {
    // New frames while covered, such as another resize, maximize,
    // or focus move: the pictures turn there from where they show,
    // at the speed they have, and the real windows go at once.
    let (share, rate) = morph.progress();
    let at_rest = morph.stage != Stage::Moving || morph.elapsed >= morph.length();
    // A stack that turns for the first time under this cover starts from its
    // rows, as it does under a cover of its own.
    let starts = !ctx
        .rows_before
        .iter()
        .any(|(mate, _)| morph.turned_to.contains(mate));
    let shown = prev_frames
        .iter()
        .map(|frame| {
            let shown = frame.at(share);
            if starts {
                in_row(shown, frame.entity, &ctx.rows_before)
            } else {
                shown
            }
        })
        .collect::<Vec<_>>();
    let duration = ctx.duration;
    let entry = turn_entry(prev_frames, &shown, heading, rate, duration);
    // Drop any pending fresh-picture ask (and any reply that
    // arrived in this frame's Focus pass) whose window changed
    // its target size on this turn.
    morph
        .refresh_ask
        .retain(|&(win_entity, ask_size, generation)| {
            let unchanged = heading
                .iter()
                .find(|&&(e, _, _)| e == win_entity)
                .is_some_and(|&(_, _, to)| to.size() == ask_size);
            if !unchanged {
                env.photos
                    .morph_asked
                    .retain(|asked| asked.generation != generation);
                env.photos
                    .morph_replies
                    .retain(|reply| reply.generation != generation);
            }
            unchanged
        });
    morph.pending_unveil.retain(|pending| {
        heading
            .iter()
            .find(|&&(e, _, _)| e == pending.entity)
            .is_some_and(|&(_, _, to)| to.size() == pending.fits)
    });
    // Drop any in-flight background or morph capture for windows
    // whose size is changing on this turn, so a capture taken at
    // the old size cannot land after `snap` resizes the window.
    for (frame, &(.., to)) in prev_frames.iter().zip(heading) {
        if frame.to.size() != to.size() {
            env.photos.supersede(CoverSubject::Window(frame.id));
        }
    }
    morph.frames = heading
        .iter()
        .zip(shown)
        .map(|(&(entity, id, to), from)| Reframe {
            entity,
            id,
            from,
            to,
        })
        .collect();
    morph.note_hidden();
    // The frames head elsewhere, onto pictures. Pictures at rest wait for a
    // window that a maximize grows, as a new cover does: its app may refuse
    // the width. Pictures on the move keep their speed instead.
    let now = env.time.elapsed();
    morph.open = if at_rest {
        morph_open_windows(ctx.maximize_target, morph, &env.photos, now)
    } else {
        Vec::new()
    };
    morph.turned_to.clone_from(&ctx.turned_to);
    morph.entry = entry;
    morph.elapsed = 0.0;
    morph.counted = 0.0;
    morph.duration = duration;
    morph.stage = if morph.frames.iter().all(|frame| frame.from == frame.to) {
        Stage::Landing {
            deadline: now + LANDING_TIMEOUT,
            settled: 0,
        }
    } else if morph.open.is_empty() {
        Stage::Moving
    } else {
        Stage::Waiting { waited: 0.0 }
    };
    let guard = morph.guard.take();
    morph.guard = Some(snap(
        ctx.entity, position, ctx.target, &ctx.row, guard, commands,
    ));
    if morph.open.is_empty() {
        launch(morph, screen, &env.photos, now, &[]);
    }
    debug!("cover over resized strip {} turned", ctx.entity);
}

fn active_morph_end_reason(
    ctx: &MorphStripCtx<'_>,
    morph: &CoverMorph,
    env: &CoverResizeEnv,
    prev_frames: &[Reframe],
    heading: &[(Entity, WinID, IRect)],
) -> Option<&'static str> {
    let maximize_morph = ctx.maximize_target.is_some();
    let same_windows = ctx.row.len() == morph.frames.len()
        && if maximize_morph {
            ctx.row.iter().all(|window| {
                morph
                    .frames
                    .iter()
                    .any(|frame| frame.entity == window.entity)
            })
        } else {
            ctx.row
                .iter()
                .zip(&morph.frames)
                .all(|(window, frame)| window.entity == frame.entity)
        };
    if !cover_enabled(&env.config) {
        Some("switched off")
    } else if !has_access(&env.photos) {
        Some("capture access lost")
    } else if !ctx.shown_here {
        Some("strip not shown")
    } else if ctx.display.id() != morph.display
        || ctx.display.bounds() != morph.bounds
        || ctx.viewport != morph.viewport
    {
        Some("display or viewport changed")
    } else if ctx.scrolling {
        Some("scroll")
    } else if env.is_dragging() {
        Some("drag")
    } else if env.mission_control.0 {
        Some("Mission Control")
    } else if !same_windows || prev_frames.len() != heading.len() {
        Some("windows changed")
    } else if ctx.row.iter().any(StripWindow::is_tab) {
        Some("tabbed windows")
    } else if !ctx.turns_rows && ctx.row.iter().any(StripWindow::turns_height) {
        Some("height changes")
    } else if ctx.row.iter().any(StripWindow::asks_refused_width) {
        Some("a width the window refused before")
    } else if !ctx.turns_rows
        && heading
            .iter()
            .zip(prev_frames)
            .any(|((.., to), frame)| !same_rows(*to, frame.to))
    {
        Some("a window moves up or down")
    } else {
        None
    }
}

fn update_active_morph(
    ctx: &MorphStripCtx<'_>,
    morph: &mut CoverMorph,
    position: &mut Mut<Position>,
    env: &mut CoverResizeEnv,
    screen: &mut dyn CoverScreen,
    commands: &mut Commands,
) {
    if morph.stage == Stage::Moving {
        morph.counted += env.step.secs();
        // Core Animation runs on while the engine stalls, so the
        // morph's clock is where the screen shows it.
        morph.elapsed = match screen.morph_share(morph.display) {
            Some(share) if morph.counted < morph.length() + SHOWN_GRACE => {
                if share >= 1.0 {
                    morph.length()
                } else {
                    morph.phase_of(share)
                }
            }
            _ => morph.counted,
        };
    }
    let heading = headings(ctx);
    let prev_frames = heading
        .iter()
        .filter_map(|&(win_entity, ..)| {
            morph
                .frames
                .iter()
                .find(|frame| frame.entity == win_entity)
                .copied()
        })
        .collect::<Vec<_>>();
    if let Some(reason) = active_morph_end_reason(ctx, morph, env, &prev_frames, &heading) {
        // The real windows are where the layout put them already, or
        // ease on from there.
        debug!(
            "cover over resized strip {} ended early: {reason}",
            ctx.entity
        );
        for &(_, _, generation) in &morph.refresh_ask {
            env.photos
                .morph_asked
                .retain(|asked| asked.generation != generation);
            env.photos
                .morph_replies
                .retain(|reply| reply.generation != generation);
        }
        end_guard(morph.guard.take(), commands);
        if !env.started.0.contains(&morph.display) {
            screen.hide(morph.display);
        }
        commands.entity(ctx.entity).remove::<CoverMorph>();
        return;
    }
    if heading
        .iter()
        .zip(&prev_frames)
        .any(|((.., to), frame)| *to != frame.to)
    {
        turn_active_morph(
            ctx,
            morph,
            position,
            &prev_frames,
            &heading,
            env,
            (screen, commands),
        );
        return;
    }
    if morph.stage == Stage::Moving && morph.elapsed >= morph.length() {
        debug!("cover over resized strip {} landed", ctx.entity);
        morph.stage = Stage::Landing {
            deadline: env.time.elapsed() + LANDING_TIMEOUT,
            settled: 0,
        };
    }
}

struct PreparedMorph {
    frames: Vec<Reframe>,
    matched_rest: Vec<IRect>,
    rest_origin: IVec2,
}

fn prepare_new_morph_frames(
    ctx: &MorphStripCtx<'_>,
    env: &CoverResizeEnv,
) -> Result<PreparedMorph, Option<&'static str>> {
    let maximize_morph = ctx.maximize_target.is_some();
    if !cover_enabled(&env.config) {
        return Err(Some("switched off"));
    }
    if !has_access(&env.photos) {
        return Err(Some("capture access lost"));
    }
    if !ctx.shown_here {
        return Err(Some("strip not shown"));
    }
    if let Some(reason) = ctx.blocked_start {
        return Err(Some(reason));
    }
    if env.is_dragging() {
        return Err(Some("drag"));
    }
    if env.mission_control.0 {
        return Err(Some("Mission Control"));
    }
    if !ctx.turns_rows && ctx.row.iter().any(StripWindow::turns_height) {
        return Err(Some("height changes"));
    }
    if ctx.row.iter().any(StripWindow::asks_refused_width) {
        return Err(Some("a width the window refused before"));
    }
    let Some(rest) = env.resting.0.get(&ctx.entity) else {
        return Err(Some("it did not rest"));
    };
    let same_windows = rest.frames.len() == ctx.row.len()
        && if maximize_morph {
            ctx.row.iter().all(|window| {
                rest.frames
                    .iter()
                    .any(|(rested, _)| *rested == window.entity)
            })
        } else {
            rest.frames
                .iter()
                .zip(&ctx.row)
                .all(|((rested, _), window)| *rested == window.entity)
        };
    let matched_rest = ctx
        .row
        .iter()
        .filter_map(|window| {
            rest.frames
                .iter()
                .find(|(rested, _)| *rested == window.entity)
                .map(|(_, frame)| *frame)
        })
        .collect::<Vec<_>>();
    if !same_windows || matched_rest.len() != ctx.row.len() {
        return Err(Some("windows changed"));
    }
    let heading = headings(ctx);
    let frames = heading
        .iter()
        .zip(&matched_rest)
        .map(|(&(entity, id, to), frame)| Reframe {
            entity,
            id,
            from: in_row(
                IRect::from_corners(frame.min + rest.origin, frame.max + rest.origin),
                entity,
                &ctx.rows_before,
            ),
            to,
        })
        .collect::<Vec<_>>();
    if frames.iter().all(|frame| frame.from == frame.to) {
        return Err(None);
    }
    if !ctx.turns_rows && frames.iter().any(|frame| !same_rows(frame.from, frame.to)) {
        return Err(Some("a window moves up or down"));
    }
    Ok(PreparedMorph {
        frames,
        matched_rest,
        rest_origin: rest.origin,
    })
}

fn start_new_morph(
    ctx: &MorphStripCtx<'_>,
    position: &mut Mut<Position>,
    env: &mut CoverResizeEnv,
    screen: &mut dyn CoverScreen,
    commands: &mut Commands,
) {
    let PreparedMorph {
        frames,
        matched_rest,
        rest_origin,
    } = match prepare_new_morph_frames(ctx, env) {
        Ok(prepared) => prepared,
        Err(Some(reason)) => {
            debug!("cover skipped over resized strip {}: {reason}", ctx.entity);
            return;
        }
        Err(None) => return,
    };
    // The pictures show where the windows rested.
    let before = ctx
        .row
        .iter()
        .zip(&matched_rest)
        .map(|(window, frame)| StripWindow {
            id: window.id,
            entity: window.entity,
            frame: in_row(*frame, window.entity, &ctx.rows_before),
            heading: window.heading,
            size: window.size,
            resize: window.resize,
            limits: window.limits,
            at_rest: true,
            shares: window.shares,
            focused: window.focused,
        })
        .collect();
    let scene = match scene_of(
        before,
        &ctx.fronts,
        ctx.display,
        ctx.display.visible_bounds(ctx.dock),
        rest_origin,
        &env.floating,
        &env.photos,
    ) {
        Ok(scene) => scene,
        Err(reason) => {
            debug!("cover skipped over resized strip {}: {reason}", ctx.entity);
            return;
        }
    };
    let shown = scene.pictures.len();
    let area = scene.viewport;
    screen.show(&scene);
    env.started.0.push(ctx.display.id());
    // Supersede any in-flight background capture for windows whose size
    // changes here, so an old-size ask cannot capture the snapped window.
    for frame in &frames {
        if frame.to.size() != frame.from.size() {
            env.photos.supersede(CoverSubject::Window(frame.id));
        }
    }
    let duration = ctx.duration;
    let pictured = frames
        .iter()
        .map(|frame| (frame.entity, frame.from.size()))
        .collect::<Vec<_>>();
    let mut morph = CoverMorph {
        display: ctx.display.id(),
        bounds: ctx.display.bounds(),
        viewport: ctx.viewport,
        area,
        frames,
        hid: Vec::new(),
        backed: pictured.clone(),
        pictured,
        refresh_ask: Vec::new(),
        pending_unveil: Vec::new(),
        stale_title: Vec::new(),
        entry: 0.0,
        elapsed: 0.0,
        duration,
        counted: 0.0,
        stage: Stage::Moving,
        open: Vec::new(),
        turned_to: ctx.turned_to.clone(),
        guard: None,
    };
    morph.note_hidden();
    morph.guard = Some(snap(
        ctx.entity, position, ctx.target, &ctx.row, None, commands,
    ));
    let now = env.time.elapsed();
    morph.open = morph_open_windows(ctx.maximize_target, &morph, &env.photos, now);
    if morph.open.is_empty() {
        launch(&mut morph, screen, &env.photos, now, &[]);
    } else {
        morph.stage = Stage::Waiting { waited: 0.0 };
    }
    debug!("cover over resized strip {}: {shown} pictures", ctx.entity);
    commands.entity(ctx.entity).insert(morph);
}

/// A window that a maximize grows has no picture of its new layout
/// unless it was this size before. Its old picture would open onto a
/// fill, so the pictures rest until the window has its new frame,
/// and the frame then opens onto the window itself.
fn morph_open_windows(
    maximize_target: Option<Entity>,
    morph: &CoverMorph,
    photos: &CoverPhotos,
    now: Duration,
) -> Vec<WinID> {
    let Some(target_entity) = maximize_target else {
        return Vec::new();
    };
    morph
        .frames
        .iter()
        .filter(|frame| frame.entity == target_entity && frame.grows())
        .filter(|frame| {
            photos
                .heading(frame.id, frame.to.size(), true, now)
                .is_none()
        })
        .map(|frame| frame.id)
        .collect()
}

/// Starts a cover for each eligible resize, turns a covered resize that
/// gets new frames, and ends one the cover can no longer show.
pub(super) fn cover_resizes(
    mut strips: MorphStrips,
    displays: Query<(&Display, Option<&DockPosition>)>,
    mut env: CoverResizeEnv,
    screen: Option<NonSendMut<CoverScreenHandle>>,
    mut commands: Commands,
) {
    env.started.0.clear();
    let Some(mut screen) = screen else {
        for (entity, ..) in &strips {
            commands.entity(entity).remove::<MaximizeMorph>();
        }
        return;
    };
    for (
        entity,
        strip,
        mut position,
        marker,
        morph,
        child,
        active,
        scrolling,
        fullscreen,
        sliding,
        swiping,
        maximize_morph,
        stack_turn,
    ) in &mut strips
    {
        let maximize_target = maximize_morph.map(|morph| morph.0);
        if maximize_target.is_some() {
            commands.entity(entity).remove::<MaximizeMorph>();
        }
        let idle = morph.is_none() && maximize_target.is_none() && stack_turn.is_none();
        if idle && (env.resizes.is_empty() || !cover_enabled(&env.config)) {
            continue;
        }
        let mut row = strip_windows(strip, &env.windows, &env.config);
        if idle && row.iter().all(|window| window.resize.is_none()) {
            continue;
        }
        let Ok((display, dock)) = displays.get(child.parent()) else {
            continue;
        };
        let turns_layout = env.head_stack_layout(&mut row);
        let before = morph.as_ref().map_or(&[][..], |morph| &morph.turned_to);
        let turned_to = if turns_layout {
            Vec::new()
        } else {
            let focus = row.iter().find(|window| window.focused);
            turned_stacks(strip, before, stack_turn, focus.map(|window| window.entity))
        };
        let turns_rows = turns_layout || maximize_target.is_some() || turned_to != before;
        let row_step = display.visible_bounds(dock).height();
        let duration = if turns_layout {
            ease::layout_duration(&env.config).min(LONGEST_SLIDE)
        } else {
            ease::duration(&env.config)
        };
        let fronts = column_fronts(strip, &env.history);
        let target = marker.as_ref().map_or(position.0, |marker| marker.0);
        let viewport = display.actual_display_bounds(dock, &env.config);
        let shown_here =
            active || shows(&env.window_manager, display.id(), &env.shown_strips, entity);
        let blocked_start = if sliding || swiping || scrolling {
            Some("strip moves")
        } else if fullscreen {
            Some("fullscreen")
        } else {
            None
        };
        let ctx = MorphStripCtx {
            entity,
            display,
            dock,
            viewport,
            target,
            row,
            maximize_target,
            turns_rows,
            duration,
            rows_before: stack_rows(strip, stack_turn.map(|turn| turn.from), row_step),
            rows_after: turned_to
                .iter()
                .flat_map(|&to| stack_rows(strip, Some(to), row_step))
                .collect(),
            turned_to,
            fronts,
            shown_here,
            scrolling,
            blocked_start,
        };
        if let Some(mut morph) = morph {
            update_active_morph(
                &ctx,
                &mut morph,
                &mut position,
                &mut env,
                &mut *screen.0,
                &mut commands,
            );
        } else {
            start_new_morph(&ctx, &mut position, &mut env, &mut *screen.0, &mut commands);
        }
    }
}

/// Starts the pictures of `morph` moving. The frame of each window of `open`
/// opens onto the window itself. A window that returns to a size it had
/// before, as a maximized window that is restored does, shows its picture
/// at that size from the start, in the morph's own transaction. A window
/// that grows still gets a fresh picture once it shows its new frame, which
/// takes that one's place unseen.
fn launch(
    morph: &mut CoverMorph,
    screen: &mut dyn CoverScreen,
    photos: &CoverPhotos,
    now: Duration,
    open: &[WinID],
) {
    for id in open {
        screen.open(morph.display, *id);
    }
    head_pictures(morph, screen, photos, now, open);
    screen.morph(morph.display, &morph.sent(), &morph.shares(), PATH_STEP);
}

/// Gives the next morph of `morph`'s cover the picture each window of it
/// had at the size its frame heads to, if one is kept, but for the windows
/// of `open`. A turn sends a morph of its own, which shows only the
/// pictures given for it, so it gives them again.
fn head_pictures(
    morph: &mut CoverMorph,
    screen: &mut dyn CoverScreen,
    photos: &CoverPhotos,
    now: Duration,
    open: &[WinID],
) {
    for frame in morph.frames.clone() {
        // The frame holds a picture of the window at `backed`, whatever the
        // frame does on the way: a frame that heads to another size shows
        // the window as it was at that size, even when a turn only moves
        // it, as a focus key does once a restore has its size.
        let Some(backed) = morph.backed(frame.entity) else {
            continue;
        };
        let to = frame.to.size();
        // Laid over a larger picture, rather than in its place, it is kept
        // for less time: see `CoverPhotos::heading`.
        let replaces = to.x >= backed.x && to.y >= backed.y;
        if !close(to, backed)
            && !open.contains(&frame.id)
            && let Some(photo) = photos.heading(frame.id, to, replaces, now)
            && screen.head_picture(morph.display, frame.id, to, photo)
        {
            if replaces {
                morph.back(frame.entity, to);
                morph.stale_title.retain(|&stale| stale != frame.entity);
            }
            debug!(
                "cover over a resize shows window {} as it was at {}",
                frame.id,
                frame.to.size()
            );
        }
    }
}

/// Whether the window server shows the window of `frame` at the frame the
/// layout committed for it, of the size the morph heads to, with no write
/// to it on its way.
fn shows_new_frame(
    frame: &Reframe,
    frames: &Query<(&Window, &Position, &Bounds)>,
    shown_frames: Option<&ShownFrames>,
) -> bool {
    let Ok((window, position, bounds)) = frames.get(frame.entity) else {
        return false;
    };
    let cell = IRect::from_corners(position.0, position.0 + bounds.0);
    let committed = window.margins().shown(cell);
    if window.write_pending() || !close(committed.size(), frame.to.size()) {
        return false;
    }
    shown_frames.is_none_or(|shown| {
        shown.watch_morph(&[frame.id]).iter().any(|(id, shown)| {
            *id == frame.id && close(shown.min, committed.min) && close(shown.max, committed.max)
        })
    })
}

#[derive(SystemParam)]
pub(super) struct WaitingMorphEnv<'w, 's> {
    frames: Query<'w, 's, (&'static Window, &'static Position, &'static Bounds)>,
    refusing: Query<'w, 's, (), With<RefusingWidth>>,
    shown_frames: Option<Res<'w, ShownFrames>>,
    photos: Res<'w, CoverPhotos>,
    time: Res<'w, Time>,
    step: Res<'w, AnimationStep>,
}

/// Starts each waiting morph once the windows it waits for show their new
/// frames, with their frames open onto them. One that has waited
/// [`OPEN_WAIT`] starts as any other resize does, onto pictures and a fill.
pub(super) fn start_waiting_morphs(
    mut morphs: Query<&mut CoverMorph>,
    env: WaitingMorphEnv,
    screen: Option<NonSendMut<CoverScreenHandle>>,
) {
    let Some(mut screen) = screen else {
        return;
    };
    let now = env.time.elapsed();
    for mut morph in &mut morphs {
        let Stage::Waiting { waited } = morph.stage else {
            continue;
        };
        // Counted in animation steps, as the morph's own clock is: the
        // engine's time can leap after a pause.
        let waited = waited + env.step.secs();
        let ready = morph
            .frames
            .iter()
            .filter(|frame| morph.open.contains(&frame.id))
            .all(|frame| shows_new_frame(frame, &env.frames, env.shown_frames.as_deref()));
        // An app that answered with a narrower frame refuses the width: the
        // pictures rest on while the engine undoes the maximize.
        let refused = !ready
            && morph
                .frames
                .iter()
                .filter(|frame| morph.open.contains(&frame.id))
                .any(|frame| env.refusing.contains(frame.entity));
        let limit = if refused { REFUSED_WAIT } else { OPEN_WAIT };
        if !ready && waited < limit {
            morph.stage = Stage::Waiting { waited };
            continue;
        }
        if ready {
            debug!(
                "cover over a maximize opens onto the window after {:.0} ms",
                waited * 1000.0
            );
        } else {
            debug!("cover over a maximize waited its limit for the window");
            morph.open.clear();
        }
        let open = morph.open.clone();
        launch(&mut morph, &mut *screen.0, &env.photos, now, &open);
        morph.counted = 0.0;
        morph.elapsed = 0.0;
        morph.stage = Stage::Moving;
    }
}

/// Whether two frames of a window span the same rows: a resize under the
/// cover moves windows only sideways.
fn same_rows(a: IRect, b: IRect) -> bool {
    a.min.y == b.min.y && a.max.y == b.max.y
}

/// Where a turn enters the curve: the edge that has furthest to go keeps
/// the speed it had, so the turn does not jolt.
fn turn_entry(
    before: &[Reframe],
    shown: &[IRect],
    heading: &[(Entity, WinID, IRect)],
    rate: f64,
    duration: f64,
) -> f64 {
    let edges = before
        .iter()
        .zip(shown)
        .zip(heading)
        .flat_map(|((frame, shown), (.., to))| {
            [
                (frame.from.min.x, frame.to.min.x, shown.min.x, to.min.x),
                (frame.from.max.x, frame.to.max.x, shown.max.x, to.max.x),
                (frame.from.min.y, frame.to.min.y, shown.min.y, to.min.y),
                (frame.from.max.y, frame.to.max.y, shown.max.y, to.max.y),
            ]
        });
    let Some((from, old_to, now, to)) = edges.max_by_key(|(_, _, now, to)| (to - now).abs()) else {
        return 0.0;
    };
    let speed = f64::from(old_to - from) * rate;
    ease::entry_for_speed(speed, f64::from(to - now), duration)
}

/// Target frame and classification for a window watched under a landing cover.
struct CommittedTarget {
    id: WinID,
    want: IRect,
    tucked: bool,
    is_sliver: bool,
}

fn committed_targets(
    row: &[StripWindow],
    frames: &Query<(&Window, &Position, &Bounds, Has<EdgeSlice>)>,
    area: IRect,
    hid: &[Entity],
    sliver: i32,
) -> Vec<CommittedTarget> {
    row.iter()
        .filter_map(|window| {
            let (found, position, bounds, tucked) = frames.get(window.entity).ok()?;
            let cell = IRect::from_corners(position.0, position.0 + bounds.0);
            let want = found.margins().shown(cell);
            let is_sliver = !tucked && is_horizontal_sliver(want, area, sliver);
            let visible = !tucked && !is_sliver && !want.intersect(area).is_empty();
            (visible || hid.contains(&window.entity)).then_some(CommittedTarget {
                id: found.id(),
                want,
                tucked,
                is_sliver,
            })
        })
        .collect()
}

fn close_axis(a: i32, b: i32) -> bool {
    (a - b).abs() <= 2
}

fn matches_committed(target: &CommittedTarget, frame: IRect, area: IRect, sliver: i32) -> bool {
    if close(frame.min, target.want.min) && close(frame.max, target.want.max) {
        return true;
    }
    if target.tucked {
        // macOS WindowServer clamps bottom-tucked windows above the display bottom so
        // the titlebar stays reachable; accept the clamped position once horizontally
        // in place and tucked near the bottom edge.
        return close_axis(frame.min.x, target.want.min.x)
            && close_axis(frame.max.x, target.want.max.x)
            && close(frame.size(), target.want.size())
            && frame.min.y >= area.max.y.min(target.want.min.y) - 64
            && frame.min.y <= target.want.min.y + 2;
    }
    if target.is_sliver {
        let left_sliver = target.want.max.x <= area.min.x + sliver + SLIVER_TOLERANCE
            && frame.max.x >= target.want.max.x - SLIVER_TOLERANCE
            && frame.max.x <= area.min.x + sliver + SLIVER_TOLERANCE;
        let right_sliver = target.want.min.x >= area.max.x - sliver - SLIVER_TOLERANCE
            && frame.min.x >= area.max.x - sliver - SLIVER_TOLERANCE
            && frame.min.x <= target.want.min.x + SLIVER_TOLERANCE;
        return close_axis(frame.min.y, target.want.min.y)
            && close(frame.size(), target.want.size())
            && (left_sliver || right_sliver);
    }
    false
}

/// Whether the window server shows each window of `row` that a cover over
/// `area` hides, at the frame the layout committed it to: one whose
/// committed frame meets `area`, or one of `hid`, which met it before. A
/// write call can return before its app shows the new frame, and an app
/// that is late can have its old frame read back as the window's own, so
/// the check goes by the layout's frame, and a window the window server
/// does not list is not there yet. Windows the cover never hides cannot
/// show an overlap as it comes down, and are left out to keep the read
/// short.
pub(super) fn shows_committed(
    row: &[StripWindow],
    frames: &Query<(&Window, &Position, &Bounds, Has<EdgeSlice>)>,
    area: IRect,
    hid: &[Entity],
    shown: &ShownFrames,
    sliver: i32,
) -> bool {
    let committed = committed_targets(row, frames, area, hid, sliver);
    let ids = committed.iter().map(|target| target.id).collect::<Vec<_>>();
    let read = shown.watch_morph(&ids);
    committed.iter().all(|target| {
        read.iter()
            .find(|(shown, _)| *shown == target.id)
            .is_some_and(|(_, frame)| matches_committed(target, *frame, area, sliver))
    })
}

/// Returns numeric `(window_id, shown_frame, want_frame)` for any committed
/// window that does not currently match [`shows_committed`], for diagnostics.
pub(super) fn uncommitted_frames(
    row: &[StripWindow],
    frames: &Query<(&Window, &Position, &Bounds, Has<EdgeSlice>)>,
    area: IRect,
    hid: &[Entity],
    shown: &ShownFrames,
    sliver: i32,
) -> Vec<(WinID, Option<IRect>, IRect)> {
    let committed = committed_targets(row, frames, area, hid, sliver);
    let ids = committed.iter().map(|target| target.id).collect::<Vec<_>>();
    let read = shown.watch_morph(&ids);
    committed
        .iter()
        .filter_map(|target| {
            let found = read
                .iter()
                .find(|(shown, _)| *shown == target.id)
                .map(|(_, frame)| *frame);
            let ok = found.is_some_and(|frame| matches_committed(target, frame, area, sliver));
            (!ok).then_some((target.id, found, target.want))
        })
        .collect()
}

#[derive(SystemParam)]
pub(super) struct LiftCoverEnv<'w, 's> {
    windows: CoverWindows<'w, 's>,
    frames: Query<
        'w,
        's,
        (
            &'static Window,
            &'static Position,
            &'static Bounds,
            Has<EdgeSlice>,
        ),
    >,
    shown_frames: Option<Res<'w, ShownFrames>>,
    config: Res<'w, Config>,
    time: Res<'w, Time>,
    window_manager: Res<'w, WindowManager>,
}

pub(super) struct LandingCheck<'a> {
    pub(super) label: &'static str,
    pub(super) entity: Entity,
    pub(super) strip: &'a LayoutStrip,
    pub(super) area: IRect,
    pub(super) hid: &'a [Entity],
    /// The windows the cover shows in front of their full-height stacks,
    /// besides the focused one.
    pub(super) fronts: &'a [Entity],
    pub(super) deadline: Duration,
    pub(super) settled: u8,
}

/// Checks whether a landed cover's real windows have settled at their committed
/// frames (or hit `deadline`), returning the updated settled count when it must
/// keep waiting, or `None` once the cover should lift (after logging any
/// timeout mismatches).
pub(super) fn check_landing(check: LandingCheck<'_>, env: &LiftCoverEnv) -> Option<u8> {
    let sliver = env.config.sliver_width();
    let now = env.time.elapsed();
    let shown_frames = env.shown_frames.as_deref();
    let row = strip_windows(check.strip, &env.windows, &env.config);
    let in_place = row.iter().all(|window| window.at_rest)
        && shown_frames.is_none_or(|shown| {
            shows_committed(&row, &env.frames, check.area, check.hid, shown, sliver)
        })
        // The windows of a full-height stack share one frame, so the cover
        // waits for the one it shows, or that has focus, to be in front.
        && row
            .iter()
            .filter(|window| window.shares == Some(Shares::FullHeight))
            .filter(|window| window.focused || check.fronts.contains(&window.entity))
            .all(|window| {
                shows_in_front(
                    window.entity,
                    check.strip,
                    &env.windows,
                    &env.window_manager,
                )
            });
    let settled = if in_place { check.settled + 1 } else { 0 };
    if settled < LANDED_FRAMES && now < check.deadline {
        return Some(settled);
    }
    let late = if settled >= LANDED_FRAMES {
        ""
    } else {
        if let Some(shown) = shown_frames {
            let mismatches =
                uncommitted_frames(&row, &env.frames, check.area, check.hid, shown, sliver);
            if !mismatches.is_empty() {
                debug!(
                    "{} {} landing mismatch: {mismatches:?}",
                    check.label, check.entity
                );
            }
        }
        " at its time limit"
    };
    debug!("{} {} lifted{late}", check.label, check.entity);
    None
}

/// Takes each resize's cover down at once when its pictures have landed
/// and its windows rest at their new frames, or when it has waited
/// [`LANDING_TIMEOUT`]. It never fades: a fade over the real windows shows
/// the old picture and the new layout as one blurred double image.
pub(super) fn lift_morphs(
    mut strips: Query<(Entity, &LayoutStrip, &mut CoverMorph)>,
    env: LiftCoverEnv,
    screen: Option<NonSendMut<CoverScreenHandle>>,
    mut commands: Commands,
) {
    let Some(mut screen) = screen else {
        return;
    };
    for (entity, strip, mut morph) in &mut strips {
        let Stage::Landing { deadline, settled } = morph.stage else {
            continue;
        };
        let check = LandingCheck {
            label: "cover over resized strip",
            entity,
            strip,
            area: morph.area,
            hid: &morph.hid,
            fronts: &morph.turned_to,
            deadline,
            settled,
        };
        if let Some(settled) = check_landing(check, &env) {
            morph.stage = Stage::Landing { deadline, settled };
        } else {
            screen.0.hide(morph.display);
            end_guard(morph.guard, &mut commands);
            commands.entity(entity).remove::<CoverMorph>();
        }
    }
}

#[derive(SystemParam)]
pub(super) struct RefreshMorphEnv<'w, 's> {
    slides: Query<'w, 's, &'static CoverSlide>,
    frames: Query<'w, 's, (&'static Window, &'static Position, &'static Bounds)>,
    shown_frames: Option<Res<'w, ShownFrames>>,
    photos: ResMut<'w, CoverPhotos>,
    history: Res<'w, FocusHistory>,
    config: Res<'w, Config>,
    time: Res<'w, Time>,
    watching_morph: Local<'s, bool>,
}

/// Asks for a fresh picture of each window a resize's cover shows widening
/// past its picture, once the window server shows the window at its new
/// frame, so the frame opens onto the window's new layout rather than onto
/// the fill. It asks once a window and size, and the picture arrives
/// through [`keep_cover_photos`](super::keep_cover_photos), which hands it
/// to [`unveil`].
pub(super) fn refresh_morph_pictures(
    mut morphs: Query<&mut CoverMorph>,
    mut env: RefreshMorphEnv,
    screen: Option<NonSendMut<CoverScreenHandle>>,
) {
    let Some(mut screen) = screen else {
        return;
    };
    let now = env.time.elapsed();
    if !env.photos.morph_asked.is_empty() {
        env.photos
            .morph_asked
            .retain(|asked| now.saturating_sub(asked.at) < ASK_TIMEOUT);
    }
    // A resize's cover and a landing slide's both watch where the window
    // server shows their windows: the watch stops once neither is left.
    let watched = !morphs.is_empty() || env.slides.iter().any(CoverSlide::lands);
    if !watched {
        if *env.watching_morph {
            if let Some(shown) = env.shown_frames.as_ref() {
                shown.stop_morph();
            }
            *env.watching_morph = false;
        }
        return;
    }
    *env.watching_morph = true;
    if morphs.is_empty() {
        return;
    }
    if !cover_enabled(&env.config) || env.photos.access != Access::Allowed {
        return;
    }
    for mut morph in &mut morphs {
        let ready =
            morph
                .outgrown()
                .filter_map(|frame| {
                    let (window, position, bounds) = env.frames.get(frame.entity).ok()?;
                    let cell = IRect::from_corners(position.0, position.0 + bounds.0);
                    // The layout's committed frame (which may sit at an off-screen
                    // sliver) matches the target size, and no write is pending.
                    let committed = window.margins().shown(cell);
                    (!window.write_pending() && close(committed.size(), frame.to.size()))
                        .then_some((frame.entity, frame.id, committed, frame.to))
                })
                .collect::<Vec<_>>();
        if ready.is_empty() {
            continue;
        }
        // Sample off the main thread via the background shown-frame sampler.
        let ids = ready.iter().map(|(_, id, ..)| *id).collect::<Vec<_>>();
        let read = env
            .shown_frames
            .as_ref()
            .map(|shown| shown.watch_morph(&ids));
        for (entity, id, committed, to) in ready {
            let shows = read.as_ref().is_none_or(|read| {
                read.iter().any(|(shown, frame)| {
                    *shown == id
                        && close(frame.min, committed.min)
                        && close(frame.max, committed.max)
                })
            });
            if !shows {
                continue;
            }
            env.photos.generation = env.photos.generation.wrapping_add(1);
            let generation = env.photos.generation;
            let subject = CoverSubject::Window(id);
            let title_epoch = env.photos.title_epoch(id);
            env.photos.supersede(subject);
            screen
                .0
                .photograph_window(id, to.size(), morph.display, generation);
            env.photos.morph_asked.push(Asked {
                subject,
                generation,
                at: now,
                size: to.size(),
                excluding: Vec::new(),
                title_epoch,
                focused: env.history.confirmed() == Some(entity),
            });
            morph.refresh_ask.retain(|&(e, ..)| e != entity);
            morph.refresh_ask.push((entity, to.size(), generation));
            debug!(
                "fresh cover picture of window {id} asked at {}x{}",
                to.width(),
                to.height()
            );
        }
    }
}

/// Validates and applies morph capture replies staged in this frame's `Focus`
/// pass, after [`cover_resizes`] has resolved any turn or abort for this
/// frame. Replies superseded by a turn or abort have already been discarded;
/// valid replies update the cache (only when the window still exists and heads
/// to that size if no live morph owns it) and unveil on any live morph once
/// its presented frame fits the new picture.
pub(super) fn apply_morph_replies(
    mut morphs: Query<&mut CoverMorph>,
    windows: super::SizedWindows,
    history: Res<FocusHistory>,
    mut photos: ResMut<CoverPhotos>,
    mut screen: Option<NonSendMut<CoverScreenHandle>>,
) {
    let replies = std::mem::take(&mut photos.morph_replies);
    for reply in replies {
        if reply.title_epoch < photos.title_epoch(reply.id) {
            // Asked for before the window's title changed, it shows another
            // tab or document.
            continue;
        }
        let mut owned_by_morph = false;
        let mut accepted_for_morph = false;
        for mut morph in &mut morphs {
            let Some(frame) = morph
                .frames
                .iter()
                .find(|frame| frame.id == reply.id)
                .copied()
            else {
                continue;
            };
            owned_by_morph = true;
            let matches_ask = morph
                .refresh_ask
                .iter()
                .any(|&(entity, ask_size, ask_gen)| {
                    entity == frame.entity
                        && ask_gen == reply.generation
                        && close(ask_size, reply.size)
                });
            if !matches_ask || !close(frame.to.size(), reply.size) {
                continue;
            }
            accepted_for_morph = true;
            if let Ok(photo) = &reply.result
                && morph.needs_picture(frame.entity, frame.to.size())
            {
                let fits = frame.to.size();
                morph
                    .pending_unveil
                    .retain(|pending| pending.entity != frame.entity);
                morph.pending_unveil.push(PendingUnveil {
                    entity: frame.entity,
                    id: reply.id,
                    fits,
                    photo: photo.clone(),
                    require_focus: None,
                });
            }
        }
        if owned_by_morph {
            if !accepted_for_morph {
                continue;
            }
        } else {
            // Without a live morph (e.g. after a normal lift), validate
            // against the window's current resolved target size so a late
            // reply cannot overwrite a usable cache entry after a subsequent
            // uncovered resize.
            if !super::window_matches_size(&windows, reply.id, reply.size) {
                continue;
            }
        }
        let asked = Asked {
            subject: CoverSubject::Window(reply.id),
            generation: reply.generation,
            at: reply.taken,
            size: reply.size,
            excluding: Vec::new(),
            title_epoch: reply.title_epoch,
            focused: reply.focused,
        };
        apply_cover_reply(
            &mut photos,
            screen.as_deref_mut(),
            asked,
            &reply.result,
            None,
            reply.taken,
        );
    }

    let confirmed = history.confirmed();
    queue_background_cover_updates(&mut morphs, &mut photos, confirmed);

    // No picture first shows while pictures are not allowed.
    if photos.access == Access::Allowed
        && let Some(mut screen) = screen
    {
        unveil_ready_pictures(&mut morphs, screen.0.as_mut(), confirmed);
    }
}

/// Validates staged background capture updates for displays covered by a
/// [`CoverMorph`] and queues them into `pending_unveil` so `Stage::Waiting`
/// and presented-width gates hold.
fn queue_background_cover_updates(
    morphs: &mut Query<&mut CoverMorph>,
    photos: &mut CoverPhotos,
    confirmed: Option<Entity>,
) {
    let cover_updates = std::mem::take(&mut photos.cover_updates);
    for update in cover_updates {
        if photos.access != Access::Allowed || update.title_epoch < photos.title_epoch(update.id) {
            continue;
        }
        for mut morph in morphs.iter_mut() {
            if morph.display != update.display {
                continue;
            }
            let Some(frame) = morph
                .frames
                .iter()
                .find(|frame| frame.id == update.id)
                .copied()
            else {
                continue;
            };
            if update.focused != (confirmed == Some(frame.entity))
                || !close(frame.to.size(), update.size)
                || morph.needs_picture(frame.entity, frame.to.size())
                || morph.pending_unveil.iter().any(|pending| {
                    pending.entity == frame.entity && pending.require_focus.is_none()
                })
            {
                continue;
            }
            let fits = frame.to.size();
            morph
                .pending_unveil
                .retain(|pending| pending.entity != frame.entity);
            morph.pending_unveil.push(PendingUnveil {
                entity: frame.entity,
                id: update.id,
                fits,
                photo: update.photo.clone(),
                require_focus: Some(update.focused),
            });
        }
    }
}

/// Unveils each accepted fresh picture whose presented frame now fits it
/// (never replacing early while a turn back from a wider frame is still
/// wider than the new picture).
fn unveil_ready_pictures(
    morphs: &mut Query<&mut CoverMorph>,
    screen: &mut dyn super::CoverScreen,
    confirmed: Option<Entity>,
) {
    for mut morph in morphs.iter_mut() {
        // The pictures of a waiting morph rest, and a fresh one shows a window
        // at the size it has yet to open to.
        if morph.pending_unveil.is_empty() || matches!(morph.stage, Stage::Waiting { .. }) {
            continue;
        }
        let share = morph.progress().0;
        let pending_list = std::mem::take(&mut morph.pending_unveil);
        for pending in pending_list {
            let Some(frame) = morph
                .frames
                .iter()
                .find(|frame| frame.entity == pending.entity)
                .copied()
            else {
                continue;
            };
            if let Some(expected_focus) = pending.require_focus
                && expected_focus != (confirmed == Some(pending.entity))
            {
                continue;
            }
            let (shown_w, shown_h) = frame.size_at(share);
            if shown_w > f64::from(pending.fits.x) || shown_h > f64::from(pending.fits.y) {
                morph.pending_unveil.push(pending);
                continue;
            }
            let should_replace = pending.require_focus.is_some()
                || morph.needs_picture(pending.entity, pending.fits);
            if should_replace {
                if screen.replace_picture(morph.display, pending.id, pending.fits, &pending.photo) {
                    if pending.require_focus.is_none() {
                        morph.back(pending.entity, pending.fits);
                        morph.stale_title.retain(|&stale| stale != pending.entity);
                        if let Some((_, pictured)) = morph
                            .pictured
                            .iter_mut()
                            .find(|(pictured_entity, _)| *pictured_entity == pending.entity)
                        {
                            *pictured = pending.fits;
                        }
                        debug!(
                            "cover over a resize shows the fresh picture of window {}",
                            pending.id
                        );
                    }
                } else {
                    morph.pending_unveil.push(pending);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use bevy::ecs::entity::Entity;
    use bevy::math::IRect;

    use super::{CommittedTarget, Reframe, matches_committed};

    #[test]
    fn reframe_size_at_tracks_continuous_bounds_size_when_edges_round_inward() {
        let frame = Reframe {
            entity: Entity::PLACEHOLDER,
            id: 0,
            from: IRect::new(0, 20, 780, 768),
            to: IRect::new(-256, 20, 512, 768),
        };
        // Independent edge rounding (`min.x` -243.2 -> -243, `max.x` 525.4 -> 525)
        // underestimates width as 768, while Core Animation presents 768.6.
        assert_eq!(frame.at(0.95).width(), 768);
        let (w, h) = frame.size_at(0.95);
        assert!((w - 768.6).abs() < 1e-9, "expected 768.6, got {w}");
        assert!((h - 748.0).abs() < 1e-9, "expected 748.0, got {h}");

        let tall = Reframe {
            entity: Entity::PLACEHOLDER,
            id: 1,
            from: IRect::new(0, 0, 500, 780),
            to: IRect::new(0, -256, 500, 512),
        };
        assert_eq!(tall.at(0.95).height(), 768);
        let (tw, th) = tall.size_at(0.95);
        assert!((tw - 500.0).abs() < 1e-9, "expected 500.0, got {tw}");
        assert!((th - 768.6).abs() < 1e-9, "expected 768.6, got {th}");
    }

    #[test]
    fn sliver_matches_clamped_edge_and_rejects_far_offscreen_frames() {
        let area = IRect::new(0, 20, 1024, 768);
        let sliver = 5;

        let left = CommittedTarget {
            id: 1,
            want: IRect::new(-695, 20, 5, 768),
            tucked: false,
            is_sliver: true,
        };
        let clamped_left = IRect::new(-692, 20, 8, 768);
        assert!(matches_committed(&left, clamped_left, area, sliver));
        let far_left = IRect::new(-795, 20, -95, 768);
        assert!(!matches_committed(&left, far_left, area, sliver));

        let right = CommittedTarget {
            id: 2,
            want: IRect::new(1019, 20, 1719, 768),
            tucked: false,
            is_sliver: true,
        };
        let clamped_right = IRect::new(1016, 20, 1716, 768);
        assert!(matches_committed(&right, clamped_right, area, sliver));
        let far_right = IRect::new(1119, 20, 1819, 768);
        assert!(!matches_committed(&right, far_right, area, sliver));
    }
}
