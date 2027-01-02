//! The window overview: one row of cards on every display, for the windows of
//! the strip it shows and its floating windows (miri#809).
//!
//! macOS tells of another desktop only once it has slid all the way in. So
//! every desktop that is not shown has its row ready on it too, and macOS
//! slides that in with it.
//!
//! The real windows stay where they are. A card shows its window's app icon
//! and title, and, when `[overview].previews` is on and macOS allows it, a
//! picture of the window. While the overview is open the event tap sends it
//! the keyboard, the pointer and the trackpad as [`Input`], and
//! [`redirect`] turns window commands into steps between its cards.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::time::Duration;

use bevy::app::{App, PostUpdate, PreUpdate};
use bevy::ecs::change_detection::DetectChanges as _;
use bevy::ecs::entity::{Entity, EntityHashSet};
use bevy::ecs::hierarchy::ChildOf;
use bevy::ecs::message::MessageReader;
use bevy::ecs::query::{Has, With};
use bevy::ecs::resource::Resource;
use bevy::ecs::schedule::IntoScheduleConfigs as _;
use bevy::ecs::schedule::SystemCondition as _;
use bevy::ecs::schedule::common_conditions::on_message;
use bevy::ecs::system::{Commands, NonSendMut, Query, Res, ResMut, SystemParam};
use bevy::ecs::world::World;
use bevy::math::{DVec2, IRect, IVec2};
use bevy::time::Time;
use objc2_core_foundation::CGPoint;
use objc2_core_graphics::CGDirectDisplayID;
use tracing::debug;

use crate::commands::{Command, Direction, Operation, visible_floating_entities};
use crate::config::{Config, swipe::focus_direction};
use crate::ecs::drag::DragState;
use crate::ecs::focus::FocusHistory;
use crate::ecs::layout::{Column, LayoutStrip};
use crate::ecs::params::Windows;
use crate::ecs::slice_photos::{Photo, PhotoError};
use crate::ecs::workspace::PreviousStripPosition;
use crate::ecs::workspace::desktops::{
    DesktopFocus, add_desktop_to, change_in_overview, close_desktop_in_overview, focus_id_of,
    go_to_in_overview, hand_over,
};
use crate::ecs::workspace::space_switch::{KeyboardGoal, SpaceSwitch, follow_macos};
use crate::ecs::{
    ActiveDisplayMarker, DockPosition, Initializing, MissionControlActive, NativeFullscreenMarker,
    Position, PostUpdateSet, PreUpdateSet, RepositionMarker, SelectedVirtualMarker,
};
use crate::events::Event;
use crate::manager::{Application, Display, WindowManager};
use crate::platform::{Pid, WinID, WorkspaceId};

pub mod bar;
pub mod layout;
pub mod map;
mod pictures;

use bar::{Bar, BarHit, Name, Picture, StopId, Stops};
use layout::{Content, DRect, Placed, Row, Rows};
use map::Map;
use pictures::AskedForBar;

/// How long a scroll rests before the selected card moves the rest of the way
/// to the middle.
const SCROLL_PAUSE: Duration = Duration::from_millis(120);
/// A scroll that coasts after the fingers left lands once it moves fewer
/// points than this at a time: the spring takes over from its long, slow end.
const COAST_END: f64 = 8.0;
/// How many times its last move a coasting scroll would still go. macOS slows
/// one by about 3 % at a time.
const COAST_LEFT: f64 = 30.0;

/// An app of macOS with a window that nobody sees.
const INPUT_HELPER: &str = "com.apple.TextInputUI.xpc.CursorUIViewService";

/// How long the focus of another desktop may take to come.
const TURN: Duration = Duration::from_millis(800);
/// How long after an event the desktops that are not shown may still change.
const STIR: Duration = Duration::from_secs(1);
/// How long the overview goes on without the keyboard. macOS can take it for a
/// change of desktop before it tells of that.
const UNKEYED: Duration = Duration::from_millis(250);

/// Something the user did to the overview.
#[derive(Clone, Debug, PartialEq)]
pub enum Input {
    /// A swipe up asks for the overview. It stays open if it is.
    Open,
    Close,
    /// Another app or window took the keyboard.
    LostKeyboard,
    /// Moves the selection to the next card that way.
    Step(Direction),
    /// Focuses the selected window.
    Pick,
    /// Focuses this window, on any desktop.
    PickWindow(WinID),
    /// Focuses this window: `VoiceOver` pressed its card. Does nothing when the
    /// card is gone.
    Press(WinID),
    /// Goes to a stop in the bar of a display, or adds a desktop there:
    /// `VoiceOver` pressed it.
    Bar(CGDirectDisplayID, BarHit),
    /// Selects this window: `VoiceOver` moved to its card.
    Select(WinID),
    /// Goes to another desktop, adds one, or closes the one in view, on the
    /// display with the selection.
    Desktop(Operation),
    /// Goes one stop along the row of the display with the pointer. Fingers
    /// that went left are positive.
    Swipe(f64),
    /// Focuses the window whose card or map icon is there, or goes to the stop
    /// in the bar. Closes the overview when there is nothing.
    Click(CGPoint),
    /// Moves the row under `point` left by `delta` points, and selects the
    /// card this brings to the middle.
    Pan {
        point: CGPoint,
        delta: f64,
        /// The fingers are off the trackpad, and the scroll slows on its own.
        coasting: bool,
    },
}

/// One window's card, as the screen draws it.
#[derive(Clone, Debug, PartialEq)]
pub struct CardScene {
    pub window: WinID,
    pub pid: Pid,
    pub title: String,
    pub app: String,
    /// From the top left corner of the display, with no pan.
    pub frame: DRect,
    pub floating: bool,
    /// The window's own place, in global points: a tiled one's place in the
    /// strip, also off the display.
    pub real: IRect,
}

#[derive(Clone, Debug, PartialEq)]
pub struct RowScene {
    pub display: CGDirectDisplayID,
    /// The desktop this row is on.
    pub space: WorkspaceId,
    /// The stop it shows: a desktop, or a window in full screen.
    pub stop: Entity,
    pub bounds: IRect,
    pub bar: Bar,
    /// What the display shows now, at the strip's scale, with no pan.
    pub screen: DRect,
    pub map: Option<Map>,
    pub pan: f64,
    pub cards: Vec<CardScene>,
    /// The card that is marked.
    pub selected: Option<WinID>,
}

impl RowScene {
    /// Whether `point`, in global points, is on the display of this row.
    fn holds(&self, point: DVec2) -> bool {
        let (min, max) = (self.bounds.min.as_dvec2(), self.bounds.max.as_dvec2());
        DRect { min, max }.contains(point)
    }
}

/// Everything the overview shows.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Scene {
    /// One for each display, on the desktop it shows.
    pub rows: Vec<RowScene>,
    /// Those of the desktops that are not shown.
    pub beside: Vec<RowScene>,
    pub selected: Option<WinID>,
}

/// How the overview gets from one scene to the next.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Motion {
    Instant,
    /// A spring, at `[options].animation_speed`.
    Spring(f64),
}

/// The result of hit-testing a panel's live presented cards.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CardHit {
    Card(WinID),
    Miss,
}

