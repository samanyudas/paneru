use bevy::app::{App, PostUpdate, PreUpdate};
use bevy::ecs::entity::Entity;
use bevy::ecs::message::MessageReader;
use bevy::ecs::query::{Added, Or, With};
use bevy::ecs::resource::Resource;
use bevy::ecs::schedule::IntoScheduleConfigs;
use bevy::ecs::system::{Query, Res, ResMut};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tracing::warn;

use super::{Command, Operation};

use crate::ecs::state::{
    PaneruActiveState, PaneruQueryState, PaneruVirtualWorkspaceState, PaneruWindowState,
    QueryStateParams, StateEvent,
};
use crate::ecs::{
    ActiveWorkspaceMarker, FocusedMarker, RepositionMarker, ResizeMarker, Scrolling, Unmanaged,
};
use crate::events::Event;
use crate::platform::WinID;
use crate::types::wire::{self, Response};

/// Minimum spacing between geometry-only `OnScreenChanged` broadcasts while
/// windows are actively animating or scrolling. First motion broadcasts at
/// 0 ms, and the final settled frame flushes as soon as motion ends.
const ON_SCREEN_MOTION_COALESCE: Duration = Duration::from_millis(80);

#[derive(Default, Resource)]
struct StateSubscribers {
    streams: Vec<Arc<wire::Subscriber>>,
}

#[derive(Default, Resource)]
struct StateBroadcastCache {
    workspace: Option<WorkspaceBroadcastSnapshot>,
    focus: Option<FocusBroadcastSnapshot>,
    virtual_workspaces: Option<Vec<PaneruVirtualWorkspaceState>>,
    on_screen: Option<Vec<PaneruWindowState>>,
    titles: BTreeMap<WinID, String>,
    last_on_screen_sent: Option<Instant>,
    pending_on_screen_flush: bool,
}

#[derive(Clone, Debug, PartialEq)]
struct WorkspaceBroadcastSnapshot {
    display_id: Option<u32>,
    native_workspace_id: Option<u64>,
    virtual_workspace_number: Option<u32>,
}

impl From<&PaneruActiveState> for WorkspaceBroadcastSnapshot {
    fn from(active: &PaneruActiveState) -> Self {
        Self {
            display_id: active.display_id,
            native_workspace_id: active.native_workspace_id,
            virtual_workspace_number: active.virtual_workspace_number,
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
                | Event::Command {
                    command:
                        Command::Window(
                            Operation::Virtual(_)
                            | Operation::VirtualNumber(_)
                            | Operation::VirtualAdd,
                        ),
                } => intent.signals.virtual_workspace_changed = true,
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
        (state_subscribe_handler, state_query_handler).in_set(crate::ecs::PreUpdateSet::Dispatch),
    );
    app.add_systems(
        PostUpdate,
        state_event_broadcast_handler
            .in_set(crate::ecs::PostUpdateSet::Bookkeeping)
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
                _ = respond_to.try_send(Response::Query(state.extract().to_query_payload(*kind)));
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
        subscribers.streams.push(subscriber.clone());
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

    let Some(state) = state else {
        let mut outgoing = Vec::new();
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
        return outgoing;
    };

    let mut outgoing = Vec::new();

    if intent.signals.virtual_workspace_changed {
        let workspace = WorkspaceBroadcastSnapshot::from(&state.active);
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

    outgoing
}

type ActiveMotion<'w, 's> =
    Query<'w, 's, (), Or<(With<RepositionMarker>, With<ResizeMarker>, With<Scrolling>)>>;

fn state_event_broadcast_handler(
    mut messages: MessageReader<Event>,
    mut subscribers: ResMut<StateSubscribers>,
    mut cache: ResMut<StateBroadcastCache>,
    focused_changes: Query<Entity, Added<FocusedMarker>>,
    active_workspace_changes: Query<Entity, Added<ActiveWorkspaceMarker>>,
    active_motion: ActiveMotion,
    state: QueryStateParams,
) {
    let events = messages.read().collect::<Vec<_>>();

    if subscribers.streams.is_empty() {
        return;
    }

    let signals = StateBroadcastSignals {
        virtual_workspace_changed: !active_workspace_changes.is_empty(),
        windows_changed: events.iter().any(|event| {
            let Event::WindowMoved { window_id } = event else {
                return false;
            };
            state
                .windows()
                .find(*window_id)
                .and_then(|(_, entity)| state.windows().get_managed(entity))
                .is_some_and(|(_, _, unmanaged)| matches!(unmanaged, Some(Unmanaged::Floating)))
        }),
        window_focused: !focused_changes.is_empty(),
    };
    let mut intent = StateBroadcastIntent::from_events(events, signals);
    let now = Instant::now();
    let moving = !active_motion.is_empty();
    if apply_on_screen_motion_coalesce(&mut intent, &mut cache, moving, now) {
        return;
    }
    if intent.is_empty() {
        return;
    }

    let document = intent.requires_state().then(|| state.extract());
    let outgoing = collect_state_broadcast_events_for_intent(
        &intent,
        document.as_ref(),
        &mut cache,
        |window_id| {
            state
                .windows()
                .find(window_id)
                .and_then(|(window, _)| window.title().ok())
        },
    );

    if intent.on_screen_changed {
        cache.pending_on_screen_flush = false;
        if outgoing
            .iter()
            .any(|event| matches!(event, StateEvent::OnScreenChanged { .. }))
        {
            cache.last_on_screen_sent = Some(now);
        }
    }

    if outgoing.is_empty() {
        return;
    }

    // Each send is non-blocking and bounded, so a stalled reader drops the
    // event instead of blocking the main thread.
    subscribers.streams.retain(|channel| {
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
    use crate::ecs::state::{Frame, PaneruVirtualWorkspaceState, PaneruWindowState};
    use crate::events::Event as PaneruEvent;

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
            })
            .collect();

        PaneruQueryState {
            version: 1,
            timestamp: 123,
            active,
            virtual_workspaces: vec![PaneruVirtualWorkspaceState {
                number: virtual_workspace_number,
                native_workspace_id: 10,
                active: true,
                shown: true,
                windows,
            }],
        }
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
}
