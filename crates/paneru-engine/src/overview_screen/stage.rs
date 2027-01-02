//! Everything of the overview that belongs to one desktop: the cards, the shelf,
//! the map, and the sheet of glass behind them. When the user goes to another
//! desktop, the old stage slides away to the side and the new one comes after
//! it, below the desktop bar, which stays.

use bevy::math::DVec2;
use objc2::rc::Retained;
use objc2_app_kit::{NSFontWeightRegular, NSFontWeightSemibold};
use objc2_core_foundation::{CGPoint, CGRect, CGSize};
use objc2_foundation::{NSNumber, ns_string};
use objc2_quartz_core::{
    CALayer, CAMediaTiming as _, CASpringAnimation, kCAAlignmentCenter, kCAFillModeBackwards,
};

use super::card::{self, text_line};
use super::texts::{Text, Texts};
use super::{MIRI_SPEED, color, plain, transact};
use crate::ecs::overview::bar::Bar;
use bevy::ecs::entity::Entity;

/// How long the spring of a slide takes to respond at Miri's own animation
/// speed, in seconds.
const RESPONSE: f64 = 0.26;
/// The space between two stages.
const GAP: f64 = 48.0;

/// Which way the stages go.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Way {
    Left,
    Right,
}

impl Way {
    /// The way from desktop `from` to desktop `to` in `bar`. None when it is the
    /// same one, or `from` is gone. Nor does a window in full screen slide:
    /// macOS slides its whole Space.
    pub(super) fn between(bar: &Bar, from: Entity, to: Entity) -> Option<Self> {
        let place = |stop| {
            bar.tabs.iter().position(|tab| {
                let here = tab.picture.stop;
                here.strip == stop && here.full_screen.is_none()
            })
        };
        let (from, to) = (place(from)?, place(to)?);
        (from != to).then_some(if to > from { Self::Left } else { Self::Right })
    }

    /// How far a stage of `width` goes, to the right.
    fn travel(self, width: f64) -> f64 {
        match self {
            Self::Left => -(width + GAP),
            Self::Right => width + GAP,
        }
    }
}

pub(super) struct Stage {
    pub(super) layer: Retained<CALayer>,
    /// Holds `screen` and the strip's cards, and moves as the row pans.
    pub(super) strip: Retained<CALayer>,
    pub(super) shelf: Retained<CALayer>,
    /// The display itself, as a sheet of glass behind the cards of what it
    /// shows now.
    pub(super) screen: Retained<CALayer>,
    /// The text on `screen` of a desktop without windows.
    pub(super) empty: Retained<CALayer>,
}

impl Stage {
    /// A stage on a display of `size`, whose glass is as large as `glass`.
    pub(super) fn new(size: DVec2, glass: DVec2, texts: &Texts, scale: f64) -> Self {
        let whole = CGRect::new(CGPoint::ZERO, CGSize::new(size.x, size.y));
        let layer = plain(whole);
        // A wide strip must not show beside a stage that slides.
        layer.setMasksToBounds(true);
        let (strip, shelf) = (plain(whole), plain(whole));
        let glass = CGSize::new(glass.x, glass.y);
        let screen = plain(CGRect::new(CGPoint::ZERO, glass));
        screen.setCornerRadius(card::RADIUS + 4.0);
        screen.setBackgroundColor(Some(&color(1.0, 1.0, 1.0, 0.12)));
        screen.setBorderWidth(1.0);
        screen.setBorderColor(Some(&color(1.0, 1.0, 1.0, 0.22)));
        screen.setZPosition(-1.0);
        let empty = empty_text(glass, texts, scale);
        empty.setHidden(true);
        screen.addSublayer(&empty);
        strip.addSublayer(&screen);
        layer.addSublayer(&strip);
        layer.addSublayer(&shelf);
        Self {
            layer,
            strip,
            shelf,
            screen,
            empty,
        }
    }

    /// Where the display shows the stage now, to the right of its place.
    pub(super) fn offset(&self) -> f64 {
        // SAFETY: a main-thread read of the layer that is on screen.
        let shown = unsafe { self.layer.presentationLayer() };
        let x = shown.map_or(0.0, |shown| shown.position().x - self.layer.position().x);
        if x.is_finite() { x } else { 0.0 }
    }

    /// Slides in after `old` from where that one is now, and takes it off the
    /// display when it is out of view. Returns the layer that leaves.
    pub(super) fn slide_in(&self, old: &Self, way: Way, speed: f64) -> Retained<CALayer> {
        let travel = way.travel(self.layer.bounds().size.width);
        let from = old.offset();
        slide(&self.layer, from - travel, 0.0, speed);
        let leaving = old.layer.clone();
        leaving.setZPosition(-1.0);
        let gone = leaving.clone();
        transact(
            || slide(&leaving, from, travel, speed),
            Some(Box::new(move || {
                transact(|| gone.removeFromSuperlayer(), None);
            })),
        );
        leaving
    }
}

/// Springs `layer` to `to` from `from`, both to the right of its place.
fn slide(layer: &CALayer, from: f64, to: f64, speed: f64) {
    let response = (RESPONSE * MIRI_SPEED / speed.max(1.0)).clamp(0.18, 0.40);
    let omega = std::f64::consts::TAU / response;
    let middle = layer.bounds().size.width / 2.0;
    let mut place = layer.position();
    place.x = middle + to;
    layer.setPosition(place);
    let animation = CASpringAnimation::animationWithKeyPath(Some(ns_string!("position.x")));
    animation.setMass(1.0);
    animation.setStiffness(omega * omega);
    animation.setDamping(2.0 * omega);
    // SAFETY: the key path takes numbers, and the fill mode is a constant.
    unsafe {
        animation.setFromValue(Some(&NSNumber::new_f64(middle + from)));
        animation.setToValue(Some(&NSNumber::new_f64(middle + to)));
        animation.setFillMode(kCAFillModeBackwards);
    }
    animation.setDuration(animation.settlingDuration().clamp(0.24, 0.65));
    layer.addAnimation_forKey(&animation, Some(ns_string!("slide")));
}

/// The text in the middle of an empty desktop's glass.
fn empty_text(glass: CGSize, texts: &Texts, scale: f64) -> Retained<CALayer> {
    let holder = plain(CGRect::new(CGPoint::ZERO, glass));
    // SAFETY: plain reads of constants.
    let (semibold, regular) = unsafe { (NSFontWeightSemibold, NSFontWeightRegular) };
    let title = text_line(&texts.get(Text::EmptyDesktop), 18.0, semibold, 0.9, scale);
    let hint = text_line(
        &texts.get(Text::EmptyDesktopHint),
        13.0,
        regular,
        0.65,
        scale,
    );
    let heights = [&hint, &title].map(|line| line.bounds().size.height);
    let between = 6.0;
    let bottom = ((glass.height - heights[0] - heights[1] - between) / 2.0).round();
    let places = [bottom, bottom + heights[0] + between];
    for ((line, height), y) in [&hint, &title].into_iter().zip(heights).zip(places) {
        line.setFrame(CGRect::new(
            CGPoint::new(16.0, y),
            CGSize::new((glass.width - 32.0).max(1.0), height),
        ));
        // SAFETY: a plain read of a constant.
        line.setAlignmentMode(unsafe { kCAAlignmentCenter });
        holder.addSublayer(line);
    }
    holder
}
