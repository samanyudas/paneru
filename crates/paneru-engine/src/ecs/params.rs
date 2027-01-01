use bevy::{
    ecs::{
        entity::Entity,
        hierarchy::ChildOf,
        query::{With, Without},
        system::{Commands, Query, Res, ResMut, Single, SystemParam},
    },
    math::IRect,
};
use tracing::warn;

use super::{ActiveDisplayMarker, FocusFollowsMouse, SkipReshuffle};
use crate::{
    config::Config,
    ecs::{
        ActiveWorkspaceMarker, AwaitingHandle, Bounds, DockPosition, FlashMessage, FocusedMarker,
        Initializing, LayoutPosition, NativeFullscreenMarker, PendingWidthSettlement, Position,
        RepositionMarker, ResizeMarker, Scrolling, Unmanaged, VerifyWindowPosition,
        VerifyWindowSize, WidthRatio, layout::LayoutStrip,
    },
    manager::{Application, Display, Origin, Size, Window, WindowManager},
    platform::{ProcessSerialNumber, WinID},
};

/// A Bevy `SystemParam` that provides access to the application's configuration and related state.
/// It allows systems to query various configuration options and modify flags like `FocusFollowsMouse` or `SkipReshuffle`.
#[derive(SystemParam)]
pub struct GlobalState<'w> {
    /// Resource to manage the window ID for focus-follows-mouse behavior.
    focus_follows_mouse_id: ResMut<'w, FocusFollowsMouse>,
    /// Resource to determine if window reshuffling should be skipped.
    skip_reshuffle: ResMut<'w, SkipReshuffle>,

    initializing: Option<Res<'w, Initializing>>,
}

impl GlobalState<'_> {
    /// Returns the `WinID` of the window currently marked for focus-follows-mouse.
    ///
    /// # Returns
    ///
    /// An `Option<WinID>` if a window is marked, otherwise `None`.
    pub fn ffm_flag(&self) -> Option<WinID> {
        self.focus_follows_mouse_id.0
    }

    /// Sets the `WinID` for the focus-follows-mouse flag.
    ///
    /// # Arguments
    ///
    /// * `flag` - An `Option<WinID>` to set as the focus-follows-mouse target.
    pub fn set_ffm_flag(&mut self, flag: Option<WinID>) {
        self.focus_follows_mouse_id.as_mut().0 = flag;
    }

    /// Sets the `skip_reshuffle` flag.
    /// When `true`, window reshuffling logic will be temporarily bypassed.
    ///
    /// # Arguments
    ///
    /// * `to` - A boolean value to set the `skip_reshuffle` flag to.
    pub fn set_skip_reshuffle(&mut self, to: bool) {
        self.skip_reshuffle.as_mut().0 = to;
    }

    /// Returns `true` if window reshuffling should be skipped.
    ///
    /// # Returns
    ///
    /// `true` if reshuffling is skipped, `false` otherwise.
    pub fn skip_reshuffle(&self) -> bool {
        self.skip_reshuffle.0
    }

    pub fn initializing(&self) -> bool {
        self.initializing.is_some()
    }
}

/// A Bevy `SystemParam` that provides immutable access to the currently active `Display` and other displays.
/// It ensures that only one display is marked as active at any given time.
#[derive(SystemParam)]
pub struct ActiveDisplay<'w, 's> {
    strip: Single<
        'w,
        's,
        (
            &'static LayoutStrip,
            Entity,
            Option<&'static NativeFullscreenMarker>,
        ),
        With<ActiveWorkspaceMarker>,
    >,
    /// The single active `Display` component, marked with `ActiveDisplayMarker`.
    display: Single<
        'w,
        's,
        (&'static Display, Entity, Option<&'static DockPosition>),
        With<ActiveDisplayMarker>,
    >,
    /// A query for all other `Display` components that are not marked as active.
    other_displays: Query<'w, 's, &'static Display, Without<ActiveDisplayMarker>>,
}

impl ActiveDisplay<'_, '_> {
    /// Returns an immutable reference to the active `Display`.
    pub fn display(&self) -> &Display {
        self.display.0
    }

    pub fn entity(&self) -> Entity {
        self.display.1
    }

