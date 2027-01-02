use std::collections::HashSet;
use std::sync::mpsc::Receiver;
use std::time::Duration;

use bevy::MinimalPlugins;
use bevy::app::App as BevyApp;
use bevy::app::{
    AppExit, First, Last, MainScheduleOrder, PostUpdate, PreUpdate, RunFixedMainLoop, SpawnScene,
    Startup,
};
use bevy::ecs::change_detection::DetectChanges;
use bevy::ecs::hierarchy::ChildOf;
use bevy::ecs::lifecycle::RemovedComponents;
use bevy::ecs::message::{MessageRegistry, Messages, ShouldUpdateMessages};
use bevy::ecs::query::{Added, Changed, Or, With};
use bevy::ecs::resource::Resource;
use bevy::ecs::schedule::SystemCondition;
use bevy::ecs::schedule::common_conditions::{
    any_with_component, not, on_message, resource_changed, resource_exists,
};
use bevy::ecs::schedule::{ScheduleLabel as _, SingleThreadedExecutor, SystemSet};
use bevy::ecs::system::{Commands, EntityCommands, Local, Query, Res, SystemId, SystemParam};
use bevy::prelude::Event as BevyEvent;
use bevy::tasks::Task;
use bevy::time::Timer;
use bevy::time::common_conditions::on_timer;
use bevy::time::{Time, Virtual};
use bevy::{
    app::Update,
    ecs::{component::Component, entity::Entity, schedule::IntoScheduleConfigs},
};
use derive_more::{Deref, DerefMut};
use tracing::{Level, error, instrument, warn};

use crate::commands::register_commands;
use crate::config::snippet::SnippetDialect;
use crate::config::{CONFIGURATION_FILE, Config, InitialWindowWidth, WindowParams};
use crate::ecs::layout::LayoutStrip;
use crate::ecs::state::PaneruState;
use crate::errors::Result;
use crate::events::{Event, EventSender, InputEvent};
#[cfg(feature = "lua")]
use crate::lua;
use crate::manager::{
    Answer, Application, Origin, ProcessApi, Size, Window, WindowManager, WindowManagerApi,
    WindowManagerOS,
};
use crate::overlay::{DragOverlay, FlashMessageManager, OverlayManager};
use crate::platform::{Modifiers, PlatformCallbacks, WinID, WorkspaceId};

pub mod conflict;
pub mod display;
mod display_homes;
pub(crate) mod display_rules;
pub mod drag;
pub mod ease;
pub mod focus;
pub mod layout;
pub mod layout_ops;
pub mod maximize;
pub mod mouse;
pub mod native_membership;
pub mod overview;
pub mod pacing;
pub mod params;
pub mod refusal;
pub mod restore;
#[cfg(feature = "lua")]
pub mod script_state;
pub mod scroll;
pub mod shared_edge;
mod shown_space;
pub mod slice_input;
pub mod slice_photos;
pub mod state;
pub mod strip_cover;
pub mod systems;
pub mod tile_overrides;
mod triggers;
pub mod workspace;

// Shared by the Lua reload system so a `paneru.setup{...}` reload applies the
// same menubar/passthrough side effects as a TOML reload.
#[cfg(feature = "lua")]
pub(crate) use triggers::apply_config_side_effects;

/// Work that must precede Bevy's clock update in [`First`].
#[derive(SystemSet, Debug, Clone, PartialEq, Eq, Hash)]
pub enum FirstSet {
    /// Answer pending Lua queries and pump OS events before sampling time.
    Pump,
}

/// Deterministic execution phases for the [`PreUpdate`] schedule.
///
/// Bevy's topological sort breaks ties between unconstrained systems using its
/// internal node-insertion order, and `DagGroups::flatten` uses `swap_remove`
/// whenever a system tuple carries a `.run_if(...)` condition (creating an
/// anonymous set). Codifying explicit phase sets guarantees that adding or
/// modifying a `.run_if(...)` anywhere in the schedule can never permute
/// unrelated systems.
#[derive(SystemSet, Debug, Clone, PartialEq, Eq, Hash)]
pub enum PreUpdateSet {
    /// Split high-rate pointer/gesture events out of `Messages<Event>` before
    /// command and trigger readers iterate the main queue.
    Demux,
    /// Process commands, display changes, and window creation events pumped this
    /// frame.
    Dispatch,
}

/// Deterministic execution phases for the [`Update`] schedule.
#[derive(SystemSet, Debug, Clone, PartialEq, Eq, Hash)]
pub enum UpdateSet {
    /// Pointer and touchpad gesture handling (`MouseEventsPlugin`,
    /// `ScrollEventsPlugin`).
    Input,
    /// OS event triggers, external window move/resize frame sync, and workspace
    /// switching / cleanup handlers.
    Events,
    /// Startup and runtime process/application/window spawning, default sizing,
    /// floating-rule classification, and initial workspace strip population.
    Spawn,
    /// Focus event handling and focus-driven window size verification.
    Focus,
    /// Workspace visibility restoration (`show_active_workspace`). Runs after
    /// `Events`, `Spawn`, and `Focus` have flushed any `ActiveWorkspaceMarker`
    /// additions, and before `Layout` so newly unparked strips have their
    /// on-screen `Position` before window layout positions are computed.
    Workspace,
    /// Tiling layout calculation (`LayoutEventsPlugin`).
    Layout,
    /// Timers, marker cleanup, state persistence, and Lua event forwarding.
    Housekeeping,
}

/// Deterministic execution phases for the [`PostUpdate`] schedule.
#[derive(SystemSet, Debug, Clone, PartialEq, Eq, Hash)]
pub enum PostUpdateSet {
    /// Interpolate and commit window positions and sizes to the OS.
    Animate,
    /// Update dim overlays, flash messages, mouse-follows-focus, and menu bar.
    Ui,
    /// Clean up destroyed workspaces, save preferences, and broadcast state.
    Bookkeeping,
}

type OverlayStripChanged<'w, 's> = Query<
    'w,
    's,
    (),
    (
        With<ActiveWorkspaceMarker>,
        Or<(Changed<LayoutStrip>, Added<Scrolling>)>,
    ),
>;

type OverlayFocusedMoved<'w, 's> = Query<
    'w,
    's,
    (),
    (
        With<FocusedMarker>,
        Or<(Changed<Position>, Changed<Bounds>)>,
    ),
>;

#[derive(SystemParam)]
struct OverlaysDirtyParams<'w, 's> {
    config: Option<Res<'w, Config>>,
    theme: Option<Res<'w, SystemTheme>>,
    mission_control: Option<Res<'w, MissionControlActive>>,
    drag: Option<Res<'w, drag::DragState>>,
    was_dragging: Local<'s, bool>,
    strip_changed: OverlayStripChanged<'w, 's>,
    scrolling_removed: RemovedComponents<'w, 's, Scrolling>,
    covers_removed: RemovedComponents<'w, 's, strip_cover::CoverSlide>,
    covers_added: Query<'w, 's, (), Added<strip_cover::CoverSlide>>,
    morphs_removed: RemovedComponents<'w, 's, strip_cover::CoverMorph>,
    morphs_added: Query<'w, 's, (), Added<strip_cover::CoverMorph>>,
    focus_gained: Query<'w, 's, (), Added<FocusedMarker>>,
    focus_lost: RemovedComponents<'w, 's, FocusedMarker>,
    workspace_changed: Query<'w, 's, (), Added<ActiveWorkspaceMarker>>,
    focused_moved: OverlayFocusedMoved<'w, 's>,
}

fn overlays_dirty(mut params: OverlaysDirtyParams) -> bool {
    let scrolling_ended = params.scrolling_removed.read().count() > 0
        || params.covers_removed.read().count() > 0
        || !params.covers_added.is_empty()
        || params.morphs_removed.read().count() > 0
        || !params.morphs_added.is_empty();
    let focus_lost = params.focus_lost.read().count() > 0;
    let dragging = params.drag.as_ref().is_some_and(|drag| drag.is_dragging());
    let drag_toggled = dragging != *params.was_dragging;
    *params.was_dragging = dragging;
    let Some(config) = params.config else {
        return false;
    };
    let enabled = config.has_dim_inactive_color() || config.border_active_window();
    config.is_changed()
        || (enabled
            && (drag_toggled
                || (!dragging
                    && (params.theme.is_some_and(|theme| theme.is_changed())
                        || params.mission_control.is_some_and(|mc| mc.is_changed())
                        || scrolling_ended
                        || focus_lost
                        || !params.strip_changed.is_empty()
                        || !params.focus_gained.is_empty()
                        || !params.workspace_changed.is_empty()
                        || !params.focused_moved.is_empty()))))
}

fn native_tabs_enabled(config: Option<Res<Config>>) -> bool {
    config.is_none_or(|config| config.native_tabs_enabled())
}

fn not_exiting(exit: Option<Res<Messages<AppExit>>>) -> bool {
    exit.is_none_or(|exit| exit.is_empty())
}

fn configure_schedule_sets(app: &mut bevy::app::App) {
    app.configure_sets(
        First,
        FirstSet::Pump
            .after(bevy::ecs::message::MessageUpdateSystems)
            .before(bevy::time::TimeSystems),
    );
    app.configure_sets(
        PreUpdate,
        (PreUpdateSet::Demux, PreUpdateSet::Dispatch).chain(),
    );
    app.configure_sets(
        Update,
        (
            UpdateSet::Input,
            UpdateSet::Events,
            UpdateSet::Spawn,
            UpdateSet::Focus,
            UpdateSet::Workspace,
            UpdateSet::Layout,
            UpdateSet::Housekeeping,
        )
            .chain(),
    );
    app.configure_sets(
        PostUpdate,
        (
            PostUpdateSet::Animate,
            PostUpdateSet::Ui,
            PostUpdateSet::Bookkeeping,
        )
            .chain(),
    );
}

