//! Maximizing a window, and restoring it with the next toggle. A
//! double-click on a window's title bar toggles that window, and the
//! maximize command toggles the focused window.
//!
//! A maximized tiled window is a column of its strip as wide as the
//! viewport, keeping the configured display edge and window gaps like any
//! other tiled column. It scrolls with
//! the strip like any column, and moves with it to another display or
//! workspace. A stacked window leaves its stack for a column of its own to
//! the right of the stack, and goes back to its place there on restore when
//! it can. See [`LayoutStrip::maximize`]. A width, stack, or float command,
//! or a drop into its column, restores it first and then applies. A user's
//! edge resize ends maximize at the new width.
//!
//! A maximized floating window fills the usable area of its display over the
//! layout, and returns to its frame on restore.
//!
//! A double-click on a floating window's title bar stays with macOS, which
//! zooms the window with its own animation. The engine's write and hold would
//! cut that animation short, and the window would jump. The maximize command
//! still toggles a floating window, and a double-click restores a floating
//! window that the command maximized.

use std::time::Duration;

use bevy::app::{App, Plugin, PostUpdate, PreUpdate, Update};
use bevy::ecs::change_detection::{DetectChanges as _, DetectChangesMut as _};
use bevy::ecs::component::Component;
use bevy::ecs::entity::{Entity, EntityHashMap};
use bevy::ecs::hierarchy::ChildOf;
use bevy::ecs::lifecycle::RemovedComponents;
use bevy::ecs::message::MessageReader;
use bevy::ecs::observer::On;
use bevy::ecs::query::{Changed, Has, Or, With};
use bevy::ecs::schedule::IntoScheduleConfigs as _;
use bevy::ecs::schedule::common_conditions::{any_with_component, on_message};
use bevy::ecs::system::{Commands, Local, Query, Res, SystemParam};
use bevy::ecs::world::Ref;
use bevy::math::{IRect, IVec2};
use bevy::prelude::Event as BevyEvent;
use bevy::time::Time;
use tracing::debug;

use crate::commands::{Operation, filter_window_operations};
use crate::config::Config;
use crate::ecs::drag::PointerResize;
use crate::ecs::drag::tiling::{supersede_native_resize, track_resize_gesture};
use crate::ecs::layout::{
    Before, FALLBACK_TOP_BAR_HEIGHT, LayoutStrip, RestoreTo, ViewportAnchor, ViewportShare,
    effective_stack_limit,
};
use crate::ecs::state::SaveSession;
use crate::ecs::systems::window_frame_update;
use crate::ecs::{
    Bounds, DockPosition, FocusedMarker, Position, PostUpdateSet, PreUpdateSet, ResizeMarker,
    SpawnCommandsExt as _, TopBarHeight, Unmanaged, UpdateSet, VerifyWindowSize, WidthAnchor,
    WidthRatio, WidthRun,
};
use crate::events::{Event, InputEvent, MouseButton};
use crate::manager::{Display, Origin, Size, Window, WindowManager, origin_from};
use crate::platform::double_click_tap;

/// Top-bar height published to the double-click gate for windows whose top bar
/// has not been lazily measured yet. Wide enough to cover tall browser toolbars
/// and tab strips (up to 96+ pt); clicks below the real top bar are replayed by
/// [`double_click_toggle`] within one frame.
const UNMEASURED_TOP_BAR_HEIGHT: i32 = 120;

/// How long the engine holds a window at the frame a toggle gave it. The
/// app answers the same double-click with its own zoom, which can land
/// after the engine's write and would otherwise count as a user resize.
const FRAME_HOLD: Duration = Duration::from_secs(1);

/// How far above its target's bottom edge a shrinking window first ends.
/// See [`approach`].
pub const EDGE_RELEASE: i32 = 100;

/// Maximizes `entity`, or restores it when it is maximized.
#[derive(BevyEvent)]
struct ToggleMaximize {
    entity: Entity,
    /// The point a double-click toggled the window at. A floating window
    /// fills the display under it, and without it the display under the
    /// window's center.
    at: Option<Origin>,
}

/// A maximized floating window.
#[derive(Component, Clone, Copy, Debug)]
pub struct FloatingMaximized {
    /// The frame that fills the display's usable area, padding included.
    frame: IRect,
    /// How far the window sat from the usable area's top-left corner, so it
    /// returns to the same place relative to its display.
    offset: IVec2,
}

/// Holds a window at the frame its last toggle gave it until `until`.
#[derive(Component, Clone, Copy, Debug)]
pub struct FrameHold {
    until: Duration,
}

