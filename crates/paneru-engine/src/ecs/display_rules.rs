//! The `display` and the `virtual_workspace` of a `[windows]` rule, and the
//! `rules` display layout policy, which applies the `[windows]` rules again
//! after a display change.
//!
//! A window goes to the display its rule names only when that display is
//! present. Otherwise it stays where it is, so a rule never strands a window.
//!
//! A desktop counts only for a window that opens, and after a display change
//! under that policy. At any other time, a window is where the user wants it.

use bevy::ecs::change_detection::{DetectChangesMut, Mut};
use bevy::ecs::component::Component;
use bevy::ecs::entity::Entity;
use bevy::ecs::hierarchy::ChildOf;
use bevy::ecs::query::{Has, With, Without};
use bevy::ecs::system::RunSystemOnce;
use bevy::ecs::world::World;
use bevy::math::IRect;
use tracing::{debug, warn};

use super::display::{compact_workspace_strips, new_column_width, pending_size, shown_strip};
use super::display_homes::{Arrival, WIDTH_TOLERANCE, apply};
use super::layout::{ExposeFocusedSurvivorAfterRemoval, LayoutStrip};
use super::native_membership::{NativeMembership, shown_on_another_display};
use super::scroll::absorb_inserted_column;
use super::workspace::desktops::{
    arrive_out_of_view, desktop_at, focus_if_empty_active, send_from,
};
use super::workspace::focus_hold::{stay_when_hidden, window_took_keyboard};
use super::workspace::is_in_fullscreen_space;
use super::{
    Bounds, DockPosition, FocusedMarker, LaunchWindows, LayoutPosition, NativeFullscreenMarker,
    Position, RepositionMarker, ResizeMarker, Scrolling, SelectedVirtualMarker, SpawnCommandsExt,
    Unmanaged, VerifyWindowPosition, WindowProperties,
};
use crate::config::{Config, DisplayTarget};
use crate::manager::{Application, Display, Origin, Size, Window, WindowManager};
use crate::platform::WinID;
use crate::util::round_px;

/// Applies the `[windows]` rules to every open window after a display
/// change, under the `rules` policy: floating or tiled, then the display and
/// the desktop, then the width and the column index.
pub(crate) fn apply_after_display_change(world: &mut World) {
    if let Err(err) = world.run_system_once(super::triggers::reapply_window_rules) {
        warn!("can not apply the window rules after a display change: {err}");
    }
    world.flush();
}

/// What a rule asks of a window's place, once it is floating or tiled.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum RuleScope {
    /// Only the display.
    Display,
    /// The display and the desktop, for a window that has just opened.
    Opening,
    /// The display, the desktop, the width, and the column index.
    All,
}

impl RuleScope {
    /// For window `id`, which the engine has just found. One that was there
    /// before the engine keeps its desktop.
    pub(crate) fn of_new_window(id: WinID, launch: Option<&LaunchWindows>) -> Self {
        if launch.is_some_and(|launch| launch.is_open_since_launch(id)) {
            Self::Display
        } else {
            Self::Opening
        }
    }

    /// Whether `properties` ask for a place.
    pub(crate) fn has_place_in(self, properties: &WindowProperties) -> bool {
        match self {
            Self::Display => properties.display_target().is_some(),
            Self::Opening => {
                properties.display_target().is_some() || properties.desktop().is_some()
            }
            Self::All => true,
        }
    }
}

/// Remembers a display-rule placement that was skipped while a window was
/// minimized or hidden, so it runs once the window becomes visible.
#[derive(Component, Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct DeferredDisplayRule(pub(crate) RuleScope);

/// Records deferred rule placement for `entity`, with the wider scope if one was
/// already queued.
pub(crate) fn defer(world: &mut World, entity: Entity, scope: RuleScope) {
    let Ok(mut entry) = world.get_entity_mut(entity) else {
        return;
    };
    let merged = entry
        .get::<DeferredDisplayRule>()
        .map_or(scope, |existing| existing.0.max(scope));
    entry.insert(DeferredDisplayRule(merged));
}

