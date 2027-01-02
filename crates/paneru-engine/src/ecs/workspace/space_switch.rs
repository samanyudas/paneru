//! A switch to another native Space that macOS has not finished: to a
//! full-screen window, or from one to a desktop or to another one.
//!
//! A switch has no wish of its own for the keyboard; [`KeyboardGoal`] holds the
//! one keyboard destination and delivers it once any pending switch ends.

use bevy::ecs::entity::Entity;
use bevy::ecs::hierarchy::ChildOf;
use bevy::ecs::resource::Resource;
use bevy::ecs::world::World;
use bevy::math::IRect;
use bevy::time::Time;
use std::time::Duration;
use tracing::{debug, warn};

use super::desktops::{DesktopFocus, Desktops, focus_of, set_desktop_focus};
use super::focus_hold::{FocusHold, focus_or_nothing};
use super::full_screen::Visit;
use super::parking::is_in_sight;
use super::{PreviousStripPosition, show_beside_the_keyboard, spawn_restore_focus_guard};
use crate::ecs::focus::FocusWindow;
use crate::ecs::layout::LayoutStrip;
use crate::ecs::overview::Overview;
use crate::ecs::{
    ActiveDisplayMarker, ActiveWorkspaceMarker, NativeFullscreenMarker, PointerFollowsFocus,
    SelectedVirtualMarker, SpawnCommandsExt,
};
use crate::events::Event;
use crate::manager::{Application, Display, Window, WindowManager};
use crate::platform::WorkspaceId;

const WAIT: Duration = Duration::from_secs(3);
const ASK_AGAIN: Duration = Duration::from_secs(1);
const TURN_BACK: Duration = Duration::from_millis(500);

/// The one keyboard destination: set when the overview closes or by a desktop
/// command without the overview.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Goal {
    pub(crate) display: Entity,
    pub(crate) stop: Entity,
    pub(crate) window: Option<Entity>,
}

impl Goal {
    pub(crate) fn new(display: Entity, stop: Entity, window: Option<Entity>) -> Self {
        Self {
            display,
            stop,
            window,
        }
    }
}

#[derive(Debug, Default, Resource)]
pub(crate) struct KeyboardGoal(Option<Goal>);

impl KeyboardGoal {
    pub(crate) fn is_pending(&self) -> bool {
        self.0.is_some()
    }

    pub(crate) fn target(&self) -> Option<(Entity, Entity)> {
        self.0.map(|goal| (goal.display, goal.stop))
    }

    pub(crate) fn clear(&mut self) {
        self.0 = None;
    }

    pub(crate) fn refuses_during_switch(
        &self,
        switch: &SpaceSwitch,
        window: Entity,
        owner: Option<Entity>,
    ) -> bool {
        let Some(goal) = self.0.filter(|_| switch.is_pending()) else {
            return false;
        };
        if switch.target_on(goal.display).is_some() {
            return true;
        }
        goal.window
            .map_or(owner != Some(goal.stop), |target| window != target)
    }

    /// Gives the keyboard to `goal`: waits if `goal.display` is sliding, else
    /// delivers now and keeps `goal` armed if another display still slides.
    pub(crate) fn give(world: &mut World, goal: Goal) {
        let switch = world.resource::<SpaceSwitch>();
        if switch.target_on(goal.display).is_some() {
            world.resource_mut::<Self>().0 = Some(goal);
            return;
        }
        let any_switch = switch.is_pending();
        deliver(world, goal);
        world.resource_mut::<Self>().0 = any_switch.then_some(goal);
    }

    /// Adopts a window clicked on a non-sliding display while another display
    /// still slides, so an in-flight first request on that other display cannot
    /// steal the keyboard when it activates or finishes sliding.
    pub(crate) fn adopt_clicked(world: &mut World, window: Entity) {
        let Some(sliding_display) = world
            .resource::<SpaceSwitch>()
            .0
            .as_ref()
            .map(|pending| pending.display)
        else {
            return;
        };
        if world
            .get_resource::<Overview>()
            .is_some_and(Overview::is_open)
        {
            return;
        }
        let Some((display, stop)) = owner_of_clicked(world, window) else {
            return;
        };
        if display == sliding_display {
            return;
        }
        world.entity_mut(display).insert(ActiveDisplayMarker);
        world.resource_mut::<Self>().0 = Some(Goal::new(display, stop, Some(window)));
    }
}

fn owner_of_clicked(world: &mut World, window: Entity) -> Option<(Entity, Entity)> {
    let tiled = world
        .query::<(Entity, &LayoutStrip, &ChildOf)>()
        .iter(world)
        .find_map(|(stop, strip, parent)| {
            strip.contains(window).then_some((parent.parent(), stop))
        });
    if tiled.is_some() {
        return tiled;
    }
    let center = world.get::<Window>(window)?.frame().center();
    let display = world
        .query::<(Entity, &Display)>()
        .iter(world)
        .find_map(|(entity, display)| display.bounds().contains(center).then_some(entity))?;
    let stop = Desktops::shown_strip(world, display)?;
    Some((display, stop))
}

