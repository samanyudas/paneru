//! What a display shows once a window leaves full screen. Its desktop comes into
//! view with it, if the user was watching it, and otherwise nothing changes.
//!
//! macOS reports that in several steps, in any order: the Space of the desktops
//! comes into view, the window is in it, and the full-screen Space is gone. A
//! closed window is only gone. A swipe to the desktops looks the same at first,
//! but the window stays in full screen.
//!
//! What the user picks once the desktops are in view is newer than all that. The
//! window then goes to its desktop, and the view and the keyboard stay.

use bevy::ecs::component::Component;
use bevy::ecs::entity::Entity;
use bevy::ecs::hierarchy::ChildOf;
use bevy::ecs::message::MessageReader;
use bevy::ecs::query::{Or, With, Without};
use bevy::ecs::system::Query;
use bevy::ecs::world::World;
use bevy::time::Time;
use std::time::Duration;
use tracing::{debug, warn};

use super::desktops::{DesktopFocus, focus_of};
use super::focus_hold::{FocusHold, focus_or_nothing};
use super::parking::return_windows_to_their_places;
use super::row::{Row, home_of, keep_rows};
use super::show_beside_the_keyboard;
use super::space_switch::SpaceSwitch;
use crate::ecs::focus::FocusWindow;
use crate::ecs::layout::LayoutStrip;
use crate::ecs::params::Windows;
use crate::ecs::{
    ActiveDisplayMarker, ActiveWorkspaceMarker, FocusedMarker, FullscreenOrigin,
    NativeFullscreenMarker, RefreshWindowSizeOnFocus, SpawnCommandsExt,
};
use crate::events::Event;
use crate::manager::{Application, Display, Window, WindowManager};
use crate::platform::WorkspaceId;

/// How long after the Space of the desktops came into view macOS can still
/// report that the window left full screen.
const LATE: Duration = Duration::from_secs(1);

/// The full-screen window that a display shows, or showed until a moment ago.
#[derive(Clone, Component, Debug)]
pub(crate) struct Visit {
    strip: Entity,
    space: WorkspaceId,
    window: Entity,
    /// The desktop that it came from.
    home: Entity,
    /// The window that has the focus there without this one.
    heir: Option<Entity>,
    /// When the desktops came into view again.
    back: Option<Duration>,
    /// The user has gone on to something else since then.
    left: bool,
    /// The window that they clicked.
    clicked: Option<Entity>,
}

impl Visit {
    /// `None` when `strip` has no window in full screen.
    pub(super) fn to(world: &World, strip: Entity) -> Option<Self> {
        let marker = world.get::<NativeFullscreenMarker>(strip)?;
        let layout = world.get::<LayoutStrip>(strip)?;
        let display = world.get::<ChildOf>(strip)?.parent();
        let home = home_of(world, world.get::<Row>(display)?.strips(), marker)?;
        Some(Self {
            strip,
            space: layout.id(),
            window: layout.first().ok()?.top()?,
            home,
            heir: focus_of(world, home),
            back: None,
            left: false,
            clicked: None,
        })
    }

    /// The desktops came into view at `now`. `left` tells whether the user has
    /// picked a focus there.
    pub(super) fn ends_at(self, now: Duration, left: bool) -> Self {
        Self {
            back: Some(now),
            left,
            ..self
        }
    }

    pub(crate) fn needs_frame(&self) -> bool {
        self.back.is_some()
    }

    /// `None` once the window has closed.
    pub(super) fn open_window(&self, world: &World) -> Option<Entity> {
        world.get::<Window>(self.window).map(|_| self.window)
    }

    /// Whether the user has picked a focus since the desktops of `display` came
    /// into view, and which window that is, if macOS or a click named one.
    ///
    /// A window that leaves full screen has the keyboard when it returns, so
    /// another one has it then only by a choice of the user. On the way there
    /// macOS can name another window for a moment. After a window that closed, macOS gives
    /// it to one by itself, and only a click is a choice.
    fn choice_of_the_user(&self, world: &mut World, display: Entity) -> (bool, Option<Entity>) {
        let focused = window_with_the_keyboard(world).filter(|&focused| focused != self.window);
        let is_here = world
            .query_filtered::<&ChildOf, (With<LayoutStrip>, With<ActiveWorkspaceMarker>)>()
            .iter(world)
            .any(|parent| parent.parent() == display);
        let chose = self.left || (focused.is_some() && self.open_window(world).is_some());
        (is_here && chose, self.clicked.or(focused))
    }