    /// Returns an iterator over immutable references to all other displays (non-active).
    pub fn other(&self) -> impl Iterator<Item = &Display> {
        self.other_displays.iter()
    }

    pub fn active_strip(&self) -> &LayoutStrip {
        self.strip.0
    }

    pub fn active_strip_entity(&self) -> Entity {
        self.strip.1
    }

    pub fn fullscreen(&self) -> Option<&NativeFullscreenMarker> {
        self.strip.2
    }

    /// Returns the `IRect` representing the bounds of the active display.
    pub fn bounds(&self) -> IRect {
        self.display.0.bounds()
    }

    pub fn dock(&self) -> Option<&DockPosition> {
        self.display.2
    }

    /// Returns the `IRect` representing the bounds of the active display, correctly padded by
    /// potential dock position and or padding configuration.
    pub fn actual_bounds(&self, config: &Config) -> IRect {
        self.display().actual_display_bounds(self.dock(), config)
    }
}

/// A Bevy `SystemParam` that provides mutable access to the currently active `Display` and other displays.
/// It allows systems to modify the active display and its associated `LayoutStrip`s.
#[derive(SystemParam)]
pub struct ActiveDisplayMut<'w, 's> {
    strip: Single<'w, 's, (&'static mut LayoutStrip, Entity), With<ActiveWorkspaceMarker>>,
    /// The single active `Display` component, marked with `ActiveDisplayMarker`.
    display: Single<
        'w,
        's,
        (&'static Display, Entity, Option<&'static DockPosition>),
        With<ActiveDisplayMarker>,
    >,
}

impl ActiveDisplayMut<'_, '_> {
    pub fn display(&self) -> &Display {
        self.display.0
    }

    pub fn dock(&self) -> Option<&DockPosition> {
        self.display.2
    }

    pub fn active_strip(&mut self) -> &mut LayoutStrip {
        &mut self.strip.0
    }

    /// The active strip, read without marking it changed.
    pub fn strip(&self) -> &LayoutStrip {
        &self.strip.0
    }

    pub fn active_strip_entity(&self) -> Entity {
        self.strip.1
    }

    /// Returns the `IRect` representing the bounds of the active display, correctly padded by
    /// potential dock position and or padding configuration.
    pub fn actual_bounds(&self, config: &Config) -> IRect {
        self.display().actual_display_bounds(self.dock(), config)
    }
}

/// Queries indicating layout geometry is actively changing on screen.
///
/// Kept separate from [`FrameActivity`] so `Send` systems (such as subscription
/// broadcasting and `AwaitLayout`) can observe layout motion without pulling in
/// unrelated OSD [`FlashMessage`]s or `NonSend` resources.
#[derive(SystemParam)]
pub struct LayoutMotion<'w, 's> {
    repositioning: Query<'w, 's, (), With<RepositionMarker>>,
    resizing: Query<'w, 's, (), With<ResizeMarker>>,
    scrolling: Query<'w, 's, (), With<Scrolling>>,
    drag: Option<Res<'w, crate::ecs::drag::DragState>>,
    slides: Query<'w, 's, (), With<crate::ecs::shared_edge::Slide>>,
    covers: Query<'w, 's, (), With<crate::ecs::strip_cover::CoverSlide>>,
    swipe_covers: Query<'w, 's, (), With<crate::ecs::strip_cover::CoverSwipe>>,
    resize_covers: Query<'w, 's, (), With<crate::ecs::strip_cover::CoverMorph>>,
}

impl LayoutMotion<'_, '_> {
    /// Returns `true` while any layout strip, window, or cover is animating or scrolling.
    pub fn is_animating(&self) -> bool {
        !self.repositioning.is_empty()
            || !self.resizing.is_empty()
            || !self.scrolling.is_empty()
            || !self.slides.is_empty()
            || !self.covers.is_empty()
            || !self.swipe_covers.is_empty()
            || !self.resize_covers.is_empty()
    }

