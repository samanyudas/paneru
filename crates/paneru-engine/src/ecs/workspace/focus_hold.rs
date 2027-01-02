//! Keeps the keyboard where the user is while the desktop in view changes.
//!
//! macOS reports a focus without its cause. A window that gets the keyboard on
//! its own, because another one closed or its app came to the front, looks the
//! same as one that the user picked. So from the moment the engine asks for a
//! focus until macOS says that it is there, a report for another window is an
//! older one, or macOS' own choice: the engine drops it and asks again.
//!
//! The first report that counts ends the hold. A click, a change of the native
//! Space, and a focus command end it or move it, too. On an empty desktop the
//! answer is Finder in front without a focused window: a report counts only
//! while its app is in front, so from then on the user must have picked it. The
//! time limit is only for an answer that never comes.
//!
//! While a display is on its way to another native Space, the focus of the new
//! one is not asked for yet, and no report counts.

use bevy::ecs::entity::{Entity, EntityHashSet};
use bevy::ecs::hierarchy::ChildOf;
use bevy::ecs::lifecycle::Add;
use bevy::ecs::observer::On;
use bevy::ecs::query::{Or, With};
use bevy::ecs::resource::Resource;
use bevy::ecs::system::{Query, Res, ResMut};
use bevy::ecs::world::World;
use bevy::time::Time;
use std::time::Duration;
use tracing::{debug, warn};

use super::desktops::Desktops;
use super::space_switch::SpaceSwitch;
use crate::ecs::focus::PendingSameAppFocus;
use crate::ecs::layout::LayoutStrip;
use crate::ecs::{
    ActiveWorkspaceMarker, FocusedMarker, FrontSwitchQuestion, SpawnCommandsExt,
    WindowFocusQuestion,
};
use crate::events::Event;
use crate::manager::{Application, Display, Window, WindowManager};
use crate::platform::WorkspaceId;

/// How long macOS gets to report the focus. It takes well under this.
const ANSWER_WAIT: Duration = Duration::from_millis(350);
/// How long it gets when an app is busy.
const BUSY_WAIT: Duration = Duration::from_secs(2);

/// The focus that macOS has not confirmed yet, if there is one.
#[derive(Debug, Default, Resource)]
pub(crate) struct FocusHold(Option<Held>);

#[derive(Debug)]
struct Held {
    /// The window that gets the focus, or `None` on an empty desktop.
    focus: Option<Entity>,
    /// A window that can turn out to have closed, and the one that has the focus
    /// then.
    heir: Option<(Entity, Entity)>,
    /// The windows that were there. A new one takes the focus as ever.
    known: EntityHashSet,
    /// The native Space that was in view.
    space: Option<WorkspaceId>,
    since: Duration,
    /// Another Space comes into view first. See [`SpaceSwitch`].
    ///
    /// [`SpaceSwitch`]: super::space_switch::SpaceSwitch
    waits_for_space: bool,
}

impl FocusHold {
    /// Holds the focus at `focus` from now on.
    pub(crate) fn begin(world: &mut World, focus: Option<Entity>) {
        let known = world
            .query_filtered::<Entity, With<Window>>()
            .iter(world)
            .collect();
        let space = world
            .query_filtered::<&LayoutStrip, With<ActiveWorkspaceMarker>>()
            .iter(world)
            .next()
            .map(LayoutStrip::id);
        let since = world.resource::<Time>().elapsed();
        world.insert_resource(Self(Some(Held {
            focus,
            heir: None,
            known,
            space,
            since,
            waits_for_space: false,
        })));
    }

    /// Gives the focus to `heir` if it turns out during the hold that `window` has
    /// closed.
    pub(super) fn falls_to(&mut self, window: Entity, heir: Entity) {
        if let Some(held) = &mut self.0 {
            held.heir = Some((window, heir));
        }
    }