impl FrameHold {
    /// A hold that ends at `until`, as a test sets one up.
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub fn until(until: Duration) -> Self {
        Self { until }
    }
}

/// A tiled window whose app refused the width of a maximized column on a
/// display whose usable area was `viewport` points. It would sit at the
/// column's left edge with the desktop showing beside it, so its maximize
/// was undone, and it is not maximized again while the area is that size
/// unless the window later accepts a wider width than `accepted_width`.
#[derive(Component, Clone, Copy, Debug)]
pub struct MaximizeRefused {
    viewport: IVec2,
    accepted_width: i32,
}

impl MaximizeRefused {
    /// Whether `width` exceeds the width this window accepted when it refused
    /// maximize, showing it is no longer capped there.
    pub fn cleared_by(self, width: i32) -> bool {
        width > self.accepted_width + REFUSED_SLACK
    }
}

/// A tiled window whose app last answered a finished write of its maximized
/// frame with a narrower one. A picture cover that waits for the window to
/// show that frame rests on instead of moving toward it.
#[derive(Component, Clone, Copy, Debug)]
pub struct RefusingWidth;

/// How many times in a row a maximized tiled window answers a finished
/// write with a narrower frame before its app counts as refusing the width.
const REFUSALS: u8 = 2;

/// How long a maximized tiled window must keep answering with a narrower
/// frame before its app counts as refusing the width. Slow or asynchronous
/// apps (such as Chromium browsers) can take 100 to 300 ms to commit a
/// wider size, while a fixed-width window still refuses well within
/// `REFUSED_WAIT` (800 ms) and `FRAME_HOLD` (1 s).
const REFUSED_GRACE: Duration = Duration::from_millis(350);

/// Consecutive narrower frames seen during one maximize hold.
#[derive(Clone, Copy, Debug)]
struct WidthRefusal {
    count: u8,
    since: Duration,
}

/// How much narrower than asked a frame is before it counts as a refusal,
/// in points.
const REFUSED_SLACK: i32 = 2;

/// One-frame marker on a [`LayoutStrip`] whose layout just changed due to a
/// tiled maximize or restore toggle. Consumed by `strip_cover::resize` so the
/// picture cover morphs both horizontal and vertical frame changes (including
/// edge-padding fill and stack unstack/restack) instead of skipping them.
#[derive(Component, Clone, Copy, Debug)]
pub struct MaximizeMorph(pub Entity);

pub struct MaximizePlugin;

impl Plugin for MaximizePlugin {
    fn build(&self, app: &mut App) {
        app.add_observer(toggle_maximize)
            .add_systems(
                PreUpdate,
                command_toggle
                    .in_set(PreUpdateSet::Dispatch)
                    .run_if(on_message::<Event>),
            )
            .add_systems(
                Update,
                (double_click_toggle, fill_drop_display)
                    .in_set(UpdateSet::Input)
                    .run_if(on_message::<InputEvent>),
            )
            .add_systems(
                Update,
                hold_frames
                    .after(track_resize_gesture)
                    .before(window_frame_update)
                    .in_set(UpdateSet::Events)
                    .run_if(any_with_component::<FrameHold>),
            )
            .add_systems(
                PostUpdate,
                publish_top_bars
                    .in_set(PostUpdateSet::Bookkeeping)
                    .run_if(top_bars_dirty),
            );
    }
}

/// Toggles the focused window on the maximize command.
pub fn command_toggle(
    mut messages: MessageReader<Event>,
    focused: Query<Entity, With<FocusedMarker>>,
    mut commands: Commands,
) {
    if filter_window_operations(&mut messages, |op| matches!(op, Operation::Maximize))
        .next()
        .is_none()
    {
        return;
    }
    if let Ok(entity) = focused.single() {
        commands.trigger(ToggleMaximize { entity, at: None });
    }
}

/// The windows a title bar double-click can toggle.
type Clicked<'w, 's> = Query<
    'w,
    's,
    (
        Entity,
        &'static mut Window,
        Option<&'static TopBarHeight>,
        Option<&'static Unmanaged>,
        Has<FloatingMaximized>,
        Option<&'static MaximizeRefused>,
    ),
>;

type TopBarWindows<'w, 's> = Query<
    'w,
    's,
    (
        &'static Window,
        Option<&'static TopBarHeight>,
        Option<&'static Unmanaged>,
        Has<FloatingMaximized>,
    ),
>;

