use bevy::app::{App, PostUpdate, PreUpdate};
use bevy::ecs::entity::Entity;
use bevy::ecs::message::MessageReader;
use bevy::ecs::query::Added;
use bevy::ecs::resource::Resource;
use bevy::ecs::schedule::IntoScheduleConfigs;
use bevy::ecs::schedule::common_conditions::on_message;
use bevy::ecs::system::{Query, Res, ResMut};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tracing::warn;

use super::{Command, Operation};

use crate::ecs::layout::LayoutStrip;
use crate::ecs::layout_ops::LayoutOpsProcessed;
use crate::ecs::overview::Overview;
use crate::ecs::params::LayoutMotion;
use crate::ecs::state::{
    PaneruActiveState, PaneruQueryState, PaneruVirtualWorkspaceState, PaneruWindowState,
    QueryStateParams, StateEvent,
};
use crate::ecs::{ActiveWorkspaceMarker, FocusedMarker, Unmanaged};
use crate::events::Event;
use crate::platform::{WinID, WorkspaceId};
use crate::types::wire::{self, Response};

/// Minimum spacing between geometry-only `OnScreenChanged` broadcasts while
/// windows are actively animating or scrolling. First motion broadcasts at
/// 0 ms, and the final settled frame flushes as soon as motion ends.
const ON_SCREEN_MOTION_COALESCE: Duration = Duration::from_millis(80);

enum SubscriberChannel {
    Wire(Arc<wire::Subscriber>),
    #[cfg(test)]
    Test(std::sync::mpsc::Sender<StateEvent>),
}

impl SubscriberChannel {
    fn try_send(&self, event: &StateEvent) -> Result<(), wire::Error> {
        match self {
            Self::Wire(channel) => channel.try_send(event),
            #[cfg(test)]
            Self::Test(sender) => sender
                .send(event.clone())
                .map_err(|_| wire::Error::PeerGone),
        }
    }
}

#[derive(Default, Resource)]
struct StateSubscribers {
    streams: Vec<SubscriberChannel>,
}

#[derive(Default, Resource)]
struct StateBroadcastCache {
    workspace: Option<WorkspaceBroadcastSnapshot>,
    focus: Option<FocusBroadcastSnapshot>,
    virtual_workspaces: Option<Vec<PaneruVirtualWorkspaceState>>,
    on_screen: Option<Vec<PaneruWindowState>>,
    titles: BTreeMap<WinID, String>,
    overview_open: bool,
    last_on_screen_sent: Option<Instant>,
    pending_on_screen_flush: bool,
    /// The Space and the number of every desktop when this last ran, in order.
    desktops: Vec<(WorkspaceId, u32)>,
}

#[derive(Clone, Debug, PartialEq)]
struct WorkspaceBroadcastSnapshot {
    display_id: Option<u32>,
    native_workspace_id: Option<u64>,
    virtual_workspace_number: Option<u32>,
    /// The Space and the number of every desktop, in order.
    desktops: Vec<(WorkspaceId, u32)>,
}

