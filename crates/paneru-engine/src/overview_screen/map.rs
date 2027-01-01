//! Draws the map below the cards, with the look of Miri's dock.

use objc2::rc::Retained;
use objc2_core_foundation::{CGPoint, CGRect, CGSize};
use objc2_quartz_core::CALayer;

use super::bar::round;
use super::icons::{Icon, Icons, icon_layer, set_icon};
use super::{Motion, PART, centre, color, fade_layer, flipped, move_layer, plain, scale_layer};
use crate::ecs::overview::layout::{DRect, count};
use crate::ecs::overview::map::{Kind, Map, Slot};
use crate::platform::{Pid, WinID};

const RING_GAP: f64 = 1.5;
const RING_WIDTH: f64 = 2.0;
const SLOT_RADIUS: f64 = 9.0;
/// An icon that lies behind the one in front of its stack.
const BEHIND_SCALE: f64 = 0.94;
const BEHIND_OPACITY: f32 = 0.82;
/// How far up the icon of the selected window goes in a stack of several apps.
const LIFT: f64 = 1.5;

pub(super) struct MapLayers {
    /// What the layers show.
    map: Map,
    /// The icons of each slot.
    icons: Vec<Vec<Retained<CALayer>>>,
    pub(super) layer: Retained<CALayer>,
    /// Around the slot of the selected window.
    ring: Retained<CALayer>,
}

impl MapLayers {
    /// The layers of `map`, in one that is `height` points high.
    pub(super) fn new(map: &Map, icons: &Icons, height: f64) -> Self {
        // It holds its parts at their places on the display.
        let layer = CALayer::new();
        let glass = |frame: DRect, radius, (white, alpha), z| {
            let part = plain(flipped(frame, height));
            round(&part, radius);
            part.setBackgroundColor(Some(&color(white, white, white, alpha)));
            part.setZPosition(z);
            layer.addSublayer(&part);
            part
        };
        let pill = glass(map.frame, map.frame.size().y / 2.6, (0.08, 0.42), -20.0);
        pill.setBorderWidth(1.0);
        pill.setBorderColor(Some(&color(1.0, 1.0, 1.0, 0.2)));
        if let Some(here) = map.here {
            glass(here, here.size().y / 2.6, (1.0, 0.2), -10.0);
        }
        let slots = map.slots.iter().map(|slot| {
            if slot.kind != Kind::OneWindow {
                let back = glass(slot.frame, SLOT_RADIUS * map.shrink, (1.0, 0.09), -5.0);
                back.setBorderWidth(0.75);
                back.setBorderColor(Some(&color(1.0, 1.0, 1.0, 0.14)));
            }
            let tiles = slot.tiles.iter().map(|tile| {
                let icon = icon_layer(icons.get(tile.pid), flipped(tile.frame, height));
                layer.addSublayer(&icon);
                icon
            });
            tiles.collect()
        });
        let slots = slots.collect();
        let ring = CALayer::new();
        ring.setBorderWidth(RING_WIDTH);
        ring.setBorderColor(Some(&color(1.0, 1.0, 1.0, 1.0)));
        ring.setZPosition(10.0);
        ring.setHidden(true);
        layer.addSublayer(&ring);
        let layers = Self {
            map: map.clone(),
            icons: slots,
            layer,
            ring,
        };
        layers.stack(None, height, Motion::Instant);
        layers
    }

    /// Shows `icon` for the app with process id `pid`.
    pub(super) fn set_icon(&self, pid: Pid, icon: &Icon, motion: Motion) {
        let tiles = self.map.slots.iter().flat_map(|slot| &slot.tiles);
        let icons = tiles.zip(self.icons.iter().flatten());
        for (_, layer) in icons.filter(|(tile, _)| tile.pid == pid) {
            set_icon(layer, icon, motion);
        }
    }

    /// Whether these layers show `map` as they are.
    pub(super) fn draws(&self, map: &Map) -> bool {
        self.map == *map
    }

    pub(super) fn select(&self, selected: Option<WinID>, height: f64, motion: Motion) {
        self.stack(selected, height, motion);
        let holds = |slot: &&Slot| selected.is_some_and(|window| slot.tile_of(window).is_some());
        let Some(slot) = self.map.slots.iter().find(holds) else {
            self.ring.setHidden(true);
            return;
        };
        let frame = flipped(slot.frame, height);
        let motion = if self.ring.isHidden() {
            Motion::Instant
        } else {
            motion
        };
        let around = 2.0 * (RING_GAP + RING_WIDTH);
        self.ring.setBounds(CGRect::new(
            CGPoint::ZERO,
            CGSize::new(frame.size.width + around, frame.size.height + around),
        ));
        let radius = SLOT_RADIUS * self.map.shrink;
        round(&self.ring, radius + RING_GAP + RING_WIDTH);
        self.ring.setHidden(false);
        move_layer(&self.ring, None, centre(frame), motion);
    }

    /// Puts one icon of each stack in front of the others: the last one of a
    /// fan, and among several apps the one of `selected`.
    fn stack(&self, selected: Option<WinID>, height: f64, motion: Motion) {
        for (slot, icons) in self.map.slots.iter().zip(&self.icons) {
            let chosen = selected.and_then(|window| slot.tile_of(window));
            let front = match slot.kind {
                Kind::OneWindow => continue,
                Kind::OneApp => slot.tiles.len() - 1,
                Kind::SeveralApps => chosen.unwrap_or(0),
            };
            let lifted = slot.kind == Kind::SeveralApps && chosen.is_some();
            let recedes = slot.kind == Kind::OneApp || lifted;
            for (index, (tile, icon)) in slot.tiles.iter().zip(icons).enumerate() {
                let is_front = index == front;
                icon.setZPosition(-count(index.abs_diff(front)));
                shade(icon, self.map.shrink);
                let (scale, opacity) = if recedes && !is_front {
                    (BEHIND_SCALE, BEHIND_OPACITY)
                } else {
                    (1.0, 1.0)
                };
                scale_layer(icon, None, (scale, scale), motion);
                fade_layer(icon, None, opacity, &PART, motion);
                let mut place = centre(flipped(tile.frame, height));
                if lifted && is_front {
                    place.y += LIFT * self.map.shrink;
                }
                move_layer(icon, None, place, motion);
            }
        }
    }
}

/// The shadow of an icon on the one behind it.
fn shade(layer: &CALayer, shrink: f64) {
    layer.setShadowColor(Some(&color(0.0, 0.0, 0.0, 1.0)));
    layer.setShadowOpacity(0.28);
    layer.setShadowRadius(3.0 * shrink);
    layer.setShadowOffset(CGSize::new(-1.5 * shrink, -shrink));
}