/// Draws the overview and takes its pictures. The OS side of this module.
pub trait OverviewScreen {
    /// Whether macOS lets the engine take pictures. It never asks the user.
    fn may_photograph(&self) -> bool;
    /// Whether the user asked macOS for less motion.
    fn reduces_motion(&self) -> bool;
    /// Hit-tests presented card bounds at `point` (top-down display-local
    /// coordinates). Returns `Some(CardHit)` when the screen tracks live card
    /// layers, or `None` to fall back to the layout's destination cards.
    fn hit_card(
        &self,
        _display: CGDirectDisplayID,
        _space: WorkspaceId,
        _point: DVec2,
    ) -> Option<CardHit> {
        None
    }
    /// Takes the keyboard back for an overview that stays open.
    fn take_keyboard(&mut self);
    /// Shows `scene`. The first one opens the overview, with each card
    /// starting where its window is.
    fn show(&mut self, scene: &Scene, motion: Motion);
    /// Takes the overview down, with each card ending where its window is in
    /// `scene`, and lets go of every picture.
    fn hide(&mut self, scene: &Scene, motion: Motion);
    /// Whether the last scene got a panel on this desktop. macOS can refuse
    /// one on a desktop that is not shown, and no card takes a picture there.
    fn has_panel(&self, display: CGDirectDisplayID, space: WorkspaceId) -> bool;
    /// Takes a still picture of a window, `size` in points. It answers with
    /// [`Event::OverviewPhoto`].
    fn photograph(
        &mut self,
        window: WinID,
        size: IVec2,
        display: CGDirectDisplayID,
        generation: u32,
    );
    /// Takes a picture of the wallpaper of a display, `size` in points and
    /// without any window. It answers with [`Event::OverviewWallpaper`].
    fn photograph_wallpaper(&mut self, display: CGDirectDisplayID, size: IVec2, generation: u32);
    /// Puts a picture behind the windows of each desktop in the bar of a display.
    fn set_wallpaper(&mut self, display: CGDirectDisplayID, photo: &Photo);
    /// Puts a still picture on a card, and in the bar.
    fn set_photo(&mut self, window: WinID, photo: &Photo);
    /// Makes the pictures of exactly these windows live.
    fn set_live(&mut self, windows: &[WinID]);
    /// Lets go of every picture, so the cards show app icons.
    fn clear_photos(&mut self);
    /// Something that [`Event::OverviewReady`] announced can be used.
    fn ready(&mut self);
}

/// Without this resource there is no overview, as in tests that need none.
pub struct OverviewScreenHandle(pub Box<dyn OverviewScreen>);

/// A Space of a display, which has a panel.
type Panel = (CGDirectDisplayID, WorkspaceId);

/// Where the user is while the overview is open: the display, its stop, and the
/// selected card, or none on an empty desktop.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Place {
    pub display: CGDirectDisplayID,
    pub stop: Entity,
    pub window: Option<WinID>,
}

impl Place {
    fn new(display: CGDirectDisplayID, stop: Entity, window: Option<WinID>) -> Self {
        Self {
            display,
            stop,
            window,
        }
    }
}

/// The windows of a desktop that is not shown, and the one that has the focus
/// once it is, if it has windows.
#[derive(Clone, Debug, PartialEq)]
struct Aside {
    content: Content,
    selected: Option<WinID>,
}

/// The title of each window that had a card. An app is asked once, and again when
/// it tells of another title, as one that is busy holds the click for as long as
/// it takes to answer.
type Titles = HashMap<WinID, String>;

#[derive(Debug)]
struct Session {
    contents: Vec<Content>,
    beside: Vec<Aside>,
    rows: Rows,
    scene: Scene,
    titles: Titles,
    /// Where the user is while the overview is open.
    at: Place,
    /// Whether the user moved to another display or stop since opening.
    moved: bool,
    /// Windows that existed when the overview opened, or already had a report.
    known: EntityHashSet,
    /// A new window that opened on `at.stop` while the overview was open.
    opened: Option<(Entity, Entity)>,
    /// Native Spaces requested by an engine `SpaceSwitch` while open, in order,
    /// so their arrivals (even late or repeated back-and-forth) never steal `at`.
    requested: Vec<(CGDirectDisplayID, WorkspaceId)>,
    /// Names the pictures asked for since the overview opened.
    generation: u32,
    /// Whether the cards show pictures.
    previews: bool,
    /// When the last scroll came, until the selected card is in the middle.
    scrolled: Option<Duration>,
    /// The row went to its card before the scroll had coasted to its end, so
    /// the rest of that scroll does nothing.
    landed: bool,
    /// The Space and the stop that each display shows.
    places: Vec<(Panel, Entity)>,
    /// When a display last went to another desktop, or the engine was last
    /// about to give the keyboard to a window.
    turned: Option<Duration>,
    /// When something last happened that can change the other desktops.
    stirred: Duration,
    /// The cards that a picture was asked for, each on a panel.
    asked: HashSet<(Panel, WinID)>,
    asked_for_bar: AskedForBar,
    /// When another app or window took the keyboard.
    unkeyed: Option<Duration>,
    /// Frames left before a picked window has its place and the cards can
    /// head for it.
    leaving: Option<u8>,
}

/// The overview, when it is open.
#[derive(Debug, Default, Resource)]
pub struct Overview {
    session: Option<Session>,
    generation: u32,
    /// macOS gave the keyboard to another display, or to a window on a hidden
    /// desktop, while the overview was open, and the engine did not follow.
    missed_focus: bool,
}

impl Overview {
    /// Whether the overview takes the user's input.
    pub fn is_open(&self) -> bool {
        self.session
            .as_ref()
            .is_some_and(|session| session.leaving.is_none())
    }

    /// Whether the overview needs another frame without another event.
    pub fn needs_frame(&self) -> bool {
        // An open one looks at which desktop is there on every frame: macOS
        // tells of another one only a third of a second after it is there.
        self.session.is_some()
    }

    /// Where the user is while the overview is open.
    pub fn at(&self) -> Option<Place> {
        let session = self.session.as_ref().filter(|_| self.is_open())?;
        Some(session.at)
    }

    pub fn selected(&self) -> Option<WinID> {
        self.session.as_ref()?.at.window
    }

    pub(super) fn missed_focus(&mut self) {
        self.missed_focus = true;
    }

    /// Handles a focus report while open: selects a new window on `at.stop`,
    /// otherwise records missed focus. Returns whether `entity` became selected.
    pub(super) fn take_focus_report(
        &mut self,
        entity: Entity,
        window: WinID,
        on_stop: bool,
        now: Duration,
    ) -> bool {
        let Some(session) = self
            .session
            .as_mut()
            .filter(|session| session.leaving.is_none())
        else {
            return false;
        };
        if session.known.insert(entity) && on_stop {
            session.at.window = Some(window);
            session.opened = Some((session.at.stop, entity));
            session.turned = Some(now);
            return true;
        }
        self.missed_focus = true;
        false
    }

    fn set_place(world: &mut World, display: CGDirectDisplayID, stop: Entity, reset: bool) {
        if !reset
            && world
                .get_resource::<Self>()
                .and_then(Self::at)
                .is_some_and(|at| (at.display, at.stop) == (display, stop))
        {
            return;
        }
        let window = focus_id_of(world, stop);
        if let Some(mut overview) = world.get_resource_mut::<Self>()
            && let Some(session) = overview.session.as_mut().filter(|s| s.leaving.is_none())
        {
            session.moved |= reset || (session.at.display, session.at.stop) != (display, stop);
            session.at = Place::new(display, stop, window);
        }
    }
}