    /// Whether the window is no longer in full screen, now that its display
    /// shows `space`.
    fn is_over(&self, world: &World, space: WorkspaceId) -> bool {
        let Some(window) = world.get::<Window>(self.window) else {
            return true;
        };
        let in_strip = world
            .get::<LayoutStrip>(self.strip)
            .is_some_and(|strip| strip.contains(self.window));
        !in_strip
            || world
                .resource::<WindowManager>()
                .windows_in_workspace(space)
                .is_ok_and(|listed| listed.contains(&window.id()))
    }
}

/// The window that macOS names as focused now. The one of its last report, when
/// the app in front does not answer at once.
fn window_with_the_keyboard(world: &mut World) -> Option<Entity> {
    let answer = world
        .query::<&Application>()
        .iter(world)
        .find(|app| app.is_frontmost())
        .and_then(|app| app.ask_focused_window_id().take());
    let named = answer.and_then(Result::ok).and_then(|id| {
        world
            .query::<(Entity, &Window)>()
            .iter(world)
            .find(|(_, window)| window.id() == id)
            .map(|(entity, _)| entity)
    });
    named.or_else(|| {
        world
            .query_filtered::<Entity, With<FocusedMarker>>()
            .iter(world)
            .next()
    })
}

/// Notes a click elsewhere than on the window that leaves full screen.
pub(super) fn note_clicks(
    mut messages: MessageReader<Event>,
    windows: Windows,
    mut visits: Query<&mut Visit>,
) {
    for event in messages.read().filter(|event| FocusHold::is_choice(event)) {
        let clicked = match event {
            Event::MouseDown { window_id, .. } => window_id.and_then(|id| windows.find(id)),
            _ => None,
        };
        let clicked = clicked.map(|(_, window)| window);
        for mut visit in visits.iter_mut().filter(|visit| visit.back.is_some()) {
            visit.left = clicked != Some(visit.window);
            visit.clicked = clicked;
        }
    }
}

/// How long after the desktops came into view Miri looks at their hidden
/// windows. Apps such as Chromium put theirs back in view then.
const APPS_ANSWER: Duration = Duration::from_millis(80);

/// On a display that shows a full-screen window, and after that until Miri has
/// looked at the hidden windows. Has the time at which the desktops came into
/// view.
#[derive(Component)]
pub(crate) struct HidesDesktops(Option<Duration>);

impl HidesDesktops {
    pub(crate) fn needs_frame(&self) -> bool {
        self.0.is_some()
    }
}

type Visits<'w, 's> = Query<
    'w,
    's,
    (),
    Or<(
        With<NativeFullscreenMarker>,
        With<Visit>,
        With<HidesDesktops>,
    )>,
>;

pub(super) fn has_visits(visits: Visits) -> bool {
    !visits.is_empty()
}