/// The switch that macOS has not finished, if there is one.
#[derive(Debug, Default, Resource)]
pub(crate) struct SpaceSwitch(Option<Pending>);

#[derive(Debug)]
struct Pending {
    display: Entity,
    target: Entity,
    on_the_way: Vec<WorkspaceId>,
    visit: Option<Visit>,
    left: bool,
    since: Duration,
    asked: Duration,
}

impl SpaceSwitch {
    pub(crate) fn is_pending(&self) -> bool {
        self.0.is_some()
    }

    pub(crate) fn target_on(&self, display: Entity) -> Option<Entity> {
        let pending = self.0.as_ref()?;
        (pending.display == display).then_some(pending.target)
    }

    pub(super) fn is_needed(world: &World, display: Entity, target: Entity) -> bool {
        world.resource::<Self>().target_on(display).is_some()
            || shown_on(world, display).map(|(space, _)| space) != space_of(world, target)
    }

    pub(crate) fn begin(world: &mut World, display: Entity, target: Entity) {
        let (Some(space), Some((shown, bounds))) =
            (space_of(world, target), shown_on(world, display))
        else {
            return;
        };
        let mut on_the_way = vec![shown];
        if let Some(before) = world.resource_mut::<Self>().0.take()
            && before.display == display
        {
            on_the_way.extend(before.on_the_way);
            on_the_way.extend(space_of(world, before.target));
        }
        ask(world, target, (space, bounds));
        let now = world.resource::<Time>().elapsed();
        world.resource_mut::<Self>().0 = Some(Pending {
            display,
            target,
            on_the_way,
            visit: Visit::to(world, target),
            left: shown != space,
            since: now,
            asked: now,
        });
    }
}

fn ask(world: &mut World, target: Entity, (space, bounds): (WorkspaceId, IRect)) {
    debug!("asking macOS for Space {space}");
    if world.get::<NativeFullscreenMarker>(target).is_none() {
        let window_manager = world.resource::<WindowManager>();
        if let Err(err) = window_manager.switch_to_space(space, bounds) {
            warn!("can not ask macOS for Space {space}: {err}");
        }
    } else if let Some(window) = focus_of(world, target) {
        let app = world.get::<ChildOf>(window).map(ChildOf::parent);
        if let Some(app) = app.and_then(|app| world.get::<Application>(app)) {
            world
                .resource::<WindowManager>()
                .activate_application(app.pid());
        }
        world.trigger(FocusWindow {
            entity: window,
            raise: true,
        });
    }
}

fn space_of(world: &World, strip: Entity) -> Option<WorkspaceId> {
    world.get::<LayoutStrip>(strip).map(LayoutStrip::id)
}

fn shown_on(world: &World, display: Entity) -> Option<(WorkspaceId, IRect)> {
    let display = world.get::<Display>(display)?;
    let space = world
        .resource::<WindowManager>()
        .active_display_space(display.id())
        .ok()?;
    Some((space, display.bounds()))
}

fn take_goal_if_closed(world: &mut World) -> Option<Goal> {
    (!world
        .get_resource::<Overview>()
        .is_some_and(Overview::is_open))
    .then(|| world.resource_mut::<KeyboardGoal>().0.take())
    .flatten()
}