fn register_update_systems(app: &mut bevy::app::App) {
    const CLOSED_WINDOW_CHECK_FREQ: Duration = Duration::from_secs(1);
    const UNORDERED_WINDOW_SWEEP_FREQ: Duration = Duration::from_secs(5);
    const LOW_POWER_MODE_CHECK: Duration = Duration::from_mins(1);
    const APP_OBSERVABILITY_CHECK_FREQ: Duration = Duration::from_millis(200);

    app.add_systems(
        Update,
        (
            conflict::note_conflict_transitions
                .run_if(on_message::<Event>)
                .before(systems::window_frame_update),
            systems::window_frame_update.run_if(
                on_message::<Event>
                    .or_else(any_with_component::<crate::ecs::drag::NativeResizeStart>)
                    .or_else(any_with_component::<systems::DeferredFrameRead>),
            ),
            workspace::verify_pending_destroys
                .run_if(not(resource_exists::<Initializing>))
                .run_if(on_timer(CLOSED_WINDOW_CHECK_FREQ)),
            workspace::cleanup_unordered_windows
                .run_if(not(resource_exists::<Initializing>))
                .run_if(on_timer(UNORDERED_WINDOW_SWEEP_FREQ)),
            systems::regroup_stray_native_tabs
                .run_if(native_tabs_enabled)
                .run_if(not(resource_exists::<Initializing>))
                .run_if(not(restore::is_restoring))
                .run_if(|reconcile: Option<Res<display::DisplayReconcileState>>| {
                    reconcile.is_none_or(|reconcile| !reconcile.is_reconciling())
                })
                .run_if(on_timer(CLOSED_WINDOW_CHECK_FREQ)),
            systems::auto_discover_unmanaged_focused_windows.run_if(on_message::<Event>),
            triggers::answer_front_switch.after(triggers::front_switched_trigger),
        )
            .in_set(UpdateSet::Events),
    );
    app.add_systems(
        Update,
        (
            systems::retry_application_observers.run_if(on_timer(APP_OBSERVABILITY_CHECK_FREQ)),
            systems::recover_windowless_applications
                .run_if(not(resource_exists::<Initializing>))
                .run_if(on_timer(CLOSED_WINDOW_CHECK_FREQ)),
            systems::add_launched_process.run_if(on_timer(APP_OBSERVABILITY_CHECK_FREQ)),
            systems::await_accessibility.run_if(not(conflict::conflict_tripped)),
            systems::add_launched_application.run_if(on_timer(APP_OBSERVABILITY_CHECK_FREQ)),
            (
                systems::add_existing_process,
                systems::add_existing_application,
            )
                .chain()
                .run_if(resource_exists::<Initializing>),
            (
                triggers::apply_window_defaults.run_if(not(conflict::conflict_tripped)),
                systems::detect_tabbed_windows.run_if(native_tabs_enabled),
                triggers::apply_window_positions.run_if(not(conflict::conflict_tripped)),
            )
                .chain()
                .after(systems::add_launched_application)
                .after(systems::add_existing_application),
            systems::finish_setup
                .after(triggers::apply_window_positions)
                .run_if(resource_exists::<Initializing>)
                .run_if(not_exiting),
            triggers::recheck_window_level
                .after(triggers::apply_window_positions)
                .run_if(any_with_component::<AboveOrdinaryCheck>),
            triggers::size_windows_restore_did_not_match
                .after(triggers::recheck_window_level)
                .run_if(any_with_component::<AwaitsTitleMatch>),
        )
            .in_set(UpdateSet::Spawn),
    );
    app.add_systems(
        Update,
        (
            systems::fresh_marker_cleanup,
            systems::timeout_ticker,
            systems::update_low_power_state
                .run_if(resource_exists::<LowPowerMode>)
                .run_if(on_timer(LOW_POWER_MODE_CHECK)),
            restore::tick_restore_grace.run_if(resource_exists::<restore::SessionRestore>),
            state::periodic_state_save
                .run_if(resource_exists::<state::StateFile>)
                .run_if(not(resource_exists::<Initializing>))
                .run_if(on_message::<state::SaveSession>.or_eager(on_timer(Duration::from_mins(5))))
                .run_if(not(conflict::conflict_tripped)),
            state::save_soon
                .run_if(resource_exists::<state::StateFile>)
                .run_if(not(resource_exists::<Initializing>).and_then(not(restore::is_restoring)))
                .run_if(not(conflict::conflict_tripped)),
            state::cleanup_on_exit
                .run_if(resource_exists::<state::StateFile>)
                .run_if(not(resource_exists::<Initializing>))
                .run_if(on_message::<AppExit>),
            #[cfg(feature = "lua")]
            script_state::periodic_script_state_save.run_if(on_timer(Duration::from_mins(5))),
            #[cfg(feature = "lua")]
            script_state::script_state_cleanup_on_exit.run_if(on_message::<AppExit>),
        )
            .in_set(UpdateSet::Housekeeping),
    );
}

fn register_post_update_systems(app: &mut bevy::app::App) {
    app.add_systems(
        PostUpdate,
        ((
            systems::animate_entities,
            systems::animate_resize_entities,
            shared_edge::step_slides,
            pacing::pace_rows
                .run_if(not(resource_exists::<Initializing>).and_then(pacing::pacing_needs_run)),
            systems::finish_repositions,
            systems::finish_resizes,
            systems::finish_resize_motions,
            systems::commit_window_frame
                .run_if(not(resource_exists::<Initializing>))
                .run_if(not(conflict::conflict_tripped)),
            systems::finish_covered_placements,
            systems::verify_window_position
                .run_if(not(resource_exists::<Initializing>))
                .run_if(not(conflict::conflict_tripped)),
            triggers::window_resize_verifier
                .run_if(any_with_component::<VerifyWindowSize>)
                .run_if(not(conflict::conflict_tripped)),
            triggers::settle_width_requests.run_if(not(conflict::conflict_tripped)),
        )
            .chain(),)
            .in_set(PostUpdateSet::Animate),
    );
    app.add_systems(
        PostUpdate,
        (
            (
                systems::update_overlays.run_if(overlays_dirty),
                systems::update_flash_messages,
            )
                .chain(),
            crate::menubar::update_menu_bar.run_if(
                crate::menubar::menu_bar_active.and_then(
                    crate::menubar::menu_bar_dirty
                        .or_eager(crate::menubar::menu_viewport_dirty)
                        .or_eager(resource_changed::<Config>)
                        .or_eager(resource_changed::<crate::menubar::MenuBarVisibility>),
                ),
            ),
        )
            .in_set(PostUpdateSet::Ui),
    );
    // Last, after every system that writes window frames: the runner exits
    // only once the frame has finished, so an animation still running would
    // otherwise overwrite the frames cleanup restores.
    app.add_systems(
        Last,
        (
            systems::report_slow_frame,
            systems::cleanup_on_exit.run_if(on_message::<AppExit>),
        ),
    );
}

/// * `app` - The Bevy application to register the systems with.
pub fn register_systems(app: &mut bevy::app::App) {
    native_membership::register(app);
    app.init_resource::<conflict::WindowConflictGuard>();
    app.init_resource::<pacing::SlideHolds>();
    app.init_resource::<systems::AnimationStep>();
    shared_edge::register(app);
    slice_photos::register(app);
    strip_cover::register(app);
    overview::register(app);
    slice_input::register(app);

    configure_schedule_sets(app);

    app.add_systems(
        Startup,
        (
            systems::gather_displays,
            systems::gather_initial_processes,
            systems::sync_initial_strip_origins,
        )
            .chain(),
    );
    // Registered with `add_message`, not `init_resource`, so the buffer is
    // double-buffered and dropped after a frame like any other message stream.
    app.add_message::<InputEvent>();
    app.add_message::<crate::events::PointerMotion>();
    app.init_resource::<systems::PumpedPointerMotion>();
    app.init_resource::<systems::FrameWorkStart>();
    app.add_message::<state::SaveSession>();
    // Sample Bevy time after the blocking OS wait, so this frame uses its own
    // elapsed interval rather than the previous frame's sleep.
    app.add_systems(
        First,
        systems::pump_events
            .in_set(FirstSet::Pump)
            .run_if(not_exiting),
    );
    app.add_systems(
        PreUpdate,
        (
            systems::step_animation_clock.in_set(PreUpdateSet::Demux),
            systems::demux_input_events
                .in_set(PreUpdateSet::Demux)
                .run_if(on_message::<Event>),
            // Read creation notifications in the same frame that pumps them.
            // Otherwise an idle pump can wait up to its next timeout before
            // the first resize of a newly visible window.
            systems::window_creation_event
                .run_if(on_message::<Event>)
                .in_set(PreUpdateSet::Dispatch),
        ),
    );
    register_update_systems(app);
    register_post_update_systems(app);
}

/// Registers all the event triggers for the window manager.
pub fn register_triggers(app: &mut bevy::app::App) {
    app.init_resource::<triggers::ConfirmedAppFocus>();
    app.add_systems(
        Update,
        (
            triggers::front_switched_trigger.run_if(on_message::<Event>),
            triggers::mission_control_trigger.run_if(on_message::<Event>),
            triggers::application_event_trigger.run_if(on_message::<Event>),
            triggers::dispatch_application_messages.run_if(on_message::<Event>),
            (
                triggers::confirm_space_departures.run_if(on_message::<Event>),
                triggers::recover_window_handles
                    .after(systems::window_frame_update)
                    .run_if(not(conflict::conflict_tripped)),
                triggers::window_destroyed_trigger,
            )
                .chain(),
            triggers::invalidate_window_title.run_if(on_message::<Event>),
            triggers::refresh_configuration_trigger.run_if(on_message::<Event>),
            triggers::refresh_window_padding
                .after(triggers::refresh_configuration_trigger)
                .run_if(resource_changed::<Config>)
                .run_if(not(resource_exists::<Initializing>)),
            triggers::refresh_window_placement
                .after(triggers::refresh_configuration_trigger)
                .run_if(resource_changed::<Config>)
                .run_if(not(resource_exists::<Initializing>)),
            triggers::theme_change_trigger.run_if(on_message::<Event>),
            triggers::prune_dead_strip_entries,
        )
            .in_set(UpdateSet::Events),
    );
    app.add_systems(
        Update,
        triggers::window_focused_trigger
            .in_set(UpdateSet::Focus)
            .before(focus::fix_window_size_on_focus)
            .run_if(on_message::<Event>.or_else(any_with_component::<WindowFocusQuestion>)),
    );
    app.add_observer(triggers::window_unmanaged_trigger)
        .add_observer(triggers::window_managed_trigger)
        .add_observer(triggers::window_minimized_trigger)
        .add_observer(triggers::spawn_window_trigger)
        .add_observer(triggers::send_message_trigger)
        .add_observer(triggers::window_removal_trigger)
        .add_observer(triggers::cleanup_timeout_trigger)
        .add_observer(triggers::drop_step_partners_trigger)
        .add_observer(restore::restore_window_state);
}

/// Marker component for the currently focused window.
#[derive(Component)]
pub struct FocusedMarker;

/// Marks a focus change that a Miri command asked for, so that
/// `mouse_follows_focus` moves the pointer to it.
///
/// On a window, it marks the focus that the same frame gives the window. On a
/// strip, it marks the focus that `show_active_workspace` restores when the
/// strip becomes active. Clicks, app activation, and pointer-driven focus
/// never carry it, so they leave the pointer where it is.
#[derive(Component)]
pub struct PointerFollowsFocus;

#[derive(Component)]
pub struct ActiveWorkspaceMarker;

#[derive(Component)]
pub struct SelectedVirtualMarker;

#[derive(Component)]
pub struct FlashMessage(pub String);

/// Marker component for the currently active display.
#[derive(Component)]
pub struct ActiveDisplayMarker;

/// Marker component signifying a freshly created process, application, or window.
#[derive(Component)]
pub struct FreshMarker;

/// Marker component used to gather existing processes and windows during initialization.
#[derive(Component)]
pub struct ExistingMarker;

/// Component representing a request to reposition a window. The move follows
/// the curve in [`ease`], whose progress [`ease::PositionEase`] keeps.
#[derive(Component, Debug, Deref, DerefMut)]
#[require(ease::PositionEase)]
pub struct RepositionMarker(pub Origin);

/// Component representing a request to resize a window. The resize follows
/// the curve in [`ease`], whose progress [`ease::SizeEase`] keeps.
#[derive(Component, Debug, Deref, DerefMut)]
#[require(ease::SizeEase)]
pub struct ResizeMarker(pub Size);

/// Marker component indicating that windows around the marked entity need to be reshuffled.
#[derive(Component)]
pub struct ReshuffleAroundMarker;

#[derive(Component)]
pub struct RefitAfterRemoval;

#[derive(Component)]
pub struct PlaceAfterArrival {
    pub destination: Entity,
    /// A plain keyboard step crossed to the display beside, so the
    /// destination strip gets the edge invariant even when continuous swipe
    /// is on: no desktop beside the ends of a strip wider than the display,
    /// and a strip that fits pinned to the left edge.
    pub at_crossed_edge: bool,
}

/// Marker component requesting that the strip scroll *minimally* to keep the
/// entity's NEW layout position inside the viewport. Unlike
/// [`ReshuffleAroundMarker`], this does not anchor the entity to its old visual
/// position — if the new layout slot is already on-screen, the strip is left
/// alone and the entity is free to slide there. Only when the new slot would
/// fall off the edge does the strip scroll just enough to expose it.
#[derive(Component)]
pub struct EnsureVisibleMarker {
    /// Assign the corrected scroll directly instead of animating toward it.
    /// Needed for the one-tick-delayed correction issued after a virtual
    /// workspace restore (`show_active_workspace`): its own `ensure_visible`
    /// call is skipped on the activation tick by
    /// `ensure_visible_in_strip`'s `is_added(ActiveWorkspaceMarker)` guard,
    /// so by the time it actually runs (the next tick), it has no way to
    /// tell this apart from an ordinary reshuffle-driven correction — which
    /// must keep animating regardless of `virtual_workspace_animations`.
    /// `false` for every other caller, which should keep animating.
    pub snap: bool,
}