/// Notes which full-screen window each display shows, and shows its desktop when
/// it leaves full screen there. Looks at the hidden windows once the display
/// shows its desktops again.
pub(super) fn follow_visits(world: &mut World) {
    let now = world.resource::<Time>().elapsed();
    keep_rows(world);
    let displays = world
        .query::<(Entity, &Display)>()
        .iter(world)
        .map(|(entity, display)| (entity, display.id()))
        .collect::<Vec<_>>();
    for (display, id) in displays {
        let Ok(space) = world.resource::<WindowManager>().active_display_space(id) else {
            continue;
        };
        let shown = world
            .query_filtered::<(Entity, &LayoutStrip), With<NativeFullscreenMarker>>()
            .iter(world)
            .find(|(_, strip)| strip.id() == space)
            .map(|(strip, _)| strip);
        if let Some(strip) = shown {
            world.entity_mut(display).insert(HidesDesktops(None));
            // The user can be on the way to another desktop already.
            let leaves = world.resource::<SpaceSwitch>().target_on(display).is_some();
            if !leaves && let Some(visit) = Visit::to(world, strip) {
                world.entity_mut(display).insert(visit);
            }
            continue;
        }
        if let Some(mut hides) = world.get_mut::<HidesDesktops>(display)
            && now >= *hides.0.get_or_insert(now) + APPS_ANSWER
        {
            world.entity_mut(display).remove::<HidesDesktops>();
            if let Err(err) = world.run_system_cached(return_windows_to_their_places) {
                warn!("can not look at the hidden windows: {err}");
            }
        }
        // macOS can take the full-screen Space away while it still shows it.
        let Some(mut visit) = world
            .get_mut::<Visit>(display)
            .filter(|visit| visit.space != space)
        else {
            continue;
        };
        let back = *visit.back.get_or_insert(now);
        let visit = visit.clone();
        if visit.is_over(world, space) {
            world.entity_mut(display).remove::<Visit>();
            return_home(world, display, &visit, space);
        } else if now.saturating_sub(back) >= LATE {
            world.entity_mut(display).remove::<Visit>();
        }
    }
}

/// Shows the desktop that the window of `visit` came from, when `space` has
/// several and the user has picked nothing else. The window is there at once, so
/// that it has the focus. Until macOS says that the full-screen Space is gone,
/// its strip stays, without a window.
fn return_home(world: &mut World, display: Entity, visit: &Visit, space: WorkspaceId) {
    let &Visit {
        strip,
        window,
        home,
        heir,
        ..
    } = visit;
    let desktops = world
        .query_filtered::<(Entity, &LayoutStrip), Without<NativeFullscreenMarker>>()
        .iter(world)
        .filter(|(_, strip)| strip.id() == space)
        .map(|(desktop, _)| desktop)
        .collect::<Vec<_>>();
    if desktops.len() < 2 || !desktops.contains(&home) {
        return;
    }
    debug!("window {window} leaves full screen for desktop {home}");
    let (stays, choice) = visit.choice_of_the_user(world, display);
    let origin = world
        .get::<NativeFullscreenMarker>(strip)
        .and_then(|marker| marker.origin.clone());
    let place = origin.map(|origin| {
        let mut strips = world.query::<(Entity, &NativeFullscreenMarker)>();
        place_among(strips.iter(world), strip, &origin)
    });
    if let Some(mut full_screen) = world.get_mut::<LayoutStrip>(strip)
        && full_screen.contains(window)
    {
        full_screen.remove(window);
        world
            .entity_mut(strip)
            .insert(NativeFullscreenMarker { origin: None });
        if let Some(mut desktop) = world.get_mut::<LayoutStrip>(home) {
            match place {
                Some(index) => desktop.insert_at(index, window),
                None => desktop.append(window),
            }
        }
        world.entity_mut(window).insert(RefreshWindowSizeOnFocus);
        // The window with the keyboard stays in view.
        let in_view = choice.filter(|choice| {
            let desktop = world.get::<LayoutStrip>(home);
            stays && desktop.is_some_and(|desktop| desktop.contains(*choice))
        });
        world.commands().reshuffle_around(in_view.unwrap_or(window));
    }
    if stays {
        debug!("the user stays with {choice:?}");
        if choice.is_some() {
            FocusHold::begin(world, choice);
            focus_or_nothing(world, choice);
        }
        return;
    }
    // macOS can give the keyboard to another window before the engine hears that
    // this one closed.
    let focus = [Some(window), heir].into_iter().flatten().find(|&window| {
        world
            .get::<LayoutStrip>(home)
            .is_some_and(|desktop| desktop.contains(window))
    });
    if let Some(focus) = focus {
        world.entity_mut(home).insert(DesktopFocus::on(focus));
    }
    if show(world, home)
        && let Some(entity) = focus_of(world, home)
    {
        // macOS can have another app in front, or a window that just closed.
        world.trigger(FocusWindow {
            entity,
            raise: true,
        });
        // The engine can hear only now that the window closed.
        if let Some(heir) = heir {
            world.resource_mut::<FocusHold>().falls_to(window, heir);
        }
    }
}