/// Runs any deferred display-rule placement once `entity` becomes visible.
pub(crate) fn apply_deferred(world: &mut World, entity: Entity) {
    let Some(DeferredDisplayRule(scope)) = world
        .get_entity_mut(entity)
        .ok()
        .and_then(|mut entry| entry.take::<DeferredDisplayRule>())
    else {
        return;
    };
    let Some(app_entity) = world.get::<ChildOf>(entity).map(ChildOf::parent) else {
        return;
    };
    let (Some(window), Some(app)) = (
        world.get::<Window>(entity),
        world.get::<Application>(app_entity),
    ) else {
        return;
    };
    let properties = WindowProperties::new(app, window, world.resource::<Config>());
    if scope.has_place_in(&properties) {
        place(world, entity, &properties, scope);
    }
}

/// Applies the place `properties` give the window `entity`, as `scope` says.
pub(crate) fn place(
    world: &mut World,
    entity: Entity,
    properties: &WindowProperties,
    scope: RuleScope,
) {
    // Floating or tiling the window, queued before this, happens first.
    world.flush();
    let desktop = properties.desktop().filter(|_| scope > RuleScope::Display);
    let is_there = match properties.display_target() {
        Some(target) => to_display(world, entity, target, desktop, properties, scope),
        None => true,
    };
    if is_there && let Some(desktop) = desktop {
        to_desktop(world, entity, desktop, properties, scope);
    }
    if scope == RuleScope::All {
        fit(world, entity, properties);
    }
    world.flush();
}

/// Applies the place `properties` give `entity`, a window that has just opened.
/// One that goes out of view does not take the user along.
pub(crate) fn place_new_window(
    world: &mut World,
    entity: Entity,
    properties: &WindowProperties,
    scope: RuleScope,
) {
    let check_hidden = scope > RuleScope::Display && properties.desktop().is_some();
    let had_keyboard = check_hidden && window_took_keyboard(world, entity);
    place(world, entity, properties, scope);
    if check_hidden {
        stay_when_hidden(world, entity, had_keyboard);
    }
}

/// Sends tiled `entity` to the desktop `number` of its display, counted from 0.
fn to_desktop(
    world: &mut World,
    entity: Entity,
    number: u32,
    properties: &WindowProperties,
    scope: RuleScope,
) {
    if world.get::<Unmanaged>(entity).is_some() {
        return;
    }
    let Some(source) = strip_of(world, entity) else {
        return;
    };
    let Some(target) = desktop_at(world, source, number) else {
        debug!("window {entity} stays, as no desktop there is number {number}");
        return;
    };
    if target != source {
        debug!("moving window {entity} to desktop {number}, as its rule says");
        send_from(world, source, entity, target, scope == RuleScope::All);
    }
    if let Some(index) = properties.insertion() {
        let keep_place = world.get::<SelectedVirtualMarker>(target).is_some()
            && (properties.dont_focus()
                || !world
                    .get::<ChildOf>(entity)
                    .and_then(|parent| world.get::<Application>(parent.parent()))
                    .is_some_and(|app| app.is_frontmost()));
        let focused_index = keep_place
            .then(|| {
                focused_in(world, target)
                    .filter(|&focused| focused != entity)
                    .and_then(|focused| world.get::<LayoutStrip>(target)?.index_of(focused).ok())
            })
            .flatten();
        let before_index = world
            .get::<LayoutStrip>(target)
            .and_then(|strip| strip.index_of(entity).ok());
        move_to_index(world, target, entity, index);
        if let (Some(focused_idx), Some(was_at)) = (focused_index, before_index)
            && index <= focused_idx
            && was_at > focused_idx
            && let Some(width) = pending_size(world, entity).map(|size| size.x)
        {
            keep_focus_in_place(world, target, index, width);
        }
    }
}