impl From<&PaneruQueryState> for WorkspaceBroadcastSnapshot {
    fn from(state: &PaneruQueryState) -> Self {
        let desktops = state.virtual_workspaces.iter();
        Self {
            display_id: state.active.display_id,
            native_workspace_id: state.active.native_workspace_id,
            virtual_workspace_number: state.active.virtual_workspace_number,
            desktops: desktops
                .map(|desktop| (desktop.native_workspace_id, desktop.number))
                .collect(),
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
struct FocusBroadcastSnapshot {
    window_id: Option<WinID>,
    bundle_id: Option<String>,
    title: Option<String>,
    virtual_workspace_number: Option<u32>,
}

impl From<&PaneruActiveState> for FocusBroadcastSnapshot {
    fn from(active: &PaneruActiveState) -> Self {
        Self {
            window_id: active.focused_window_id,
            bundle_id: active.focused_bundle_id.clone(),
            title: active.focused_window_title.clone(),
            virtual_workspace_number: active.virtual_workspace_number,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct StateBroadcastSignals {
    virtual_workspace_changed: bool,
    windows_changed: bool,
    window_focused: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct CheatSheetHoldPayload {
    visible: bool,
    shift: bool,
    command: bool,
}

#[derive(Clone, Debug, Default, PartialEq)]
struct StateBroadcastIntent {
    signals: StateBroadcastSignals,
    on_screen_changed: bool,
    title_changes: BTreeSet<WinID>,
    display_changes: Vec<Option<u32>>,
    active_display_changed: bool,
    cheat_sheet_holds: Vec<CheatSheetHoldPayload>,
    /// The overview has opened or closed.
    overview_changed: Option<bool>,
}

impl StateBroadcastIntent {
    fn from_events<'a>(
        events: impl IntoIterator<Item = &'a Event>,
        signals: StateBroadcastSignals,
    ) -> Self {
        let mut intent = Self {
            signals,
            ..Self::default()
        };

        for event in events {
            match event {
                Event::SpaceChanged
                | Event::SpaceCurrentChanged { .. }
                | Event::Command {
                    command:
                        Command::Window(
                            Operation::Virtual(_)
                            | Operation::VirtualNumber(_)
                            | Operation::VirtualAdd,
                        ),
                } => intent.signals.virtual_workspace_changed = true,
                Event::SpaceDestroyed { .. }
                | Event::Command {
                    command: Command::Window(Operation::VirtualClose),
                } => {
                    intent.signals.virtual_workspace_changed = true;
                    intent.signals.windows_changed = true;
                }
                Event::WindowCreated { .. }
                | Event::WindowSpawned { .. }
                | Event::WindowDestroyed { .. }
                | Event::WindowMinimized { .. }
                | Event::WindowDeminimized { .. }
                | Event::Command {
                    command:
                        Command::Window(
                            Operation::VirtualMove(_, _)
                            | Operation::VirtualMoveNumber(_, _)
                            | Operation::VirtualSendId(..)
                            | Operation::ToNextDisplay(_)
                            | Operation::ToDisplay(..)
                            | Operation::MoveToDisplay(_)
                            | Operation::Swap(_)
                            | Operation::MoveStep(..)
                            | Operation::MoveEdge(..)
                            | Operation::Stack(_)
                            | Operation::Unstack(_)
                            | Operation::Consume
                            | Operation::Expel
                            | Operation::ToggleTabbedDisplay,
                        ),
                } => intent.signals.windows_changed = true,
                Event::WindowFocused { .. } => intent.signals.window_focused = true,
                // Geometry alone decides what's on screen, so plain moves and
                // resizes can change the visible set on their own.
                Event::WindowMoved { .. } | Event::WindowResized { .. } => {
                    intent.on_screen_changed = true;
                }
                Event::WindowTitleChanged { window_id } => {
                    intent.title_changes.insert(*window_id);
                }
                Event::DisplayAdded { display_id }
                | Event::DisplayRemoved { display_id }
                | Event::DisplayMoved { display_id }
                | Event::DisplayResized { display_id }
                | Event::DisplayConfigured { display_id } => {
                    let display_id = Some(*display_id);
                    if !intent.display_changes.contains(&display_id) {
                        intent.display_changes.push(display_id);
                    }
                }
                Event::DisplayChanged => {
                    intent.active_display_changed = true;
                }
                Event::CheatSheetHold {
                    visible,
                    shift,
                    command,
                } => {
                    intent.cheat_sheet_holds.push(CheatSheetHoldPayload {
                        visible: *visible,
                        shift: *shift,
                        command: *command,
                    });
                }
                _ => {}
            }
        }

        // Anything that rearranges windows, rows or displays also rearranges
        // what is on screen; titles ride along in the on-screen payload.
        intent.on_screen_changed |= intent.signals.windows_changed
            || intent.signals.virtual_workspace_changed
            || intent.active_display_changed
            || !intent.title_changes.is_empty();

        intent
    }

    fn requires_state(&self) -> bool {
        self.signals.virtual_workspace_changed
            || self.signals.windows_changed
            || self.signals.window_focused
            || self.on_screen_changed
            || self.active_display_changed
    }

    fn is_empty(&self) -> bool {
        !self.requires_state()
            && self.title_changes.is_empty()
            && self.display_changes.is_empty()
            && self.cheat_sheet_holds.is_empty()
            && self.overview_changed.is_none()
    }

    fn is_on_screen_only(&self) -> bool {
        self.on_screen_changed
            && !self.signals.virtual_workspace_changed
            && !self.signals.windows_changed
            && !self.signals.window_focused
            && !self.active_display_changed
            && self.title_changes.is_empty()
            && self.display_changes.is_empty()
            && self.cheat_sheet_holds.is_empty()
            && self.overview_changed.is_none()
    }
}

/// Decides whether a geometry-only `OnScreenChanged` broadcast can wait while
/// windows are still in motion, and promotes any deferred flush once the
/// cooldown expires or motion settles.
fn apply_on_screen_motion_coalesce(
    intent: &mut StateBroadcastIntent,
    cache: &mut StateBroadcastCache,
    moving: bool,
    now: Instant,
) -> bool {
    let cooldown_elapsed = cache
        .last_on_screen_sent
        .is_none_or(|last| now.saturating_duration_since(last) >= ON_SCREEN_MOTION_COALESCE);

    if cache.pending_on_screen_flush && (!moving || cooldown_elapsed) {
        intent.on_screen_changed = true;
    }

    if intent.is_on_screen_only() && moving && !cooldown_elapsed {
        cache.pending_on_screen_flush = true;
        return true;
    }

    false
}

pub(super) fn register_query_commands(app: &mut App) {
    let active_subscribers = |subscribers: Option<Res<StateSubscribers>>| {
        subscribers.is_some_and(|subscribers| !subscribers.streams.is_empty())
    };

    app.init_resource::<StateSubscribers>();
    app.init_resource::<StateBroadcastCache>();
    app.add_systems(
        PreUpdate,
        (state_subscribe_handler, state_query_handler)
            .run_if(on_message::<Event>)
            .in_set(crate::ecs::PreUpdateSet::Dispatch),
    );
    app.add_systems(
        PostUpdate,
        state_event_broadcast_handler
            .in_set(crate::ecs::PostUpdateSet::Bookkeeping)
            .after(crate::ecs::workspace::workspace_destroyed_handler)
            .run_if(active_subscribers),
    );
}

/// Answers socket queries that read the world: state documents and the window
/// set. Both live in one system so only one system holds [`QueryStateParams`]'s
/// world access. The window set is a separate variant rather than folded into
/// [`StateQueryKind`] since it projects a different value (the layout tree).
fn state_query_handler(mut messages: MessageReader<Event>, state: QueryStateParams) {
    // Each reply channel holds one message and gets exactly one, so try_send
    // cannot fill; a client that hung up in the meantime is simply gone.
    for event in messages.read() {
        match event {
            Event::StateQuery { kind, respond_to } => {
                _ = respond_to.try_send(Response::Query(state.extract().into_query_payload(*kind)));
            }
            Event::WindowSetQuery { respond_to } => {
                _ = respond_to.try_send(Response::WindowSet(Box::new(state.extract_window_set())));
            }
            _ => {}
        }
    }
}

fn state_subscribe_handler(
    mut messages: MessageReader<Event>,
    mut subscribers: ResMut<StateSubscribers>,
) {
    for event in messages.read() {
        let Event::StateSubscribe { subscriber } = event else {
            continue;
        };
        subscribers
            .streams
            .push(SubscriberChannel::Wire(subscriber.clone()));
    }
}

#[cfg(test)]
fn collect_state_broadcast_events<'a>(
    events: impl IntoIterator<Item = &'a Event>,
    state: &PaneruQueryState,
    cache: &mut StateBroadcastCache,
    title_for_window: impl Fn(WinID) -> Option<String>,
    signals: StateBroadcastSignals,
) -> Vec<StateEvent> {
    let intent = StateBroadcastIntent::from_events(events, signals);
    collect_state_broadcast_events_for_intent(&intent, Some(state), cache, title_for_window)
}

fn collect_state_broadcast_events_for_intent(
    intent: &StateBroadcastIntent,
    state: Option<&PaneruQueryState>,
    cache: &mut StateBroadcastCache,
    title_for_window: impl Fn(WinID) -> Option<String>,
) -> Vec<StateEvent> {
    let mut display_changes = intent.display_changes.clone();
    if intent.active_display_changed
        && let Some(state) = state
        && !display_changes.contains(&state.active.display_id)
    {
        display_changes.push(state.active.display_id);
    }

    let mut title_changes = BTreeMap::new();
    for window_id in &intent.title_changes {
        title_changes.insert(*window_id, title_for_window(*window_id).unwrap_or_default());
    }

    let mut outgoing = Vec::new();

    if let Some(state) = state {
        if intent.signals.virtual_workspace_changed {
            let workspace = WorkspaceBroadcastSnapshot::from(state);
            if cache.workspace.as_ref() != Some(&workspace)
                && (workspace.native_workspace_id.is_some()
                    || workspace.virtual_workspace_number.is_some())
            {
                outgoing.push(StateEvent::VirtualWorkspaceChanged {
                    active: state.active.clone(),
                });
                cache.workspace = Some(workspace);
            }
        }

        if intent.signals.windows_changed
            && cache.virtual_workspaces.as_ref() != Some(&state.virtual_workspaces)
        {
            outgoing.push(StateEvent::WindowsChanged {
                virtual_workspace_number: state.active.virtual_workspace_number,
                active: state.active.clone(),
            });
            cache.virtual_workspaces = Some(state.virtual_workspaces.clone());
        }

        if intent.on_screen_changed {
            let on_screen = state.on_screen().into_iter().cloned().collect::<Vec<_>>();
            if cache.on_screen.as_ref() != Some(&on_screen) {
                outgoing.push(StateEvent::OnScreenChanged {
                    windows: on_screen.clone(),
                    active: state.active.clone(),
                });
                cache.on_screen = Some(on_screen);
            }
        }

        if intent.signals.window_focused {
            let focus = FocusBroadcastSnapshot::from(&state.active);
            if focus.window_id.is_some() && cache.focus.as_ref() != Some(&focus) {
                outgoing.push(StateEvent::WindowFocused {
                    window_id: focus.window_id,
                    bundle_id: focus.bundle_id.clone(),
                    title: focus.title.clone(),
                    virtual_workspace_number: focus.virtual_workspace_number,
                });
                cache.focus = Some(focus);
            }
        }
    }

    for (window_id, title) in title_changes {
        if cache.titles.get(&window_id) == Some(&title) {
            continue;
        }
        outgoing.push(StateEvent::WindowTitleChanged {
            window_id,
            title: title.clone(),
        });
        cache.titles.insert(window_id, title);
    }

    for display_id in display_changes {
        outgoing.push(StateEvent::DisplayChanged { display_id });
    }

    for hold in &intent.cheat_sheet_holds {
        outgoing.push(StateEvent::CheatSheetHold {
            visible: hold.visible,
            shift: hold.shift,
            command: hold.command,
        });
    }

    if let Some(open) = intent.overview_changed {
        outgoing.push(StateEvent::OverviewChanged { open });
        cache.overview_open = open;
    }

    outgoing
}

#[derive(bevy::ecs::system::SystemParam)]
struct BroadcastEnv<'w, 's> {
    subscribers: ResMut<'w, StateSubscribers>,
    cache: ResMut<'w, StateBroadcastCache>,
    focused_changes: Query<'w, 's, Entity, Added<FocusedMarker>>,
    active_workspace_changes: Query<'w, 's, Entity, Added<ActiveWorkspaceMarker>>,
    strips: Query<'w, 's, &'static LayoutStrip>,
    motion: LayoutMotion<'w, 's>,
    overview: Option<Res<'w, Overview>>,
}

fn state_event_broadcast_handler(
    mut messages: MessageReader<Event>,
    mut layout_ops: MessageReader<LayoutOpsProcessed>,
    mut env: BroadcastEnv,
    state: QueryStateParams,
) {
    let events = messages.read().collect::<Vec<_>>();
    let layout_ops_processed = layout_ops.read().count() != 0;

    if env.subscribers.streams.is_empty() {
        return;
    }

    // Desktops also come, go, and get another number without a switch.
    let strips = env.strips.iter();
    let mut desktops = strips
        .map(|strip| (strip.id(), strip.virtual_index))
        .collect::<Vec<_>>();
    desktops.sort_unstable();
    let desktops_changed = desktops != env.cache.desktops;
    env.cache.desktops = desktops;

    let signals = StateBroadcastSignals {
        virtual_workspace_changed: desktops_changed || !env.active_workspace_changes.is_empty(),
        windows_changed: layout_ops_processed
            || events.iter().any(|event| {
                let Event::WindowMoved { window_id } = event else {
                    return false;
                };
                state
                    .windows()
                    .find(*window_id)
                    .and_then(|(_, entity)| state.windows().get_managed(entity))
                    .is_some_and(|(_, _, unmanaged)| matches!(unmanaged, Some(Unmanaged::Floating)))
            }),
        window_focused: !env.focused_changes.is_empty(),
    };
    let mut intent = StateBroadcastIntent::from_events(events, signals);
    let overview_open = env.overview.as_deref().is_some_and(Overview::is_open);
    intent.overview_changed = (overview_open != env.cache.overview_open).then_some(overview_open);
    let now = Instant::now();
    let moving = env.motion.is_moving();
    if apply_on_screen_motion_coalesce(&mut intent, &mut env.cache, moving, now) {
        return;
    }
    if intent.is_empty() {
        return;
    }

    let document = intent.requires_state().then(|| state.extract());
    let outgoing = collect_state_broadcast_events_for_intent(
        &intent,
        document.as_ref(),
        &mut env.cache,
        |window_id| {
            state
                .windows()
                .find(window_id)
                .and_then(|(window, _)| window.title().ok())
        },
    );

    if intent.on_screen_changed {
        // Keep the post-settle flush armed when this broadcast ran mid-motion
        // (e.g. due to a structural event or periodic 80 ms swipe sample), so
        // subscribers still receive final settled coordinates once motion ends.
        env.cache.pending_on_screen_flush = moving;
        if outgoing
            .iter()
            .any(|event| matches!(event, StateEvent::OnScreenChanged { .. }))
        {
            env.cache.last_on_screen_sent = Some(now);
        }
    }

    if outgoing.is_empty() {
        return;
    }

    // Each send is non-blocking and bounded, so a stalled reader drops the
    // event instead of blocking the main thread.
    env.subscribers.streams.retain(|channel| {
        for event in &outgoing {
            match channel.try_send(event) {
                Ok(()) => {}
                // The subscriber's process is gone (a real kernel signal rather
                // than a write error a merely slow reader would produce).
                Err(wire::Error::PeerGone) => return false,
                // Alive but not keeping up: drop this event and keep the subscriber.
                Err(err) => warn!("pushing broadcast event: {err}"),
            }
        }
        true
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ecs::overview::{Motion, OverviewScreen, OverviewScreenHandle, Scene};
    use crate::ecs::slice_photos::Photo;
    use crate::ecs::state::{Frame, PaneruVirtualWorkspaceState, PaneruWindowState};
    use crate::events::Event as PaneruEvent;
    use bevy::math::IVec2;

    fn query_state_with_active_window(
        window_id: WinID,
        bundle_id: &str,
        title: &str,
        virtual_workspace_number: u32,
        window_ids: Vec<WinID>,
    ) -> PaneruQueryState {
        let active = PaneruActiveState {
            display_id: Some(1),
            native_workspace_id: Some(10),
            virtual_workspace_number: Some(virtual_workspace_number),
            focused_window_id: Some(window_id),
            focused_bundle_id: Some(bundle_id.to_string()),
            focused_app_name: Some("Test App".to_string()),
            focused_window_title: Some(title.to_string()),
        };
        let windows = window_ids
            .into_iter()
            .map(|window_id| PaneruWindowState {
                window_id,
                bundle_id: bundle_id.to_string(),
                app_name: "Test App".to_string(),
                title: title.to_string(),
                role: Some("AXWindow".to_string()),
                subrole: Some("AXStandardWindow".to_string()),
                presence: crate::types::state::WindowPresence {
                    focused: active.focused_window_id == Some(window_id),
                    visible: true,
                },
                floating: false,
                minimized: false,
                display_id: Some(1),
                frame: Some(Frame {
                    x: 0,
                    y: 0,
                    width: 800,
                    height: 600,
                }),
                column: Some(0),
                row: Some(0),
                tabbed: false,
                column_active: None,
                auto_floats: None,
                manual_override: None,
                width_share: None,
            })
            .collect();

        PaneruQueryState {
            version: 1,
            timestamp: 123,
            overview_open: false,
            active,
            virtual_workspaces: vec![PaneruVirtualWorkspaceState {
                number: virtual_workspace_number,
                native_workspace_id: 10,
                display_id: Some(1),
                active: true,
                shown: true,
                windows,
            }],
        }
    }

    fn attach_primed_subscriber(
        harness: &mut crate::tests::TestHarness,
    ) -> (PaneruQueryState, std::sync::mpsc::Receiver<StateEvent>) {
        use bevy::ecs::system::SystemState;

        // Flush any buffered setup events so the subscriber starts caught up
        // to the current tick, just like an already-connected client.
        harness.app.update();
        harness.app.update();

        let world = harness.world();
        let mut query = SystemState::<QueryStateParams>::new(world);
        let snapshot = query.get(world).unwrap().extract();
        let (tx, rx) = std::sync::mpsc::channel();
        *world.resource_mut::<StateBroadcastCache>() = StateBroadcastCache {
            workspace: Some(WorkspaceBroadcastSnapshot::from(&snapshot)),
            focus: Some(FocusBroadcastSnapshot::from(&snapshot.active)),
            virtual_workspaces: Some(snapshot.virtual_workspaces.clone()),
            on_screen: Some(snapshot.on_screen().into_iter().cloned().collect()),
            titles: BTreeMap::new(),
            overview_open: false,
            last_on_screen_sent: None,
            pending_on_screen_flush: false,
            desktops: Vec::new(),
        };
        world
            .resource_mut::<StateSubscribers>()
            .streams
            .push(SubscriberChannel::Test(tx));
        // Run one idle tick to sync `state_event_broadcast_handler`'s readers.
        harness.app.update();
        let _ = drain_subscriber(&rx);
        (snapshot, rx)
    }

    fn drain_subscriber(rx: &std::sync::mpsc::Receiver<StateEvent>) -> Vec<StateEvent> {
        std::iter::from_fn(|| rx.try_recv().ok()).collect()
    }

    #[test]
    fn test_state_broadcast_coalesces_focus_events_to_current_state() {
        let state = query_state_with_active_window(
            26_261,
            "com.cmuxterm.app",
            "aicommit2 ~/P/nixos-config",
            2,
            vec![26_261],
        );
        let mut cache = StateBroadcastCache::default();
        let events = [
            PaneruEvent::WindowFocused { window_id: 18_639 },
            PaneruEvent::WindowFocused { window_id: 26_261 },
            PaneruEvent::WindowFocused { window_id: 26_261 },
        ];

        let outgoing = collect_state_broadcast_events(
            events.iter(),
            &state,
            &mut cache,
            |_| None,
            StateBroadcastSignals::default(),
        );

        assert_eq!(outgoing.len(), 1);
        assert_eq!(
            outgoing[0],
            StateEvent::WindowFocused {
                window_id: Some(26_261),
                bundle_id: Some("com.cmuxterm.app".to_string()),
                title: Some("aicommit2 ~/P/nixos-config".to_string()),
                virtual_workspace_number: Some(2),
            }
        );

        let duplicate = collect_state_broadcast_events(
            events.iter(),
            &state,
            &mut cache,
            |_| None,
            StateBroadcastSignals::default(),
        );

        assert!(duplicate.is_empty(), "{duplicate:?}");
    }

    #[test]
    fn test_state_broadcasts_floating_window_moves_and_skips_unchanged_state() {
        let state =
            query_state_with_active_window(26_261, "com.cmuxterm.app", "term", 2, vec![26_261]);
        let mut cache = StateBroadcastCache::default();
        let events = [PaneruEvent::WindowMoved { window_id: 26_261 }];
        let signals = StateBroadcastSignals {
            windows_changed: true,
            ..StateBroadcastSignals::default()
        };

        let outgoing =
            collect_state_broadcast_events(events.iter(), &state, &mut cache, |_| None, signals);

        // A move republishes both the window list and the on-screen set.
        assert_eq!(outgoing.len(), 2);
        let StateEvent::WindowsChanged {
            virtual_workspace_number,
            active,
        } = &outgoing[0]
        else {
            panic!("expected a windows_changed event, got {:?}", outgoing[0]);
        };
        assert_eq!(*virtual_workspace_number, Some(2));
        assert_eq!(active.focused_window_id, Some(26_261));
        let StateEvent::OnScreenChanged { windows, .. } = &outgoing[1] else {
            panic!("expected an on_screen_changed event, got {:?}", outgoing[1]);
        };
        assert_eq!(
            windows
                .iter()
                .map(|window| window.window_id)
                .collect::<Vec<_>>(),
            vec![26_261]
        );

        let duplicate =
            collect_state_broadcast_events(events.iter(), &state, &mut cache, |_| None, signals);

        assert!(duplicate.is_empty(), "{duplicate:?}");

        let changed_state = query_state_with_active_window(
            26_261,
            "com.cmuxterm.app",
            "term",
            2,
            vec![26_261, 26_262],
        );
        let changed = collect_state_broadcast_events(
            events.iter(),
            &changed_state,
            &mut cache,
            |_| None,
            signals,
        );

        assert_eq!(changed.len(), 2);
        assert!(matches!(changed[0], StateEvent::WindowsChanged { .. }));
        let StateEvent::OnScreenChanged { windows, .. } = &changed[1] else {
            panic!("expected an on_screen_changed event, got {:?}", changed[1]);
        };
        assert_eq!(
            windows
                .iter()
                .map(|window| window.window_id)
                .collect::<Vec<_>>(),
            vec![26_261, 26_262]
        );
    }

    #[test]
    fn test_window_moves_track_the_on_screen_set() {
        // A bare move (no window-list or workspace change) still has to be
        // looked at.
        let intent = StateBroadcastIntent::from_events(
            [PaneruEvent::WindowMoved { window_id: 10 }].iter(),
            StateBroadcastSignals::default(),
        );
        assert!(intent.on_screen_changed);
        assert!(intent.requires_state());
        assert!(
            !intent.signals.windows_changed,
            "a move is not a window-list change"
        );

        // The set itself is cached, so a move that changes nothing visible is
        // not broadcast twice.
        let state = query_state_with_active_window(1, "com.example.app", "term", 1, vec![1]);
        let mut cache = StateBroadcastCache::default();
        let first = collect_state_broadcast_events(
            [PaneruEvent::WindowMoved { window_id: 1 }].iter(),
            &state,
            &mut cache,
            |_| None,
            StateBroadcastSignals::default(),
        );
        assert_eq!(first.len(), 1);
        assert!(matches!(first[0], StateEvent::OnScreenChanged { .. }));

        let repeat = collect_state_broadcast_events(
            [PaneruEvent::WindowMoved { window_id: 1 }].iter(),
            &state,
            &mut cache,
            |_| None,
            StateBroadcastSignals::default(),
        );
        assert!(repeat.is_empty(), "{repeat:?}");
    }

    #[test]
    fn test_state_broadcast_emits_focus_when_focused_marker_changes_without_event_message() {
        let state = query_state_with_active_window(
            26_262,
            "com.openai.codex",
            "Codex",
            2,
            vec![26_261, 26_262],
        );
        let mut cache = StateBroadcastCache::default();

        let outgoing = collect_state_broadcast_events(
            std::iter::empty(),
            &state,
            &mut cache,
            |_| None,
            StateBroadcastSignals {
                window_focused: true,
                ..StateBroadcastSignals::default()
            },
        );

        assert_eq!(outgoing.len(), 1);
        assert_eq!(
            outgoing[0],
            StateEvent::WindowFocused {
                window_id: Some(26_262),
                bundle_id: Some("com.openai.codex".to_string()),
                title: Some("Codex".to_string()),
                virtual_workspace_number: Some(2),
            }
        );
    }

    #[test]
    fn test_state_broadcast_intent_skips_state_for_empty_or_unrelated_events() {
        let empty =
            StateBroadcastIntent::from_events(std::iter::empty(), StateBroadcastSignals::default());
        assert!(empty.is_empty());
        assert!(!empty.requires_state());

        let unrelated = StateBroadcastIntent::from_events(
            [
                PaneruEvent::ThemeChanged,
                PaneruEvent::MouseUp {
                    point: objc2_core_foundation::CGPoint::default(),
                    modifiers: crate::platform::Modifiers::empty(),
                    button: crate::events::MouseButton::Left,
                },
            ]
            .iter(),
            StateBroadcastSignals::default(),
        );
        assert!(unrelated.is_empty());
        assert!(!unrelated.requires_state());
    }

    #[test]
    fn test_state_broadcast_intent_classifies_relevant_events() {
        let intent = StateBroadcastIntent::from_events(
            [
                PaneruEvent::SpaceChanged,
                PaneruEvent::WindowMinimized { window_id: 10 },
                PaneruEvent::WindowFocused { window_id: 11 },
                PaneruEvent::WindowTitleChanged { window_id: 12 },
                PaneruEvent::DisplayResized { display_id: 2 },
            ]
            .iter(),
            StateBroadcastSignals::default(),
        );

        assert!(intent.signals.virtual_workspace_changed);
        assert!(intent.signals.windows_changed);
        assert!(intent.signals.window_focused);
        assert_eq!(intent.title_changes, [12].into());
        assert_eq!(intent.display_changes, vec![Some(2)]);
        assert!(intent.requires_state());
        assert!(!intent.is_empty());

        let current_changed = StateBroadcastIntent::from_events(
            [PaneruEvent::SpaceCurrentChanged { space_id: 42 }].iter(),
            StateBroadcastSignals::default(),
        );
        assert!(current_changed.signals.virtual_workspace_changed);
        assert!(current_changed.on_screen_changed);

        let destroyed = StateBroadcastIntent::from_events(
            [PaneruEvent::SpaceDestroyed { space_id: 42 }].iter(),
            StateBroadcastSignals::default(),
        );
        assert!(destroyed.signals.virtual_workspace_changed);
        assert!(destroyed.signals.windows_changed);
        assert!(destroyed.on_screen_changed);

        // Closing a desktop renumbers those after it and moves its windows.
        let closed = StateBroadcastIntent::from_events(
            [PaneruEvent::Command {
                command: Command::Window(Operation::VirtualClose),
            }]
            .iter(),
            StateBroadcastSignals::default(),
        );
        assert!(closed.signals.virtual_workspace_changed);
        assert!(closed.signals.windows_changed);

        for op in [
            Operation::Stack(crate::commands::Side::West),
            Operation::Unstack(crate::commands::Side::East),
            Operation::ToggleTabbedDisplay,
        ] {
            let stack_intent = StateBroadcastIntent::from_events(
                [PaneruEvent::Command {
                    command: Command::Window(op),
                }]
                .iter(),
                StateBroadcastSignals::default(),
            );
            assert!(stack_intent.signals.windows_changed);
            assert!(stack_intent.on_screen_changed);
        }
    }

    /// Going away, an empty desktop changes the number or the count of the others
    /// without a switch. Mutant `reaping_is_silent`.
    #[test]
    fn removing_an_empty_desktop_notifies_subscribers() {
        use crate::config::Config;
        use crate::tests::TestHarness;

        // The desktop in view has windows or is the last one, and desktop 2 is
        // empty and out of view.
        for (shown, number) in [(0, 1), (2, 2)] {
            let mut harness = TestHarness::new().with_windows(2).with_finder();
            harness.settle();
            for operation in [
                Operation::VirtualAdd,
                Operation::VirtualAdd,
                Operation::VirtualNumber(shown),
            ] {
                harness.run_cmd(operation);
                harness.advance(Duration::from_secs(1));
            }
            let (state, rx) = attach_primed_subscriber(&mut harness);
            assert_eq!(state.active.virtual_workspace_number, Some(shown + 1));
            assert_eq!(state.virtual_workspaces.len(), 3);

            let config = "[options]\nreap_empty_workspaces = true\n[bindings]\n";
            harness
                .world()
                .insert_resource(Config::try_from(config).expect("config should parse"));
            harness.advance(Duration::from_secs(1));

            let events = drain_subscriber(&rx);
            let numbers = events.iter().filter_map(|event| match event {
                StateEvent::VirtualWorkspaceChanged { active } => active.virtual_workspace_number,
                _ => None,
            });
            assert_eq!(numbers.collect::<Vec<_>>(), [number], "{events:?}");

            harness.advance(Duration::from_secs(1));
            assert_eq!(drain_subscriber(&rx), [], "nothing else changes");
        }
    }

    #[test]
    fn test_layout_batches_notify_subscribers_on_swap_stack_and_place() {
        use bevy::ecs::message::Messages;
        use bevy::math::IRect;

        use crate::tests::{
            EXT_DISPLAY_HEIGHT, EXT_DISPLAY_ID, EXT_DISPLAY_WIDTH, EXT_WORKSPACE_ID,
            TEST_DISPLAY_WIDTH, TestHarness,
        };
        use crate::types::windowset::LayoutOp;

        let mut harness = TestHarness::new()
            .with_display(
                EXT_DISPLAY_ID,
                IRect::new(
                    TEST_DISPLAY_WIDTH,
                    0,
                    TEST_DISPLAY_WIDTH + EXT_DISPLAY_WIDTH,
                    EXT_DISPLAY_HEIGHT,
                ),
                vec![EXT_WORKSPACE_ID],
            )
            .with_windows(3)
            .with_focused_window(0);
        let layout = |ops| Event::Command {
            command: Command::Layout(ops),
        };
        harness.advance(Duration::from_millis(500));

        let (_, rx) = attach_primed_subscriber(&mut harness);
        let mut cursor = harness
            .world()
            .resource::<Messages<LayoutOpsProcessed>>()
            .get_cursor_current();
        let assert_step = |harness: &mut TestHarness,
                           cursor: &mut bevy::ecs::message::MessageCursor<LayoutOpsProcessed>,
                           ops: Vec<LayoutOp>,
                           label: &str| {
            harness.world().write_message(layout(ops));
            harness.app.update();
            let processed = cursor
                .read(harness.world().resource::<Messages<LayoutOpsProcessed>>())
                .count();
            assert_eq!(processed, 1, "{label}: expected one LayoutOpsProcessed");
            let events = drain_subscriber(&rx);
            let changed = events
                .iter()
                .filter(|event| matches!(event, StateEvent::WindowsChanged { .. }))
                .count();
            assert_eq!(
                changed, 1,
                "{label} must emit one WindowsChanged: {events:?}"
            );
        };

        // 1. Swap reorders columns and emits one WindowsChanged.
        assert_step(
            &mut harness,
            &mut cursor,
            vec![LayoutOp::Swap(0, 1)],
            "swap",
        );

        // 2. Stack mutates strip columns and emits one WindowsChanged.
        assert_step(
            &mut harness,
            &mut cursor,
            vec![LayoutOp::Stack {
                window: 1,
                onto: 0,
                tabs: false,
            }],
            "stack",
        );

        // 3. Cross-display Place moves a window to the secondary display's Space
        // and emits WindowsChanged.
        assert_step(
            &mut harness,
            &mut cursor,
            vec![LayoutOp::Place {
                window: 2,
                space: EXT_WORKSPACE_ID,
                workspace: 1,
                index: 0,
            }],
            "cross-display place",
        );

        // 4. Empty and all-skipped batches emit neither LayoutOpsProcessed nor subscriber events.
        harness.advance(Duration::from_millis(500));
        let _ = drain_subscriber(&rx);
        let _ = cursor
            .read(harness.world().resource::<Messages<LayoutOpsProcessed>>())
            .count();
        harness.world().write_message(layout(vec![]));
        harness
            .world()
            .write_message(layout(vec![LayoutOp::Swap(1, 99)]));
        harness.app.update();
        assert_eq!(
            cursor
                .read(harness.world().resource::<Messages<LayoutOpsProcessed>>())
                .count(),
            0
        );
        assert_eq!(drain_subscriber(&rx), Vec::<StateEvent>::new());
    }

    #[test]
    fn test_layout_focus_and_focused_set_width_broadcast_correctly() {
        use bevy::ecs::message::Messages;

        use crate::tests::TestHarness;
        use crate::types::windowset::LayoutOp;

        let mut harness = TestHarness::new().with_windows(2).with_focused_window(0);
        let layout = |ops| Event::Command {
            command: Command::Layout(ops),
        };
        harness.advance(Duration::from_millis(500));

        let (_, rx) = attach_primed_subscriber(&mut harness);
        let mut cursor = harness
            .world()
            .resource::<Messages<LayoutOpsProcessed>>()
            .get_cursor_current();

        // 1. Focus-only layout batch emits only WindowFocused, not WindowsChanged/OnScreenChanged.
        harness
            .world()
            .write_message(layout(vec![LayoutOp::Focus(1)]));
        harness.app.update();
        assert_eq!(
            cursor
                .read(harness.world().resource::<Messages<LayoutOpsProcessed>>())
                .count(),
            0,
            "focus-only layout batch must not write LayoutOpsProcessed"
        );
        let focus_events = drain_subscriber(&rx);
        assert!(
            focus_events.iter().any(|event| matches!(
                event,
                StateEvent::WindowFocused {
                    window_id: Some(1),
                    ..
                }
            )),
            "focus-only layout batch must still emit WindowFocused"
        );
        assert!(
            !focus_events.iter().any(|event| matches!(
                event,
                StateEvent::WindowsChanged { .. } | StateEvent::OnScreenChanged { .. }
            )),
            "focus-only layout batch must not emit spurious WindowsChanged or OnScreenChanged: {focus_events:?}"
        );

        // 2. Focused SetWidth delegates to Operation::SetWidth (ordered after
        // apply_layout_ops in PreUpdateSet::Dispatch) and emits LayoutOpsProcessed
        // + WindowsChanged once resize_window actually applies the resize.
        harness
            .world()
            .write_message(layout(vec![LayoutOp::SetWidth {
                window: 1,
                ratio: 0.75,
            }]));
        harness.app.update();
        assert_eq!(
            cursor
                .read(harness.world().resource::<Messages<LayoutOpsProcessed>>())
                .count(),
            1,
            "resize_window must emit LayoutOpsProcessed once Operation::SetWidth applies"
        );
        let resize_events = drain_subscriber(&rx);
        assert!(
            resize_events
                .iter()
                .any(|event| matches!(event, StateEvent::WindowsChanged { .. })),
            "focused SetWidth must notify subscribers once resize_window applies: {resize_events:?}"
        );
    }

    #[test]
    fn test_on_screen_motion_coalesce_emits_first_defers_mid_motion_and_flushes_on_settle() {
        let mut cache = StateBroadcastCache::default();
        let t0 = Instant::now();

        // First move during active motion runs immediately (0 ms peek latency).
        let mut first = StateBroadcastIntent {
            on_screen_changed: true,
            ..StateBroadcastIntent::default()
        };
        assert!(!apply_on_screen_motion_coalesce(
            &mut first, &mut cache, true, t0
        ));
        cache.last_on_screen_sent = Some(t0);

        // Subsequent geometry-only move within coalesce window is deferred.
        let mut mid = StateBroadcastIntent {
            on_screen_changed: true,
            ..StateBroadcastIntent::default()
        };
        assert!(apply_on_screen_motion_coalesce(
            &mut mid,
            &mut cache,
            true,
            t0 + Duration::from_millis(16),
        ));
        assert!(cache.pending_on_screen_flush);

        // Focus event during cooldown is never suppressed.
        let mut focus = StateBroadcastIntent {
            signals: StateBroadcastSignals {
                window_focused: true,
                ..StateBroadcastSignals::default()
            },
            on_screen_changed: true,
            ..StateBroadcastIntent::default()
        };
        assert!(!apply_on_screen_motion_coalesce(
            &mut focus,
            &mut cache,
            true,
            t0 + Duration::from_millis(24),
        ));

        // Once motion settles, pending flush promotes an empty intent immediately.
        cache.pending_on_screen_flush = true;
        let mut settled = StateBroadcastIntent::default();
        assert!(!apply_on_screen_motion_coalesce(
            &mut settled,
            &mut cache,
            false,
            t0 + Duration::from_millis(32),
        ));
        assert!(settled.on_screen_changed);
    }

    #[test]
    fn test_cheat_sheet_hold_broadcasts_without_state_extraction_or_on_screen() {
        let events = [
            PaneruEvent::CheatSheetHold {
                visible: true,
                shift: false,
                command: false,
            },
            PaneruEvent::CheatSheetHold {
                visible: true,
                shift: true,
                command: false,
            },
            PaneruEvent::CheatSheetHold {
                visible: false,
                shift: false,
                command: false,
            },
        ];

        let intent =
            StateBroadcastIntent::from_events(events.iter(), StateBroadcastSignals::default());
        assert!(!intent.is_empty());
        assert!(!intent.requires_state());
        assert!(!intent.on_screen_changed);
        assert!(!intent.is_on_screen_only());

        let mut cache = StateBroadcastCache::default();
        let outgoing =
            collect_state_broadcast_events_for_intent(&intent, None, &mut cache, |_| None);
        assert_eq!(
            outgoing,
            vec![
                StateEvent::CheatSheetHold {
                    visible: true,
                    shift: false,
                    command: false,
                },
                StateEvent::CheatSheetHold {
                    visible: true,
                    shift: true,
                    command: false,
                },
                StateEvent::CheatSheetHold {
                    visible: false,
                    shift: false,
                    command: false,
                },
            ]
        );
    }

    #[test]
    fn test_cheat_sheet_hold_bypasses_motion_coalesce_and_forwards_with_state() {
        let mut cache = StateBroadcastCache::default();
        let t0 = Instant::now();
        cache.last_on_screen_sent = Some(t0);

        let events = [
            PaneruEvent::WindowMoved { window_id: 1 },
            PaneruEvent::CheatSheetHold {
                visible: true,
                shift: false,
                command: true,
            },
        ];
        let mut intent =
            StateBroadcastIntent::from_events(events.iter(), StateBroadcastSignals::default());
        assert!(!intent.is_on_screen_only());
        assert!(
            !apply_on_screen_motion_coalesce(
                &mut intent,
                &mut cache,
                true,
                t0 + Duration::from_millis(16),
            ),
            "CheatSheetHold must never be deferred by on-screen motion coalescing"
        );

        let state = query_state_with_active_window(1, "com.example.app", "term", 1, vec![1]);
        let outgoing =
            collect_state_broadcast_events_for_intent(&intent, Some(&state), &mut cache, |_| None);
        assert_eq!(outgoing.len(), 2);
        assert!(matches!(outgoing[0], StateEvent::OnScreenChanged { .. }));
        assert_eq!(
            outgoing[1],
            StateEvent::CheatSheetHold {
                visible: true,
                shift: false,
                command: true,
            }
        );
    }

    /// Draws nothing.
    struct NoScreen;

    impl OverviewScreen for NoScreen {
        fn may_photograph(&self) -> bool {
            false
        }

        fn reduces_motion(&self) -> bool {
            true
        }

        fn take_keyboard(&mut self) {}

        fn show(&mut self, _scene: &Scene, _motion: Motion) {}

        fn hide(&mut self, _scene: &Scene, _motion: Motion) {}

        fn has_panel(&self, _display: u32, _space: WorkspaceId) -> bool {
            true
        }

        fn photograph(&mut self, _: WinID, _: IVec2, _display: u32, _generation: u32) {}

        fn photograph_wallpaper(&mut self, _display: u32, _: IVec2, _generation: u32) {}

        fn set_wallpaper(&mut self, _display: u32, _photo: &Photo) {}

        fn set_photo(&mut self, _window: WinID, _photo: &Photo) {}

        fn set_live(&mut self, _windows: &[WinID]) {}

        fn clear_photos(&mut self) {}

        fn ready(&mut self) {}
    }

    /// The Mac app puts its own dock away while the overview is open.
    #[test]
    fn the_overview_is_told_once_when_it_opens_and_once_when_it_closes() {
        let mut harness = crate::tests::TestHarness::new().with_windows(2);
        let screen = OverviewScreenHandle(Box::new(NoScreen));
        harness.world().insert_non_send(screen);
        let (snapshot, rx) = attach_primed_subscriber(&mut harness);
        assert!(!snapshot.overview_open);
        let changes = |harness: &mut crate::tests::TestHarness| {
            harness.advance(Duration::from_secs(1));
            drain_subscriber(&rx)
                .into_iter()
                .filter_map(|event| match event {
                    StateEvent::OverviewChanged { open } => Some(open),
                    _ => None,
                })
                .collect::<Vec<_>>()
        };
        for open in [true, false] {
            let command = Command::Overview;
            harness.world().write_message(Event::Command { command });
            assert_eq!(changes(&mut harness), [open]);
            assert!(changes(&mut harness).is_empty(), "nothing changed");
            let world = harness.world();
            let mut query = bevy::ecs::system::SystemState::<QueryStateParams>::new(world);
            let state = query.get(world).expect("the state").extract();
            assert_eq!(state.overview_open, open);
        }
    }

    #[test]
    fn geometry_broadcast_coalesces_within_window_and_flushes_on_settle() {
        let now = Instant::now();
        let mut cache = StateBroadcastCache {
            last_on_screen_sent: Some(now),
            ..Default::default()
        };
        let moved = [Event::WindowMoved { window_id: 1 }];

        let mut intent =
            StateBroadcastIntent::from_events(&moved, StateBroadcastSignals::default());
        assert!(apply_on_screen_motion_coalesce(
            &mut intent,
            &mut cache,
            true,
            now + Duration::from_millis(16),
        ));
        assert!(cache.pending_on_screen_flush);

        // Once motion settles (even inside the 80 ms window), the pending flush fires.
        let mut settled = StateBroadcastIntent::from_events(&[], StateBroadcastSignals::default());
        assert!(!apply_on_screen_motion_coalesce(
            &mut settled,
            &mut cache,
            false,
            now + Duration::from_millis(32),
        ));
        assert!(settled.on_screen_changed);
    }

    #[test]
    fn test_geometry_broadcast_defers_during_reposition_and_flushes_despite_flash_message() {
        use std::time::Duration;

        use crate::config::Config;
        use crate::ecs::{RepositionMarker, SpawnCommandsExt as _};
        use crate::manager::{Origin, Window};
        use crate::tests::TestHarness;

        let config = Config::try_from("[options]\nanimation_speed = 3.0\n").unwrap();
        let mut harness = TestHarness::new().with_config(config).with_windows(2);
        harness.advance(Duration::from_millis(500));
        let (_, rx) = attach_primed_subscriber(&mut harness);

        // Seed `last_on_screen_sent` to now so the next mid-motion geometry
        // event hits the 80 ms motion-coalescing window.
        harness
            .world()
            .resource_mut::<StateBroadcastCache>()
            .last_on_screen_sent = Some(Instant::now());

        let entity = {
            let mut query = harness.world().query::<(Entity, &Window)>();
            query
                .iter(harness.world())
                .find(|(_, w)| w.id() == 0)
                .map(|(e, _)| e)
                .expect("window 0")
        };

        // Start a real animation (`RepositionMarker`) and echo `WindowMoved` mid-slide.
        let target = Origin::new(100, 20);
        harness
            .world()
            .entity_mut(entity)
            .insert(RepositionMarker(target));
        harness
            .world()
            .write_message(Event::WindowMoved { window_id: 0 });
        harness.advance(Duration::from_millis(16));

        assert!(
            harness.world().get::<RepositionMarker>(entity).is_some(),
            "animation should still be in flight after one 16 ms frame"
        );
        assert!(
            harness
                .world()
                .resource::<StateBroadcastCache>()
                .pending_on_screen_flush
        );

        // Show an unrelated OSD `FlashMessage` while the slide finishes naturally.
        // Motion settling must flush `OnScreenChanged` despite the active OSD.
        harness
            .world()
            .commands()
            .flash_message("Workspace 1".to_owned(), 5.0);
        harness.world().flush();
        harness.advance(Duration::from_secs(2));

        assert!(
            harness.world().get::<RepositionMarker>(entity).is_none(),
            "animation should have settled"
        );
        let delivered = drain_subscriber(&rx);
        assert!(
            delivered
                .iter()
                .any(|event| matches!(event, StateEvent::OnScreenChanged { .. })),
            "deferred OnScreenChanged must flush on settle even with an active FlashMessage: {delivered:?}"
        );
        assert!(
            !harness
                .world()
                .resource::<StateBroadcastCache>()
                .pending_on_screen_flush
        );
    }
}
