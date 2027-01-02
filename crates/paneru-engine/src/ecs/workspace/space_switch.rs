//! A switch to another native Space that macOS has not finished: to a
//! full-screen window, or from one to a desktop or to another one.
//!
//! The engine asks, and macOS answers later, or never, or shows yet another
//! Space because the user went there. So nothing of the engine changes before
//! the display shows the Space, and what the display shows decides in the end.

use bevy::ecs::entity::Entity;
use bevy::ecs::hierarchy::ChildOf;
use bevy::ecs::query::With;
use bevy::ecs::resource::Resource;
use bevy::ecs::world::World;
use bevy::math::IRect;
use bevy::time::Time;
use std::time::Duration;
use tracing::{debug, warn};

use super::desktops::focus_of;
use super::focus_hold::{FocusHold, focus_or_nothing};
use super::full_screen::Visit;
use super::show_beside_the_keyboard;
use crate::ecs::focus::FocusWindow;
use crate::ecs::layout::LayoutStrip;
use crate::ecs::{
    ActiveDisplayMarker, ActiveWorkspaceMarker, NativeFullscreenMarker, PointerFollowsFocus,
    SelectedVirtualMarker,
};
use crate::events::Event;
use crate::manager::{Application, Display, Window, WindowManager};
use crate::platform::WorkspaceId;

/// How long macOS gets to show the Space. A busy app can take more than a
/// second to come to the front.
const WAIT: Duration = Duration::from_secs(3);
/// How long the engine waits before it asks again. macOS can lose the request,
/// as when another app comes to the front in the same moment.
const ASK_AGAIN: Duration = Duration::from_secs(1);
/// When the user turns back before macOS has left the Space, macOS can still
/// leave it for what was asked first. It starts to do that within this time.
const TURN_BACK: Duration = Duration::from_millis(500);

/// The switch that macOS has not finished, if there is one.
#[derive(Debug, Default, Resource)]
pub(crate) struct SpaceSwitch(Option<Pending>);

#[derive(Debug)]
struct Pending {
    display: Entity,
    /// The desktop or full-screen window to show.
    target: Entity,
    /// The Spaces that macOS can show before the one of the target: the one
    /// that the user left, and those that were asked for and passed.
    on_the_way: Vec<WorkspaceId>,
    /// The window in full screen, when that is the target.
    visit: Option<Visit>,
    /// Whether arriving at `target` takes the keyboard. Cleared when the user
    /// goes to another display.
    takes_keyboard: bool,
    /// A window on `target`'s Space that the user picked before macOS showed it.
    picked: Option<Entity>,
    /// Whether the display has shown another Space than the target's.
    left: bool,
    since: Duration,
    /// When the engine last asked.
    asked: Duration,
}

impl SpaceSwitch {
    pub(crate) fn is_pending(&self) -> bool {
        self.0.is_some()
    }

    /// Where `display` is going.
    pub(crate) fn target_on(&self, display: Entity) -> Option<Entity> {
        let pending = self.0.as_ref()?;
        (pending.display == display).then_some(pending.target)
    }

    /// The display and target that take the keyboard once macOS arrives.
    pub(crate) fn keyboard_target(&self) -> Option<(Entity, Entity)> {
        let pending = self.0.as_ref().filter(|pending| pending.takes_keyboard)?;
        Some((pending.display, pending.target))
    }

    /// Lets a switch on another display finish without taking the keyboard.
    /// Returns whether a switch yielded.
    pub(crate) fn yield_keyboard(&mut self, display: Option<Entity>) -> bool {
        let Some(pending) = self
            .0
            .as_mut()
            .filter(|pending| pending.takes_keyboard && Some(pending.display) != display)
        else {
            return false;
        };
        pending.takes_keyboard = false;
        pending.picked = None;
        true
    }

    /// Gives the keyboard to `display`'s pending switch, optionally on `window`.
    pub(crate) fn take_keyboard(&mut self, display: Entity, window: Option<Entity>) {
        if let Some(pending) = self.0.as_mut().filter(|pending| pending.display == display) {
            pending.takes_keyboard = true;
            if window.is_some() {
                pending.picked = window;
            }
        }
    }

    /// Whether `target` needs macOS: `display` shows another Space, or can be on
    /// its way to one.
    pub(super) fn is_needed(world: &World, display: Entity, target: Entity) -> bool {
        world.resource::<Self>().target_on(display).is_some()
            || shown_on(world, display).map(|(space, _)| space) != space_of(world, target)
    }

    /// Asks macOS for the Space of strip `target`, a desktop or a full-screen
    /// window of `display`.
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
        FocusHold::wait_for_space(world);
        ask(world, target, (space, bounds));
        let now = world.resource::<Time>().elapsed();
        let pending = Pending {
            display,
            target,
            on_the_way,
            visit: Visit::to(world, target),
            takes_keyboard: true,
            picked: None,
            left: shown != space,
            since: now,
            asked: now,
        };
        world.resource_mut::<Self>().0 = Some(pending);
    }
}

