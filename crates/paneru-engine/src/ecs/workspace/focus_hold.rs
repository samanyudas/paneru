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
//! A window that opens on a hidden desktop, because a `[windows]` rule says so,
//! gets the keyboard from macOS, and its app can come to the front a while later.
//! The user did not choose that, so its reports do not count for a moment.

use bevy::ecs::entity::{Entity, EntityHashSet};
use bevy::ecs::hierarchy::ChildOf;
use bevy::ecs::lifecycle::Add;
use bevy::ecs::observer::On;
use bevy::ecs::query::{Has, Or, With, Without};
use bevy::ecs::resource::Resource;
use bevy::ecs::system::{Query, Res, ResMut};
use bevy::ecs::world::World;
use bevy::time::Time;
use std::time::Duration;
use tracing::{debug, warn};

use super::desktops::Desktops;
use crate::ecs::focus::PendingSameAppFocus;
use crate::ecs::layout::LayoutStrip;
use crate::ecs::{
    ActiveWorkspaceMarker, EnsureVisibleMarker, FocusedMarker, FrontSwitchQuestion,
    NativeFullscreenMarker, ReshuffleAroundMarker, SelectedVirtualMarker, SpawnCommandsExt,
    WindowFocusQuestion,
};
use crate::events::Event;
use crate::manager::{Application, Display, Window, WindowManager};
use crate::platform::WorkspaceId;

/// How long macOS gets to report the focus. It takes well under this.
const ANSWER_WAIT: Duration = Duration::from_millis(350);
/// How long it gets when an app is busy, and an app to come to the front after it
/// opened a window.
const BUSY_WAIT: Duration = Duration::from_secs(2);

/// The focus that macOS has not confirmed yet, if there is one.
#[derive(Debug, Default, Resource)]
pub(crate) struct FocusHold {
    held: Option<Held>,
    /// The windows that opened out of view and have not been bounced yet.
    newcomers: Vec<Newcomer>,
    /// A newly spawned window whose focus report arrived before it joined a strip.
    unplaced_focus: Option<Entity>,
}