    /// Lets no report count until the switch to another Space has ended.
    pub(super) fn wait_for_space(world: &mut World) {
        Self::begin(world, None);
        if let Some(held) = &mut world.resource_mut::<Self>().0 {
            held.waits_for_space = true;
        }
    }

    /// Ends [`Self::wait_for_space`]. Returns whether it still went on, so that
    /// the user has not chosen a focus meanwhile.
    pub(super) fn end_wait(world: &mut World) -> bool {
        let held = world.resource_mut::<Self>().0.take();
        held.is_some_and(|held| held.waits_for_space)
    }

    /// Whether macOS has yet to say that the focus is where the engine put it.
    pub(crate) fn is_held(&self) -> bool {
        self.0.is_some()
    }

    /// Whether the engine put the focus on `window`, and macOS has yet to say so.
    pub(super) fn is_on(&self, window: Entity) -> bool {
        self.0
            .as_ref()
            .is_some_and(|held| held.focus == Some(window))
    }

    /// Whether no report counts, because another Space comes into view first.
    pub(crate) fn waits_for_space(&self) -> bool {
        self.0.as_ref().is_some_and(|held| held.waits_for_space)
    }

    /// Takes a report that `window` has the focus. Returns whether it counts,
    /// and then the hold is over. `shares_tabs` tells whether two windows are
    /// tabs of one group. While `overview` is open, only a focus that the
    /// engine itself asked for counts.
    pub(crate) fn accepts(
        &mut self,
        window: Entity,
        overview: bool,
        shares_tabs: impl FnOnce(Entity, Entity) -> bool,
    ) -> bool {
        let refused = match &self.0 {
            None => overview,
            Some(held) => {
                (overview || held.known.contains(&window))
                    && (held.waits_for_space
                        || held
                            .focus
                            .is_none_or(|focus| focus != window && !shares_tabs(focus, window)))
            }
        };
        if !refused {
            self.0 = None;
        }
        !refused
    }

    /// Ends the hold once another native Space is in view.
    pub(crate) fn stay_in(&mut self, space: Option<WorkspaceId>) {
        self.0
            .take_if(|held| !held.waits_for_space && held.space != space);
    }

    /// Ends the hold, because the user chose a focus.
    pub(crate) fn release(&mut self) {
        self.0 = None;
    }

    /// Whether the user can choose a focus with `event`, so that the reports
    /// after it count.
    pub(crate) fn is_choice(event: &Event) -> bool {
        matches!(event, Event::MouseDown { .. } | Event::MissionControlExit)
    }

    /// Asks macOS for the held focus again.
    pub(crate) fn ask_again(world: &mut World) {
        let held = world.resource::<Self>().0.as_ref();
        match held
            .filter(|held| !held.waits_for_space)
            .map(|held| held.focus)
        {
            Some(Some(window)) => world.commands().focus_entity(window, true),
            Some(None) => focus_nothing(world),
            None => {}
        }
    }

    /// Holds the focus after `departing` went away, with the window that took
    /// over from them, or without one when the desktop in view is empty now.
    /// macOS picks a window by itself then, which can be one of a hidden
    /// desktop. With a single desktop there is none, so nothing is held.
    pub(crate) fn after_departure(world: &mut World, departing: &EntityHashSet) {
        let Some(shown) = Desktops::in_view(world).and_then(|desktops| desktops.shown_of_several())
        else {
            return;
        };
        let named = world.resource::<Self>().0.as_ref();
        if let Some((_, heir)) = named
            .and_then(|held| held.heir)
            .filter(|(window, _)| departing.contains(window))
            && !departing.contains(&heir)
            && world
                .get::<LayoutStrip>(shown)
                .is_some_and(|strip| strip.contains(heir))
        {
            focus_or_nothing(world, Some(heir));
        }
        let heir = world
            .query_filtered::<Entity, With<FocusedMarker>>()
            .iter(world)
            .find(|window| !departing.contains(window));
        let empty = world.get::<LayoutStrip>(shown).is_some_and(|strip| {
            strip
                .all_windows()
                .iter()
                .all(|window| departing.contains(window))
        });
        if heir.is_none() && !empty {
            return;
        }
        Self::begin(world, heir);
        if heir.is_none() {
            focus_nothing(world);
        }
    }
}