/// The strip holding `entity`, unless the window is in native full screen.
fn strip_of(world: &mut World, entity: Entity) -> Option<Entity> {
    let (strip, space_id) = world
        .query::<(Entity, &LayoutStrip, Has<NativeFullscreenMarker>)>()
        .iter(world)
        .find(|(_, strip, fullscreen)| !fullscreen && strip.contains(entity))
        .map(|(entity, strip, _)| (entity, strip.id()))?;
    // A window that opened in full screen before `SpaceChanged` arrived can
    // still sit on an ordinary strip while macOS already shows it on a
    // full-screen Space.
    let id = world.get::<Window>(entity)?.id();
    let active_spaces = world
        .query::<&Display>()
        .iter(world)
        .filter_map(|display| {
            world
                .resource::<WindowManager>()
                .active_display_space(display.id())
                .ok()
        })
        .collect::<Vec<_>>();
    let window_manager = world.resource::<WindowManager>();
    let in_full_screen = std::iter::once(space_id)
        .chain(active_spaces)
        .any(|space| is_in_fullscreen_space(window_manager, space, id));
    (!in_full_screen).then_some(strip)
}

fn viewport(world: &World, display: Entity) -> Option<IRect> {
    let dock = world.get::<DockPosition>(display);
    let config = world.resource::<Config>();
    Some(
        world
            .get::<Display>(display)?
            .actual_display_bounds(dock, config),
    )
}

/// The first present display `target` names, from `displays` in left to
/// right order.
fn resolve<T: Copy>(target: &DisplayTarget, displays: &[(T, &Display)]) -> Option<T> {
    let found = |test: &dyn Fn(&Display) -> bool| {
        displays
            .iter()
            .find(|(_, display)| test(display))
            .map(|(found, _)| *found)
    };
    match target {
        DisplayTarget::BuiltIn => found(&Display::is_builtin),
        DisplayTarget::External => found(&|display| !display.is_builtin()),
        DisplayTarget::Main => {
            found(&Display::is_main).or_else(|| displays.first().map(|(found, _)| *found))
        }
        DisplayTarget::Named(name) => found(&|display| {
            display
                .uuid()
                .is_some_and(|uuid| uuid.eq_ignore_ascii_case(name))
        })
        .or_else(|| {
            found(&|display| {
                display
                    .name()
                    .is_some_and(|shown| shown.eq_ignore_ascii_case(name))
            })
        }),
    }
}

/// Moves `entity` to the display `target` names, when it is present and the
/// window is on another one, and there to the desktop `desktop`, counted from
/// 0, or the shown one. Returns whether `entity` is now on `target`.
fn to_display(
    world: &mut World,
    entity: Entity,
    target: &DisplayTarget,
    desktop: Option<u32>,
    properties: &WindowProperties,
    scope: RuleScope,
) -> bool {
    let mut displays = world
        .query::<(Entity, &Display)>()
        .iter(world)
        .collect::<Vec<_>>();
    displays.sort_by_key(|(_, display)| {
        let bounds = display.physical_bounds();
        (bounds.min.x, bounds.min.y, display.id())
    });
    let Some(display) = resolve(target, &displays) else {
        debug!("the display of window {entity}'s rule ({target:?}) is absent");
        return false;
    };
    match world.get::<Unmanaged>(entity) {
        None => tiled_to_display(world, entity, display, desktop, properties, scope),
        Some(Unmanaged::Floating) => {
            floating_to_display(world, entity, display, properties);
            true
        }
        Some(Unmanaged::Minimized | Unmanaged::Hidden) => false,
    }
}