/// Asks macOS for `space`, the one of strip `target`, on the display with
/// `bounds`.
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

/// The Space that `display` shows, and its bounds.
fn shown_on(world: &World, display: Entity) -> Option<(WorkspaceId, IRect)> {
    let display = world.get::<Display>(display)?;
    let window_manager = world.resource::<WindowManager>();
    let space = window_manager.active_display_space(display.id()).ok()?;
    Some((space, display.bounds()))
}

/// Ends the switch once the display shows the Space, or another one that the
/// user went to, or when macOS does not answer.
pub(super) fn finish_space_switch(world: &mut World) {
    let now = world.resource::<Time>().elapsed();
    let Some(mut pending) = world.resource_mut::<SpaceSwitch>().0.take() else {
        return;
    };
    if let Some(visit) = &pending.visit
        && Visit::to(world, pending.target).is_none()
    {
        // The window left full screen first. Its desktop shows instead.
        world.resource::<WindowManager>().finish_space_switch();
        let left = !pending.takes_keyboard || !FocusHold::end_wait(world);
        if left {
            // The user has chosen a focus meanwhile.
        } else if let Some(window) = visit.open_window(world) {
            FocusHold::begin(world, Some(window));
            focus_or_nothing(world, Some(window));
        } else {
            keep_shown(world);
        }
        let visit = visit.clone().ends_at(now, left);
        world.entity_mut(pending.display).insert(visit);
        return;
    }
    let waited = now.saturating_sub(pending.since);
    let shown = shown_on(world, pending.display).map(|(space, _)| space);
    let space = space_of(world, pending.target);
    let arrived = shown.is_some() && shown == space;
    pending.left |= !arrived;
    if arrived && (pending.left || waited >= TURN_BACK) {
        world.resource::<WindowManager>().finish_space_switch();
        show_target(world, &pending);
        return;
    }
    let elsewhere = shown.is_none_or(|shown| !pending.on_the_way.contains(&shown));
    if arrived || (space.is_some() && !elsewhere && waited < WAIT) {
        if !arrived
            && now.saturating_sub(pending.asked) >= ASK_AGAIN
            && let Some(space) = space
            && let Some((_, bounds)) = shown_on(world, pending.display)
        {
            ask(world, pending.target, (space, bounds));
            pending.asked = now;
        }
        world.resource_mut::<SpaceSwitch>().0 = Some(pending);
        return;
    }
    debug!("macOS shows Space {shown:?} instead of {space:?}");
    world.resource::<WindowManager>().finish_space_switch();
    if !pending.takes_keyboard || !FocusHold::end_wait(world) {
        // The user has chosen a focus meanwhile.
    } else if elsewhere {
        ask_for_the_focus(world);
    } else {
        keep_shown(world);
    }
}

/// Shows `target`, now that its Space is in view.
fn show_target(world: &mut World, pending: &Pending) {
    let target = pending.target;
    let picked = pending
        .picked
        .filter(|&window| world.get::<Window>(window).is_some());
    let takes_keyboard = pending.takes_keyboard
        && (picked.is_some() || world.resource::<FocusHold>().waits_for_space());
    if !takes_keyboard {
        if world.get::<NativeFullscreenMarker>(target).is_none()
            && let Err(err) = world.run_system_cached_with(show_beside_the_keyboard, target)
        {
            warn!("can not show a desktop: {err}");
        }
        return;
    }
    // A desktop that was hidden gets its focus back with its place.
    let was_hidden = world.get::<NativeFullscreenMarker>(target).is_none()
        && world.get::<SelectedVirtualMarker>(target).is_none();
    let focus = picked.or_else(|| focus_of(world, target));
    world
        .entity_mut(pending.display)
        .insert(ActiveDisplayMarker);
    world
        .entity_mut(target)
        .insert((ActiveWorkspaceMarker, PointerFollowsFocus));
    FocusHold::begin(world, focus);
    if picked.is_some() || !was_hidden {
        focus_or_nothing(world, focus);
    }
}

/// Gives the keyboard back to what the display still shows.
fn keep_shown(world: &mut World) {
    let shown = world
        .query_filtered::<Entity, (With<LayoutStrip>, With<ActiveWorkspaceMarker>)>()
        .iter(world)
        .next();
    let focus = shown.and_then(|shown| focus_of(world, shown));
    FocusHold::begin(world, focus);
    focus_or_nothing(world, focus);
}

/// Goes where macOS has the keyboard. What it reported while the overview was
/// open did not count.
pub(crate) fn follow_macos(world: &mut World) {
    world.write_message(Event::DisplayChanged);
    ask_for_the_focus(world);
}

/// Asks the app in front for its focused window again. What it reported during
/// the switch did not count.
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