type TopBarDirtyQuery<'w, 's> = Query<
    'w,
    's,
    (),
    (
        With<Window>,
        Or<(
            Changed<Window>,
            Changed<TopBarHeight>,
            Changed<Unmanaged>,
            Changed<FloatingMaximized>,
        )>,
    ),
>;

fn top_bars_dirty(
    changed: TopBarDirtyQuery,
    mut removed_windows: RemovedComponents<Window>,
    mut removed_top_bars: RemovedComponents<TopBarHeight>,
    mut removed_unmanaged: RemovedComponents<Unmanaged>,
    mut removed_maximized: RemovedComponents<FloatingMaximized>,
    mut initialized: Local<bool>,
) -> bool {
    let removed_windows = removed_windows.read().count() > 0;
    let removed_top_bars = removed_top_bars.read().count() > 0;
    let removed_unmanaged = removed_unmanaged.read().count() > 0;
    let removed_maximized = removed_maximized.read().count() > 0;
    if !*initialized {
        *initialized = true;
        return true;
    }
    !changed.is_empty()
        || removed_windows
        || removed_top_bars
        || removed_unmanaged
        || removed_maximized
}

/// Publishes the screen-space top-bar rectangles of every tiled window and
/// command-maximized floating window to [`double_click_tap`] so the event tap
/// can hold title-bar double-clicks without calling Accessibility IPC.
fn publish_top_bars(
    windows: TopBarWindows,
    mut last_published: Local<Vec<(crate::platform::WinID, IRect)>>,
    mut scratch: Local<Vec<(crate::platform::WinID, IRect)>>,
) {
    scratch.clear();
    scratch.extend(
        windows
            .iter()
            .filter(|(_, _, unmanaged, maximized)| unmanaged.is_none() || *maximized)
            .map(|(window, top_bar, _, _)| {
                let frame = window.shown_frame();
                let height = top_bar.map_or(UNMEASURED_TOP_BAR_HEIGHT, |bar| bar.0);
                let bar = IRect::new(
                    frame.min.x,
                    frame.min.y,
                    frame.max.x,
                    (frame.min.y + height).min(frame.max.y),
                );
                (window.id(), bar)
            }),
    );
    if *scratch == *last_published {
        return;
    }
    last_published.clear();
    last_published.extend_from_slice(&scratch);
    double_click_tap::set_top_bars(scratch.clone());
}

/// Toggles a window when its title bar is double-clicked. A double-click on
/// a control in the title bar, such as a button or tab, is the control's
/// own, and one on a floating window that the command did not maximize is
/// macOS's. So is one on a tiled window whose app refused the maximized
/// width: the engine has nothing to do with it, so the app answers it as it
/// would without the engine.
fn double_click_toggle(
    mut messages: MessageReader<InputEvent>,
    mut windows: Clicked,
    strips: Query<(&LayoutStrip, &ChildOf)>,
    displays: Query<(&Display, Option<&DockPosition>)>,
    window_manager: Res<WindowManager>,
    config: Res<Config>,
    mut commands: Commands,
) {
    for InputEvent(event) in messages.read() {
        let Event::MouseDown {
            point,
            button: MouseButton::Left,
            window_id,
            clicks: 2,
            hold,
            ..
        } = event
        else {
            continue;
        };
        let Some(window_id) = window_id.or_else(|| window_manager.find_window_at_point(point).ok())
        else {
            debug!("double-click at {point:?} left to the app: no window under it");
            double_click_tap::replay(*hold);
            continue;
        };
        let point = origin_from(*point);
        let Some((entity, mut window, top_bar, unmanaged, maximized, refused)) = windows
            .iter_mut()
            .find(|(_, window, ..)| window.id() == window_id)
        else {
            debug!("double-click on window {window_id} left to the app: not a managed window");
            double_click_tap::replay(*hold);
            continue;
        };
        // The engine stops reading a maximized floating window's moves, so a
        // window the user dragged is read here to find its top bar.
        if maximized && !window.write_pending() {
            _ = window.update_frame();
        }
        if !in_top_bar(&window, top_bar, point) {
            debug!("double-click on window {window_id} left to the app: below its top bar");
            double_click_tap::replay(*hold);
            continue;
        }
        match window.control_at(point) {
            Ok(false) => {}
            Ok(true) => {
                debug!("double-click on window {window_id} left to the app: on a control");
                double_click_tap::replay(*hold);
                continue;
            }
            Err(err) => {
                debug!("no maximize: element under {point} unreadable: {err}");
                double_click_tap::replay(*hold);
                continue;
            }
        }
        if matches!(unmanaged, Some(Unmanaged::Floating)) && !maximized {
            // A hold left by the command's restore would undo macOS's zoom.
            if let Ok(mut entity_commands) = commands.get_entity(entity) {
                entity_commands.try_remove::<(FrameHold, RefusingWidth)>();
            }
            double_click_tap::replay(*hold);
            continue;
        }
        if unmanaged.is_none()
            && let Some(refused) = refused
        {
            if !window.write_pending() && refused.cleared_by(window.frame().width()) {
                if let Ok(mut entity_commands) = commands.get_entity(entity) {
                    entity_commands.try_remove::<MaximizeRefused>();
                }
            } else if strips
                .iter()
                .find(|(strip, _)| strip.contains(entity))
                .filter(|(strip, _)| strip.maximized(entity).is_none())
                .and_then(|(_, child_of)| displays.get(child_of.parent()).ok())
                .is_some_and(|(display, dock)| {
                    display.actual_display_bounds(dock, &config).size() == refused.viewport
                })
            {
                debug!(
                    "double-click on window {window_id} left to the app: it refuses the maximized width"
                );
                double_click_tap::replay(*hold);
                continue;
            }
        }
        if !double_click_tap::consume(*hold) {
            // The tap gave the press up, at its time limit or for a newer
            // press: the app may have it, and the toggle would be late.
            debug!("double-click on window {window_id} dropped: its hold ended");
            continue;
        }
        commands.trigger(ToggleMaximize {
            entity,
            at: Some(point),
        });
    }
}