/// Marks a [`LayoutStrip`](crate::ecs::layout::LayoutStrip) whose offset was
/// placed deliberately by the user (`Operation::Center`, `Operation::Snap`)
/// rather than derived from a window frame. While it is present and still
/// current, `reshuffle_layout_strip` leaves the offset alone — edge invariant
/// included — for any window that is already fully visible.
///
/// Currency is a value comparison, not change detection: the animator writes
/// `Position` every frame and `layout_sizes_changed` turns that into a
/// `LayoutStrip` change, so a tick would go stale immediately. `signature`
/// holds the ordered column tops with their target widths, which survives
/// scrolling and tab reordering but not an add, remove, reorder or resize.
#[derive(Component, Debug)]
pub struct ManualStripOffset {
    pub signature: Vec<(Entity, i32)>,
    /// True during the placement frame so same-frame swipe deltas cannot strip
    /// a deliberate `Center`/`Snap` before `UpdateSet::Layout` arbitration.
    /// Cleared in `UpdateSet::Housekeeping`.
    pub fresh: bool,
}

#[derive(Component, Debug)]
pub struct Scrolling {
    pub velocity: f64,
    pub position: f64,
    /// When true, the user's fingers are on the trackpad.
    pub is_user_swiping: bool,
    /// Last time a physical swipe event was received.
    pub last_event: Duration,
    /// When the fingers or the wheel last moved the strip. Unlike
    /// `last_event`, a touch-down that continues the swipe leaves it.
    pub moved_at: Duration,
    /// The kind of input driving the strip, which decides how long a pause
    /// in it counts as the fingers lifting.
    pub input: ScrollInput,
    /// The strip offset when the swipe began. A strip that fits its display
    /// springs back here.
    pub anchor: f64,
    /// The offset the strip settles on once the swipe has ended. Only set
    /// with `auto_center` off; see `scroll::settle_strip`.
    pub settle: Option<f64>,
    /// Where the strip was when the settle began, how long it has run, and
    /// the speed it carried on. Unset until the settle's first step.
    pub ease: Option<SettleEase>,
    /// The top window of the column a window-landing swipe would land on, as
    /// of its last detent pulse.
    pub detent: Option<Entity>,
    /// The strip offset where the fingers touched down. A window-landing
    /// swipe steps by how far they moved the strip from here.
    pub origin: f64,
    /// The window a window-landing settle focuses once it lands.
    pub landing_focus: Option<Entity>,
    /// The focused window when the swipe began. If focus has since left it
    /// for a window outside the swiped strip, the settle leaves focus there:
    /// the user chose another window during the swipe.
    pub focus_at_start: Option<Entity>,
    /// A window in the column a window-landing swipe began on: the focused
    /// one, or the one a caught settle was headed for.
    pub start: Option<Entity>,
    /// Between the trackpad reporting the fingers down and reporting them
    /// lifted. Fingers held still send no swipe events, so this, not a pause,
    /// ends a window-landing swipe.
    pub fingers_down: bool,
    /// When the trackpad last reported the fingers lifted during this swipe.
    pub lifted_at: Option<Duration>,
    /// Where the strip showed when fingers touched down on its settle, in
    /// this frame. A settle's `position` is where the strip shows, so
    /// `scroll::constrain` turns it into the finger travel that shows the
    /// strip there, before the fingers' first movement.
    pub caught: Option<f64>,
    /// How far the shown strip moved for each point of `position`'s
    /// travel, at the last `scroll::constrain`: 1 while the strip follows
    /// freely, less while it resists past an end or a column, and 0 while
    /// it is held.
    pub slope: f64,
    /// The part of a caught place that resistance cannot show, and the
    /// stretch past the edge that stood for the rest of it when the
    /// fingers caught the strip. It fades as the fingers bring the strip
    /// back toward the edge, so a caught strip never jumps.
    pub excess: Option<(f64, f64)>,
}

/// The progress of a settle along its ease. See `scroll::settle_strip`.
#[derive(Clone, Copy, Debug)]
pub struct SettleEase {
    pub from: f64,
    /// Where the settle entered the curve, as a share of the curve's time,
    /// which carries on the strip's speed at the lift. See
    /// `ease::entry_for_speed`.
    pub start: f64,
    pub elapsed: f64,
    /// The `animation_speed` captured when the settle began, so reloading
    /// config mid-flick never shifts the remaining trajectory.
    pub animation_speed: f64,
    /// The strip's speed at the lift, in points per second, when the
    /// fingers flicked it toward its landing. The settle then follows
    /// `ease::flick_offset`, which swings a little past the landing.
    pub flick: Option<f64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScrollInput {
    /// A multi-finger trackpad swipe, which reports continuously while the
    /// fingers are down.
    Gesture,
    /// Modifier-scroll, which a mouse wheel reports as separate ticks.
    Wheel,
}

impl ScrollInput {
    /// How long the input may pause before the swipe counts as ended.
    pub fn idle_threshold(self) -> Duration {
        match self {
            Self::Gesture => Duration::from_millis(50),
            Self::Wheel => Duration::from_millis(150),
        }
    }
}

#[derive(Component, Clone, Debug, Default, Deref, DerefMut)]
pub struct LayoutPosition(pub Origin);

/// Where the layout last placed a tiled window on screen: its slot plus the
/// strip offset, after an offscreen window is parked as an edge sliver.
/// Unlike [`Position`], a move the user makes does not change it, so with
/// [`Bounds`] it still says where the window was when a drag began.
#[derive(Component, Clone, Copy, Debug, Deref, DerefMut)]
pub struct PresentedOrigin(pub Origin);

#[derive(Component, Clone, Debug, Deref, DerefMut)]
pub struct Position(pub Origin);

#[derive(Component, Clone, Debug, Deref, DerefMut)]
pub struct Bounds(pub Size);

/// The width a tiled window was given, as a share of its display's padded
/// viewport. A command, a rule or a resize by hand sets it. A size read back
/// from the app doesn't, so an app's least width on a narrow display isn't
/// carried to the next one.
#[derive(Component, Clone, Debug, Deref, DerefMut)]
pub struct WidthRatio(pub f64);

/// The macOS frame, without Paneru's padding, that a window had before the
/// engine managed it. Exit cleanup returns the window there. Only windows in
/// [`LaunchWindows`] get one, so a window opened later keeps its place.
#[derive(Component, Clone, Copy, Debug)]
pub struct PreLaunchFrame(pub bevy::math::IRect);

/// The windows that existed when the engine started. A window in this set is
/// recorded the first time the engine sees it, which is before any layout can
/// move it, however late a slow scan discovers it.
#[derive(Resource, Clone, Debug, Default)]
pub struct LaunchWindows {
    pub windows: HashSet<WinID>,
    /// Those that closed since. An app can open a window again with the same ID.
    pub closed: HashSet<WinID>,
}

impl LaunchWindows {
    /// Whether window `id` is open since before the engine started.
    pub fn is_open_since_launch(&self, id: WinID) -> bool {
        self.windows.contains(&id) && !self.closed.contains(&id)
    }
}

/// The smallest height a window has accepted, learned when it refused a
/// smaller one. Stack layout never gives it less.
#[derive(Component, Clone, Copy, Debug)]
pub struct MinimumHeight(pub i32);

/// The height of a window that cannot be resized, learned when it refused a
/// taller one. Stack layout gives the rest of the column to the others.
#[derive(Component, Clone, Copy, Debug)]
pub struct MaximumHeight(pub i32);

/// The narrowest and widest widths a window has accepted, each learned when
/// it refused a width past it. A column reserves the widest minimum among its
/// members, and a member that cannot grow keeps its own width at the column's
/// left edge, leaving the rest of the column empty.
#[derive(Component, Clone, Copy, Debug, Default)]
pub struct WidthLimits {
    pub min: Option<i32>,
    pub max: Option<i32>,
}

/// Marks a tiled window whose width was explicitly set wider than its
/// display's tiling area (for example via `SetWidth(2.0)` or a width preset
/// above `1.0`). Layout keeps such columns unclamped to the viewport width
/// until a `<= 1.0` width command, display transfer, or unmanage clears it.
///
/// Mutate only through [`SpawnCommandsExt::set_oversized_width`] so width
/// intent and the marker cannot drift out of sync.
#[derive(Component, Clone, Copy, Debug, PartialEq, Eq)]
pub struct OversizedWidth(());

/// The stacked windows that took part in a height step with this window, the
/// window that stepped or one it took height from or gave height to, each with
/// the height it received, negative when it gave. A part of the step this
/// window refuses goes back to them, so the rest of the stack keeps its
/// heights. Dropped when the window's size check ends.
#[derive(Component, Clone, Debug, Default)]
pub struct StepPartners(pub Vec<(Entity, i32)>);

/// How far a window's top bar (title bar, toolbar, or navigation bar) reaches
/// below its top edge, as last measured. Measured the first time an
/// overlapping stack needs it, and again when the window loses focus or
/// resizes, because a top bar can change then, such as when a browser shows
/// its bookmarks bar. A window with no measurable top bar keeps
/// [`layout::FALLBACK_TOP_BAR_HEIGHT`].
#[derive(Component, Clone, Copy, Debug, PartialEq, Eq)]
pub struct TopBarHeight(pub i32);

/// A top bar Accessibility could not read, such as while its app was busy.
/// The window keeps its last [`TopBarHeight`], or the fallback height if it
/// has none, until the timer finishes and the top bar is read again. Each
/// failure doubles the wait, up to a limit.
#[derive(Component, Debug)]
pub struct TopBarRetry(pub bevy::time::Timer);

/// Marks a window entity that is currently on a native macOS fullscreen space.
/// The window has been removed from its tiled position in the strip.
/// `order` gives the sequence in which windows went fullscreen (0, 1, 2, …)
/// so they can be navigated left-to-right in that order after the tiled strip.
#[derive(Clone, Component, Debug)]
pub struct NativeFullscreenMarker {
    /// Unknown when the window was in full screen before the engine started, and
    /// gone once the window has returned or closed.
    pub origin: Option<FullscreenOrigin>,
}

/// Where a window was before it went into full screen.
#[derive(Clone, Debug)]
pub struct FullscreenOrigin {
    pub layout_strip: Entity,
    pub workspace_id: WorkspaceId,
    /// The column among those of the strip and the other windows of it that are
    /// in full screen.
    pub index: usize,
}

/// Enum component indicating the unmanaged state of a window.
#[derive(Component, Debug)]
pub enum Unmanaged {
    /// The window is floating and not part of the tiling layout.
    Floating,
    /// The window is minimized.
    Minimized,
    /// The window is hidden.
    Hidden,
}

/// Marks a minimized window that floated before, so restoring it floats it
/// again instead of tiling it.
#[derive(Component, Debug)]
pub struct FloatsWhenRestored;

/// Marks a floating window that was not on screen when it opened. macOS opens
/// one that never is, to show the input language, each time the keyboard goes
/// to Finder.
#[derive(Component, Debug)]
pub struct OpenedOffScreen;

/// Attached to a window whose `Event::WindowDestroyed` was deferred while the
/// screen was locked or displays were unsettled. Once unlocked and settled,
/// `verify_pending_destroys` checks liveness with a bounded attempt budget so
/// floating, minimized/hidden, and native-tabbed windows that genuinely closed
/// during the transition are still reaped without continuous AX polling.
#[derive(Component, Debug)]
pub struct PendingDestroyCheck {
    remaining_checks: u8,
}

impl PendingDestroyCheck {
    const MAX_CHECKS: u8 = 3;

    #[must_use]
    pub const fn new() -> Self {
        Self {
            remaining_checks: Self::MAX_CHECKS,
        }
    }

