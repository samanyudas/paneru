//! A press on an edge slice panel: the engine focuses the window the panel
//! shows and scrolls it into view, then posts the press again on the pressed
//! row once the window is there.

use std::time::Duration;

use bevy::app::{App, PostUpdate, Update};
use bevy::ecs::message::MessageReader;
use bevy::ecs::schedule::IntoScheduleConfigs as _;
use bevy::ecs::schedule::common_conditions::{on_message, resource_exists};
use bevy::ecs::system::SystemParam;
use bevy::prelude::{Commands, Entity, Has, Query, Res, Resource, Time, With};
use tracing::debug;

use crate::commands::{FocusSource, focus_with_verification};
use crate::ecs::layout::LayoutStrip;
use crate::ecs::params::Windows;
use crate::ecs::shared_edge::Slide;
use crate::ecs::{PostUpdateSet, RepositionMarker, ResizeMarker, SpawnCommandsExt as _, UpdateSet};
use crate::events::Event;
use crate::manager::{Display, Window, WindowManager, origin_from};
use crate::platform::slice_tap::{GIVE_UP, SlicePress};

#[derive(Resource, Debug)]
pub(crate) struct PendingPress {
    press: SlicePress,
    window: Entity,
    give_up_at: Duration,
}

pub(crate) fn register(app: &mut App) {
    app.add_systems(
        Update,
        reveal_pressed
            .in_set(UpdateSet::Input)
            .run_if(on_message::<Event>),
    )
    .add_systems(
        PostUpdate,
        deliver_press
            .in_set(PostUpdateSet::Ui)
            .run_if(resource_exists::<PendingPress>),
    );
}

/// Focuses and reveals the window of each press, as a focus command does.
/// A later press replaces an earlier one.
fn reveal_pressed(
    mut messages: MessageReader<Event>,
    windows: Windows,
    window_manager: Res<WindowManager>,
    time: Res<Time>,
    mut commands: Commands,
) {
    for event in messages.read() {
        let Event::SlicePress { press } = event else {
            continue;
        };
        commands.remove_resource::<PendingPress>();
        let Some((_, entity)) = windows.find(press.window_id) else {
            debug!(
                "edge slice press dropped: window {} is gone",
                press.window_id
            );
            window_manager.cancel_press(press.id);
            continue;
        };
        focus_with_verification(
            entity,
            windows.focused().map(|(_, e)| e),
            None,
            FocusSource::Other,
            &mut commands,
        );
        commands.reshuffle_around(entity);
        commands.insert_resource(PendingPress {
            press: *press,
            window: entity,
            give_up_at: time.elapsed() + GIVE_UP,
        });
        debug!(
            "edge slice press revealing: press {} window {}",
            press.id, press.window_id
        );
    }
}

#[derive(SystemParam)]
struct DeliverPressEnv<'w, 's> {
    covered: Query<'w, 's, &'static LayoutStrip, crate::ecs::strip_cover::UnderCover>,
    sliding: Query<'w, 's, (), With<Slide>>,
    displays: Query<'w, 's, &'static Display>,
    window_manager: Res<'w, WindowManager>,
    time: Res<'w, Time>,
}

/// Posts the press once its window rests on a display where the window
/// server sends the press to it, with no photo of it sliding or over it.
fn deliver_press(
    pending: Res<PendingPress>,
    windows: Query<(&Window, Has<RepositionMarker>, Has<ResizeMarker>)>,
    env: DeliverPressEnv,
    mut commands: Commands,
) {
    let press = &pending.press;
    if env.time.elapsed() >= pending.give_up_at {
        debug!(
            "edge slice press gave up: press {} window {} did not reach the pressed point",
            press.id, press.window_id
        );
        commands.remove_resource::<PendingPress>();
        return;
    }
    let Ok((window, moving, resizing)) = windows.get(pending.window) else {
        debug!(
            "edge slice press dropped: window {} is gone",
            press.window_id
        );
        env.window_manager.cancel_press(press.id);
        commands.remove_resource::<PendingPress>();
        return;
    };
    // A window under a picture cover sits where the move began until the
    // cover lifts, so its press waits for that.
    let under_cover = env
        .covered
        .iter()
        .any(|strip| strip.contains(pending.window));
    if moving
        || resizing
        || under_cover
        || env.sliding.contains(pending.window)
        || window.write_pending()
    {
        return;
    }
    let shown = window.shown_frame();
    if press.exact
        && (press.at.x < 0.0
            || press.at.y < 0.0
            || press.at.x >= f64::from(shown.width())
            || press.at.y >= f64::from(shown.height()))
    {
        debug!(
            "edge slice press dropped: press {} window {} shrank past ({:.0}, {:.0})",
            press.id, press.window_id, press.at.x, press.at.y
        );
        env.window_manager.cancel_press(press.id);
        commands.remove_resource::<PendingPress>();
        return;
    }
    let point = press.point_in(shown);
    let on_display = env
        .displays
        .iter()
        .any(|display| display.bounds().contains(origin_from(point)));
    if !on_display || env.window_manager.find_window_at_point(&point).ok() != Some(window.id()) {
        return;
    }
    env.window_manager.post_press(press, point);
    debug!(
        "edge slice press arrived: press {} window {} at ({:.0}, {:.0})",
        press.id, press.window_id, point.x, point.y
    );
    commands.remove_resource::<PendingPress>();
}
