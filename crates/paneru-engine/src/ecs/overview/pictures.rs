//! The pictures in the desktop bar: the windows of each stop, and the wallpaper
//! behind them. Both only when the cards show pictures, too.

use bevy::math::{DVec2, IVec2};
use objc2_core_graphics::CGDirectDisplayID;
use std::collections::{HashMap, HashSet};
use std::time::Duration;

use super::{Overview, OverviewScreen, Session, TURN};
use crate::ecs::slice_photos::{Photo, PhotoError};
use crate::platform::WinID;

/// How wide the picture of a wallpaper is, in points: a stop of the bar with
/// some room.
const WALLPAPER_WIDTH: f64 = 160.0;

/// What was asked for since the overview opened.
#[derive(Debug, Default)]
pub(super) struct AskedForBar {
    windows: HashSet<WinID>,
    wallpapers: HashSet<CGDirectDisplayID>,
}

impl Session {
    /// Asks for a picture of each window in a bar that has had no card, and so
    /// none of a larger size.
    pub(super) fn photograph_bars(&mut self, screen: &mut dyn OverviewScreen) {
        let with_card = self.asked.iter().map(|(_, window)| *window);
        self.asked_for_bar.windows.extend(with_card);
        for row in &self.scene.rows {
            let windows = row.bar.windows().collect::<HashMap<_, _>>();
            for (window, size) in windows {
                if self.asked_for_bar.windows.insert(window) {
                    let size = size.round().as_ivec2().max(IVec2::ONE);
                    screen.photograph(window, size, row.display, self.generation);
                }
            }
        }
    }

    /// Asks once for the wallpaper of each display, when it rests on a desktop:
    /// behind a window in full screen macOS shows black, and on the way from one
    /// desktop to another it shows parts of both.
    pub(super) fn photograph_wallpapers(
        &mut self,
        screen: &mut dyn OverviewScreen,
        now: Duration,
        switches: bool,
    ) {
        let rests = !switches && self.turned.is_none_or(|at| now >= at + TURN);
        if !self.previews || !rests {
            return;
        }
        for row in self
            .scene
            .rows
            .iter()
            .filter(|row| row.bar.is_on_a_desktop())
        {
            if self.asked_for_bar.wallpapers.insert(row.display) {
                let size = row.bounds.size().as_dvec2().max(DVec2::ONE);
                let size = DVec2::new(WALLPAPER_WIDTH, WALLPAPER_WIDTH * size.y / size.x);
                let size = size.round().as_ivec2().max(IVec2::ONE);
                screen.photograph_wallpaper(row.display, size, self.generation);
            }
        }
    }
}

impl Overview {
    pub(super) fn receive_wallpaper(
        &mut self,
        display: CGDirectDisplayID,
        generation: u32,
        result: &Result<Photo, PhotoError>,
        screen: &mut dyn OverviewScreen,
    ) {
        let Some(session) = self.session_with_pictures(generation) else {
            return;
        };
        match result {
            Ok(photo) => screen.set_wallpaper(display, photo),
            Err(PhotoError::Refused) => session.drop_photos(screen),
            Err(_) => {}
        }
    }
}