    /// Consumes one post-settle liveness check and returns `true` when the
    /// budget is exhausted and the marker should be removed.
    pub fn consume_attempt(&mut self) -> bool {
        self.remaining_checks = self.remaining_checks.saturating_sub(1);
        self.remaining_checks == 0
    }
}

impl Default for PendingDestroyCheck {
    fn default() -> Self {
        Self::new()
    }
}

/// Marks a minimized window that an explicit `FocusId` command asked to
/// unminimize, so `WindowDeminimized` focuses and reveals it once macOS
/// restores it. Always paired with a bounded [`Timeout`].
#[derive(Component, Debug)]
pub struct FocusOnDeminimize;

/// Marks a window that its app opened while hidden, after the engine
/// started. It gets the new-window width when it first joins a strip, once
/// the app shows. (miri#305)
#[derive(Component, Debug)]
pub struct OpenedHidden;

/// Marks a new window that opened in the startup grace period before its
/// title arrived, while a saved window of its app has a title. A later
/// restore pass may still match it by that title and give it its saved
/// width, so it gets the new-window width only when the grace period ends
/// without a match, and only if its width is still `width`, the width it
/// had when it started to wait. (miri#305)
#[derive(Component, Debug)]
pub struct AwaitsTitleMatch {
    pub width: i32,
}

/// The strip slot a window left when it stopped being managed, so managing it
/// again returns it there.
#[derive(Clone, Component, Copy, Debug)]
pub struct PreviousManagedStrip {
    pub workspace_id: WorkspaceId,
    pub virtual_index: u32,
    pub index: usize,
    pub rejoin: Rejoin,
}

impl PreviousManagedStrip {
    /// Whether `strip` is the one the window left.
    pub fn left(&self, strip: &LayoutStrip) -> bool {
        strip.id() == self.workspace_id && strip.virtual_index == self.virtual_index
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Rejoin {
    /// A restored minimized window returns to its row, even off screen.
    AnyRow,
    /// A floating window is tiled where the user is looking, so it returns to
    /// its slot only while its row is on screen.
    VisibleRow,
}

/// Wrapper component for a `ProcessApi` trait object, enabling dynamic dispatch for process-related operations within Bevy.
#[derive(Component, Deref, DerefMut)]
pub struct BProcess(pub Box<dyn ProcessApi>);

/// Component to manage a timeout, often used for delaying actions or retries.
#[derive(Component)]
pub struct Timeout {
    /// The Bevy timer instance.
    pub timer: Timer,
    /// An optional system to execute on timeout.
    pub system_id: Option<SystemId>,
    /// Optional custom expiry action. When `None`, the owning entity is
    /// despawned on timeout; when `Some`, the callback runs on the entity
    /// (e.g. removing temporary marker components without despawning the entity).
    pub on_expire: Option<fn(&mut EntityCommands)>,
}

impl Timeout {
    /// Creates a new `Timeout` with a specified duration and an optional message.
    /// The timer is set to run once.
    ///
    /// # Arguments
    ///
    /// * `duration` - The `Duration` for the timeout.
    /// * `message` - An `Option<String>` containing a message to associate with the timeout.
    ///
    /// # Returns
    ///
    /// A new `Timeout` instance.
    pub fn new(duration: Duration, message: Option<String>, commands: &mut Commands) -> Self {
        let timer = Timer::new(duration, bevy::time::TimerMode::Once);
        let system_id = message.map(|message| {
            commands.register_system(move || {
                tracing::debug!("{message}");
            })
        });
        Self {
            timer,
            system_id,
            on_expire: None,
        }
    }

    /// Creates a timeout attached to an existing entity that removes `Timeout`
    /// and `C` when the timer expires instead of despawning the entity.
    #[must_use]
    pub fn for_component<C: Component>(duration: Duration) -> Self {
        let timer = Timer::new(duration, bevy::time::TimerMode::Once);
        Self {
            timer,
            system_id: None,
            on_expire: Some(|entity_commands| {
                entity_commands.try_remove::<(Self, C)>();
            }),
        }
    }
}

/// Component used as a retry mechanism for stray focus events that arrive before the target window is fully created.
#[derive(Component)]
pub struct StrayFocusEvent(pub WinID);

/// Asks the application `app` which window it focused, after it came to the
/// front, and waits for its answer. The answer focuses that window. A failed
/// answer (e.g. transient `kAXErrorCannotComplete` while the app switches)
/// is asked again until the entity's [`Timeout`] ends, if `retry`, and
/// otherwise starts such a retry. `no_window` tells that the app did answer, and
/// that it has no focused window, as Finder on an empty desktop.
#[derive(Component)]
pub struct FrontSwitchQuestion {
    pub app: Entity,
    pub answer: Option<Answer<Result<WinID>>>,
    pub retry: bool,
    pub no_window: bool,
}

/// Asks `app` which window it currently considers focused, after a
/// `WindowFocused` notification for `window_id` arrived from an app that did
/// not answer within the brief same-frame wait. Once the answer arrives,
/// `window_focused_trigger` applies the focus (including native-tab and
/// floating-dialog redirection, or dropping stale events).
#[derive(Component)]
pub struct WindowFocusQuestion {
    pub window_id: WinID,
    pub app: Entity,
    pub answer: Answer<Result<WinID>>,
    pub suppressed_visit: Option<Entity>,
}

/// Attached to a window after a keyboard focus request to verify whether the
/// application accepted or rejected focus once the settle [`Timeout`] completes.
/// `asked_again` is set once the request has been repeated for an application
/// that had not answered the first one.
#[derive(Component, Default)]
pub struct VerifyFocus {
    pub asked_again: bool,
    /// Whether this focus check was armed by a swipe-paging gesture (so paging
    /// boundary resets cancel only page-origin checks, never cross-Space or
    /// cross-display shortcut retries).
    pub page: bool,
    /// The app's answer to which window it focused, asked once the settle
    /// [`Timeout`] completed. A busy app can take the whole Accessibility
    /// timeout to answer, so the engine does not wait for it.
    pub answer: Option<Answer<Result<WinID>>>,
    /// How many times the settle [`Timeout`] was extended for the answer.
    pub answer_waits: u8,
}

/// Waits for a replacement AX handle without discarding the window entity.
/// Uses its own timer because the window's `Timeout` can verify focus.
#[derive(Component)]
pub struct AwaitingHandle(pub Timer);

/// Marks a window that `confirm_space_departures` found gone after a Space
/// notification, so `window_destroyed_trigger` closes it from that same
/// notification without another AX read or a second destroy event.
#[derive(Component)]
pub struct DepartureConfirmed;

/// Reads a new window's level again each frame until the timer ends.
/// Chrome shows its Picture-in-Picture window at the normal level and raises
/// it a few tens of milliseconds later.
#[derive(Component)]
pub struct AboveOrdinaryCheck {
    pub timer: Timer,
    /// The frame the window opened with, when the engine tiled it without
    /// waiting for the check. `None` while the window waits for the check to
    /// tile.
    pub tiled_from: Option<bevy::math::IRect>,
}

#[derive(Component)]
pub struct BruteforceWindows(Task<Vec<Window>>);

/// A launched process or startup application whose app did not answer
/// Accessibility in time when the engine registered its observers or listed
/// its windows. Until the app answers a probe on a worker thread, the main
/// loop makes no observer registration, window listing, or unresolved-window
/// discovery AX calls to it. Then the process gets a fresh launch watch, or
/// the application retries observer registration and lists its windows.
#[derive(Component)]
pub struct AwaitingAccessibility {
    /// How many times the app answered a probe and then was still too busy
    /// to observe or list windows.
    misses: u32,
    phase: AccessibilityProbe,
}

pub enum AccessibilityProbe {
    Resting(Timer),
    Probing(Task<bool>),
    Answered,
}

impl AwaitingAccessibility {
    pub fn probe_now() -> Self {
        Self {
            misses: 0,
            phase: AccessibilityProbe::Resting(Timer::new(
                Duration::ZERO,
                bevy::time::TimerMode::Once,
            )),
        }
    }

    pub(crate) fn is_answered(&self) -> bool {
        matches!(self.phase, AccessibilityProbe::Answered)
    }

    /// Rests longer after each miss, up to 30 s, so an app that is free only
    /// briefly between long blocks cannot keep blocking the main loop.
    pub fn missed(&mut self) {
        self.misses += 1;
        let rest = Duration::from_secs(1 << (self.misses - 1).min(5)).min(Duration::from_secs(30));
        self.phase = AccessibilityProbe::Resting(Timer::new(rest, bevy::time::TimerMode::Once));
    }
}

#[derive(Clone, Component, Copy, Debug, PartialEq, Eq)]
pub enum DockPosition {
    Bottom(i32),
    Left(i32),
    Right(i32),
    Hidden,
}

impl DockPosition {
    /// The most, in points, that two readings of a Dock on the same side may
    /// differ and still agree.
    /// Readings of the Dock's frame were within 1 point of macOS's work area
    /// whenever macOS had published the change.
    const AGREEMENT: i32 = 8;

    /// The Dock position to use, from the one macOS's work area `reported`
    /// and the one the Dock's own frame `measured`. macOS's reading is exact
    /// while the two agree. When they plainly disagree, macOS has not
    /// published a Dock change yet, or never will, so the Dock's frame wins.
    pub fn settle(reported: Option<Self>, measured: Option<Self>) -> Option<Self> {
        match (reported, measured) {
            (Some(reported), Some(measured)) if reported.agrees_with(measured) => Some(reported),
            (reported, measured) => measured.or(reported),
        }
    }

    fn agrees_with(self, other: Self) -> bool {
        match (self, other) {
            (Self::Bottom(a), Self::Bottom(b))
            | (Self::Left(a), Self::Left(b))
            | (Self::Right(a), Self::Right(b)) => (a - b).abs() <= Self::AGREEMENT,
            (Self::Hidden, Self::Hidden) => true,
            _ => false,
        }
    }
}

/// Where a run of width changes keeps a column: flush against a display edge it
/// started on, or around the center it started at.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WidthAnchor {
    Left,
    Right,
    Center(i32),
}

/// The anchor of the current run of width changes on a column. Focus changes,
/// non-width placement commands, and swipe or scroll gestures end the run.
/// App size corrections and animation do not (miri#39).
#[derive(Component)]
pub struct WidthRun {
    pub anchor: WidthAnchor,
}

/// A window, or a strip, that a width command just moved. It eases to the
/// new layout on the short [`ease::Curve::EaseOut`] instead of the spring, so
/// a resize answers the key at once and lands in about 100 ms: a slower
/// resize gives each app's late frames time to overlap their neighbours.
/// Pacing still holds a window beside a slower one until that one shows its
/// move. Removed once the entity has neither a move nor a resize left.
#[derive(Component)]
pub struct ResizeMotion;

/// A window whose next frame lands under a picture cover, which hides how it
/// gets there. Its write moves it before it sizes it, so its app lays it out
/// once. Removed once the frame is written.
#[derive(Component)]
pub(crate) struct PlacedUnderCover;

/// A width command's finite request for native readback and anchored placement.
#[derive(Component)]
pub struct PendingWidthSettlement {
    requested_width: i32,
    strip: Entity,
    viewport: bevy::math::IRect,
    expires: Duration,
    expected_strip_x: Option<i32>,
    phase: WidthSettlementPhase,
}

enum WidthSettlementPhase {
    InitialReadback,
    Grace {
        deadline: Duration,
        reads_remaining: u8,
    },
    Reconciled,
}

impl PendingWidthSettlement {
    pub(crate) fn new(
        requested_width: i32,
        strip: Entity,
        viewport: bevy::math::IRect,
        now: Duration,
    ) -> Self {
        Self {
            requested_width,
            strip,
            viewport,
            expires: now + Duration::from_secs(10),
            expected_strip_x: None,
            phase: WidthSettlementPhase::InitialReadback,
        }
    }
}

/// Asks `window_resize_verifier` to read back a window's native size once no
/// geometry animation, layout change, or handle recovery is pending for it.
/// Transient read failures are retried for at most three attempts.
#[derive(Component)]
pub struct VerifyWindowSize {
    remaining: u8,
    /// When a readback first showed the window taller than asked for, or of
    /// another width.
    mismatched_since: Option<Duration>,
    /// How far the check has got in releasing a window that kept a taller
    /// height, before that height counts as its minimum.
    release: Release,
    /// Whether the asked width was already retried once at the window's
    /// accepted height after a combined height-and-width refusal.
    retried_width: bool,
}

/// macOS ignores a small shrink that leaves a window's bottom edge near the
/// bottom of the screen, but takes a larger one and then lets the window grow
/// into that zone. A window that kept a taller height is first lowered, then
/// grown back to the asked height, and only a height it keeps after that is
/// its minimum. Each step waits until its write has landed, then until the
/// window shows it, for at most `LATE_RESIZE_GRACE`, since an app can apply
/// a size late.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Release {
    #[default]
    Untried,
    /// Asked for a lower height, landed since the time given, if it has.
    Lowering(Option<Duration>),
    /// Asked for the height back, landed since the time given, if it has.
    Regrowing(Option<Duration>),
    Done,
}

impl Default for VerifyWindowSize {
    fn default() -> Self {
        Self {
            remaining: 3,
            mismatched_since: None,
            release: Release::Untried,
            retried_width: false,
        }
    }
}

#[derive(Component)]
pub struct VerifyWindowPosition {
    remaining: u8,
    /// Frames to let pass before the first check.
    wait: u8,
}

impl Default for VerifyWindowPosition {
    fn default() -> Self {
        Self {
            remaining: 3,
            wait: 0,
        }
    }
}

impl VerifyWindowPosition {
    /// For a window its strip has just finished carrying: the layout writes
    /// the window's last position on the next frame, so that is checked.
    pub fn after_slide() -> Self {
        Self {
            wait: 1,
            ..Self::default()
        }
    }