type Toggles<'w, 's> = Query<
    'w,
    's,
    (
        &'static mut Window,
        &'static mut Position,
        &'static mut Bounds,
        Option<&'static WidthRatio>,
        Option<&'static Unmanaged>,
        Option<&'static FloatingMaximized>,
        Option<&'static MaximizeRefused>,
    ),
>;

/// Maximizes a window, or restores it when it is maximized. A tiled window
/// becomes a column of its strip that fills its strip's display. A floating
/// window fills a display over the layout.
fn toggle_maximize(
    toggle: On<ToggleMaximize>,
    mut windows: Toggles,
    mut strips: Query<(Entity, &mut LayoutStrip, &ChildOf)>,
    displays: Query<(&Display, Option<&DockPosition>)>,
    config: Res<Config>,
    time: Res<Time>,
    mut commands: Commands,
) {
    let ToggleMaximize { entity, at } = *toggle;
    let Ok((mut window, mut position, mut bounds, width_ratio, unmanaged, maximized, refused)) =
        windows.get_mut(entity)
    else {
        return;
    };
    if matches!(unmanaged, Some(Unmanaged::Minimized | Unmanaged::Hidden)) {
        return;
    }
    let Ok(mut entity_commands) = commands.get_entity(entity) else {
        return;
    };
    // A new toggle starts a new hold: a width refused before answered the
    // last one.
    entity_commands
        .try_insert(FrameHold {
            until: time.elapsed() + FRAME_HOLD,
        })
        .try_remove::<RefusingWidth>();

    let tiled = unmanaged
        .is_none()
        .then(|| {
            strips
                .iter_mut()
                .find(|(_, strip, _)| strip.contains(entity))
        })
        .flatten();
    if let Some((strip_entity, mut strip, child_of)) = tiled {
        let Ok((display, dock)) = displays.get(child_of.parent()) else {
            return;
        };
        let viewport = display.actual_display_bounds(dock, &config);
        if strip.maximized(entity).is_none()
            && let Some(refused) = refused
        {
            if !window.write_pending() && refused.cleared_by(window.frame().width()) {
                if let Ok(mut entity_commands) = commands.get_entity(entity) {
                    entity_commands.try_remove::<MaximizeRefused>();
                }
            } else if refused.viewport == viewport.size() {
                debug!("no maximize: the window's app refused this width before");
                if let Ok(mut entity_commands) = commands.get_entity(entity) {
                    entity_commands.try_remove::<(FrameHold, RefusingWidth)>();
                }
                return;
            }
        }
        let frame = IRect::from_corners(position.0, position.0 + bounds.0);
        toggle_tiled(
            (entity, frame, width_ratio.map(|share| share.0)),
            strip_entity,
            &mut strip,
            (display.bounds(), viewport),
            &config,
            &mut commands,
        );
        return;
    }

    // The engine stops reading a maximized window's moves, so an app may
    // have moved it to another display since.
    if maximized.is_some() && !window.write_pending() {
        _ = window.update_frame();
    }
    let point = at.unwrap_or_else(|| window.frame().center());
    let Some(visible) = displays
        .iter()
        .find(|(display, _)| display.bounds().contains(point))
        .map(|(display, dock)| display.visible_bounds(dock))
    else {
        return;
    };
    let padding = IVec2::new(window.horizontal_padding(), window.vertical_padding());
    if let Some(maximized) = maximized {
        debug!("restoring maximized window {}", window.id());
        entity_commands.try_remove::<FloatingMaximized>();
        // Set without a change, so the frame is not written at once and
        // the window can first end clear of the screen's edge.
        let frame = floating_frame(bounds.0, maximized.offset, visible, padding);
        position.bypass_change_detection().0 = frame.min;
        bounds.bypass_change_detection().0 = frame.size();
        let from = window.frame();
        approach(&mut window, from, frame);
    } else {
        debug!("maximizing window {}", window.id());
        let frame = filled(&window, visible);
        entity_commands.try_insert(FloatingMaximized {
            frame,
            offset: position.0 - visible.min,
        });
        window.place(frame);
    }
}