/// Moves tiled `entity`, with its native tabs, into the strip `display`
/// shows, or that of desktop `desktop` there, at the rule's index or after the
/// last column. Returns whether `entity` is now on `display`.
fn tiled_to_display(
    world: &mut World,
    entity: Entity,
    display: Entity,
    desktop: Option<u32>,
    properties: &WindowProperties,
    scope: RuleScope,
) -> bool {
    let Some(source) = strip_of(world, entity) else {
        return false;
    };
    let Some(source_display) = world.get::<ChildOf>(source).map(ChildOf::parent) else {
        return false;
    };
    if source_display == display {
        hold_if_shown_elsewhere(world, entity, source, display);
        return true;
    }
    let Some(id) = world.get::<Display>(display).map(Display::id) else {
        return false;
    };
    let strips = world
        .query_filtered::<(Entity, &LayoutStrip, Has<SelectedVirtualMarker>), Without<NativeFullscreenMarker>>()
        .iter(world)
        .collect::<Vec<_>>();
    let Some(shown) = shown_strip(world.resource::<WindowManager>(), id, strips) else {
        debug!("display {id} shows no strip, so window {entity} stays");
        return false;
    };
    let desktop = desktop.and_then(|number| desktop_at(world, shown, number));
    let target = desktop.unwrap_or(shown);
    let (Some(source_viewport), Some(target_viewport)) =
        (viewport(world, source_display), viewport(world, display))
    else {
        return false;
    };
    let Some(strip) = world.get::<LayoutStrip>(source) else {
        return false;
    };
    let members = strip.tab_group(entity).unwrap_or_else(|| vec![entity]);
    let maximized = strip.maximized(entity).is_some();
    let Some(column) = strip
        .index_of(entity)
        .ok()
        .and_then(|index| strip.copy_column(index))
        .and_then(|column| column.retain(|window| members.contains(&window)))
    else {
        return false;
    };
    let gap = properties
        .insertion()
        .unwrap_or_else(|| world.get::<LayoutStrip>(target).map_or(0, LayoutStrip::len));
    let width = properties.fixed_width_ratio().map_or_else(
        || {
            if let Some(share) = world.get::<crate::ecs::WidthRatio>(entity).map(|w| w.0) {
                round_px(share * f64::from(target_viewport.width()))
                    .clamp(1, target_viewport.width())
            } else {
                // A resize still under way, such as the one a display change just
                // queued, is the width the window has on its source display.
                let width = pending_size(world, entity).map_or(0, |size| size.x);
                new_column_width(width, source_viewport, target_viewport)
            }
        },
        |ratio| round_px(ratio * f64::from(target_viewport.width())),
    );
    if let Some(ratio) = properties.fixed_width_ratio() {
        for &member in &members {
            world.commands().set_width_share(member, ratio);
        }
    }
    // A column that lands at or before the focused column of `target` would
    // push it right, past the display's edge when it is full width.
    let focused_index = focused_in(world, target)
        .filter(|focused| !members.contains(focused))
        .and_then(|focused| world.get::<LayoutStrip>(target)?.index_of(focused).ok());
    let target_was_empty = world
        .get::<LayoutStrip>(target)
        .is_some_and(LayoutStrip::is_empty);
    debug!("moving window {entity} to display {id}, as its rule says");
    let size = Size::new(width, target_viewport.height());
    for space in apply(world, vec![Arrival::crossing(target, gap, column, size)]) {
        compact_workspace_strips(world, space);
    }
    if scope == RuleScope::All
        && let Ok(mut source_entity) = world.get_entity_mut(source)
    {
        source_entity.insert(ExposeFocusedSurvivorAfterRemoval);
    }
    if target == shown {
        if focused_index.is_some_and(|index| gap <= index) {
            let slot_width = if maximized {
                target_viewport.width()
            } else {
                width
            };
            keep_focus_in_place(world, target, gap, slot_width);
        }
        if target_was_empty && scope == RuleScope::All {
            focus_if_empty_active(world, display, target, entity);
        }
    } else {
        arrive_out_of_view(world, source, &members, target);
    }
    hold_on_display(world, entity, members, target);
    true
}