    /// Whether it is still to wait, counting the frame.
    pub fn waiting(&mut self) -> bool {
        let waiting = self.wait > 0;
        self.wait = self.wait.saturating_sub(1);
        waiting
    }

    pub fn tick(&mut self) -> bool {
        self.remaining = self.remaining.saturating_sub(1);
        self.remaining == 0
    }
}

/// Marker attached to windows after a display change so [`focus::fix_window_size_on_focus`]
/// re-reads their OS frame once when focused instead of polling AX on every focus change.
#[derive(Component)]
pub struct RefreshWindowSizeOnFocus;

#[derive(Deref, DerefMut, Resource)]
pub struct LowPowerMode(pub bool);

#[derive(Resource)]
pub struct SystemTheme {
    pub is_dark: bool,
}

/// Resource to control whether window reshuffling should be skipped.
#[derive(Resource)]
pub struct SkipReshuffle(pub bool);

/// Component marking a deferred reshuffle while the mouse button is held down.
/// Spawned with a `Timeout` so it auto-despawns if the mouse-up event is lost.
#[derive(Component)]
pub struct MouseHeldMarker(pub Entity);

/// Marks a window whose mouse-down was released outside its shown bounds (such
/// as dragging content into a neighbor). Suppresses a trailing macOS
/// focus-on-mouse-up reshuffle for that window until its short timeout expires.
#[derive(Component)]
pub struct DragReleasedOutsideMarker(pub Entity);

/// Resource indicating whether Mission Control is currently active.
#[derive(Resource)]
pub struct MissionControlActive(pub bool);

/// Resource holding the `WinID` of a window that should gain focus when focus-follows-mouse is enabled.
#[derive(Resource)]
pub struct FocusFollowsMouse(pub Option<WinID>);

#[derive(Resource)]
pub struct Initializing;

/// Bevy event trigger for spawning new windows.
#[derive(BevyEvent)]
pub struct SpawnWindowTrigger(pub Vec<Window>);

/// Reads AppKit/SkyLight/Config properties (menu bar height, notch, name,
/// Dock position) for display `.0`. When `.1` is `true` (standalone refreshes
/// such as `ScreenParametersChanged` or `MenuBarHiddenChanged`), a change in
/// `Display::bounds()` records [`ViewportMoved`] so strips shift immediately.
/// Startup and reconcile callers pass `false` because they sync or rebase
/// every strip against the updated `Display::bounds()` directly.
#[derive(BevyEvent)]
pub struct ReadDisplayProperties(pub Entity, pub(crate) bool);

/// Records where the Dock sits on a display, and lays out that display's
/// strips again when it moved, so tiled and maximized windows fit the new
/// usable area.
#[derive(BevyEvent)]
pub struct SetDock {
    pub display: Entity,
    pub dock: DockPosition,
}

/// Marks a display whose usable area changed after its strips were laid
/// out, such as when its Dock moved. The value is how far the area's corner
/// moved. The layout moves the display's strips with it and removes the mark.
#[derive(Component, Debug)]
pub struct ViewportMoved(pub bevy::math::IVec2);

#[derive(BevyEvent)]
pub struct SendMessageTrigger(pub Event);

#[derive(BevyEvent)]
pub struct RestoreWindowState;

#[derive(BevyEvent)]
pub struct RaiseWindow {
    pub entity: Entity,
    pub with_strip: bool,
}

pub trait SpawnCommandsExt {
    fn reposition_entity(&mut self, entity: Entity, origin: Origin);

    fn resize_entity(&mut self, entity: Entity, size: Size);

    /// Records the width `entity` was given. See [`WidthRatio`].
    fn set_width_share(&mut self, entity: Entity, share: f64);

    /// Sets or clears [`OversizedWidth`] on `entity` so explicit width intent
    /// and the marker stay synchronized through one helper.
    fn set_oversized_width(&mut self, entity: Entity, oversized: bool);

    fn reshuffle_around(&mut self, entity: Entity);

    fn refit_after_removal(&mut self, entity: Entity);

    fn place_after_arrival(&mut self, entity: Entity, destination: Entity, at_crossed_edge: bool);

    fn ensure_visible(&mut self, entity: Entity);

    /// Like [`SpawnCommandsExt::ensure_visible`], but `snap` controls whether
    /// `ensure_visible_in_strip`'s correction is animated or assigned
    /// directly. Only `show_active_workspace` needs this — everyone else
    /// wants the correction to keep animating.
    fn ensure_visible_snap(&mut self, entity: Entity, snap: bool);

    fn focus_entity(&mut self, entity: Entity, raise: bool);

    /// Like [`SpawnCommandsExt::focus_entity`], for a focus change that a Miri
    /// command asked for. With `mouse_follows_focus`, the pointer follows it.
    fn focus_entity_for_command(&mut self, entity: Entity, raise: bool);

    fn flash_message(&mut self, message: String, duration: f32);

    // Spawns a layout strip in a single place, to properly insert all components.
    fn spawn_layout_strip(
        &mut self,
        layout_strip: LayoutStrip,
        origin: Origin,
        display_entity: Entity,
        active: bool,
    ) -> EntityCommands<'_>;

    // Spawns a parked layout strip without inserting SelectedVirtualMarker.
    fn spawn_parked_strip(
        &mut self,
        layout_strip: LayoutStrip,
        origin: Origin,
        display_entity: Entity,
    ) -> EntityCommands<'_>;
}

impl SpawnCommandsExt for Commands<'_, '_> {
    #[instrument(level = Level::TRACE, skip(self))]
    fn reposition_entity(&mut self, entity: Entity, origin: Origin) {
        if let Ok(mut entity_commands) = self.get_entity(entity) {
            entity_commands.try_insert(RepositionMarker(origin));
        }
    }

    #[instrument(level = Level::TRACE, skip(self))]
    fn resize_entity(&mut self, entity: Entity, size: Size) {
        if size.x <= 0 || size.y <= 0 {
            return;
        }
        if let Ok(mut entity_commands) = self.get_entity(entity) {
            entity_commands.try_insert((ResizeMarker(size), VerifyWindowSize::default()));
        }
    }

    #[instrument(level = Level::TRACE, skip(self))]
    fn set_width_share(&mut self, entity: Entity, share: f64) {
        if !share.is_finite() || share <= 0.0 {
            return;
        }
        if let Ok(mut entity_commands) = self.get_entity(entity) {
            entity_commands.try_insert(WidthRatio(share));
        }
    }

    #[instrument(level = Level::TRACE, skip(self))]
    fn set_oversized_width(&mut self, entity: Entity, oversized: bool) {
        if let Ok(mut entity_commands) = self.get_entity(entity) {
            if oversized {
                entity_commands.try_insert(OversizedWidth(()));
            } else {
                entity_commands.try_remove::<OversizedWidth>();
            }
        }
    }

    #[instrument(level = Level::TRACE, skip(self))]
    fn reshuffle_around(&mut self, entity: Entity) {
        if let Ok(mut entity_commands) = self.get_entity(entity) {
            entity_commands.try_insert(ReshuffleAroundMarker);
        }
    }

    #[instrument(level = Level::TRACE, skip(self))]
    fn refit_after_removal(&mut self, entity: Entity) {
        if let Ok(mut entity_commands) = self.get_entity(entity) {
            entity_commands.try_insert((ReshuffleAroundMarker, RefitAfterRemoval));
        }
    }

    #[instrument(level = Level::TRACE, skip(self))]
    fn place_after_arrival(&mut self, entity: Entity, destination: Entity, at_crossed_edge: bool) {
        if let Ok(mut entity_commands) = self.get_entity(entity) {
            entity_commands.try_insert((
                ReshuffleAroundMarker,
                PlaceAfterArrival {
                    destination,
                    at_crossed_edge,
                },
            ));
        }
    }

    #[instrument(level = Level::TRACE, skip(self))]
    fn ensure_visible(&mut self, entity: Entity) {
        self.ensure_visible_snap(entity, false);
    }

    #[instrument(level = Level::TRACE, skip(self))]
    fn ensure_visible_snap(&mut self, entity: Entity, snap: bool) {
        if let Ok(mut entity_commands) = self.get_entity(entity) {
            entity_commands.try_insert(EnsureVisibleMarker { snap });
        }
    }

    #[instrument(level = Level::TRACE, skip(self))]
    fn focus_entity(&mut self, entity: Entity, raise: bool) {
        if self.get_entity(entity).is_ok() {
            // Trigger `FocusWindow` before inserting `FocusedMarker` so
            // `focus_window_trigger` still sees the previously focused window
            // via `windows.focused()` when calling `focus_without_raise`.
            self.trigger(focus::FocusWindow { entity, raise });
            if let Ok(mut entity_commands) = self.get_entity(entity) {
                entity_commands.try_insert(FocusedMarker);
            }
        }
    }

    #[instrument(level = Level::TRACE, skip(self))]
    fn focus_entity_for_command(&mut self, entity: Entity, raise: bool) {
        if let Ok(mut entity_commands) = self.get_entity(entity) {
            entity_commands.try_insert(PointerFollowsFocus);
        }
        self.focus_entity(entity, raise);
    }

    #[instrument(level = Level::TRACE, skip(self))]
    fn flash_message(&mut self, message: String, duration: f32) {
        let timeout = Timeout::new(Duration::from_secs_f32(duration), None, self);
        self.spawn((timeout, FlashMessage(message)));
    }

    #[instrument(level = Level::TRACE, skip(self))]
    fn spawn_layout_strip(
        &mut self,
        layout_strip: LayoutStrip,
        origin: Origin,
        display_entity: Entity,
        active: bool,
    ) -> EntityCommands<'_> {
        let is_default_virtual = layout_strip.virtual_index == 0;
        let mut spawned = self.spawn((layout_strip, Position(origin), ChildOf(display_entity)));
        if active {
            spawned.insert(ActiveWorkspaceMarker);
        } else if is_default_virtual {
            spawned.insert(SelectedVirtualMarker);
        }
        spawned
    }

    #[instrument(level = Level::TRACE, skip(self))]
    fn spawn_parked_strip(
        &mut self,
        layout_strip: LayoutStrip,
        origin: Origin,
        display_entity: Entity,
    ) -> EntityCommands<'_> {
        self.spawn((layout_strip, Position(origin), ChildOf(display_entity)))
    }
}