    /// Returns `true` while window geometry is actively in motion, including
    /// an in-progress manual window drag.
    pub fn is_moving(&self) -> bool {
        self.is_animating() || self.drag.as_ref().is_some_and(|drag| drag.is_dragging())
    }
}

type VerifyingPositions<'w, 's> = Query<
    'w,
    's,
    (),
    (
        With<VerifyWindowPosition>,
        Without<RepositionMarker>,
        Without<Unmanaged>,
    ),
>;

/// Work that needs prompt frames without another external event.
#[derive(SystemParam)]
pub struct FrameActivity<'w, 's> {
    layout_motion: LayoutMotion<'w, 's>,
    verifying_positions: VerifyingPositions<'w, 's>,
    flash_messages: Query<'w, 's, (), With<FlashMessage>>,
    awaiting_handles: Query<'w, 's, (), With<AwaitingHandle>>,
    size_checks: Query<'w, 's, (), With<VerifyWindowSize>>,
    level_checks: Query<'w, 's, (), With<crate::ecs::AboveOrdinaryCheck>>,
    width_settlements: Query<'w, 's, (), With<PendingWidthSettlement>>,
    native: Option<Res<'w, crate::ecs::native_membership::NativeMembership>>,
    time: Option<Res<'w, bevy::time::Time>>,
    pointer_resize: Option<Res<'w, crate::ecs::drag::PointerResize>>,
    drag_edges: Query<'w, 's, (), With<crate::ecs::drag::EdgeHold>>,
    native_resizes: Query<'w, 's, &'static crate::ecs::drag::NativeResizeStart>,
    slice_press: Option<Res<'w, crate::ecs::slice_input::PendingPress>>,
    frame_reads: Query<'w, 's, &'static crate::ecs::systems::DeferredFrameRead>,
    focus_checks: Query<'w, 's, &'static crate::ecs::VerifyFocus>,
    front_switches: Query<'w, 's, &'static crate::ecs::FrontSwitchQuestion>,
    window_focus_questions: Query<'w, 's, (), With<crate::ecs::WindowFocusQuestion>>,
    shown_space: Option<Res<'w, crate::ecs::shown_space::ShownSpaceCheck>>,
    space_switch: Option<Res<'w, crate::ecs::workspace::space_switch::SpaceSwitch>>,
    visits: Query<'w, 's, &'static crate::ecs::workspace::full_screen::Visit>,
    hides_desktops: Query<'w, 's, &'static crate::ecs::workspace::full_screen::HidesDesktops>,
    dim_state: Option<Res<'w, crate::ecs::focus::WindowDimState>>,
    pending_same_app_focus: Option<Res<'w, crate::ecs::focus::PendingSameAppFocus>>,
    overview: Option<Res<'w, crate::ecs::overview::Overview>>,
    window_manager: Option<Res<'w, WindowManager>>,
}

impl FrameActivity<'_, '_> {
    /// Returns `true` while any window is still awaiting a post-refresh position check.
    pub fn is_verifying(&self) -> bool {
        !self.verifying_positions.is_empty()
            && !self
                .window_manager
                .as_ref()
                .is_some_and(|manager| manager.screen_locked())
    }

    /// Returns `true` while drawing or handle recovery needs another frame.
    pub fn mid_frame(&self) -> bool {
        self.layout_motion.is_animating()
            || self.is_verifying()
            || !self.flash_messages.is_empty()
            || !self.awaiting_handles.is_empty()
            || self.checks_a_size()
            || !self.level_checks.is_empty()
            || !self.width_settlements.is_empty()
            || !self.drag_edges.is_empty()
            || self.slice_press.is_some()
            || self
                .overview
                .as_ref()
                .is_some_and(|overview| overview.needs_frame())
            || self
                .shown_space
                .as_ref()
                .is_some_and(|check| check.is_pending())
            || self
                .space_switch
                .as_ref()
                .is_some_and(|switch| switch.is_pending())
            || self
                .visits
                .iter()
                .any(crate::ecs::workspace::full_screen::Visit::needs_frame)
            || self
                .hides_desktops
                .iter()
                .any(crate::ecs::workspace::full_screen::HidesDesktops::needs_frame)
            || self.dim_state.as_ref().is_some_and(|dim| dim.is_fading())
            || self
                .native_resizes
                .iter()
                .any(crate::ecs::drag::NativeResizeStart::needs_frame)
            || self
                .native
                .as_ref()
                .zip(self.time.as_ref())
                .is_some_and(|(native, time)| native.needs_frame(time.elapsed()))
            || self
                .pointer_resize
                .as_ref()
                .is_some_and(|resize| !matches!(**resize, crate::ecs::drag::PointerResize::Idle))
            || self.awaits_an_app()
    }

