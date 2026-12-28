//! The map below the cards: the whole strip as a line of app icons.

use objc2::rc::Retained;
use objc2_core_foundation::CGPoint;
use objc2_quartz_core::CALayer;

use super::icons::{Icons, icon_layer, set_icon};
use super::{Motion, centre, color, flipped, move_layer, plain};
use crate::ecs::overview::RowScene;
use crate::ecs::overview::layout::{DRect, Map};
use crate::platform::{Pid, WinID};

const RING_GAP: f64 = 2.0;
const RING_WIDTH: f64 = 2.5;

pub(super) struct MapLayers {
    /// What the layers show.
    map: Map,
    apps: Vec<Pid>,
    /// The icon of each of `apps`.
    icons: Vec<Retained<CALayer>>,
    pub(super) layer: Retained<CALayer>,
    /// Around the selected window's icon.
    ring: Retained<CALayer>,
}

/// The process ids of the apps that `map` shows, in its order.
fn apps(map: &Map, row: &RowScene) -> Vec<Pid> {
    let app = |window| row.cards.iter().find(|card| card.window == window);
    let icons = map.icons.iter();
    icons
        .map(|icon| app(icon.window).map_or(0, |card| card.pid))
        .collect()
}

impl MapLayers {
    /// The map of `row`, in a layer `height` points high, if it has one.
    pub(super) fn new(row: &RowScene, icons: &Icons, height: f64) -> Option<Self> {
        let map = row.map.clone()?;
        let apps = apps(&map, row);
        // It holds its parts at their places on the display.
        let layer = CALayer::new();
        let glass = |frame: DRect, white, alpha| {
            let part = plain(flipped(frame, height));
            part.setCornerRadius(frame.size().y / 2.6);
            part.setBackgroundColor(Some(&color(white, white, white, alpha)));
            layer.addSublayer(&part);
            part
        };
        let pill = glass(map.frame, 0.08, 0.42);
        pill.setBorderWidth(1.0);
        pill.setBorderColor(Some(&color(1.0, 1.0, 1.0, 0.2)));
        if let Some(here) = map.here {
            glass(here, 1.0, 0.2);
        }
        let icons = map.icons.iter().zip(&apps).map(|(icon, pid)| {
            let part = icon_layer(icons.get(*pid), flipped(icon.frame, height));
            layer.addSublayer(&part);
            part
        });
        let icons = icons.collect();
        let ring = CALayer::new();
        ring.setBorderWidth(RING_WIDTH);
        ring.setBorderColor(Some(&color(1.0, 1.0, 1.0, 1.0)));
        ring.setHidden(true);
        layer.addSublayer(&ring);
        Some(Self {
            map,
            apps,
            icons,
            layer,
            ring,
        })
    }

    /// Shows the icon of the app with process id `pid`, if there is one now.
    pub(super) fn set_icon(&self, pid: Pid, icons: &Icons, motion: Motion) {
        let Some(icon) = icons.get(pid) else {
            return;
        };
        for (_, layer) in self
            .apps
            .iter()
            .zip(&self.icons)
            .filter(|(app, _)| **app == pid)
        {
            set_icon(layer, icon, motion);
        }
    }

    /// Whether these layers can show `row` as they are.
    pub(super) fn draws(&self, row: &RowScene) -> bool {
        row.map.as_ref() == Some(&self.map) && self.apps == apps(&self.map, row)
    }

    pub(super) fn select(&self, selected: Option<WinID>, height: f64, motion: Motion) {
        let icon = self
            .map
            .icons
            .iter()
            .find(|icon| Some(icon.window) == selected);
        let Some(icon) = icon else {
            self.ring.setHidden(true);
            return;
        };
        let mut frame = flipped(icon.frame, height);
        let motion = if self.ring.isHidden() {
            Motion::Instant
        } else {
            motion
        };
        frame.origin = CGPoint::ZERO;
        frame.size.width += 2.0 * (RING_GAP + RING_WIDTH);
        frame.size.height += 2.0 * (RING_GAP + RING_WIDTH);
        self.ring.setBounds(frame);
        self.ring.setCornerRadius(frame.size.width / 3.4);
        self.ring.setHidden(false);
        move_layer(
            &self.ring,
            None,
            centre(flipped(icon.frame, height)),
            motion,
        );
    }
}