/// Rebuilds the config watcher around `changed`, then re-registers every other
/// config file. Editors that save atomically (write-new-then-rename) break the
/// original watch, and since the TOML and Lua script share one watcher,
/// rebuilding it for just the changed file would otherwise silently stop the
/// other one from hot-reloading.
pub(crate) fn rewatch_configs(
    window_manager: &WindowManager,
    changed: &std::path::Path,
) -> Option<Box<dyn notify::Watcher>> {
    let mut watcher = window_manager
        .setup_config_watcher(changed)
        .inspect_err(|err| error!("watching the config '{}': {err}", changed.display()))
        .ok()?;

    let others = [
        CONFIGURATION_FILE.clone(),
        #[cfg(feature = "lua")]
        crate::config::discover_lua_file(),
    ];
    for other in others.into_iter().flatten() {
        if other == changed {
            continue;
        }
        if let Err(err) = watcher.watch(&other, notify::RecursiveMode::NonRecursive) {
            warn!("re-watching config '{}': {err}", other.display());
        }
    }
    Some(watcher)
}

/// Runs the Bevy schedule loop with each tick wrapped in an Objective-C
/// `NSAutoreleasePool`.
///
/// `MinimalPlugins`'s default `ScheduleRunnerPlugin` runs `app.update()` in a
/// bare Rust loop with no pool. While `pump_cocoa_event_loop` wraps
/// `nextEventMatchingMask` in its own pool, every Bevy system in `Startup`,
/// `PreUpdate` (after the pump), `Update`, and `PostUpdate` (`OverlayManager`,
/// `FlashMessageManager`, `MenuBarManager`, `NSScreen`, `NSWorkspace`,
/// `CoreAnimation` `CATransaction`s) runs outside that pool and would otherwise
/// push autoreleased objects into the root pool for the lifetime of the daemon.
/// Resolves the process exit status after a tick. When `WindowConflictGuard`
/// latched during the tick, conflict exit (`78`) governs even if an earlier
/// message (such as permission revocation `77` or `AppExit::Success`) was
/// queued first in the same frame, matching conflict cleanup.
fn resolve_app_exit(app: &BevyApp) -> Option<bevy::app::AppExit> {
    let exit = app.should_exit()?;
    if app
        .world()
        .get_resource::<conflict::WindowConflictGuard>()
        .is_some_and(conflict::WindowConflictGuard::is_tripped)
    {
        return Some(bevy::app::AppExit::from_code(
            crate::manager::WINDOW_CONFLICT_EXIT_CODE,
        ));
    }
    Some(exit)
}

fn autorelease_runner(mut app: BevyApp) -> bevy::app::AppExit {
    if app.plugins_state() != bevy::app::PluginsState::Cleaned {
        while app.plugins_state() == bevy::app::PluginsState::Adding {
            bevy::tasks::tick_global_task_pools_on_main_thread();
        }
        objc2::rc::autoreleasepool(|_| {
            app.finish();
            app.cleanup();
        });
    }

    loop {
        objc2::rc::autoreleasepool(|_| {
            app.update();
        });
        if let Some(exit) = resolve_app_exit(&app) {
            return exit;
        }
    }
}

/// Run every active frame schedule inline rather than fanning systems out across
/// the task pool: the task-pool handoff measured ~45% of main-thread time against
/// ~16% actually spent on accessibility calls, dropping to ~10% once inlined.
/// The expensive systems here all take `&mut Window` and are already mutually
/// exclusive, so the fan-out bought little; genuine parallelism (`par_iter_mut`)
/// still goes through `ComputeTaskPool` directly.
///
/// Also drops `RunFixedMainLoop` and `SpawnScene` from `MainScheduleOrder`:
/// Paneru registers no fixed-timestep or scene systems, and leaving
/// `RunFixedMainLoop` enabled caused Bevy's 64 Hz `run_fixed_main_schedule` to
/// catch up 32+ empty multi-threaded fixed ticks on every 500 ms idle wakeup.
/// Because `TimePlugin` sets `MessageRegistry.should_update` to `Waiting` and
/// expects `FixedPostUpdate`'s `signal_message_update_system` to flip it back
/// to `Ready`, we switch `should_update` to `Always` so `message_update_system`
/// in `First` still rotates double-buffered message queues every frame.
///
/// The tests run their apps through this too, so they match production.
pub(crate) fn run_frame_schedules_inline(app: &mut BevyApp) {
    if let Some(mut order) = app.world_mut().get_resource_mut::<MainScheduleOrder>() {
        order
            .labels
            .retain(|label| *label != RunFixedMainLoop.intern() && *label != SpawnScene.intern());
    }
    app.world_mut().init_resource::<MessageRegistry>();
    app.world_mut()
        .resource_mut::<MessageRegistry>()
        .should_update = ShouldUpdateMessages::Always;
    for label in [
        Startup.intern(),
        First.intern(),
        PreUpdate.intern(),
        Update.intern(),
        PostUpdate.intern(),
        Last.intern(),
    ] {
        app.edit_schedule(label, |schedule| {
            schedule.set_executor(SingleThreadedExecutor::new());
        });
    }
}

fn setup_watchers(
    window_manager: &dyn WindowManagerApi,
) -> Result<(Box<dyn notify::Watcher>, Option<std::path::PathBuf>)> {
    // Discover (or create) the Lua init script first: whether it exists decides
    // whether the TOML path runs at all, so it has to be settled before
    // `CONFIGURATION_FILE` is first read.
    #[cfg(feature = "lua")]
    let lua_path = crate::config::ensure_lua_file()
        .inspect_err(|err| warn!("preparing Lua script: {err}"))
        .ok()
        .flatten();
    #[cfg(not(feature = "lua"))]
    let lua_path: Option<std::path::PathBuf> = None;

    // With an init.lua there is no TOML at all, so watch whichever config files
    // actually exist. Both feed the same `ConfigRefresh` event.
    let toml_path = CONFIGURATION_FILE.as_deref();
    let primary = toml_path.or(lua_path.as_deref()).ok_or_else(|| {
        crate::errors::Error::InvalidConfig("no configuration file to watch".to_string())
    })?;

    let watcher = window_manager.setup_config_watcher(primary)?;

    #[cfg(feature = "lua")]
    let watcher = {
        let mut watcher = watcher;
        if let Some(path) = &lua_path
            && path.as_path() != primary
            && let Err(err) = watcher.watch(path, notify::RecursiveMode::NonRecursive)
        {
            warn!("watching Lua script '{}': {err}", path.display());
        }
        watcher
    };

    Ok((watcher, lua_path))
}

fn install_platform_resources(
    app: &mut BevyApp,
    sender: EventSender,
    receiver: Receiver<Event>,
) -> Result<(Config, objc2::MainThreadMarker, EventSender)> {
    let menu_events = sender.clone();
    let slice_events = sender.clone();
    let cover_events = sender.clone();
    let overview_events = sender.clone();
    let mut platform_callbacks = PlatformCallbacks::new(sender);
    let config = platform_callbacks.setup_handlers()?;
    let mtm = platform_callbacks.main_thread_marker;
    let overlay_manager = OverlayManager::new(mtm);
    let flash_message_manager = FlashMessageManager::new(mtm);
    app.insert_non_send(platform_callbacks)
        .insert_non_send(overlay_manager)
        .insert_non_send(flash_message_manager)
        .insert_non_send(drag::DragOverlayHandle(Box::new(DragOverlay::new(mtm))))
        .insert_non_send(slice_photos::SliceScreenHandle(Box::new(
            crate::slice_screen::SliceScreenOS::new(mtm, slice_events),
        )))
        .insert_non_send(strip_cover::CoverScreenHandle(Box::new(
            crate::cover_screen::CoverScreenOS::new(mtm, cover_events),
        )))
        .insert_non_send(overview::OverviewScreenHandle(Box::new(
            crate::overview_screen::OverviewScreenOS::new(mtm, overview_events),
        )))
        .insert_non_send(receiver);
    Ok((config, mtm, menu_events))
}

fn install_persisted_state(app: &mut BevyApp) {
    // `CONFIGURATION_FILE` is `None` exactly when an `init.lua` took the TOML
    // file out of play, so copied rules have to be written in Lua instead.
    app.insert_resource(if CONFIGURATION_FILE.is_none() {
        SnippetDialect::Lua
    } else {
        SnippetDialect::Toml
    });

    let state_file = state::StateFile(PaneruState::default_state_file_path());
    if let Some(previous_state) = PaneruState::load_from_file(&state_file.0) {
        app.insert_resource(previous_state);
    }
    app.insert_resource(state_file);

    // Overwrites the empty store `register_commands` put there, which is what
    // the mock harness keeps: only the real app reads the user's file.
    #[cfg(feature = "lua")]
    app.insert_resource(script_state::ScriptStateStore::load());
    app.insert_resource(tile_overrides::TileOverrides::load());

    // Do not insert this in mocks.
    app.insert_resource(LowPowerMode(false));
}

pub fn setup_bevy_app(sender: EventSender, receiver: Receiver<Event>) -> Result<BevyApp> {
    crate::manager::app::bound_ax_messaging_timeout()?;

    let window_manager: Box<dyn WindowManagerApi> = Box::new(WindowManagerOS::new(sender.clone()));
    let (watcher, lua_path) = setup_watchers(&*window_manager)?;

    let launch_windows = LaunchWindows {
        windows: window_manager.all_window_ids().into_iter().collect(),
        ..Default::default()
    };
    let mut app = BevyApp::new();

    app.add_plugins(MinimalPlugins)
        // `add_message`, not `init_resource`: the latter never registers the
        // buffer with bevy's `MessageRegistry`, so it's never double-buffered
        // and grows unbounded instead — every event lived for the process's
        // lifetime. Messages now live two frames, which every reader here
        // tolerates: a frame reader skipping a swipe or IPC subscribers would
        // rather drop a missed frame than act on a backlog.
        .add_message::<Event>()
        .insert_resource(Time::<Virtual>::from_max_delta(Duration::from_secs(10)))
        .insert_resource(WindowManager(window_manager))
        .insert_resource(pacing::ShownFrames::new(crate::manager::shown_frames))
        .insert_resource(SkipReshuffle(false))
        .insert_resource(SystemTheme {
            is_dark: crate::util::is_dark_mode(),
        })
        .insert_resource(MissionControlActive(false))
        .insert_resource(FocusFollowsMouse(None))
        .insert_resource(Initializing)
        .insert_resource(launch_windows)
        .insert_non_send(watcher)
        .add_plugins(mouse::MouseEventsPlugin)
        .add_plugins(drag::DragEventsPlugin)
        .add_plugins(maximize::MaximizePlugin)
        .add_plugins(scroll::ScrollEventsPlugin)
        .add_plugins(workspace::WorkspaceEventsPlugin)
        .add_plugins(layout::LayoutEventsPlugin)
        .add_plugins(focus::FocusEventsPlugin)
        .add_plugins(display::DisplayEventsPlugin)
        .add_plugins((register_triggers, register_systems, register_commands));

    run_frame_schedules_inline(&mut app);
    app.insert_resource(systems::AnimationStep::paced(Duration::from_millis(
        u64::from(systems::ACTIVE_ANIMATION_INTERVAL_MS),
    )));
    app.set_runner(autorelease_runner);

    let (config, mtm, menu_events) = install_platform_resources(&mut app, sender, receiver)?;
    install_persisted_state(&mut app);

    // Start the Lua worker and install its hot-reload plugin (kept out of the
    // mock harness). A missing/broken script falls back to an empty runtime so
    // the watcher can still pick up a later fix. `spawn` blocks until the
    // script finishes loading, so its keybinds are published before the event
    // tap can see a keypress.
    #[cfg(not(feature = "lua"))]
    let _ = lua_path;
    #[cfg(feature = "lua")]
    if let Some(path) = lua_path {
        // `paneru.bind` resolves chords on the worker, and the layout-aware
        // keymap behind that goes through Carbon/TIS — must capture it here,
        // on the main thread, before the worker can ask for it.
        crate::config::prime_virtual_keymap();
        // The worker caches the script state store and watches this stamp to
        // know when its copy is stale — including when the writer was a client
        // rather than the script itself.
        let revision = app
            .world()
            .resource::<script_state::ScriptStateStore>()
            .revision_handle();
        let worker = lua::LuaWorker::spawn(lua::LuaSource::Path(path.clone()), revision);
        // A script that called `paneru.setup{...}` is authoritative. The input
        // tap reads swipe settings off the handle `setup_handlers` returned, so
        // the script's settings go into that handle instead of a new one.
        if let Some(script_config) = worker.built_config() {
            config.replace_inner_from(&script_config);
        }
        app.insert_resource(worker);
        app.insert_resource(lua::LuaScriptPath(path));
        app.add_plugins(lua::LuaPlugin {});
    }

    // Inserted here rather than sent through the event channel: an exit that
    // arrives during startup must not leave the first frame without a config.
    app.insert_resource(config);
    crate::menubar::setup_menu_bar(&mut app, mtm, menu_events);

    Ok(app)
}