#[derive(Clone, Copy, Debug)]
struct Newcomer {
    window: Entity,
    since: Duration,
    /// A report for this newcomer was already refused in this frame; `ask_again`
    /// transfers protection to `held` and retires the newcomer.
    refused: bool,
}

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
        let mut hold = world.resource_mut::<Self>();
        hold.unplaced_focus = None;
        hold.newcomers.retain(|entry| focus != Some(entry.window));
        hold.held = Some(Held {
            focus,
            heir: None,
            known,
            space,
            since,
        });
    }

    /// Notes that macOS reported focus on a newly spawned window before it
    /// joined any strip (for example while waiting for its full-screen button).
    pub(crate) fn note_unplaced_focus(&mut self, window: Entity) {
        self.unplaced_focus = Some(window);
    }

    /// Clears any recorded unplaced focus once macOS focus is confirmed elsewhere.
    pub(crate) fn clear_unplaced_focus(&mut self) {
        self.unplaced_focus = None;
    }

    /// Gives the focus to `heir` if it turns out during the hold that `window` has
    /// closed.
    pub(super) fn falls_to(&mut self, window: Entity, heir: Entity) {
        if let Some(held) = &mut self.held {
            held.heir = Some((window, heir));
        }
    }

    /// Whether the engine put the focus on `window`, and macOS has yet to say so.
    pub(super) fn is_on(&self, window: Entity) -> bool {
        self.held
            .as_ref()
            .is_some_and(|held| held.focus == Some(window))
    }

    /// Takes a report that `window` has the focus. Returns whether it counts,
    /// and then the hold is over. `shares_tabs` tells whether two windows are
    /// tabs of one group.
    pub(crate) fn accepts(
        &mut self,
        window: Entity,
        shares_tabs: impl FnOnce(Entity, Entity) -> bool,
    ) -> bool {
        if let Some(entry) = self
            .newcomers
            .iter_mut()
            .find(|entry| entry.window == window)
        {
            entry.refused = true;
            return false;
        }
        let refused = self.held.as_ref().is_some_and(|held| {
            held.known.contains(&window)
                && held
                    .focus
                    .is_none_or(|focus| focus != window && !shares_tabs(focus, window))
        });
        if !refused {
            self.held = None;
        }
        !refused
    }

    /// Ends the hold once another native Space is in view.
    pub(crate) fn stay_in(&mut self, space: Option<WorkspaceId>) {
        self.held.take_if(|held| held.space != space);
    }

    /// Ends the hold, because the user chose a focus.
    pub(crate) fn release(&mut self) {
        *self = Self::default();
    }

    /// Ends the hold after a user click or Mission Control exit. Clicking an
    /// existing non-newcomer window keeps pending newcomers held; clicking
    /// outside any tracked window (such as the Dock or menu bar) ends both.
    pub(crate) fn release_for(&mut self, clicked: Option<Entity>) {
        self.held = None;
        self.unplaced_focus = None;
        match clicked {
            None => self.newcomers.clear(),
            Some(window) => self.newcomers.retain(|entry| entry.window != window),
        }
    }

    /// Whether the user can choose a focus with `event`, so that the reports
    /// after it count.
    pub(crate) fn is_choice(event: &Event) -> bool {
        matches!(event, Event::MouseDown { .. } | Event::MissionControlExit)
    }

    /// Asks macOS for the held focus again, or for the one that the user has when
    /// a hidden newcomer tried to take it while the overview is closed.
    pub(crate) fn ask_again(world: &mut World) {
        if world.resource::<Self>().held.is_none() {
            let open = world
                .get_resource::<crate::ecs::overview::Overview>()
                .is_some_and(crate::ecs::overview::Overview::is_open);
            if open
                || world
                    .resource::<super::space_switch::KeyboardGoal>()
                    .is_pending()
                || world.resource::<Self>().newcomers.is_empty()
            {
                return;
            }
            let mut focused = world.query_filtered::<Entity, With<FocusedMarker>>();
            let focused = focused.iter(world).next();
            Self::begin(world, focused);
        }
        {
            let mut hold = world.resource_mut::<Self>();
            let Self {
                held, newcomers, ..
            } = &mut *hold;
            if let Some(held) = held.as_mut() {
                newcomers.retain(|entry| {
                    if entry.refused {
                        held.known.insert(entry.window);
                        false
                    } else {
                        true
                    }
                });
            }
        }
        match world
            .resource::<Self>()
            .held
            .as_ref()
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
        let named = world.resource::<Self>().held.as_ref();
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

/// Whether `window` already holds the keyboard in the engine or macOS (including
/// when a focus report arrived while it had not yet joined any strip).
pub(crate) fn window_took_keyboard(world: &World, window: Entity) -> bool {
    if world.get::<FocusedMarker>(window).is_some()
        || world.resource::<FocusHold>().unplaced_focus == Some(window)
    {
        return true;
    }
    let Some(app_entity) = world.get::<ChildOf>(window).map(ChildOf::parent) else {
        return false;
    };
    let Some(app) = world.get::<Application>(app_entity) else {
        return false;
    };
    if !app.is_frontmost() {
        return false;
    }
    let id = world.get::<Window>(window).map(|w| w.id());
    app.ask_focused_window_id()
        .take()
        .and_then(Result::ok)
        .is_some_and(|focused| Some(focused) == id)
}

/// Keeps the user where they are when `window`, which has just opened, is on a
/// hidden desktop (either another desktop of its Space is selected, or its
/// display currently shows another Space such as a full-screen window).
///
/// This is the single place that decides keyboard ownership after a rule parks a
/// newly opened window: if `window` already took the keyboard (for example while
/// waiting for its full-screen button), focus returns to the user's window now
/// under a `Held` guard; otherwise `window` is recorded as a newcomer until its
/// initial activation arrives and bounces back.
pub(crate) fn stay_when_hidden(world: &mut World, window: Entity, had_keyboard: bool) {
    let strip = world
        .query_filtered::<(
            &LayoutStrip,
            &ChildOf,
            Has<SelectedVirtualMarker>,
        ), Without<NativeFullscreenMarker>>()
        .iter(world)
        .find(|(strip, ..)| strip.contains(window))
        .map(|(strip, parent, selected)| (strip.id(), parent.parent(), selected));
    let Some((space, display, selected)) = strip else {
        return;
    };
    let shown_space = world.get::<Display>(display).and_then(|display| {
        world
            .resource::<WindowManager>()
            .active_display_space(display.id())
            .ok()
    });
    let in_shown_space = shown_space.is_none_or(|shown| {
        shown == space
            || world.get::<Window>(window).is_some_and(|win| {
                world
                    .resource::<WindowManager>()
                    .windows_in_workspace(shown)
                    .is_ok_and(|listed| listed.contains(&win.id()))
            })
    });
    let took_keyboard = had_keyboard || window_took_keyboard(world, window);
    {
        let mut hold = world.resource_mut::<FocusHold>();
        if hold.unplaced_focus == Some(window) {
            hold.unplaced_focus = None;
        }
    }
    if selected && in_shown_space {
        return;
    }
    // Both would bring its desktop into view.
    world
        .entity_mut(window)
        .remove::<(ReshuffleAroundMarker, EnsureVisibleMarker)>();
    if took_keyboard {
        let open = world
            .get_resource::<crate::ecs::overview::Overview>()
            .is_some_and(crate::ecs::overview::Overview::is_open);
        if !open
            && !world
                .resource::<super::space_switch::KeyboardGoal>()
                .is_pending()
            && world.resource::<FocusHold>().held.is_none()
        {
            let focused = world
                .query_filtered::<Entity, With<FocusedMarker>>()
                .iter(world)
                .find(|&other| other != window);
            FocusHold::begin(world, focused);
            focus_or_nothing(world, focused);
        }
        return;
    }
    let now = world.resource::<Time>().elapsed();
    let mut hold = world.resource_mut::<FocusHold>();
    if !hold.newcomers.iter().any(|entry| entry.window == window) {
        hold.newcomers.push(Newcomer {
            window,
            since: now,
            refused: false,
        });
    }
}

/// A focus command of the user moves the hold to its window.
pub(super) fn follow_own_focus(focused: On<Add<FocusedMarker>>, mut hold: ResMut<FocusHold>) {
    hold.newcomers
        .retain(|entry| entry.window != focused.entity);
    if let Some(held) = &mut hold.held {
        held.focus = Some(focused.entity);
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
    if !matches!(hold.held, Some(Held { focus: None, .. })) {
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
        hold.held = None;
    }
}

/// Lets the reports of the windows that opened out of view count after a while.
pub(super) fn end_newcomers(mut hold: ResMut<FocusHold>, time: Res<Time>) {
    let now = time.elapsed();
    let is_new = |entry: &Newcomer| now.saturating_sub(entry.since) < BUSY_WAIT;
    if hold.newcomers.iter().any(|entry| !is_new(entry)) {
        hold.newcomers.retain(is_new);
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
    let Some(Held { focus, since, .. }) = hold.held else {
        return;
    };
    let busy = !questions.is_empty()
        || focus
            .and_then(|window| windows.get(window).ok())
            .is_some_and(|window| window.write_pending());
    let wait = if busy { BUSY_WAIT } else { ANSWER_WAIT };
    if time.elapsed().saturating_sub(since) >= wait {
        debug!("macOS did not report the focus, so the next report counts");
        hold.held = None;
    }
}