/// Shifts the strip `target` left by the `width` of the column it just took
/// at `gap`, so its focused column stays where it is on screen.
fn keep_focus_in_place(world: &mut World, target: Entity, gap: usize, width: i32) {
    world.resource_scope(|world, config: Mut<Config>| {
        if let Ok((strip, mut position, reposition, scrolling)) = world
            .query::<(
                &LayoutStrip,
                &mut Position,
                Option<&mut RepositionMarker>,
                Option<&mut Scrolling>,
            )>()
            .get_mut(world, target)
        {
            absorb_inserted_column(
                strip,
                gap,
                width,
                &mut position,
                reposition.map(Mut::into_inner),
                scrolling.map(Mut::into_inner),
                &config,
            );
        }
    });
}

/// Moves `entity`, already in a strip of `display`, onto it when its frame is
/// still on another display: a new window whose Space macOS had yet to list
/// joins the active strip, which can be on another display than its frame.
fn hold_if_shown_elsewhere(world: &mut World, entity: Entity, strip: Entity, display: Entity) {
    let members = world
        .get::<LayoutStrip>(strip)
        .and_then(|strip| strip.tab_group(entity))
        .unwrap_or_else(|| vec![entity]);
    if !members
        .iter()
        .any(|member| shown_on_another_display(world, *member, display))
    {
        return;
    }
    debug!("window {entity} is on another display than its strip, moving it there");
    for &member in &members {
        // The layout writes the frame again, even at the place it had.
        if let Some(mut layout) = world.get_mut::<LayoutPosition>(member) {
            layout.set_changed();
        }
    }
    hold_on_display(world, entity, members, strip);
}

/// Keeps `members`, which a rule just put in a strip of another display, on
/// that display. A newly launched app can drop the first frame write, and an
/// app such as T3 Code or Notion puts its window back on the display it
/// opened on for about a second, so the write is checked and the window is
/// sent back while the placement holds. The strip `target` scrolls the
/// window into view, as a display that is already full would otherwise tuck
/// it past its edge, unless `target` is hidden or holds another focused window. The
/// window then waits past the edge, the focus handler scrolls it into view
/// if it takes focus, and macOS files it in the display's Space once it is
/// in view.
fn hold_on_display(world: &mut World, entity: Entity, members: Vec<Entity>, target: Entity) {
    for &member in &members {
        world
            .entity_mut(member)
            .insert(VerifyWindowPosition::default());
    }
    let shown = world.get::<SelectedVirtualMarker>(target).is_some()
        && focused_in(world, target).is_none_or(|focused| members.contains(&focused));
    world
        .resource_mut::<NativeMembership>()
        .placed(members, None, true);
    if shown {
        world.commands().ensure_visible(entity);
    }
}

/// The focused window, when the strip `strip` holds it.
fn focused_in(world: &mut World, strip: Entity) -> Option<Entity> {
    let focused = world
        .query_filtered::<Entity, With<FocusedMarker>>()
        .single(world)
        .ok()?;
    world
        .get::<LayoutStrip>(strip)
        .is_some_and(|strip| strip.contains(focused))
        .then_some(focused)
}

/// Moves floating `entity` inside the usable area of `display`: into the
/// rule's grid cell, or centred and no larger than the area.
fn floating_to_display(
    world: &mut World,
    entity: Entity,
    display: Entity,
    properties: &WindowProperties,
) {
    let pending_position = world.get::<RepositionMarker>(entity).map(|marker| marker.0);
    let pending_size = world.get::<ResizeMarker>(entity).map(|marker| marker.0);
    let (Some(position), Some(bounds), Some(area)) = (
        pending_position.or_else(|| world.get::<Position>(entity).map(|position| position.0)),
        pending_size.or_else(|| world.get::<Bounds>(entity).map(|bounds| bounds.0)),
        viewport(world, display),
    ) else {
        return;
    };
    let center = IRect::from_corners(position, position + bounds).center();
    let on_display = world
        .get::<Display>(display)
        .is_some_and(|display| display.bounds().contains(center));
    if on_display {
        return;
    }
    let frame = properties.grid_ratios().map_or_else(
        || {
            let size = bounds.min(area.size());
            IRect::from_center_size(area.center(), size)
        },
        |(x, y, width, height)| {
            let scale = |ratio: f64, length: i32| round_px(f64::from(length) * ratio);
            let min = area.min + Origin::new(scale(x, area.width()), scale(y, area.height()));
            IRect::from_corners(
                min,
                min + Size::new(scale(width, area.width()), scale(height, area.height())),
            )
        },
    );
    debug!("moving floating window {entity} to {frame:?}, as its rule says");
    let mut commands = world.commands();
    commands.reposition_entity(entity, frame.min);
    if frame.size() != bounds || pending_size.is_some() {
        commands.resize_entity(entity, frame.size());
    }
}