pub fn register(app: &mut App) {
    app.init_resource::<Overview>()
        .init_resource::<Stops>()
        .add_systems(
            PreUpdate,
            go_to_another_stop
                .in_set(PreUpdateSet::Dispatch)
                .run_if(|overview: Res<Overview>| overview.is_open())
                .run_if(on_message::<Event>),
        )
        .add_systems(
            PostUpdate,
            (bar::read_stops.run_if(shows_stops), drive)
                .chain()
                .in_set(PostUpdateSet::Ui)
                .run_if(
                    on_message::<Event>
                        .or_else(|overview: Res<Overview>| overview.session.is_some()),
                ),
        );
}

/// Whether the overview is there, or opens in this frame.
fn shows_stops(overview: Res<Overview>, mut messages: MessageReader<Event>) -> bool {
    let opens = messages.read().any(|event| {
        matches!(
            event,
            Event::Overview(Input::Open)
                | Event::Command {
                    command: Command::Overview
                }
        )
    });
    opens || overview.session.is_some()
}

/// Turns the window commands in a batch of events into overview input while
/// the overview is open, and drops those that mean nothing there, so none of
/// them reaches the windows below it.
pub fn redirect(mut open: bool, events: Vec<Event>) -> Vec<Event> {
    events
        .into_iter()
        .filter_map(|event| {
            let Event::Command { command } = &event else {
                return Some(event);
            };
            match command {
                Command::Overview => {
                    open = !open;
                    Some(event)
                }
                Command::Window(operation) if open => input_for(operation).map(Event::Overview),
                Command::Mouse(_) if open => None,
                _ => Some(event),
            }
        })
        .collect()
}

fn input_for(operation: &Operation) -> Option<Input> {
    match operation {
        Operation::Focus(direction) | Operation::FocusOrVirtual(direction) => {
            Some(Input::Step(direction.clone()))
        }
        Operation::FocusStep(side, _) => Some(Input::Step(side.direction())),
        Operation::FocusEdge(side, _) => Some(Input::Step(side.end())),
        Operation::FocusId(window) => Some(Input::PickWindow(*window)),
        Operation::Virtual(_)
        | Operation::VirtualNumber(_)
        | Operation::VirtualAdd
        | Operation::VirtualClose => Some(Input::Desktop(operation.clone())),
        _ => None,
    }
}

type Displays<'w, 's> = Query<
    'w,
    's,
    (
        Entity,
        &'static Display,
        Option<&'static DockPosition>,
        Has<ActiveDisplayMarker>,
    ),