/// The size a restored tiled window takes, and where its column stood
/// before it was maximized.
#[derive(Clone, Copy, Debug)]
pub struct RestoredFrame {
    pub size: Size,
    pub anchor: WidthAnchor,
    pub width_share: f64,
}

/// Ends maximize for tiled window `entity` of `strip`, whose viewport is
/// `viewport`. The window, and every tab grouped with it, takes its size
/// from before it was maximized, and goes where `to` says. Returns `None`
/// when it is not maximized.
pub fn restore_tiled(
    entity: Entity,
    strip: &mut LayoutStrip,
    to: RestoreTo,
    viewport: IRect,
    commands: &mut Commands,
) -> Option<RestoredFrame> {
    let members = strip.tab_group(entity).unwrap_or_else(|| vec![entity]);
    let restored = strip.unmaximize(entity, to)?;
    debug!("restoring maximized window {entity}");
    commands.write_message(SaveSession);
    let size = Size::new(
        restored
            .width
            .of_viewport(viewport.width())
            .min(viewport.width()),
        restored.height.map_or(viewport.height(), |height| {
            height.of_viewport(viewport.height())
        }),
    );
    for member in members {
        if let Ok(mut entity_commands) = commands.get_entity(member) {
            entity_commands
                .try_remove::<ResizeMarker>()
                .try_insert(Bounds(size));
        }
        commands.set_oversized_width(member, false);
        commands.set_width_share(member, restored.width.share());
    }
    Some(RestoredFrame {
        size,
        anchor: restored.anchor.in_viewport(viewport),
        width_share: restored.width.share(),
    })
}

/// Maximizes tiled window `entity`, which shows `frame`, in `strip`, whose
/// viewport is `viewport`, or restores it when it is maximized.
fn toggle_tiled(
    (entity, frame, width_ratio): (Entity, IRect, Option<f64>),
    strip_entity: Entity,
    strip: &mut LayoutStrip,
    (display_bounds, viewport): (IRect, IRect),
    config: &Config,
    commands: &mut Commands,
) {
    let limit = effective_stack_limit(config, viewport.height());
    if let Some(restored) =
        restore_tiled(entity, strip, RestoreTo::Home { limit }, viewport, commands)
    {
        // The column goes back to where it stood, as after a width change,
        // rather than where the maximized column was.
        if let Ok(mut entity_commands) = commands.get_entity(entity) {
            entity_commands.try_insert(WidthRun {
                anchor: restored.anchor,
            });
        }
        if let Ok(mut strip_commands) = commands.get_entity(strip_entity) {
            strip_commands.try_insert(MaximizeMorph(entity));
        }
    } else {
        let members = strip.tab_group(entity).unwrap_or_else(|| vec![entity]);
        debug!("maximizing window {entity}");
        let index = strip.index_of(entity).ok();
        let anchor = ViewportAnchor::of(
            frame,
            viewport,
            index == Some(0),
            index.is_some_and(|index| index + 1 == strip.len()),
            config.auto_center_for(display_bounds),
        );
        // A tiled window comes back to its share, not to the width an app that
        // wouldn't go narrower shows.
        let width_share = width_ratio
            .filter(|share| share.is_finite() && *share > 0.0)
            .map_or_else(
                || ViewportShare::of(frame.width(), viewport.width()),
                ViewportShare::from_share,
            );
        let before = Before::new(
            width_share,
            ViewportShare::of(frame.height(), viewport.height()),
            anchor,
        );
        match strip.maximize(entity, config.maximized_window_side().into(), before) {
            Ok(changed) => {
                if changed && let Ok(mut strip_commands) = commands.get_entity(strip_entity) {
                    strip_commands.try_insert(MaximizeMorph(entity));
                }
            }
            Err(err) => {
                debug!("no maximize: {err}");
                return;
            }
        }
        for &member in &members {
            commands.set_width_share(member, 1.0);
        }
        // A native resize the window was settling would otherwise adopt the
        // window's old size into the column it left.
        supersede_native_resize(&members, commands);
        commands.write_message(SaveSession);
    }
    commands.reshuffle_around(entity);
}