/// A user's explicit Float or Tile choice for an open window. It takes priority
/// over window rules on live config reloads until the user toggles it back or
/// closes the window.
#[derive(Component, Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ManualPlacementOverride {
    Float,
    Tile,
}

#[derive(Clone)]
pub(crate) struct WindowProperties {
    params: Vec<WindowParams>,
    resizable: bool,
    above_ordinary: bool,
    mounted_disk_image: bool,
}

impl WindowProperties {
    pub fn new(app: &Application, window: &Window, config: &Config) -> Self {
        let bundle_id = app.bundle_id().unwrap_or_default();
        let title = window.title().unwrap_or_default();
        // A transient AX failure here yields None, so rules keyed on
        // role/subrole/identifier silently miss this window and are never re-matched.
        // Retry the match once the role becomes readable if this bites.
        let role = window.role().ok();
        let subrole = window.subrole().ok();
        let identifier = window.identifier().ok().filter(|id| !id.is_empty());
        let params = config.find_window_properties(
            &title,
            &bundle_id,
            role.as_deref(),
            subrole.as_deref(),
            identifier.as_deref(),
        );
        let floating_decided_by_rule = params
            .iter()
            .find(|props| props.floating.is_some())
            .is_some_and(|props| props.floating == Some(true) || props.targets_window_kind());
        let mounted_disk_image = !floating_decided_by_rule
            && bundle_id == "com.apple.finder"
            && window.is_mounted_disk_image();
        Self {
            params,
            resizable: window.is_resizable(),
            above_ordinary: window.is_above_ordinary_windows(),
            mounted_disk_image,
        }
    }

    /// Whether the window floats automatically: a `floating = true` rule always
    /// floats, a `floating = false` rule with a window-kind matcher
    /// (`identifier`, `role`, `subrole`, or non-wildcard `title`) forces tiling,
    /// and a wildcard `floating = false` rule keeps ordinary windows tiled while
    /// letting non-resizable, above-ordinary, or mounted-DMG windows auto-float.
    pub fn floating(&self) -> bool {
        let auto_float = !self.resizable || self.above_ordinary || self.mounted_disk_image;
        for props in &self.params {
            if let Some(floating) = props.floating {
                return floating || (auto_float && !props.targets_window_kind());
            }
        }
        auto_float
    }

    /// Whether the app keeps the window above ordinary windows, as for a
    /// Picture-in-Picture video.
    pub fn above_ordinary(&self) -> bool {
        self.above_ordinary
    }

    pub fn insertion(&self) -> Option<usize> {
        self.params.iter().find_map(|props| props.index)
    }

    pub fn display_target(&self) -> Option<&crate::config::DisplayTarget> {
        self.params.iter().find_map(|props| props.display.as_ref())
    }

    /// The desktop a `[windows]` rule names, counted from 0.
    pub fn desktop(&self) -> Option<u32> {
        let number = self.params.iter().find_map(|props| props.virtual_workspace);
        number.map(|number| number.saturating_sub(1))
    }

    pub fn dont_focus(&self) -> bool {
        self.params
            .iter()
            .find_map(|props| props.dont_focus)
            .unwrap_or(false)
    }

    pub fn border_radius(&self) -> Option<f64> {
        self.params.iter().find_map(|p| p.border_radius)
    }

    pub fn grid_ratios(&self) -> Option<(f64, f64, f64, f64)> {
        self.params.iter().find_map(WindowParams::grid_ratios)
    }

    pub fn passthrough_keys(&self) -> Vec<(u8, Modifiers)> {
        self.params
            .iter()
            .flat_map(|p| p.passthrough_keys().to_vec())
            .collect::<Vec<_>>()
    }

    pub fn width_ratio(&self, focused_ratio: Option<f64>) -> Option<f64> {
        self.params
            .iter()
            .find_map(|props| props.width)
            .map(|width| width.ratio(focused_ratio))
    }

    /// Whether a `[windows]` rule sets the window's width.
    pub fn sets_width(&self) -> bool {
        self.params.iter().any(|props| props.width.is_some())
    }

    pub fn fixed_width_ratio(&self) -> Option<f64> {
        match self.params.iter().find_map(|props| props.width) {
            Some(InitialWindowWidth::Ratio(ratio)) => Some(ratio),
            _ => None,
        }
    }

    pub fn vertical_padding(&self) -> i32 {
        self.params
            .iter()
            .find_map(|props| props.vertical_padding)
            .unwrap_or(0)
    }