>;
type Strips<'w, 's> = Query<'w, 's, (Entity, &'static LayoutStrip, Has<SelectedVirtualMarker>)>;

/// Where a strip is, or goes. A hidden one is parked, and has the place that it
/// gets back.
type StripOrigin = (
    &'static Position,
    Option<&'static RepositionMarker>,
    Option<&'static PreviousStripPosition>,
);

/// What the overview reads of the engine.
#[derive(SystemParam)]
struct Desk<'w, 's> {
    displays: Displays<'w, 's>,
    strips: Strips<'w, 's>,
    full_screen: Query<'w, 's, (), With<NativeFullscreenMarker>>,
    switch: Res<'w, SpaceSwitch>,
    goal: Res<'w, KeyboardGoal>,
    parents: Query<'w, 's, &'static ChildOf>,
    focus_history: Res<'w, FocusHistory>,
    origins: Query<'w, 's, StripOrigin>,
    desktop_focus: Query<'w, 's, &'static DesktopFocus>,
    stops: Res<'w, Stops>,
    windows: Windows<'w, 's>,
    apps: Query<'w, 's, &'static Application>,
    window_manager: Res<'w, WindowManager>,
    config: Res<'w, Config>,
    initializing: Option<Res<'w, Initializing>>,
    mission_control: Res<'w, MissionControlActive>,
    drag: Option<Res<'w, DragState>>,
    time: Res<'w, Time>,
}

impl Desk<'_, '_> {
    fn can_open(&self) -> bool {
        self.initializing.is_none()
            && !self.mission_control.0
            && !self.drag.as_ref().is_some_and(|drag| drag.holds_window())
            && !self.window_manager.screen_locked()
    }

    /// What every display shows, left to right. One with two apps that share a
    /// full-screen Space is left alone.
    fn contents(&self) -> Vec<Content> {
        let contents = self
            .displays
            .iter()
            .filter_map(|(entity, display, dock, _)| {
                let space = self
                    .window_manager
                    .active_display_space(display.id())
                    .ok()?;
                // macOS takes its time for another Space. What the user asked for
                // is there at once.
                let target = self.switch.target_on(entity);
                match target.or_else(|| self.stop_in(space, entity)) {
                    Some(stop) => self.content(display, dock, stop, space),
                    None if self.window_manager.space_is_fullscreen(space) => None,
                    None => Some(self.without_strip(display, dock, space)),
                }
            });
        let mut contents = contents.collect::<Vec<_>>();
        contents.sort_by_key(|content| {
            let min = content.bounds.min;
            (min.x, min.y, content.display)
        });
        contents
    }

    /// The desktop or the full-screen window that `display` shows when it shows
    /// `space`.
    fn stop_in(&self, space: WorkspaceId, display: Entity) -> Option<Entity> {
        let full_screen = self.window_manager.space_is_fullscreen(space);
        let mut strips = self.strips.iter();
        let stop = strips.find(|&(strip, layout, selected)| {
            let is_stop = if full_screen {
                self.full_screen.contains(strip)
            } else {
                selected
            };
            let parent = self.parents.get(strip);
            layout.id() == space && is_stop && parent.is_ok_and(|parent| parent.parent() == display)
        });
        stop.map(|(strip, ..)| strip)
    }

    /// What every other Space shows when its display goes there. `contents`
    /// says which ones are shown: macOS can have another one there when asked
    /// again, and that one would then be in neither.
    fn beside(&self, contents: &[Content]) -> Vec<Aside> {
        let mut beside = Vec::new();
        for (entity, display, dock, _) in &self.displays {
            let row = contents.iter().find(|row| row.display == display.id());
            let shown = row.map(|row| row.space).or_else(|| {
                let space = self.window_manager.active_display_space(display.id());
                space.ok()
            });
            let target = self.switch.target_on(entity);
            let target = target.and_then(|stop| Some((self.strips.get(stop).ok()?.1.id(), stop)));
            let spaces = self.strips.iter().map(|(_, layout, _)| layout.id());
            let spaces = spaces.filter(|space| Some(*space) != shown && shown.is_some());
            for space in spaces.collect::<BTreeSet<_>>() {
                let target = target.filter(|(of, _)| *of == space).map(|(_, stop)| stop);
                if let Some(stop) = target.or_else(|| self.stop_in(space, entity))
                    && let Some(content) = self.content(display, dock, stop, space)
                {
                    let selected = self.selected_in(&content);
                    beside.push(Aside { content, selected });
                }
            }
        }
        beside.sort_by_key(|aside| (aside.content.display, aside.content.space));
        beside
    }

    /// The window of `content` that gets the focus when its display shows it:
    /// the one that had it last.
    fn selected_in(&self, content: &Content) -> Option<WinID> {
        let (_, strip, _) = self.strips.get(content.stop).ok()?;
        let focus = self.desktop_focus.get(content.stop);
        let last = [
            focus.ok().and_then(|focus| focus.window(strip)),
            self.focus_history.last_floating(content.space),
        ];
        let mut last = last
            .into_iter()
            .flatten()
            .filter_map(|entity| self.windows.get(entity).map(|window| window.id()))
            .filter(|window| content.place_of(*window).is_some());
        last.next().or_else(|| content.windows().next())
    }

    /// The windows of `stop` and the floating ones of its desktop, on a display
    /// that shows `space`.
    fn content(
        &self,
        display: &Display,
        dock: Option<&DockPosition>,
        stop: Entity,
        space: WorkspaceId,
    ) -> Option<Content> {
        let (_, strip, _) = self.strips.get(stop).ok()?;
        let (columns, floating) = if self.full_screen.contains(stop) {
            let window = self.in_full_screen(strip, display)?;
            (vec![vec![window]], Vec::new())
        } else {
            let floating = self.floating(strip.id(), display);
            (self.columns(stop), floating)
        };
        Some(Content {
            display: display.id(),
            space,
            stop,
            stops: self.pictures(stop, strip.id(), display, &floating),
            bounds: display.physical_bounds(),
            area: display.actual_display_bounds(dock, &self.config),
            columns,
            floating,
        })
    }

    /// The window of `strip`, which covers `display`.
    fn in_full_screen(&self, strip: &LayoutStrip, display: &Display) -> Option<Placed> {
        Some(Placed {
            place: display.physical_bounds(),
            ..self.placed(strip.first().ok()?.top()?)?
        })
    }

    /// What `display` shows on `space`, which macOS just made. The engine makes
    /// a desktop for it once macOS tells of it.
    fn without_strip(
        &self,
        display: &Display,
        dock: Option<&DockPosition>,
        space: WorkspaceId,
    ) -> Content {
        let stop = StopId {
            strip: Entity::PLACEHOLDER,
            full_screen: None,
        };
        Content {
            display: display.id(),
            space,
            stop: stop.strip,
            stops: vec![Picture {
                stop,
                name: Name::Desktop(1),
                windows: Vec::new(),
                closes: false,
            }],
            bounds: display.physical_bounds(),
            area: display.actual_display_bounds(dock, &self.config),
            columns: Vec::new(),
            floating: self.floating(space, display),
        }
    }

    /// The windows of `strip` by column, where they are when it is in view.
    fn columns(&self, strip: Entity) -> Vec<Vec<Placed>> {
        let (Ok((position, moving, hidden)), Ok((_, strip, _))) =
            (self.origins.get(strip), self.strips.get(strip))
        else {
            return Vec::new();
        };
        let origin = hidden.map_or_else(
            || moving.map_or(position.0, |moving| moving.0),
            |hidden| hidden.origin,
        );
        let focused = self.windows.focused().map(|(_, entity)| entity);
        let last = self.focus_history.last_managed(strip.id());
        // Of native tabs, only the one in front is a window on screen.
        let front = |tabs: &mut dyn Iterator<Item = Entity>| {
            let tabs = tabs.collect::<Vec<_>>();
            let one_of = |tab: Option<Entity>| tab.filter(|tab| tabs.contains(tab));
            one_of(focused).or(one_of(last)).or(tabs.first().copied())
        };
        let tiled = |entity| {
            let placed = self.placed(entity)?;
            let min = origin + self.windows.layout_position(entity)?.0;
            Some(Placed {
                place: IRect::from_corners(min, min + placed.place.size()),
                ..placed
            })
        };
        strip
            .columns()
            .map(|column| match column {
                Column::Stack(items) => items
                    .iter()
                    .filter_map(|item| front(&mut item.window_iter()).and_then(tiled))
                    .collect::<Vec<_>>(),
                column => front(&mut column.window_iter())
                    .and_then(tiled)
                    .into_iter()
                    .collect(),
            })
            .filter(|windows| !windows.is_empty())
            .collect()
    }

    /// The floating windows of `space` on `display`.
    fn floating(&self, space: WorkspaceId, display: &Display) -> Vec<Placed> {
        visible_floating_entities(&self.windows, &self.window_manager, space, display.bounds())
            .into_iter()
            .filter(|entity| {
                let app = self.app_of(*entity);
                !app.is_some_and(|app| {
                    app.is_hidden() || app.bundle_id().as_deref() == Some(INPUT_HELPER)
                })
            })
            .filter_map(|entity| self.placed(entity))
            .collect()
    }

    fn placed(&self, entity: Entity) -> Option<Placed> {
        Some(Placed {
            window: self.windows.get(entity)?.id(),
            pid: self.app_of(entity).map_or(0, |app| app.pid()),
            place: self.windows.moving_frame(entity)?,
        })
    }

    fn app_of(&self, window: Entity) -> Option<&Application> {
        self.apps.get(self.windows.parent_of(window)?).ok()
    }

    /// Whether `row` is of a stop that macOS has yet to show.
    fn waits_for_macos(&self, row: &RowScene) -> bool {
        let stop = self.strips.get(row.stop);
        stop.is_ok_and(|(_, strip, _)| strip.id() != row.space)
    }

    fn switching_target(&self) -> Option<(CGDirectDisplayID, WorkspaceId)> {
        self.displays.iter().find_map(|(entity, display, ..)| {
            let target = self.switch.target_on(entity)?;
            let (_, strip, _) = self.strips.get(target).ok()?;
            Some((display.id(), strip.id()))
        })
    }

    fn focused(&self) -> Option<WinID> {
        self.windows.focused().map(|(window, _)| window.id())
    }

    /// The cards of `rows`, for the windows that `contents` still has, and
    /// those of the desktops in `beside`.
    fn scene(
        &self,
        contents: &[Content],
        rows: &Rows,
        beside: &[Aside],
        selected: Option<WinID>,
        titles: &mut Titles,
    ) -> Scene {
        let rows = rows.0.iter().map(|row| {
            let content = contents
                .iter()
                .find(|content| content.place() == ((row.display, row.space), row.stop));
            self.row(content, row, selected, titles)
        });
        let rows = rows.collect();
        let beside = beside.iter().map(|aside| {
            let mut row = Row::new(&aside.content);
            if let Some(selected) = aside.selected {
                row.centre(selected);
            }
            self.row(Some(&aside.content), &row, aside.selected, titles)
        });
        Scene {
            rows,
            beside: beside.collect(),
            selected,
        }
    }

    fn row(
        &self,
        content: Option<&Content>,
        row: &Row,
        selected: Option<WinID>,
        titles: &mut Titles,
    ) -> RowScene {
        let mut card = |card: &layout::Card, floating| {
            let (window, entity) = self.windows.find(card.window)?;
            let app = self.app_of(entity);
            Some(CardScene {
                window: card.window,
                pid: app.map_or(0, |app| app.pid()),
                title: titles
                    .entry(card.window)
                    .or_insert_with(|| window.title().unwrap_or_default())
                    .clone(),
                app: app.map(|app| app.name().to_string()).unwrap_or_default(),
                frame: card.frame,
                floating,
                real: content?.place_of(card.window)?,
            })
        };
        let strip = row.columns.iter().flatten();
        let mut cards = strip
            .filter_map(|tiled| card(tiled, false))
            .collect::<Vec<_>>();
        cards.extend(row.shelf.iter().filter_map(|float| card(float, true)));
        RowScene {
            display: row.display,
            space: row.space,
            stop: row.stop,
            bounds: row.bounds,
            bar: row.bar.clone(),
            screen: row.screen,
            map: row.map.clone(),
            pan: row.pan,
            selected: selected.filter(|window| cards.iter().any(|card| card.window == *window)),
            cards,
        }
    }
}

/// How the overview moves: at once when window movement is not animated or
/// the user asked macOS for less motion.
fn motion(config: &Config, screen: &dyn OverviewScreen) -> Motion {
    if config.has_animation_speed() && !screen.reduces_motion() {
        Motion::Spring(config.animation_speed())
    } else {
        Motion::Instant
    }
}

/// Whether `event` means the desktop changed under the overview so that it no
/// longer shows what is there.
fn unseats(event: &Event) -> bool {
    matches!(
        event,
        Event::MissionControlShowAllWindows
            | Event::MissionControlShowFrontWindows
            | Event::MissionControlShowDesktop
            | Event::DisplayAdded { .. }
            | Event::DisplayRemoved { .. }
            | Event::DisplayMoved { .. }
            | Event::DisplayResized { .. }
            | Event::DisplayConfigured { .. }
            | Event::SystemWoke { .. }
            | Event::ScreenUnlocked
    )
}

/// Goes where the user points in the bar, swipes, or asks for with a shortcut.
/// It does so before the frame shows the desktops, so that [`drive`] draws the
/// new cards in the same frame.
fn go_to_another_stop(
    mut messages: MessageReader<Event>,
    overview: Res<Overview>,
    window_manager: Res<WindowManager>,
    config: Res<Config>,
    mut commands: Commands,
) {
    for event in messages.read() {
        let Event::Overview(input) = event else {
            continue;
        };
        let in_bar = match input {
            Input::Click(at) => overview.hit_bar(at),
            Input::Bar(display, hit) if overview.is_open() => Some((*display, *hit)),
            _ => None,
        };
        if let Some((display, hit)) = in_bar {
            commands.queue(move |world: &mut World| match hit {
                BarHit::Stop(stop) => {
                    if let Some((display, target)) =
                        go_to_in_overview(world, stop.strip, stop.full_screen)
                    {
                        Overview::set_place(world, display, target, false);
                    }
                }
                BarHit::Close(desktop) => {
                    if let Some((display, gone, kept)) = close_desktop_in_overview(world, desktop) {
                        let at = world.resource::<Overview>().at();
                        if at.is_some_and(|at| at.stop == desktop || at.stop == gone) {
                            Overview::set_place(world, display, kept, true);
                        } else if at.is_some_and(|at| at.stop == kept)
                            && let Some(mut overview) = world.get_resource_mut::<Overview>()
                            && let Some(session) = overview.session.as_mut()
                        {
                            session.moved = true;
                        }
                    }
                }
                BarHit::Add => add_desktop_to(world, display),
                BarHit::Nothing => {}
            });
            continue;
        }
        let pointer = match input {
            Input::Desktop(operation) => (None, operation.clone()),
            Input::Swipe(way) => {
                let way = focus_direction(config.swipe_gesture_direction(), *way);
                let at = window_manager.cursor_position();
                let under = at
                    .and_then(|at| overview.row_at(&at))
                    .map(|row| row.display);
                (under, Operation::Virtual(way))
            }
            _ => continue,
        };
        commands.queue(move |world: &mut World| {
            let display = pointer
                .0
                .or_else(|| world.resource::<Overview>().at().map(|at| at.display));
            let reset = matches!(pointer.1, Operation::VirtualClose);
            if let Some(display) = display
                && let Some((display, target)) = change_in_overview(world, display, pointer.1)
            {
                Overview::set_place(world, display, target, reset);
            }
        });
    }
}

/// Opens, updates and closes the overview.
fn drive(
    mut messages: MessageReader<Event>,
    mut overview: ResMut<Overview>,
    screen: Option<NonSendMut<OverviewScreenHandle>>,
    desk: Desk,
    mut commands: Commands,
) {
    let Some(mut screen) = screen else {
        messages.clear();
        return;
    };
    let screen = &mut *screen.0;
    let mut retitled = false;
    let mut stirred = false;
    let mut snapshot: Option<Vec<Content>> = None;
    let events = messages.read().collect::<Vec<_>>();
    // The user points at the bar that they see, which is the last one drawn.
    let in_bar = |event: &&Event| match event {
        Event::Overview(Input::Click(at)) => overview.hit_bar(at).is_some(),
        _ => false,
    };
    let in_bar = events.iter().map(in_bar).collect::<Vec<_>>();
    for (event, in_bar) in events.into_iter().zip(in_bar) {
        stirred |= !matches!(
            event,
            Event::Overview(Input::Pan { .. })
                | Event::OverviewPhoto { .. }
                | Event::OverviewWallpaper { .. }
                | Event::OverviewReady
                | Event::MouseMoved { .. }
        );
        if unseats(event) {
            overview.close_and_follow(screen, &mut commands);
            continue;
        }
        match event {
            Event::Command {
                command: Command::Overview,
            } => {
                if overview.is_open() {
                    overview.close_at_place(screen, &desk, snapshot.as_deref(), &mut commands);
                } else {
                    snapshot = overview.open(screen, &desk, &mut commands);
                }
            }
            Event::Overview(Input::Open) if !overview.is_open() => {
                snapshot = overview.open(screen, &desk, &mut commands);
            }
            // `go_to_another_stop` did it.
            Event::Overview(Input::Desktop(_) | Input::Swipe(_) | Input::Bar(..)) => {}
            Event::Overview(_) if in_bar => {}
            Event::Overview(input) if overview.is_open() => {
                if !matches!(input, Input::Open | Input::Close | Input::LostKeyboard)
                    && snapshot.is_none()
                {
                    overview.sync_previews(screen, &desk);
                    snapshot = overview.reconcile(screen, &desk, false, &mut commands);
                }
                if overview.is_open() {
                    overview.take(input, screen, &desk, snapshot.as_deref(), &mut commands);
                }
            }
            Event::OverviewPhoto {
                window_id,
                generation,
                result,
            } => overview.receive(*window_id, *generation, result, screen),
            Event::OverviewWallpaper {
                display_id,
                generation,
                result,
            } => overview.receive_wallpaper(*display_id, *generation, result, screen),
            // One that is leaving has nowhere to send its cards then. An open
            // one saw the change for itself.
            Event::SpaceChanged | Event::SpaceCurrentChanged { .. } if !overview.is_open() => {
                overview.close(screen, Motion::Instant);
            }
            Event::OverviewReady => screen.ready(),
            Event::WindowTitleChanged { window_id } => {
                if let Some(session) = overview.session.as_mut() {
                    session.titles.remove(window_id);
                }
                retitled = true;
            }
            _ => {}
        }
    }
    if let Some(session) = overview.session.as_mut().filter(|_| stirred) {
        session.stirred = desk.time.elapsed();
    }
    overview.follow(screen, &desk, retitled, snapshot.as_deref(), &mut commands);
}

impl Overview {
    fn open(
        &mut self,
        screen: &mut dyn OverviewScreen,
        desk: &Desk,
        commands: &mut Commands,
    ) -> Option<Vec<Content>> {
        // One that is still leaving gives way at once.
        self.close(screen, Motion::Instant);
        if !desk.can_open() {
            return None;
        }
        let contents = desk.contents();
        let mut rows = Rows::new(&contents);
        let active = desk
            .goal
            .target()
            .and_then(|(d, _)| desk.displays.get(d).ok())
            .or_else(|| desk.displays.iter().find(|(.., active)| *active))
            .map(|(_, display, ..)| display.id());
        let here = active.and_then(|display| rows.on(display));
        let Some(here) = here.or(rows.0.first()) else {
            debug!("no desktop to show in the overview");
            return None;
        };
        let focused = desk.focused().filter(|window| rows.contains(*window));
        let row = focused
            .and_then(|window| rows.row_of(window))
            .unwrap_or(here);
        let window = focused.or_else(|| row.cards().next().map(|card| card.window));
        let at = Place::new(row.display, row.stop, window);
        commands.queue(|world: &mut World| world.resource_mut::<KeyboardGoal>().clear());
        if let Some(selected) = at.window {
            rows.centre(selected);
        }
        self.generation = self.generation.wrapping_add(1);
        self.missed_focus = false;
        let known = desk.windows.iter().map(|(_, entity)| entity).collect();
        let beside = desk.beside(&contents);
        let snapshot = contents.clone();
        let mut titles = Titles::new();
        let mut session = Session {
            places: contents.iter().map(Content::place).collect(),
            scene: desk.scene(&contents, &rows, &beside, at.window, &mut titles),
            titles,
            at,
            moved: false,
            known,
            opened: None,
            requested: desk.switching_target().into_iter().collect(),
            contents,
            beside,
            rows,
            generation: self.generation,
            previews: desk.config.overview_previews() && screen.may_photograph(),
            scrolled: None,
            landed: false,
            turned: None,
            stirred: desk.time.elapsed(),
            asked: HashSet::new(),
            asked_for_bar: AskedForBar::default(),
            unkeyed: None,
            leaving: None,
        };
        if !session.previews {
            // The screen can still have wallpapers from the last time.
            screen.clear_photos();
        }
        let motion = motion(&desk.config, screen);
        screen.show(&session.scene, motion);
        session.photograph(screen);
        session.set_live(screen, &desk.config);
        self.session = Some(session);
        Some(snapshot)
    }

    pub(super) fn close(&mut self, screen: &mut dyn OverviewScreen, motion: Motion) {
        if let Some(session) = self.session.take() {
            screen.hide(&session.scene, motion);
        }
    }

    /// Closes an overview that was unseated or lost the keyboard to another app,
    /// following macOS if any focus report was held back.
    fn close_and_follow(&mut self, screen: &mut dyn OverviewScreen, commands: &mut Commands) {
        self.close(screen, Motion::Instant);
        if std::mem::take(&mut self.missed_focus) {
            commands.queue(follow_macos);
        }
    }

    /// Closes the overview without a picked card and hands the keyboard to [`Place`].
    fn close_at_place(
        &mut self,
        screen: &mut dyn OverviewScreen,
        desk: &Desk,
        snapshot: Option<&[Content]>,
        commands: &mut Commands,
    ) {
        let Some(session) = self.session.as_ref() else {
            return;
        };
        let at = session.at;
        let opened = session
            .opened
            .filter(|&(stop, _)| stop == at.stop)
            .map(|(_, entity)| entity);
        let moved = session.moved;
        let missed = std::mem::take(&mut self.missed_focus);
        self.leave(screen, desk, snapshot);
        commands.queue(move |world: &mut World| hand_over(world, at, false, opened, moved, missed));
    }

    /// Closes the overview with each card heading for where its window is now,
    /// reusing `snapshot` when the tick already read `desk.contents()`.
    fn leave(
        &mut self,
        screen: &mut dyn OverviewScreen,
        desk: &Desk,
        snapshot: Option<&[Content]>,
    ) {
        if let Some(session) = self.session.as_mut() {
            let selected = session.at.window;
            let fresh;
            let contents = if let Some(contents) = snapshot {
                contents
            } else {
                fresh = desk.contents();
                &fresh
            };
            let titles = &mut session.titles;
            session.scene = desk.scene(contents, &session.rows, &[], selected, titles);
        }
        let motion = motion(&desk.config, screen);
        self.close(screen, motion);
    }

    /// Applies config or Screen Recording permission changes before any work
    /// on this tick can queue captures or live streams.
    fn sync_previews(&mut self, screen: &mut dyn OverviewScreen, desk: &Desk) {
        let Some(session) = self.session.as_mut() else {
            return;
        };
        if desk.config.is_changed() {
            session.follow_settings(screen, &desk.config);
        } else if session.previews && !screen.may_photograph() {
            session.drop_photos(screen);
        }
    }

    /// The row of the display with `point`, as it was last drawn.
    fn row_at(&self, point: &CGPoint) -> Option<&RowScene> {
        let session = self.session.as_ref().filter(|_| self.is_open())?;
        let point = DVec2::new(point.x, point.y);
        session.scene.rows.iter().find(|row| row.holds(point))
    }

    /// What a click at `point` hits in the bar of its display.
    fn hit_bar(&self, point: &CGPoint) -> Option<(CGDirectDisplayID, BarHit)> {
        let row = self.row_at(point)?;
        let local = DVec2::new(point.x, point.y) - row.bounds.min.as_dvec2();
        Some((row.display, row.bar.hit(local)?))
    }

    /// Handles one input, updating [`Place`] or handing over on exit.
    fn take(
        &mut self,
        input: &Input,
        screen: &mut dyn OverviewScreen,
        desk: &Desk,
        snapshot: Option<&[Content]>,
        commands: &mut Commands,
    ) {
        let Some(session) = self.session.as_mut() else {
            return;
        };
        let point = |point: &CGPoint| DVec2::new(point.x, point.y);
        let picked = match input {
            Input::Open => return,
            Input::LostKeyboard => {
                session.unkeyed = Some(desk.time.elapsed());
                return;
            }
            Input::Step(direction) => {
                let to = match session.at.window {
                    Some(from) => session.rows.step(from, direction),
                    None => session.rows.step_off(session.at.display, direction),
                };
                if let Some(to) = to {
                    session.select(to, screen, desk);
                }
                return;
            }
            Input::Select(window) => {
                if session.rows.contains(*window) && session.at.window != Some(*window) {
                    session.select(*window, screen, desk);
                }
                return;
            }
            Input::Pan {
                point: at,
                delta,
                coasting,
            } => {
                let at = point(at);
                if *coasting && session.landed {
                    return;
                }
                session.landed = *coasting && delta.abs() < COAST_END;
                let selected = session.at.window;
                let left = if session.landed { COAST_LEFT } else { 0.0 };
                let delta = delta * (1.0 + left);
                let middle = session.rows.pan(at, delta, selected).or(selected);
                if session.landed
                    && let Some(middle) = middle
                {
                    session.select(middle, screen, desk);
                    return;
                }
                if let Some(middle) = middle
                    && let Some(row) = session.rows.row_of(middle)
                {
                    let next = Place::new(row.display, row.stop, Some(middle));
                    session.go_to(next, true);
                }
                session.scrolled = Some(desk.time.elapsed());
                session.show(screen, desk, Motion::Instant);
                return;
            }
            Input::Close | Input::Desktop(_) | Input::Swipe(_) | Input::Bar(..) => None,
            // On an empty desktop the user stays there.
            Input::Pick => session.at.window,
            Input::Press(window) if !session.rows.contains(*window) => return,
            Input::PickWindow(window) | Input::Press(window) => Some(*window),
            Input::Click(at) if session.shows_old_cards_at(point(at)) => return,
            Input::Click(at) => session.rows.hit_with(point(at), |display, space, local| {
                screen.hit_card(display, space, local)
            }),
        };
        if let Some(window) = picked {
            let at = session.rows.row_of(window).map_or_else(
                || Place::new(session.at.display, Entity::PLACEHOLDER, Some(window)),
                |row| Place::new(row.display, row.stop, Some(window)),
            );
            session.at = at;
            // The strip moves to a picked window. The cards head for where
            // that takes their windows, which the engine knows two frames on.
            session.leaving = Some(2);
            self.missed_focus = false;
            commands.queue(move |world: &mut World| hand_over(world, at, true, None, false, false));
        } else {
            if let Input::Click(at) = input
                && let Some(row) = session.rows.row_at(point(at))
            {
                session.go_to(Place::new(row.display, row.stop, None), true);
            }
            self.close_at_place(screen, desk, snapshot, commands);
        }
    }

    /// The open overview, if it still wants the pictures of `generation`.
    fn session_with_pictures(&mut self, generation: u32) -> Option<&mut Session> {
        let session = self.session.as_mut()?;
        (session.generation == generation && session.previews).then_some(session)
    }

    fn receive(
        &mut self,
        window: WinID,
        generation: u32,
        result: &Result<Photo, PhotoError>,
        screen: &mut dyn OverviewScreen,
    ) {
        let Some(session) = self.session_with_pictures(generation) else {
            return;
        };
        match result {
            Ok(photo) if session.shows(window) => screen.set_photo(window, photo),
            Err(PhotoError::Refused) => session.drop_photos(screen),
            _ => {}
        }
    }

    /// Keeps an open overview in step with the windows, their titles if one is
    /// `retitled`, and the settings, and finishes one that is leaving.
    fn follow(
        &mut self,
        screen: &mut dyn OverviewScreen,
        desk: &Desk,
        retitled: bool,
        snapshot: Option<&[Content]>,
        commands: &mut Commands,
    ) {
        let Some(session) = self.session.as_mut() else {
            return;
        };
        if let Some(frames) = session.leaving {
            session.leaving = Some(frames.saturating_sub(1));
            if frames == 0 {
                self.leave(screen, desk, None);
            }
            return;
        }
        let fresh;
        let contents = if let Some(contents) = snapshot {
            if self.keeps_keyboard(screen, desk, contents, commands)
                && retitled
                && let Some(session) = self.session.as_mut()
            {
                session.show(screen, desk, Motion::Instant);
            }
            contents
        } else {
            self.sync_previews(screen, desk);
            fresh = self
                .reconcile(screen, desk, retitled, commands)
                .unwrap_or_default();
            &fresh
        };
        if let Some(session) = self.session.as_mut() {
            session.settle_scroll(contents, screen, desk);
            let now = desk.time.elapsed();
            session.photograph_wallpapers(screen, now, desk.switch.is_pending());
        }
    }

    /// Takes the keyboard back when a change of desktop took it away. Closes
    /// the overview and returns false when something else did.
    fn keeps_keyboard(
        &mut self,
        screen: &mut dyn OverviewScreen,
        desk: &Desk,
        contents: &[Content],
        commands: &mut Commands,
    ) -> bool {
        let Some(session) = self.session.as_mut() else {
            return false;
        };
        if desk.switch.is_pending() {
            // It comes back once macOS shows the Space.
            return true;
        }
        let now = desk.time.elapsed();
        let turning = session.turned.is_some_and(|at| now < at + TURN);
        if turning && session.unkeyed.take().is_some() {
            screen.take_keyboard();
        }
        let lost = session.unkeyed.is_some_and(|at| now >= at + UNKEYED);
        if lost {
            self.leave(screen, desk, Some(contents));
            if std::mem::take(&mut self.missed_focus) {
                commands.queue(follow_macos);
            }
        }
        !lost
    }

    /// Reconciles the open overview with the desktops and windows currently
    /// shown, and keeps `beside` in step. It closes when no display has a row.
    /// Returns what the displays show on this tick.
    fn reconcile(
        &mut self,
        screen: &mut dyn OverviewScreen,
        desk: &Desk,
        retitled: bool,
        commands: &mut Commands,
    ) -> Option<Vec<Content>> {
        let session = self.session.as_mut()?;
        let now = desk.time.elapsed();
        let contents = desk.contents();
        let places = contents.iter().map(Content::place).collect::<Vec<_>>();
        let switched = places != session.places;
        session.places = places;
        if let Some(target) = desk.switching_target()
            && session
                .requested
                .iter()
                .rev()
                .find(|&&(display, _)| display == target.0)
                != Some(&target)
        {
            session.requested.push(target);
        }
        if switched {
            session.turned = Some(now);
        }
        if contents.is_empty() {
            self.close_and_follow(screen, commands);
            return Some(contents);
        }
        if !self.keeps_keyboard(screen, desk, &contents, commands) {
            return Some(contents);
        }
        let session = self.session.as_mut()?;
        let mut same_beside = true;
        if switched || contents != session.contents || now < session.stirred + STIR {
            let beside = desk.beside(&contents);
            same_beside = beside == session.beside;
            session.beside = beside;
        }
        if contents == session.contents {
            if let Some(row) = session
                .contents
                .iter()
                .find(|row| row.stop == session.at.stop)
                && session.at.window.is_none_or(|w| row.place_of(w).is_none())
            {
                session.at.window = desk.selected_in(row);
            }
            if session.scene.selected != session.at.window {
                session.show_place(screen, desk);
            } else if retitled || !same_beside {
                session.show(screen, desk, Motion::Instant);
            }
            if !same_beside {
                session.photograph(screen);
            }
            return Some(contents);
        }
        session.replace(contents.clone(), desk);
        session.show_place(screen, desk);
        session.photograph(screen);
        Some(contents)
    }
}

impl Session {
    /// Moves the user to `at` without touching engine markers or keyboard focus.
    fn go_to(&mut self, at: Place, by_user: bool) {
        self.moved |= by_user && (self.at.display, self.at.stop) != (at.display, at.stop);
        self.at = at;
    }

    /// Takes `contents` as what the displays show, and keeps [`Self::at`] on a
    /// valid stop and card.
    fn replace(&mut self, contents: Vec<Content>, desk: &Desk) {
        // A display that switched native Spaces on its own (such as Ctrl+Arrow
        // or a full-screen exit, not an engine SpaceSwitch) takes the place there.
        // Any Space change consumes that display's pending requests first, even
        // when `stop` already showed the target before macOS arrived.
        let mut switched = None;
        for row in &contents {
            let space_changed = self
                .contents
                .iter()
                .any(|was| was.display == row.display && was.space != row.space);
            if !space_changed {
                continue;
            }
            let was_requested = if let Some(pos) = self
                .requested
                .iter()
                .position(|&entry| entry == (row.display, row.space))
            {
                self.requested.remove(pos);
                true
            } else if self.requested.iter().any(|&(d, _)| d == row.display) {
                self.requested.retain(|&(d, _)| d != row.display);
                true
            } else {
                false
            };
            if !was_requested
                && switched.is_none()
                && self
                    .contents
                    .iter()
                    .any(|was| was.display == row.display && was.stop != row.stop)
            {
                switched = Some(row.display);
            }
        }
        let before = std::mem::replace(&mut self.rows, Rows::new(&contents));
        self.contents = contents;
        self.rows.keep_pans(&before);
        let row = switched
            .and_then(|display| self.contents.iter().find(|row| row.display == display))
            .or_else(|| {
                self.contents
                    .iter()
                    .find(|row| row.display == self.at.display)
            })
            .unwrap_or(&self.contents[0]);
        let window = if switched.is_some() || row.stop != self.at.stop {
            desk.selected_in(row)
        } else {
            match self.at.window {
                Some(selected) if row.place_of(selected).is_some() => Some(selected),
                Some(closed) => before
                    .by_interest(Some(closed))
                    .into_iter()
                    .find(|window| row.place_of(*window).is_some())
                    .or_else(|| desk.selected_in(row)),
                None => desk.selected_in(row),
            }
        };
        self.go_to(
            Place::new(row.display, row.stop, window),
            switched.is_some(),
        );
    }

    fn show_place(&mut self, screen: &mut dyn OverviewScreen, desk: &Desk) {
        if let Some(selected) = self.at.window {
            self.rows.centre(selected);
        }
        self.scrolled = None;
        let motion = motion(&desk.config, screen);
        self.show(screen, desk, motion);
        self.set_live(screen, &desk.config);
    }

    fn follow_settings(&mut self, screen: &mut dyn OverviewScreen, config: &Config) {
        let previews = config.overview_previews() && screen.may_photograph();
        if self.previews && !previews {
            self.drop_photos(screen);
        } else if previews && !self.previews {
            self.previews = true;
            self.photograph(screen);
        }
        self.set_live(screen, config);
    }

    /// Whether a card shows `window`, also on another desktop, or a bar does.
    fn shows(&self, window: WinID) -> bool {
        let mut beside = self.beside.iter();
        let mut small = self.scene.rows.iter().flat_map(|row| row.bar.windows());
        self.rows.contains(window)
            || beside.any(|aside| aside.content.place_of(window).is_some())
            || small.any(|(small, _)| small == window)
    }

    fn show(&mut self, screen: &mut dyn OverviewScreen, desk: &Desk, motion: Motion) {
        let selected = self.at.window;
        let titles = &mut self.titles;
        let mut scene = desk.scene(&self.contents, &self.rows, &self.beside, selected, titles);
        // macOS slides a Space out with its cards, and the one of the new stop in
        // with the new ones. Only the bar tells at once where the user goes.
        for row in scene
            .rows
            .iter_mut()
            .filter(|row| desk.waits_for_macos(row))
        {
            let mut before = self.scene.rows.iter();
            let place = (row.display, row.space);
            if let Some(before) = before.find(|before| (before.display, before.space) == place) {
                let bar = row.bar.clone();
                row.clone_from(before);
                row.bar = bar;
            }
        }
        self.scene = scene;
        screen.show(&self.scene, motion);
    }

    /// Whether the display at `point` still shows the cards of the stop that the
    /// user left. A click there means nothing.
    fn shows_old_cards_at(&self, point: DVec2) -> bool {
        let mut rows = self.scene.rows.iter();
        let shown = rows.find(|row| row.holds(point));
        shown.is_some_and(|shown| {
            let goes_to = self.rows.on(shown.display);
            goes_to.is_some_and(|row| row.stop != shown.stop)
        })
    }

    fn select(&mut self, window: WinID, screen: &mut dyn OverviewScreen, desk: &Desk) {
        let next = self.rows.row_of(window).map_or_else(
            || Place::new(self.at.display, self.at.stop, Some(window)),
            |row| Place::new(row.display, row.stop, Some(window)),
        );
        self.go_to(next, true);
        self.show_place(screen, desk);
    }

    /// Moves the selected card to the middle once a scroll rests. The rows of
    /// an outgoing desktop, or with a window that closed, differ from
    /// `contents`, what the displays show now, and stay as they are.
    fn settle_scroll(
        &mut self,
        contents: &[Content],
        screen: &mut dyn OverviewScreen,
        desk: &Desk,
    ) {
        let rests = |at| desk.time.elapsed().saturating_sub(at) >= SCROLL_PAUSE;
        if self.scrolled.is_some_and(rests)
            && self.contents == contents
            && let Some(selected) = self.at.window
        {
            self.select(selected, screen, desk);
        }
    }

    /// Asks for a picture of every window with a card that had none asked for,
    /// the ones nearest the selection first and those of other desktops last.
    fn photograph(&mut self, screen: &mut dyn OverviewScreen) {
        if !self.previews {
            return;
        }
        let rows = self.scene.rows.iter().chain(&self.scene.beside);
        let rows = rows.filter(|row| screen.has_panel(row.display, row.space));
        let rows = rows.collect::<Vec<_>>();
        let cards = rows.iter().flat_map(|row| {
            let windows = row.cards.iter().map(|card| card.window);
            windows.map(|window| ((row.display, row.space), window))
        });
        let cards = cards.collect::<HashSet<_>>();
        let new = cards.difference(&self.asked).map(|(_, window)| *window);
        let mut new = new.collect::<HashSet<_>>();
        let wanted = self.rows.by_interest(self.at.window);
        let beside = self.beside.iter().flat_map(|aside| aside.content.windows());
        for window in wanted.into_iter().chain(beside) {
            // A window on all desktops has several cards, and needs one picture.
            if !new.remove(&window) {
                continue;
            }
            let found = rows.iter().find_map(|row| {
                let card = row.cards.iter().find(|card| card.window == window)?;
                Some((row.display, card))
            });
            if let Some((display, card)) = found {
                let real = card.real.size().as_dvec2().max(DVec2::ONE);
                let card = card.frame.size();
                // As large as the card shows it, and no larger.
                let scale = (card.x / real.x).max(card.y / real.y).min(1.0);
                let size = (real * scale).round().as_ivec2().max(IVec2::ONE);
                screen.photograph(window, size, display, self.generation);
            }
        }
        self.asked = cards;
        self.photograph_bars(screen);
    }

    fn set_live(&self, screen: &mut dyn OverviewScreen, config: &Config) {
        if self.previews {
            let mut windows = self.rows.by_interest(self.at.window);
            windows.truncate(config.overview_live_previews());
            screen.set_live(&windows);
        }
    }

    fn drop_photos(&mut self, screen: &mut dyn OverviewScreen) {
        self.previews = false;
        self.asked.clear();
        self.asked_for_bar = AskedForBar::default();
        screen.set_live(&[]);
        screen.clear_photos();
    }
}