/// The frame that fills `visible`, a display's usable area, padding included.
fn filled(window: &Window, visible: IRect) -> IRect {
    let padding = IVec2::new(window.horizontal_padding(), window.vertical_padding());
    IRect::from_corners(visible.min - padding, visible.max + padding)
}

/// Reads the frame of a maximized floating window when it is pressed, and
/// fills the usable area of the display it is dropped on, unless it already
/// fills it.
///
/// macOS keeps a dropped window on the display under the pointer, so the
/// pointer at the release picks the display. The window is the one pressed,
/// because macOS can drop it short of the pointer: on a native rig Finder
/// ended 18 points below it.
fn fill_drop_display(
    mut messages: MessageReader<InputEvent>,
    mut pressed: Local<Option<Entity>>,
    mut windows: Query<(Entity, &mut Window, &mut FloatingMaximized)>,
    displays: Query<(&Display, Option<&DockPosition>)>,
    window_manager: Res<WindowManager>,
    time: Res<Time>,
    mut commands: Commands,
) {
    for InputEvent(event) in messages.read() {
        match event {
            Event::MouseDown {
                point,
                button: MouseButton::Left,
                window_id,
                ..
            } => {
                let window_id =
                    window_id.or_else(|| window_manager.find_window_at_point(point).ok());
                *pressed = windows
                    .iter_mut()
                    .find(|(_, window, _)| Some(window.id()) == window_id)
                    .map(|(entity, mut window, _)| {
                        // The engine stops reading a maximized floating
                        // window's moves, so an app may have moved it since.
                        if !window.write_pending() {
                            _ = window.update_frame();
                        }
                        entity
                    });
            }
            Event::MouseUp {
                point,
                button: MouseButton::Left,
                ..
            } => {
                let Some(entity) = pressed.take() else {
                    continue;
                };
                let Ok((_, mut window, mut maximized)) = windows.get_mut(entity) else {
                    continue;
                };
                if window.write_pending() || window.update_frame().ok() == Some(maximized.frame) {
                    continue;
                }
                let point = origin_from(*point);
                let Some(visible) = displays
                    .iter()
                    .find(|(display, _)| display.bounds().contains(point))
                    .map(|(display, dock)| display.visible_bounds(dock))
                else {
                    continue;
                };
                let frame = filled(&window, visible);
                if maximized.frame == frame {
                    continue;
                }
                debug!("fitting maximized window {} to {frame:?}", window.id());
                maximized.frame = frame;
                window.place(frame);
                if let Ok(mut entity_commands) = commands.get_entity(entity) {
                    entity_commands.try_insert(FrameHold {
                        until: time.elapsed() + FRAME_HOLD,
                    });
                }
            }
            _ => {}
        }
    }
}

/// Whether `point` is in the window's top bar: its title bar, toolbar, or
/// navigation bar.
fn in_top_bar(window: &Window, top_bar: Option<&TopBarHeight>, point: Origin) -> bool {
    let frame = window.shown_frame();
    let height = top_bar.map_or_else(
        || {
            window
                .top_bar_height()
                .ok()
                .flatten()
                .unwrap_or(FALLBACK_TOP_BAR_HEIGHT)
        },
        |top_bar| top_bar.0,
    );
    (frame.min.x..frame.max.x).contains(&point.x)
        && (frame.min.y..frame.min.y + height).contains(&point.y)
}

/// Where a floating window of `size` returns: `offset` from the usable
/// area's top-left corner, moved and shrunk as needed to stay inside it.
fn floating_frame(size: IVec2, offset: IVec2, visible: IRect, padding: IVec2) -> IRect {
    let area = IRect::from_corners(visible.min - padding, visible.max + padding);
    let size = size.min(area.size());
    let origin = (visible.min + offset).clamp(area.min, area.max - size);
    IRect::from_corners(origin, origin + size)
}

