//! Draws the desktop bar: a small picture of each stop with its name below it,
//! an `x` that closes it, and the `+`.

use objc2::rc::Retained;
use objc2_app_kit::{NSFontWeight, NSFontWeightMedium, NSFontWeightRegular, NSFontWeightSemibold};
use objc2_core_foundation::{CGPoint, CGRect, CGSize};
use objc2_quartz_core::{
    CAGradientLayer, CALayer, CATextLayer, kCAAlignmentCenter, kCACornerCurveContinuous,
    kCAGravityResizeAspect,
};

use super::card::{text_line, tint};
use super::icons::{Icon, Icons, icon_layer, set_icon};
use super::texts::{Text, Texts};
use super::{Motion, color, colors, flipped, gradient, plain};
use crate::ecs::overview::bar::{Bar, Name, SmallWindow, Tab};
use crate::ecs::overview::layout::DRect;
use crate::platform::Pid;

const PICTURE_RADIUS: f64 = 8.0;
const WINDOW_RADIUS: f64 = 2.5;
const LABEL_RADIUS: f64 = 6.0;

/// What the layers of a bar are made from.
pub(super) struct Parts<'a> {
    pub(super) icons: &'a Icons,
    pub(super) texts: &'a Texts,
    /// How many pixels a point has.
    pub(super) scale: f64,
}

/// A window in the picture of a stop.
struct WindowLayers {
    pid: Pid,
    glass: Retained<CAGradientLayer>,
    icon: Retained<CALayer>,
}

pub(super) struct BarLayers {
    /// What the layers show.
    bar: Bar,
    pub(super) layer: Retained<CALayer>,
    windows: Vec<WindowLayers>,
}

impl BarLayers {
    /// The layers of `bar`, in one that is `height` points high.
    pub(super) fn new(bar: &Bar, parts: &Parts, height: f64) -> Self {
        let layer = CALayer::new();
        // Above the cards, which go by below it.
        layer.setZPosition(50.0);
        let mut windows = Vec::new();
        for tab in &bar.tabs {
            layer.addSublayer(&picture(tab, parts, height, &mut windows));
            if let Some(close) = tab.close {
                layer.addSublayer(&close_button(close, parts, height));
            }
            layer.addSublayer(&label(tab, parts, height));
        }
        layer.addSublayer(&add_button(bar.add, parts, height));
        Self {
            bar: bar.clone(),
            layer,
            windows,
        }
    }

    pub(super) fn draws(&self, bar: &Bar) -> bool {
        self.bar == *bar
    }

    /// Shows `icon` for the app with process id `pid`.
    pub(super) fn set_icon(&self, pid: Pid, icon: &Icon, motion: Motion) {
        let shades = colors(&tint::glass(icon.tint));
        for window in self.windows.iter().filter(|window| window.pid == pid) {
            set_icon(&window.icon, icon, motion);
            // SAFETY: the layer takes an array of `CGColor`.
            unsafe { window.glass.setColors(Some(&shades)) };
            // SAFETY: a plain read of a constant.
            window
                .icon
                .setContentsGravity(unsafe { kCAGravityResizeAspect });
        }
    }
}

fn round(layer: &CALayer, radius: f64) {
    layer.setCornerRadius(radius);
    // SAFETY: a plain read of a constant.
    layer.setCornerCurve(unsafe { kCACornerCurveContinuous });
}

/// Puts `line` in the middle of `frame`, `beside` points from its sides.
fn in_the_middle(line: &CATextLayer, frame: CGSize, beside: f64) {
    let height = line.bounds().size.height;
    line.setFrame(CGRect::new(
        CGPoint::new(beside, ((frame.height - height) / 2.0).round()),
        CGSize::new((frame.width - 2.0 * beside).max(1.0), height),
    ));
    // SAFETY: a plain read of a constant.
    line.setAlignmentMode(unsafe { kCAAlignmentCenter });
}

fn picture(
    tab: &Tab,
    parts: &Parts,
    height: f64,
    windows: &mut Vec<WindowLayers>,
) -> Retained<CALayer> {
    let holder = plain(flipped(tab.thumb, height));
    let whole = holder.bounds();
    let face = plain(whole);
    round(&face, PICTURE_RADIUS);
    face.setMasksToBounds(true);
    face.addSublayer(&gradient(
        whole,
        &[
            (0.0, color(0.14, 0.18, 0.28, 0.92)),
            (1.0, color(0.07, 0.09, 0.15, 0.95)),
        ],
    ));
    let full_screen = tab.picture.stop.full_screen.is_some();
    for window in &tab.picture.windows {
        let radius = if full_screen { 0.0 } else { WINDOW_RADIUS };
        let (layer, layers) = small_window(window, whole.size, radius, parts);
        face.addSublayer(&layer);
        windows.push(layers);
    }
    holder.addSublayer(&face);
    let ring = plain(whole);
    round(&ring, PICTURE_RADIUS);
    let (width, white) = if tab.in_view {
        (2.5, 0.96)
    } else {
        (1.0, 0.28)
    };
    ring.setBorderWidth(width);
    ring.setBorderColor(Some(&color(1.0, 1.0, 1.0, white)));
    holder.addSublayer(&ring);
    holder
}