/// The places of the other windows of `desktop` that are in full screen, in
/// order. `strip` is the full-screen window that does not count.
pub(super) fn others_of<'a>(
    strips: impl Iterator<Item = (Entity, &'a NativeFullscreenMarker)>,
    strip: Entity,
    desktop: Entity,
) -> Vec<usize> {
    let mut places = strips
        .filter(|(entity, _)| *entity != strip)
        .filter_map(|(_, marker)| marker.origin.as_ref())
        .filter(|origin| origin.layout_strip == desktop)
        .map(|origin| origin.index)
        .collect::<Vec<_>>();
    places.sort_unstable();
    places
}

/// Counts the windows of its desktop that were in full screen before the one of
/// `strip`, so that their places stay apart.
pub(super) fn count_others(world: &mut World, strip: Entity) {
    let mut strips = world.query::<(Entity, &NativeFullscreenMarker)>();
    let Some(desktop) = world
        .get::<NativeFullscreenMarker>(strip)
        .and_then(|marker| Some(marker.origin.as_ref()?.layout_strip))
    else {
        return;
    };
    let others = others_of(strips.iter(world), strip, desktop);
    if let Some(mut marker) = world.get_mut::<NativeFullscreenMarker>(strip)
        && let Some(origin) = marker.origin.as_mut()
    {
        for other in others {
            origin.index += usize::from(other <= origin.index);
        }
    }
}

/// Takes the window that closed in column `index` of `strip` out of the places
/// of those in full screen. `strip` is a desktop, or the window's own strip when
/// it was in full screen itself.
pub(crate) fn close_gap(world: &mut World, strip: Entity, index: usize) {
    let (desktop, index) = if let Some(mut marker) = world.get_mut::<NativeFullscreenMarker>(strip)
    {
        let Some(origin) = marker.origin.take() else {
            return;
        };
        (origin.layout_strip, origin.index)
    } else {
        let mut strips = world.query::<(Entity, &NativeFullscreenMarker)>();
        let others = others_of(strips.iter(world), strip, strip);
        let index = others
            .into_iter()
            .fold(index, |index, other| index + usize::from(other <= index));
        (strip, index)
    };
    for mut marker in world.query::<&mut NativeFullscreenMarker>().iter_mut(world) {
        if let Some(origin) = marker.origin.as_mut()
            && origin.layout_strip == desktop
            && origin.index > index
        {
            origin.index -= 1;
        }
    }
}

/// Where the window of `strip` goes among the windows that are on its desktop
/// now, without those that are still in full screen.
pub(super) fn place_among<'a>(
    strips: impl Iterator<Item = (Entity, &'a NativeFullscreenMarker)>,
    strip: Entity,
    origin: &FullscreenOrigin,
) -> usize {
    let others = others_of(strips, strip, origin.layout_strip);
    let before = others.iter().filter(|&&other| other < origin.index);
    origin.index - before.count()
}

/// Shows `strip`, which is in the Space that its display shows. The keyboard goes
/// there only if it is on that display. Returns whether it does.
pub(crate) fn show(world: &mut World, strip: Entity) -> bool {
    let Some(display) = world.get::<ChildOf>(strip).map(ChildOf::parent) else {
        return false;
    };
    let active = world
        .query_filtered::<&ChildOf, (With<LayoutStrip>, With<ActiveWorkspaceMarker>)>()
        .iter(world)
        .next()
        .map(ChildOf::parent);
    let has_keyboard = active.map_or_else(
        || world.get::<ActiveDisplayMarker>(display).is_some(),
        |active| active == display,
    );
    if has_keyboard {
        world.entity_mut(strip).insert(ActiveWorkspaceMarker);
        FocusHold::begin(world, focus_of(world, strip));
    } else if let Err(err) = world.run_system_cached_with(show_beside_the_keyboard, strip) {
        warn!("can not show a desktop: {err}");
    }
    has_keyboard
}