type Held<'w, 's> = Query<
    'w,
    's,
    (
        Entity,
        &'static mut Window,
        &'static Position,
        &'static Bounds,
        Option<&'static FloatingMaximized>,
        Option<&'static MaximizeRefused>,
        Ref<'static, FrameHold>,
    ),
>;

/// Puts a window back at the frame its last toggle gave it whenever the
/// window shows another frame until the hold ends, such as after the app's
/// own zoom.
///
/// A tiled window that keeps answering its maximized frame with a narrower
/// one has an app that refuses the width, as System Settings does. Its
/// maximize is undone, so it goes back to its column instead of standing at
/// the left of an empty one, and [`MaximizeRefused`] keeps it there.
#[derive(SystemParam)]
struct HoldFramesEnv<'w, 's> {
    displays: Query<'w, 's, (&'static Display, Option<&'static DockPosition>)>,
    gesture: Res<'w, PointerResize>,
    config: Res<'w, Config>,
    time: Res<'w, Time>,
    refusals: Local<'s, EntityHashMap<WidthRefusal>>,
}

fn hold_frames(
    mut windows: Held,
    mut strips: Query<(Entity, &mut LayoutStrip, &ChildOf)>,
    mut env: HoldFramesEnv,
    mut commands: Commands,
) {
    let now = env.time.elapsed();
    env.refusals.retain(|entity, _| windows.contains(*entity));
    for (entity, mut window, position, bounds, maximized, maximize_refused, hold) in &mut windows {
        // Wait until the toggle frame's layout and animate passes have committed
        // the new target frame; otherwise `UpdateSet::Events` sees the old
        // `Position` paired with a newly restored `Bounds` and writes a bogus
        // intermediate frame before the layout or picture cover even runs.
        // A new hold answers a new toggle, so widths refused before count
        // no more.
        if hold.is_changed() {
            env.refusals.remove(&entity);
            continue;
        }
        // The hold ends, and with it any count of the width refused.
        let ends = now >= hold.until;
        if ends {
            end_hold(entity, &mut env.refusals, &mut commands);
        }
        if window.write_pending() {
            continue;
        }
        let target = maximized.map_or_else(
            || IRect::from_corners(position.0, position.0 + bounds.0),
            |maximized| maximized.frame,
        );
        let Ok(frame) = window.update_frame() else {
            continue;
        };
        if maximize_refused.is_some_and(|refused| refused.cleared_by(frame.width()))
            && let Ok(mut entity_commands) = commands.get_entity(entity)
        {
            entity_commands.try_remove::<MaximizeRefused>();
        }
        if frame == target {
            if env.refusals.remove(&entity).is_some()
                && let Ok(mut entity_commands) = commands.get_entity(entity)
            {
                entity_commands.try_remove::<RefusingWidth>();
            }
            continue;
        }
        {
            // The user's edge resize is no zoom to undo. The hold ends here,
            // before the frame update, which takes the new size.
            if env.gesture.resizes(entity, now) {
                end_hold(entity, &mut env.refusals, &mut commands);
                continue;
            }
            // Only a window maximized in its strip can refuse the
            // maximized width: a restored one heads back to its column.
            let tiled_maximized = maximized.is_none()
                && strips
                    .iter()
                    .any(|(_, strip, _)| strip.maximized(entity).is_some());
            if !ends && tiled_maximized && frame.width() + REFUSED_SLACK < target.width() {
                let refusal = env.refusals.entry(entity).or_insert(WidthRefusal {
                    count: 0,
                    since: now,
                });
                refusal.count = refusal.count.saturating_add(1);
                if let Ok(mut entity_commands) = commands.get_entity(entity) {
                    entity_commands.try_insert(RefusingWidth);
                }
                if refusal.count >= REFUSALS
                    && now.saturating_sub(refusal.since) >= REFUSED_GRACE
                    && undo_refused_maximize(
                        entity,
                        (frame.width(), target.width()),
                        now,
                        &mut strips,
                        &env.displays,
                        &env.config,
                        &mut commands,
                    )
                {
                    env.refusals.remove(&entity);
                    continue;
                }
            } else if env.refusals.remove(&entity).is_some()
                && let Ok(mut entity_commands) = commands.get_entity(entity)
            {
                entity_commands.try_remove::<RefusingWidth>();
            }
            // Past the hold, an app that keeps refusing the frame its window
            // returns to gets a column that fits it.
            if ends
                && maximized.is_none()
                && strips.iter().any(|(_, strip, _)| strip.contains(entity))
                && let Ok(mut entity_commands) = commands.get_entity(entity)
            {
                entity_commands.try_insert(VerifyWindowSize::default());
            }
            debug!(
                "holding window {} at {target:?}, from {frame:?}",
                window.id()
            );
            approach(&mut window, frame, target);
        }
    }
}