/// Gives tiled `entity` the width and the column index its rule sets.
fn fit(world: &mut World, entity: Entity, properties: &WindowProperties) {
    if world.get::<Unmanaged>(entity).is_some() {
        return;
    }
    let Some(strip_entity) = strip_of(world, entity) else {
        return;
    };
    if let Some(ratio) = properties.fixed_width_ratio()
        && let Some(display) = world.get::<ChildOf>(strip_entity).map(ChildOf::parent)
        && let Some(viewport) = viewport(world, display)
    {
        let pending = world.get::<ResizeMarker>(entity).map(|marker| marker.0);
        if let Some(bounds) = pending.or_else(|| world.get::<Bounds>(entity).map(|bounds| bounds.0))
        {
            let width = round_px(ratio * f64::from(viewport.width()));
            if (bounds.x - width).abs() > WIDTH_TOLERANCE {
                world.commands().resize_entity(entity, bounds.with_x(width));
            }
            world.commands().set_width_share(entity, ratio);
        }
    }
    if let Some(index) = properties.insertion() {
        move_to_index(world, strip_entity, entity, index);
    }
}

fn move_to_index(world: &mut World, strip: Entity, entity: Entity, index: usize) {
    let Some(mut strip) = world.get_mut::<LayoutStrip>(strip) else {
        return;
    };
    let Ok(mut at) = strip.index_of(entity) else {
        return;
    };
    let index = index.min(strip.len().saturating_sub(1));
    // Adjacent swaps keep every other column in its order, and a stack's heights
    // as they are.
    while at < index {
        strip.swap(at, at + 1);
        at += 1;
    }
    while at > index {
        strip.swap(at - 1, at);
        at -= 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn display(id: u32, x: i32, uuid: &str, name: &str, builtin: bool) -> Display {
        Display::new(id, IRect::new(x, 0, x + 1000, 800), 0)
            .with_uuid(Some(uuid.to_owned()))
            .with_name(Some(name.to_owned()))
            .with_builtin(builtin)
    }

    #[test]
    fn a_rule_display_resolves_to_the_first_present_display_it_names() {
        let laptop = display(1, -1000, "L-UUID", "Built-in Retina Display", true);
        let left = display(2, 0, "A-UUID", "Monitor A", false);
        let right = display(3, 1000, "B-UUID", "Monitor A", false);
        let displays = [(1, &laptop), (2, &left), (3, &right)];
        let named = |name: &str| DisplayTarget::Named(name.to_owned());

        assert_eq!(resolve(&DisplayTarget::BuiltIn, &displays), Some(1));
        assert_eq!(resolve(&DisplayTarget::External, &displays), Some(2));
        assert_eq!(resolve(&DisplayTarget::Main, &displays), Some(2));
        assert_eq!(resolve(&named("b-uuid"), &displays), Some(3));
        assert_eq!(resolve(&named("monitor a"), &displays), Some(2));
        assert_eq!(resolve(&named("Monitor C"), &displays), None);
        assert_eq!(
            resolve(&DisplayTarget::BuiltIn, &displays[1..]),
            None,
            "an absent display leaves the window where it is"
        );
        assert_eq!(
            resolve(&DisplayTarget::Main, &[(1, &laptop)]),
            Some(1),
            "without a display at the origin, main is the first display"
        );
    }
}