    pub fn horizontal_padding(&self) -> i32 {
        self.params
            .iter()
            .find_map(|props| props.horizontal_padding)
            .unwrap_or(0)
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::SystemTheme;
    use crate::{config::Config, tests::TestHarness};
    use bevy::prelude::*;

    fn overlays_last_run(harness: &TestHarness) -> bevy::ecs::change_detection::Tick {
        let target = IntoSystem::into_system(crate::ecs::systems::update_overlays).system_type();
        let schedules = harness.app.world().resource::<Schedules>();
        let mut systems = schedules.get(PostUpdate).unwrap().systems().unwrap();
        systems
            .find(|(_, system)| system.system_type() == target)
            .map(|(_, system)| system.get_last_run())
            .unwrap()
    }

    fn border_config(enabled: bool) -> Config {
        Config::try_from(&*format!(
            "[options]\n[bindings]\n[decorations.active.border]\nenabled = {enabled}"
        ))
        .unwrap()
    }

    #[test]
    fn overlays_rerun_on_theme_and_config_changes_only() {
        let mut harness = TestHarness::new()
            .with_config(border_config(true))
            .with_windows(1);
        harness
            .world()
            .insert_resource(SystemTheme { is_dark: false });
        harness.advance(Duration::from_secs(1));

        let overlay_runs_after = |harness: &mut TestHarness, change: &dyn Fn(&mut World)| {
            let before = overlays_last_run(harness);
            change(harness.world());
            harness.app.update();
            overlays_last_run(harness) != before
        };

        assert!(!overlay_runs_after(&mut harness, &|_| {}), "idle frame");
        assert!(overlay_runs_after(&mut harness, &|world| {
            world.resource_mut::<SystemTheme>().is_dark = true;
        }));
        assert!(
            !overlay_runs_after(&mut harness, &|_| {}),
            "idle frame after theme change"
        );
        assert!(overlay_runs_after(&mut harness, &|world| {
            world.insert_resource(border_config(true));
        }));
        assert!(overlay_runs_after(&mut harness, &|world| {
            world.insert_resource(border_config(false));
        }));
        assert!(
            !overlay_runs_after(&mut harness, &|world| {
                world.resource_mut::<SystemTheme>().is_dark = false;
            }),
            "theme change while disabled"
        );
    }

    #[test]
    fn overlays_run_without_system_theme() {
        let mut harness = TestHarness::new()
            .with_config(border_config(true))
            .with_windows(1);
        harness.advance(Duration::from_secs(1));
        assert!(harness.world().get_resource::<SystemTheme>().is_none());

        let before = overlays_last_run(&harness);
        harness.world().insert_resource(border_config(true));
        harness.app.update();
        assert_ne!(overlays_last_run(&harness), before);
    }

    #[test]
    fn overlays_rerun_when_scrolling_starts_and_stops() {
        let mut harness = TestHarness::new()
            .with_config(border_config(true))
            .with_windows(1);
        harness.advance(Duration::from_secs(1));

        let strip_entity = harness
            .world()
            .query_filtered::<Entity, With<super::ActiveWorkspaceMarker>>()
            .single(harness.world())
            .unwrap();

        let overlay_runs_after = |harness: &mut TestHarness, change: &dyn Fn(&mut World)| {
            let before = overlays_last_run(harness);
            change(harness.world());
            harness.app.update();
            overlays_last_run(harness) != before
        };

        assert!(!overlay_runs_after(&mut harness, &|_| {}), "idle frame");
        assert!(
            overlay_runs_after(&mut harness, &|world| {
                // Miri ends an idle scroll in the frame it starts, so this one
                // is a fresh swipe that lasts until the test removes it.
                let last_event = world.resource::<Time>().elapsed();
                world.entity_mut(strip_entity).insert(super::Scrolling {
                    velocity: 0.0,
                    position: 0.0,
                    is_user_swiping: true,
                    last_event,
                    moved_at: last_event,
                    input: super::ScrollInput::Gesture,
                    anchor: 0.0,
                    settle: None,
                    ease: None,
                    detent: None,
                    origin: 0.0,
                    landing_focus: None,
                    focus_at_start: None,
                    start: None,
                    fingers_down: false,
                    lifted_at: None,
                    caught: None,
                    slope: 1.0,
                    excess: None,
                });
            }),
            "overlay must rerun to hide when Scrolling starts"
        );
        assert!(
            !overlay_runs_after(&mut harness, &|_| {}),
            "idle frame while Scrolling persists without window movement"
        );
        assert!(
            overlay_runs_after(&mut harness, &|world| {
                world.entity_mut(strip_entity).remove::<super::Scrolling>();
            }),
            "overlay must rerun to reappear when Scrolling ends"
        );
        assert!(
            !overlay_runs_after(&mut harness, &|_| {}),
            "idle frame after Scrolling ends"
        );
    }

    #[test]
    fn overlays_pause_during_drag_and_resume_on_end() {
        let mut harness = TestHarness::new()
            .with_config(border_config(true))
            .with_windows(1);
        harness
            .world()
            .insert_resource(SystemTheme { is_dark: false });
        harness.advance(Duration::from_secs(1));

        let window_entity = harness
            .world()
            .query_filtered::<Entity, With<super::FocusedMarker>>()
            .single(harness.world())
            .unwrap();

        let overlay_runs_after = |harness: &mut TestHarness, change: &dyn Fn(&mut World)| {
            let before = overlays_last_run(harness);
            change(harness.world());
            harness.app.update();
            overlays_last_run(harness) != before
        };

        assert!(!overlay_runs_after(&mut harness, &|_| {}), "idle frame");
        assert!(
            overlay_runs_after(&mut harness, &|world| {
                world.insert_resource(super::drag::DragState::Dragging(super::drag::Drag {
                    window: window_entity,
                    pointer: IVec2::ZERO,
                    target: super::drag::DropTarget::Home,
                    button_up_since: None,
                }));
            }),
            "overlay must rerun to hide when dragging starts"
        );
        assert!(
            !overlay_runs_after(&mut harness, &|world| {
                world.resource_mut::<SystemTheme>().is_dark = true;
            }),
            "overlay must stay paused while dragging"
        );
        assert!(
            overlay_runs_after(&mut harness, &|world| {
                world.insert_resource(super::drag::DragState::Idle);
            }),
            "overlay must rerun to reappear when dragging ends"
        );
        assert!(
            !overlay_runs_after(&mut harness, &|_| {}),
            "idle frame after drag ends"
        );
    }

    fn spawn_test_window(
        harness: &TestHarness,
        pid: crate::platform::Pid,
        id: crate::platform::WinID,
        size: (i32, i32),
        configure: impl FnOnce(&mut crate::tests::MockWindowData),
    ) -> crate::manager::Window {
        let window = harness.mock_state.spawn_window(
            pid,
            crate::tests::TEST_WORKSPACE_ID,
            id,
            IRect::new(0, 0, size.0, size.1),
        );
        harness.mock_state.update_window(id, configure);
        window
    }

    #[test]
    fn reapply_window_rules_keeps_wildcard_keep_tiled_helper_windows_floating() {
        use super::layout::LayoutStrip;
        use super::{SpawnWindowTrigger, Unmanaged};
        use crate::manager::Window;
        use crate::tests::{TEST_PROCESS_ID, find_window_entity};

        const NOTION_PID: crate::platform::Pid = TEST_PROCESS_ID + 10;
        const FINDER_PID: crate::platform::Pid = TEST_PROCESS_ID + 11;

        let config = Config::try_from(
            r#"
[windows.all_float]
title = ".*"
floating = true

[windows.notion_keep_tiled]
bundle_id = "notion.id"
title = ".*"
floating = false

[windows.finder_keep_tiled]
bundle_id = "com.apple.finder"
title = ".*"
floating = false
"#,
        )
        .expect("config should parse");

        let mut harness = TestHarness::new()
            .with_config(config)
            .with_app(NOTION_PID, "notion.id", "Notion", |_| {})
            .with_app(FINDER_PID, "com.apple.finder", "Finder", |_| {});
        harness.advance(Duration::from_millis(500));

        let windows = vec![
            spawn_test_window(&harness, NOTION_PID, 200, (960, 514), |w| {
                w.title = "Workspace".to_string();
            }),
            spawn_test_window(&harness, NOTION_PID, 201, (64, 64), |w| {
                w.title = String::new();
                w.traits.fixed_size = true;
            }),
            spawn_test_window(&harness, NOTION_PID, 202, (64, 64), |w| {
                w.title = String::new();
                w.traits.above_ordinary = true;
            }),
            spawn_test_window(&harness, FINDER_PID, 203, (800, 600), |w| {
                w.title = "Applications".to_string();
            }),
            spawn_test_window(&harness, FINDER_PID, 204, (540, 380), |w| {
                w.title = "MiriDMGBranded".to_string();
                w.quirks.mounted_disk_image = true;
            }),
        ];
        harness.world().trigger(SpawnWindowTrigger(windows));
        harness.advance(Duration::from_millis(500));

        super::display_rules::apply_after_display_change(harness.world());
        harness.advance(Duration::from_millis(200));

        let world = harness.world();
        let is_floating = |world: &mut World, id| {
            world
                .query::<(&Window, Option<&Unmanaged>)>()
                .iter(world)
                .find(|(w, _)| w.id() == id)
                .is_some_and(|(_, u)| matches!(u, Some(Unmanaged::Floating)))
        };
        let in_strip = |world: &mut World, id| {
            let entity = find_window_entity(id, world);
            world
                .query::<&LayoutStrip>()
                .iter(world)
                .any(|strip| strip.contains(entity))
        };

        assert!(!is_floating(world, 200) && in_strip(world, 200));
        assert!(!is_floating(world, 203) && in_strip(world, 203));
        assert!(is_floating(world, 201) && !in_strip(world, 201));
        assert!(is_floating(world, 202) && !in_strip(world, 202));
        assert!(is_floating(world, 204) && !in_strip(world, 204));
    }

    #[test]
    fn frame_schedules_omit_unused_fixed_and_scene_loops() {
        use bevy::app::{FixedUpdate, MainScheduleOrder, RunFixedMainLoop, SpawnScene};
        use bevy::ecs::schedule::ScheduleLabel as _;
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let mut harness = TestHarness::new().with_windows(1);
        harness.advance(Duration::from_millis(50));
        let order = harness.world().resource::<MainScheduleOrder>();
        assert!(!order.labels.contains(&RunFixedMainLoop.intern()));
        assert!(!order.labels.contains(&SpawnScene.intern()));

        let fixed_runs = Arc::new(AtomicUsize::new(0));
        let fixed_runs_counter = fixed_runs.clone();
        harness.app.add_systems(FixedUpdate, move || {
            fixed_runs_counter.fetch_add(1, Ordering::Relaxed);
        });

        let elapsed_before = harness.world().resource::<Time>().elapsed();
        harness.advance(Duration::from_secs(1));
        let elapsed_after = harness.world().resource::<Time>().elapsed();

        assert_eq!(
            fixed_runs.load(Ordering::Relaxed),
            0,
            "idle and active ticks must not spin empty 64 Hz FixedMain loops"
        );
        assert!(
            elapsed_after.saturating_sub(elapsed_before) >= Duration::from_secs(1),
            "virtual time must still advance without RunFixedMainLoop"
        );

        // Verify double-buffered message queues still rotate every frame even
        // though `FixedPostUpdate`'s `signal_message_update_system` never runs.
        for i in 0..50 {
            harness
                .world()
                .write_message(crate::events::Event::WindowTitleChanged { window_id: i });
            harness.app.update();
        }
        let retained = harness
            .world()
            .resource::<bevy::ecs::message::Messages<crate::events::Event>>()
            .len();
        assert!(
            retained <= 2,
            "Messages<Event> must rotate every frame instead of leaking (retained {retained})"
        );
    }

    #[test]
    fn autorelease_runner_returns_conflict_exit_over_earlier_permission_exit() {
        use super::{BevyApp, autorelease_runner, conflict};
        use bevy::app::AppExit;
        use bevy::ecs::message::MessageWriter;
        use bevy::math::IRect;

        let mut app = BevyApp::new();
        app.init_resource::<conflict::WindowConflictGuard>();
        app.add_systems(
            Update,
            |mut guard: ResMut<conflict::WindowConflictGuard>, mut exit: MessageWriter<AppExit>| {
                // Permission exit 77 arrives first in the same tick.
                exit.write(AppExit::from_code(
                    crate::manager::PERMISSION_REVOKED_EXIT_CODE,
                ));
                // Later in the same tick, the conflict guard trips and writes 78.
                let entity = Entity::from_raw_u32(1).expect("non-zero entity");
                let slot = IRect::new(0, 0, 500, 800);
                let foreign = IRect::new(100, 0, 600, 800);
                for step in 0..conflict::SINGLE_WINDOW_REVERSALS as u64 {
                    guard.record_write(entity, slot);
                    let tripped = guard.observe_frame_with_context(
                        entity,
                        1,
                        foreign,
                        Duration::from_millis(100 * (step + 1)),
                        false,
                    );
                    if tripped {
                        conflict::write_conflict_exit(&mut exit);
                    }
                }
            },
        );

        let result = autorelease_runner(app);
        assert_eq!(
            result,
            AppExit::from_code(crate::manager::WINDOW_CONFLICT_EXIT_CODE)
        );
    }

    fn system_ran_between<M>(
        harness: &TestHarness,
        schedule: impl bevy::ecs::schedule::ScheduleLabel,
        system: impl IntoSystem<(), (), M>,
        start: bevy::ecs::change_detection::Tick,
        end: bevy::ecs::change_detection::Tick,
    ) -> bool {
        let target = IntoSystem::into_system(system).system_type();
        let schedules = harness.app.world().resource::<Schedules>();
        let mut systems = schedules.get(schedule).unwrap().systems().unwrap();
        let last_run = systems
            .find(|(_, registered)| registered.system_type() == target)
            .map(|(_, registered)| registered.get_last_run())
            .expect("system registered in schedule");
        last_run.is_newer_than(start, end)
    }

    #[test]
    fn startup_exit_does_not_panic_finish_setup_or_overwrite_saved_state() {
        use std::sync::mpsc::channel;

        use crate::events::Event;

        struct RemoveFileOnDrop(std::path::PathBuf);
        impl Drop for RemoveFileOnDrop {
            fn drop(&mut self) {
                let _ = std::fs::remove_file(&self.0);
            }
        }

        let mut harness = TestHarness::new();
        // Clear TestHarness's pre-seeded mock process/ExistingMarker so the
        // test mirrors a startup where `finish_setup` would immediately clear
        // `Initializing` unless gated off by `not_exiting`.
        let seeded: Vec<Entity> = harness
            .world()
            .query_filtered::<Entity, Or<(With<super::BProcess>, With<super::ExistingMarker>)>>()
            .iter(harness.world())
            .collect();
        for entity in seeded {
            harness.world().entity_mut(entity).despawn();
        }

        let (sender, receiver) = channel();
        sender.send(Event::Exit).expect("send exit");
        sender.send(Event::ProcessesLoaded).expect("send loaded");
        harness.app.insert_non_send(receiver);
        // Supply a StateFile so the `Initializing` guard (and startup exit
        // cleanup) - not the absence of a file path - prevents saving.
        let state_path = std::env::temp_dir().join(format!(
            "paneru-startup-exit-{}-{}.json",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _guard = RemoveFileOnDrop(state_path.clone());
        harness
            .app
            .insert_resource(super::state::StateFile(state_path.clone()));

        let start = harness.app.world().read_change_tick();
        harness.app.update();
        let end = harness.app.world().read_change_tick();

        assert!(
            !state_path.exists(),
            "aborted startup must not write StateFile"
        );
        assert_eq!(harness.app.should_exit(), Some(AppExit::Success));
        assert!(harness.world().contains_resource::<Config>());
        assert!(
            harness.world().contains_resource::<super::Initializing>(),
            "finish_setup must not clear Initializing when exiting during startup"
        );
        assert_eq!(
            harness
                .world()
                .query::<&super::BProcess>()
                .iter(harness.world())
                .count(),
            0,
            "startup exit must not spawn BProcess entities"
        );
        assert!(
            system_ran_between(
                &harness,
                Startup,
                super::systems::gather_initial_processes,
                start,
                end,
            ),
            "gather_initial_processes must run during Startup"
        );
        assert!(
            !system_ran_between(&harness, First, super::systems::pump_events, start, end),
            "pump_events must not run while AppExit is pending"
        );
        assert!(
            !system_ran_between(&harness, Update, super::systems::finish_setup, start, end),
            "finish_setup must not run while AppExit is pending"
        );
        assert!(
            !system_ran_between(&harness, Update, super::state::cleanup_on_exit, start, end),
            "state::cleanup_on_exit must not run and overwrite state.json during an aborted startup"
        );
        assert!(
            !system_ran_between(
                &harness,
                Update,
                super::state::periodic_state_save,
                start,
                end,
            ),
            "state::periodic_state_save must not run while Initializing is active"
        );
        assert!(
            system_ran_between(&harness, Last, super::systems::cleanup_on_exit, start, end),
            "systems::cleanup_on_exit must still run in Last when AppExit is pending"
        );
    }

    #[test]
    fn overlays_hide_without_a_focused_window() {
        use crate::overlay::OverlayManager;

        let border_config = || {
            Config::try_from("[options]\n[decorations.active.border]\nenabled = true\n")
                .expect("border config")
        };

        let mut harness = TestHarness::new()
            .with_config(border_config())
            .with_windows(1);
        harness.advance(Duration::from_secs(1));
        harness.mock_state.os_close_window(0);
        harness.advance(Duration::from_secs(1));

        harness
            .world()
            .insert_non_send(OverlayManager::new_headless());
        harness.world().insert_resource(border_config());
        harness.app.update();
        assert!(harness.world().non_send::<OverlayManager>().is_hidden());
    }

    #[test]
    fn overlays_rerun_when_the_focused_floating_window_closes() {
        use crate::commands::{Command, Operation};
        use crate::events::Event;

        let border_config =
            Config::try_from("[options]\n[decorations.active.border]\nenabled = true\n")
                .expect("border config");
        let mut harness = TestHarness::new()
            .with_config(border_config)
            .with_windows(1);
        harness.advance(Duration::from_secs(1));
        harness.world().write_message(Event::Command {
            command: Command::Window(Operation::Manage),
        });
        harness.advance(Duration::from_secs(1));

        let start = harness.app.world().read_change_tick();
        harness.mock_state.os_close_window(0);
        harness.advance(Duration::from_secs(1));
        let end = harness.app.world().read_change_tick();
        assert!(
            system_ran_between(
                &harness,
                PostUpdate,
                super::systems::update_overlays,
                start,
                end
            ),
            "closing the focused floating window must trigger update_overlays to hide its border"
        );
    }
}