pub(super) fn finish_space_switch(world: &mut World) {
    let now = world.resource::<Time>().elapsed();
    let Some(mut pending) = world.resource_mut::<SpaceSwitch>().0.take() else {
        return;
    };
    if let Some(visit) = &pending.visit
        && Visit::to(world, pending.target).is_none()
    {
        world.resource::<WindowManager>().finish_space_switch();
        let goal = take_goal_if_closed(world);
        let owned = goal.is_some_and(|goal| goal.display == pending.display);
        if owned {
            match visit.open_window(world) {
                Some(window) => {
                    FocusHold::begin(world, Some(window));
                    focus_or_nothing(world, Some(window));
                }
                None => keep_shown(world, pending.display),
            }
        }
        world
            .entity_mut(pending.display)
            .insert(visit.clone().ends_at(now, !owned));
        if let Some(goal) = goal.filter(|goal| goal.display != pending.display) {
            deliver(world, goal);
        }
        return;
    }
    let waited = now.saturating_sub(pending.since);
    let shown = shown_on(world, pending.display).map(|(space, _)| space);
    let space = space_of(world, pending.target);
    let arrived = shown.is_some() && shown == space;
    pending.left |= !arrived;
    if arrived && (pending.left || waited >= TURN_BACK) {
        world.resource::<WindowManager>().finish_space_switch();
        let goal = take_goal_if_closed(world);
        if goal.is_none_or(|goal| goal.display != pending.display)
            && world
                .get::<NativeFullscreenMarker>(pending.target)
                .is_none()
            && let Err(err) = world.run_system_cached_with(show_beside_the_keyboard, pending.target)
        {
            warn!("can not show a desktop: {err}");
        }
        if let Some(goal) = goal {
            deliver(world, goal);
        }
        return;
    }
    let elsewhere = shown.is_none_or(|shown| !pending.on_the_way.contains(&shown));
    if arrived || (space.is_some() && !elsewhere && waited < WAIT) {
        if !arrived
            && now.saturating_sub(pending.asked) >= ASK_AGAIN
            && let Some(space) = space
            && let Some((_, bounds)) = shown_on(world, pending.display)
        {
            let full_screen = world
                .get::<NativeFullscreenMarker>(pending.target)
                .is_some();
            let overview_open = world
                .get_resource::<Overview>()
                .is_some_and(Overview::is_open);
            let goal_here = world
                .resource::<KeyboardGoal>()
                .target()
                .is_some_and(|(display, _)| display == pending.display);
            if !full_screen || overview_open || goal_here {
                ask(world, pending.target, (space, bounds));
            }
            pending.asked = now;
        }
        world.resource_mut::<SpaceSwitch>().0 = Some(pending);
        return;
    }
    debug!("macOS shows Space {shown:?} instead of {space:?}");
    world.resource::<WindowManager>().finish_space_switch();
    let Some(goal) = take_goal_if_closed(world) else {
        return;
    };
    if goal.display != pending.display {
        deliver(world, goal);
    } else if elsewhere {
        follow_macos(world);
    } else {
        keep_shown(world, pending.display);
    }
}

fn deliver(world: &mut World, goal: Goal) {
    let Some(strip) = world
        .get::<LayoutStrip>(goal.stop)
        .filter(|_| world.get::<Display>(goal.display).is_some())
    else {
        return;
    };
    let window = goal
        .window
        .filter(|&window| world.get::<Window>(window).is_some());
    let tiled = window.is_some_and(|entity| strip.contains(entity));
    let focus_seen = window.is_none()
        && world
            .get::<DesktopFocus>(goal.stop)
            .is_some_and(|df| df.seen(strip).is_some());
    let was_hidden =
        !strip.is_fullscreen() && world.get::<SelectedVirtualMarker>(goal.stop).is_none();
    let focus = window.or_else(|| focus_of(world, goal.stop));
    let focus_in_sight = focus.is_some_and(|entity| {
        let frame = world.get::<Window>(entity).map(|w| w.frame());
        let bounds = world.get::<Display>(goal.display).map(Display::bounds);
        matches!((frame, bounds), (Some(frame), Some(bounds)) if is_in_sight(frame, &[bounds]))
    });
    if let Some(entity) = window.filter(|_| tiled) {
        set_desktop_focus(world, goal.stop, entity, false);
    }
    if was_hidden || world.get::<PreviousStripPosition>(goal.stop).is_some() {
        world
            .entity_mut(goal.stop)
            .remove::<ActiveWorkspaceMarker>();
    }
    world.entity_mut(goal.display).insert(ActiveDisplayMarker);
    world
        .entity_mut(goal.stop)
        .insert((ActiveWorkspaceMarker, PointerFollowsFocus));
    world.flush();
    FocusHold::begin(world, focus);
    if window.is_some() || !was_hidden {
        if let Some(entity) = focus.filter(|_| focus_seen && focus_in_sight) {
            spawn_restore_focus_guard(entity, &mut world.commands());
            world.flush();
        }
        focus_or_nothing(world, focus);
        if let Some(entity) = window.filter(|_| tiled) {
            if was_hidden {
                world.commands().ensure_visible_snap(entity, true);
            } else {
                world.commands().reshuffle_around(entity);
            }
            world.flush();
        } else if let Some(entity) = focus.filter(|_| !was_hidden && !focus_in_sight)
            && world
                .get::<LayoutStrip>(goal.stop)
                .is_some_and(|strip| !strip.is_fullscreen() && strip.contains(entity))
        {
            world.commands().reshuffle_around(entity);
            world.flush();
        }
    }
}

fn keep_shown(world: &mut World, display: Entity) {
    if let Some(shown) = Desktops::shown_strip(world, display) {
        deliver(world, Goal::new(display, shown, None));
    }
}

pub(crate) fn follow_macos(world: &mut World) {
    world.write_message(Event::DisplayChanged);
    ask_for_the_focus(world);
}

fn ask_for_the_focus(world: &mut World) {
    let front = world
        .query::<&Application>()
        .iter(world)
        .find(|app| app.is_frontmost())
        .map(|app| app.psn());
    if let Some(psn) = front {
        world.write_message(Event::ApplicationFrontSwitched { psn });
    }
}