/// Ends the frame hold of `entity`, and any count of the width its app
/// refused: a later write is no answer to the maximize.
fn end_hold(entity: Entity, refusals: &mut EntityHashMap<WidthRefusal>, commands: &mut Commands) {
    refusals.remove(&entity);
    if let Ok(mut entity_commands) = commands.get_entity(entity) {
        entity_commands.try_remove::<(FrameHold, RefusingWidth)>();
    }
}

/// Undoes the maximize of tiled window `entity`, whose app took `widths.0`
/// points of the `widths.1` its maximized column asked for. Returns the
/// owning strip entity when the undo succeeded, or `None` when the window is
/// not maximized in a strip.
fn undo_refused_maximize(
    entity: Entity,
    widths: (i32, i32),
    now: Duration,
    strips: &mut Query<(Entity, &mut LayoutStrip, &ChildOf)>,
    displays: &Query<(&Display, Option<&DockPosition>)>,
    config: &Config,
    commands: &mut Commands,
) -> bool {
    let Some((strip_entity, mut strip, child_of)) = strips
        .iter_mut()
        .find(|(_, strip, _)| strip.maximized(entity).is_some())
    else {
        return false;
    };
    let Ok((display, dock)) = displays.get(child_of.parent()) else {
        return false;
    };
    let viewport = display.actual_display_bounds(dock, config);
    let limit = effective_stack_limit(config, viewport.height());
    let Some(restored) = restore_tiled(
        entity,
        &mut strip,
        RestoreTo::Home { limit },
        viewport,
        commands,
    ) else {
        return false;
    };
    debug!(
        "window {entity} takes {} of the {} points of its maximized column: maximize undone",
        widths.0, widths.1
    );
    if let Ok(mut entity_commands) = commands.get_entity(entity) {
        entity_commands
            .try_insert((
                WidthRun {
                    anchor: restored.anchor,
                },
                MaximizeRefused {
                    viewport: viewport.size(),
                    accepted_width: widths.0,
                },
                // The frame it returns to is held as a restore's is: macOS
                // can ignore the small shrink back from the maximized height,
                // which the layout would otherwise take for a resize by hand.
                FrameHold {
                    until: now + FRAME_HOLD,
                },
            ))
            .try_remove::<RefusingWidth>();
    }
    if let Ok(mut strip_commands) = commands.get_entity(strip_entity) {
        strip_commands.try_insert(MaximizeMorph(entity));
    }
    commands.reshuffle_around(entity);
    true
}

/// Writes `target` to a window that shows `from`. A window that must get
/// shorter first ends [`EDGE_RELEASE`] above the target's bottom edge, and
/// the hold then grows it to the target. macOS ignores a small shrink that
/// leaves a window's bottom edge near the bottom of the screen, which is
/// where a slot usually ends, but lets a window grow into that zone. On a
/// native rig the zone reached between 22 and 42 points above the edge.
fn approach(window: &mut Window, from: IRect, target: IRect) {
    let lift = if from.height() > target.height() {
        EDGE_RELEASE.min(target.height() / 2)
    } else {
        0
    };
    window.place(IRect::from_corners(
        target.min,
        target.max.with_y(target.max.y - lift),
    ));
}

#[cfg(test)]
mod tests {
    use super::*;

    const VISIBLE: IRect = IRect {
        min: IVec2::new(0, 30),
        max: IVec2::new(1000, 800),
    };

    #[test]
    fn a_floating_window_returns_to_its_offset() {
        let frame = floating_frame(
            IVec2::new(300, 200),
            IVec2::new(100, 50),
            VISIBLE,
            IVec2::ZERO,
        );
        assert_eq!(frame, IRect::new(100, 80, 400, 280));
    }

    #[test]
    fn a_floating_window_past_the_display_edge_moves_back_inside() {
        let frame = floating_frame(
            IVec2::new(300, 200),
            IVec2::new(900, 700),
            VISIBLE,
            IVec2::ZERO,
        );
        assert_eq!(frame, IRect::new(700, 600, 1000, 800));
    }

    #[test]
    fn a_floating_window_larger_than_the_display_shrinks_to_fit() {
        let frame = floating_frame(
            IVec2::new(1200, 900),
            IVec2::new(-50, 0),
            VISIBLE,
            IVec2::new(4, 4),
        );
        assert_eq!(frame, IRect::new(-4, 26, 1004, 804));
    }
}