/// Asks macOS to focus `focus`, or no window, also when the engine has it so.
pub(super) fn focus_or_nothing(world: &mut World, focus: Option<Entity>) {
    match focus {
        Some(window) => world.commands().focus_entity_for_command(window, true),
        None => focus_nothing(world),
    }
    world.flush();
}

/// Takes the focus from every window, as on an empty desktop.
pub(crate) fn focus_nothing(world: &mut World) {
    let focused = world
        .query_filtered::<Entity, With<FocusedMarker>>()
        .iter(world)
        .collect::<Vec<_>>();
    for window in focused {
        world.entity_mut(window).remove::<FocusedMarker>();
    }
    world.remove_resource::<PendingSameAppFocus>();
    let Some(display) = world
        .query_filtered::<&ChildOf, (With<LayoutStrip>, With<ActiveWorkspaceMarker>)>()
        .iter(world)
        .next()
        .map(ChildOf::parent)
    else {
        return;
    };
    let Some(bounds) = world.get::<Display>(display).map(Display::bounds) else {
        return;
    };
    if let Err(err) = world.resource::<WindowManager>().focus_desktop(bounds) {
        warn!("can not focus the empty desktop: {err}");
    }
}

/// A focus command of the user moves the hold to its window. If it lands on
/// another display than a pending Space switch, that switch yields the keyboard.
pub(super) fn follow_own_focus(
    focused: On<Add<FocusedMarker>>,
    strips: Query<(&ChildOf, &LayoutStrip)>,
    mut hold: ResMut<FocusHold>,
    mut switch: ResMut<SpaceSwitch>,
) {
    if let Some(held) = &mut hold.0 {
        held.focus = Some(focused.entity);
        if held.waits_for_space {
            let display = strips
                .iter()
                .find(|(_, strip)| strip.contains(focused.entity))
                .map(|(parent, _)| parent.parent());
            if switch.yield_keyboard(display) {
                held.waits_for_space = false;
            }
        }
    }
}

type FocusQuestions<'w, 's> =
    Query<'w, 's, (), Or<(With<FrontSwitchQuestion>, With<WindowFocusQuestion>)>>;

/// Ends the hold of an empty desktop once Finder is in front and says that it
/// has no focused window.
pub(super) fn end_hold_at_finder(
    mut hold: ResMut<FocusHold>,
    questions: Query<&FrontSwitchQuestion>,
    apps: Query<&Application>,
) {
    if !matches!(hold.0, Some(Held { focus: None, .. })) {
        return;
    }
    let at_finder = questions.iter().any(|question| {
        question.no_window
            && apps.get(question.app).is_ok_and(|app| {
                app.is_frontmost() && app.bundle_id().as_deref() == Some("com.apple.finder")
            })
    });
    if at_finder {
        debug!("no window has the focus, as on an empty desktop");
        hold.0 = None;
    }
}

/// Ends a hold that macOS does not answer. An app that still owes an answer, or
/// that has not moved the window yet, gets longer.
pub(super) fn end_unanswered_hold(
    mut hold: ResMut<FocusHold>,
    questions: FocusQuestions,
    windows: Query<&Window>,
    time: Res<Time>,
) {
    let Some(Held { focus, since, .. }) = hold.0 else {
        return;
    };
    let busy = !questions.is_empty()
        || focus
            .and_then(|window| windows.get(window).ok())
            .is_some_and(|window| window.write_pending());
    let wait = if busy { BUSY_WAIT } else { ANSWER_WAIT };
    if time.elapsed().saturating_sub(since) >= wait {
        debug!("macOS did not report the focus, so the next report counts");
        hold.0 = None;
    }
}