/// A window in a picture of `size`: glass in the colour of its app, with the
/// icon on it.
fn small_window(
    window: &SmallWindow,
    size: CGSize,
    radius: f64,
    parts: &Parts,
) -> (Retained<CALayer>, WindowLayers) {
    let (min, share) = (window.place.min, window.place.size());
    let (width, height) = (
        (share.x * size.width).max(4.0),
        (share.y * size.height).max(4.0),
    );
    let layer = plain(CGRect::new(
        CGPoint::new(min.x * size.width, size.height * (1.0 - min.y) - height),
        CGSize::new(width, height),
    ));
    layer.setCornerRadius(radius);
    layer.setMasksToBounds(true);
    layer.setBorderWidth(0.5);
    layer.setBorderColor(Some(&color(1.0, 1.0, 1.0, 0.28)));
    let icon = parts.icons.get(window.pid);
    let [top, bottom] = tint::glass(icon.map_or(tint::GREY, |icon| icon.tint));
    let glass = gradient(layer.bounds(), &[(0.0, top), (1.0, bottom)]);
    layer.addSublayer(&glass);
    let icon_width = (width.min(height) * 0.48).clamp(8.0, 22.0);
    let icon = icon_layer(
        icon,
        CGRect::new(
            CGPoint::new((width - icon_width) / 2.0, (height - icon_width) / 2.0),
            CGSize::new(icon_width, icon_width),
        ),
    );
    layer.addSublayer(&icon);
    let pid = window.pid;
    (layer, WindowLayers { pid, glass, icon })
}

fn label(tab: &Tab, parts: &Parts, height: f64) -> Retained<CALayer> {
    let label = plain(flipped(tab.label, height));
    // SAFETY: plain reads of constants.
    let (semibold, medium) = unsafe { (NSFontWeightSemibold, NSFontWeightMedium) };
    let (weight, white) = if tab.in_view {
        round(&label, LABEL_RADIUS);
        label.setBackgroundColor(Some(&color(1.0, 1.0, 1.0, 0.16)));
        (semibold, 1.0)
    } else {
        (medium, 0.84)
    };
    let line = text_line(
        &name(&tab.picture.name, parts.texts),
        12.0,
        weight,
        white,
        parts.scale,
    );
    in_the_middle(&line, label.bounds().size, 4.0);
    label.addSublayer(&line);
    label
}

/// The name of a stop, as the bar shows it.
pub(super) fn name(name: &Name, texts: &Texts) -> String {
    match name {
        Name::Desktop(number) => texts.get(Text::Desktop(*number)),
        Name::FullScreen(app) if app.is_empty() => texts.get(Text::FullScreen),
        Name::FullScreen(app) => app.clone(),
    }
}

fn close_button(frame: DRect, parts: &Parts, height: f64) -> Retained<CALayer> {
    let button = plain(flipped(frame, height));
    button.setCornerRadius(frame.size().y / 2.0);
    button.setBackgroundColor(Some(&color(0.08, 0.08, 0.10, 0.72)));
    button.setBorderWidth(0.75);
    button.setBorderColor(Some(&color(1.0, 1.0, 1.0, 0.32)));
    // SAFETY: a plain read of a constant.
    let medium: NSFontWeight = unsafe { NSFontWeightMedium };
    let cross = text_line("×", 12.0, medium, 0.92, parts.scale);
    in_the_middle(&cross, button.bounds().size, 0.0);
    button.addSublayer(&cross);
    button
}

fn add_button(frame: DRect, parts: &Parts, height: f64) -> Retained<CALayer> {
    let button = plain(flipped(frame, height));
    round(&button, PICTURE_RADIUS);
    button.setBackgroundColor(Some(&color(0.08, 0.08, 0.10, 0.56)));
    button.setBorderWidth(1.0);
    button.setBorderColor(Some(&color(1.0, 1.0, 1.0, 0.28)));
    // SAFETY: a plain read of a constant.
    let regular: NSFontWeight = unsafe { NSFontWeightRegular };
    let plus = text_line("+", 26.0, regular, 0.95, parts.scale);
    in_the_middle(&plus, button.bounds().size, 0.0);
    button.addSublayer(&plus);
    button
}