    /// Maximum event-pump sleep (in ms) while waiting for the delayed second
    /// half of a same-app `focus_without_raise` switch.
    pub fn pending_focus_timeout_ms(&self) -> Option<u32> {
        let pending = self.pending_same_app_focus.as_ref()?;
        let now = self
            .time
            .as_ref()
            .map_or(std::time::Duration::ZERO, |time| time.elapsed());
        Some(pending.remaining_ms(now))
    }

    /// Whether a size check can go on. It waits while the screen is locked,
    /// so it needs no frames then.
    fn checks_a_size(&self) -> bool {
        !self.size_checks.is_empty()
            && !self
                .window_manager
                .as_ref()
                .is_some_and(|manager| manager.screen_locked())
    }

    /// Whether a question asked of an app's writer waits for its answer,
    /// which only a later frame reads.
    fn awaits_an_app(&self) -> bool {
        self.frame_reads.iter().any(|read| read.asked)
            || self
                .focus_checks
                .iter()
                .any(|verify| verify.answer.is_some())
            || self
                .front_switches
                .iter()
                .any(|question| question.answer.is_some())
            || !self.window_focus_questions.is_empty()
    }
}

/// Bundles the window queries, config, and a command buffer that most
/// window-handling systems need. Only add this to a system that already used
/// all three: granting extra world access can cause a query-conflict panic.
#[derive(SystemParam)]
pub struct WindowCtx<'w, 's> {
    pub windows: Windows<'w, 's>,
    pub config: Res<'w, Config>,
    pub commands: Commands<'w, 's>,
}

/// A window's layout slot, current frame, width ratio, and any in-flight
/// reposition/resize markers.
type WindowPlacements<'w, 's> = Query<
    'w,
    's,
    (
        &'static LayoutPosition,
        &'static Position,
        &'static Bounds,
        &'static WidthRatio,
        Option<&'static RepositionMarker>,
        Option<&'static ResizeMarker>,
    ),
    With<Window>,
>;

#[derive(SystemParam)]
pub struct Windows<'w, 's> {
    all: Query<
        'w,
        's,
        (
            &'static Window,
            Entity,
            &'static ChildOf,
            Option<&'static Unmanaged>,
        ),
    >,
    focus: Query<'w, 's, (&'static Window, Entity), With<FocusedMarker>>,
    positions: WindowPlacements<'w, 's>,
}

impl Windows<'_, '_> {
    fn get_all(&self, entity: Entity) -> Option<(&Window, Entity, &ChildOf, Option<&Unmanaged>)> {
        self.all
            .get(entity)
            .inspect_err(|err| warn!("unable to find window: {err}"))
            .ok()
    }

    pub fn get_managed(&self, entity: Entity) -> Option<(&Window, Entity, Option<&Unmanaged>)> {
        self.get_all(entity)
            .map(|(window, entity, _, unmanaged)| (window, entity, unmanaged))
    }

    pub fn get(&self, entity: Entity) -> Option<&Window> {
        self.get_all(entity).map(|(window, _, _, _)| window)
    }

    pub fn find(&self, window_id: WinID) -> Option<(&Window, Entity)> {
        self.all
            .into_iter()
            .find(|(window, _, _, _)| window.id() == window_id)
            .map(|(window, entity, _, _)| (window, entity))
    }

    pub fn find_parent(&self, window_id: WinID) -> Option<(&Window, Entity, Entity)> {
        self.all.iter().find_map(|(window, entity, childof, _)| {
            (window.id() == window_id).then_some((window, entity, childof.parent()))
        })
    }

    pub fn find_managed(&self, window_id: WinID) -> Option<(&Window, Entity)> {
        self.all.iter().find_map(|(window, entity, _, unmanaged)| {
            (unmanaged.is_none() && window.id() == window_id).then_some((window, entity))
        })
    }

    pub fn focused(&self) -> Option<(&Window, Entity)> {
        self.focus.single().ok()
    }

    pub fn iter(&self) -> impl Iterator<Item = (&Window, Entity)> {
        self.all
            .iter()
            .map(|(window, entity, _, _)| (window, entity))
    }

    pub fn managed_iter(&self) -> impl Iterator<Item = (&Window, Entity, &ChildOf)> {
        self.all
            .iter()
            .filter_map(|(window, entity, childof, unmanaged)| {
                unmanaged.is_none().then_some((window, entity, childof))
            })
    }

    pub fn parent_of(&self, entity: Entity) -> Option<Entity> {
        self.all
            .get(entity)
            .ok()
            .map(|(_, _, childof, _)| childof.parent())
    }

    pub fn floating_iter(&self) -> impl Iterator<Item = (&Window, Entity)> {
        self.all
            .iter()
            .filter_map(|(window, entity, _, unmanaged)| {
                matches!(unmanaged, Some(Unmanaged::Floating)).then_some((window, entity))
            })
    }

    pub fn psn_of(
        &self,
        entity: Entity,
        apps: &Query<&Application>,
    ) -> Option<ProcessSerialNumber> {
        self.parent_of(entity)
            .and_then(|parent| apps.get(parent).ok())
            .map(|app| app.psn())
    }

    pub fn origin(&self, entity: Entity) -> Option<Origin> {
        self.positions
            .get(entity)
            .ok()
            .map(|(_, origin, _, _, _, _)| origin.0)
    }

    pub fn size(&self, entity: Entity) -> Option<Size> {
        self.positions
            .get(entity)
            .ok()
            .map(|(_, _, size, _, _, _)| size.0)
    }

    pub fn is_resizing(&self, entity: Entity) -> bool {
        self.positions
            .get(entity)
            .is_ok_and(|(_, _, _, _, _, resize)| resize.is_some())
    }

    pub fn width_ratio(&self, entity: Entity) -> Option<f64> {
        self.positions
            .get(entity)
            .ok()
            .map(|(_, _, _, ratio, _, _)| ratio.0)
    }

    pub fn frame(&self, entity: Entity) -> Option<IRect> {
        self.positions
            .get(entity)
            .ok()
            .map(|(_, origin, size, _, _, _)| IRect::from_corners(origin.0, origin.0 + size.0))
    }

    pub fn moving_frame(&self, entity: Entity) -> Option<IRect> {
        self.positions
            .get(entity)
            .ok()
            .map(|(_, origin, size, _, reposition, resize)| {
                let size = size.0;
                let mut frame = IRect::from_corners(origin.0, origin.0 + size);

                if let Some(reposition) = reposition {
                    frame.min = reposition.0;
                    frame.max = frame.min + size;
                }
                if let Some(resize) = resize {
                    frame.max = frame.min + resize.0;
                }
                frame
            })
    }

    pub fn layout_position(&self, entity: Entity) -> Option<&LayoutPosition> {
        self.positions
            .get(entity)
            .ok()
            .map(|(layout_position, _, _, _, _, _)| layout_position)
    }
}

#[cfg(test)]
mod tests {
    use bevy::ecs::system::RunSystemOnce;
    use bevy::prelude::{Timer, TimerMode, World};

    use super::FrameActivity;
    use crate::ecs::{AwaitingHandle, VerifyWindowSize};

    #[test]
    fn handle_recovery_keeps_frames_active_until_it_finishes() {
        let mut world = World::new();
        let active = |activity: FrameActivity| activity.mid_frame();
        assert!(!world.run_system_once(active).unwrap());
        let window = world
            .spawn(AwaitingHandle(Timer::from_seconds(1.0, TimerMode::Once)))
            .id();
        assert!(world.run_system_once(active).unwrap());
        world.entity_mut(window).remove::<AwaitingHandle>();
        assert!(!world.run_system_once(active).unwrap());
        world.entity_mut(window).insert(VerifyWindowSize::default());
        assert!(world.run_system_once(active).unwrap());
        world.entity_mut(window).remove::<VerifyWindowSize>();
        assert!(!world.run_system_once(active).unwrap());
    }
}
