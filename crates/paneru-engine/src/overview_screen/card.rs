//! The card of one window: tinted glass with the app's icon, or a picture of
//! the window with its name below.

use objc2::rc::Retained;
use objc2_app_kit::{NSFont, NSFontWeight, NSFontWeightRegular, NSFontWeightSemibold};
use objc2_core_foundation::{CFType, CGPoint, CGRect, CGSize};
use objc2_foundation::{NSString, ns_string};
use objc2_quartz_core::{
    CAGradientLayer, CALayer, CATextLayer, kCAAlignmentCenter, kCACornerCurveContinuous,
    kCATruncationEnd,
};

use super::icons::{Icon, icon_layer, set_icon};
use super::{Motion, PART, animate, color, colors, fade_layer, gradient, plain};
use crate::ecs::overview::CardScene;
use crate::ecs::overview::layout::crop;

pub(super) mod tint;

pub(super) const RADIUS: f64 = 12.0;
const RING_WIDTH: f64 = 3.5;
/// How much longer the selected card is on its longer side, in points.
const LIFT: f64 = 14.0;
/// The app's icon in the middle of a card with no picture, and the space
/// between it and the text below it.
pub(super) const LARGE_ICON: f64 = 84.0;
const SMALLEST_ICON: f64 = 18.0;
const TEXT_GAP: f64 = 12.0;
/// The shade over the bottom of a picture, behind the icon and the text.
const CAPTION_HEIGHT: f64 = 92.0;
const CAPTION_ICON: f64 = 30.0;

/// The layers of one card. The card layer keeps the card's size and is scaled
/// while it moves to or from its window, and while it is selected.
pub(super) struct CardLayers {
    pub(super) scene: CardScene,
    pub(super) layer: Retained<CALayer>,
    /// The app's icon and the text, for a card with no picture.
    pub(super) blank: Retained<CALayer>,
    pub(super) picture: Retained<CALayer>,
    /// The same over the bottom of the picture.
    pub(super) caption: Retained<CALayer>,
    glass: Retained<CAGradientLayer>,
    /// The app's icon in `blank` and in `caption`.
    icons: Vec<Retained<CALayer>>,
    /// Darkens a card that is not selected, but not its text.
    veil: Retained<CALayer>,
    ring: Retained<CALayer>,
}

impl CardLayers {
    pub(super) fn new(scene: &CardScene, icon: Option<&Icon>, scale: f64) -> Self {
        let size = scene.frame.size();
        let whole = CGRect::new(CGPoint::ZERO, CGSize::new(size.x, size.y));
        let layer = plain(whole);

        let ring = plain(CGRect::new(
            CGPoint::new(-RING_WIDTH, -RING_WIDTH),
            CGSize::new(size.x + 2.0 * RING_WIDTH, size.y + 2.0 * RING_WIDTH),
        ));
        ring.setCornerRadius(RADIUS + RING_WIDTH);
        ring.setBorderWidth(RING_WIDTH);
        ring.setBorderColor(Some(&color(1.0, 1.0, 1.0, 1.0)));
        ring.setOpacity(0.0);

        let face = plain(whole);
        face.setCornerRadius(RADIUS);
        face.setMasksToBounds(true);
        face.setBorderWidth(1.0);
        face.setBorderColor(Some(&color(1.0, 1.0, 1.0, 0.32)));
        for rounded in [&face, &ring] {
            // SAFETY: a plain read of a constant.
            rounded.setCornerCurve(unsafe { kCACornerCurveContinuous });
        }

        let [top, bottom] = tint::glass(icon.map_or(tint::GREY, |icon| icon.tint));
        let glass = gradient(whole, &[(0.0, top), (1.0, bottom)]);
        // Light on the glass from its top left corner.
        let sheen = [(0.0, 0.24), (0.35, 0.07), (0.7, 0.0)];
        let sheen = gradient(
            whole,
            &sheen.map(|(at, alpha)| (at, color(1.0, 1.0, 1.0, alpha))),
        );
        sheen.setStartPoint(CGPoint::new(0.0, 1.0));
        sheen.setEndPoint(CGPoint::new(0.6, 0.0));
        glass.addSublayer(&sheen);
        let picture = plain(whole);
        let veil = plain(whole);
        veil.setBackgroundColor(Some(&color(0.0, 0.0, 0.0, 0.16)));
        let (blank, large) = blank(scene, icon, scale);
        let (caption, small) = caption(scene, icon, scale);
        caption.setHidden(true);
        face.addSublayer(&glass);
        for part in [&picture, &veil, &blank, &caption] {
            face.addSublayer(part);
        }
        layer.addSublayer(&face);
        layer.addSublayer(&ring);
        Self {
            scene: scene.clone(),
            layer,
            blank,
            picture,
            caption,
            glass,
            icons: large.into_iter().chain([small]).collect(),
            veil,
            ring,
        }
    }

    /// The layers for a changed `scene`. A live picture draws in one of the
    /// old layers and shows or hides two others, so those move over.
    pub(super) fn rebuilt(self, scene: &CardScene, icon: Option<&Icon>, scale: f64) -> Self {
        let new = Self::new(scene, icon, scale);
        new.layer.setPosition(self.layer.position());
        new.layer.setTransform(self.layer.transform());
        new.ring.setOpacity(self.ring.opacity());
        new.veil.setOpacity(self.veil.opacity());
        for (kept, made) in [
            (&self.blank, &new.blank),
            (&self.picture, &new.picture),
            (&self.caption, &new.caption),
        ] {
            kept.setFrame(made.frame());
            // SAFETY: no sublayers is a valid value.
            unsafe { kept.setSublayers(None) };
            // SAFETY: the sublayers of a layer are layers. The array keeps
            // them while each leaves `made` for `kept`.
            let parts = unsafe { made.sublayers() }.map(|parts| parts.to_vec());
            for part in parts.iter().flatten() {
                kept.addSublayer(part);
            }
            if let Some(face) = made.superlayer() {
                kept.removeFromSuperlayer();
                // SAFETY: `made` is a sublayer of `face`.
                unsafe { face.replaceSublayer_with(made, kept) };
            }
        }
        self.layer.removeFromSuperlayer();
        Self {
            blank: self.blank,
            picture: self.picture,
            caption: self.caption,
            ..new
        }
    }

    /// Whether these layers can show `scene` as they are.
    pub(super) fn draws(&self, scene: &CardScene) -> bool {
        let was = &self.scene;
        was.frame.size() == scene.frame.size()
            && (&was.title, &was.app, was.pid) == (&scene.title, &scene.app, scene.pid)
    }

    /// Marks the card as selected or not, and returns the scale it then has.
    pub(super) fn select(&self, selected: bool, motion: Motion) -> f64 {
        let (ring, veil) = if selected { (1.0, 0.0) } else { (0.0, 1.0) };
        fade_layer(&self.ring, None, ring, &PART, motion);
        fade_layer(&self.veil, None, veil, &PART, motion);
        self.layer.setZPosition(if selected { 1.0 } else { 0.0 });
        let longer = self.scene.frame.size().max_element().max(1.0);
        if selected { 1.0 + LIFT / longer } else { 1.0 }
    }

    /// Takes the ring and the shade off a card that goes to its window.
    pub(super) fn unmark(&self, motion: Motion) {
        fade_layer(&self.ring, None, 0.0, &PART, motion);
        fade_layer(&self.veil, None, 0.0, &PART, motion);
    }

    /// Shows the app's icon and its tint, which came after the card.
    pub(super) fn set_icon(&self, icon: &Icon, motion: Motion) {
        for layer in &self.icons {
            set_icon(layer, icon, motion);
        }
        let old = self.glass.colors();
        let new = colors(&tint::glass(icon.tint));
        // SAFETY: the layer takes an array of `CGColor`.
        unsafe { self.glass.setColors(Some(&new)) };
        if let Some(old) = old {
            animate(&self.glass, ns_string!("colors"), &old, &new, motion);
        }
    }

    pub(super) fn set_picture(&self, contents: Option<&CFType>) {
        // SAFETY: callers pass a picture that a layer takes.
        unsafe { self.picture.setContents(contents.map(AsRef::as_ref)) };
        self.blank.setHidden(contents.is_some());
        self.caption.setHidden(contents.is_none());
    }

    /// Shows the part of the picture that fits the card.
    pub(super) fn crop(&self) {
        let shown = crop(self.scene.frame.size(), self.scene.real.size()).size();
        // `contentsRect` measures up from the bottom of the picture.
        self.picture.setContentsRect(CGRect::new(
            CGPoint::new(0.0, 1.0 - shown.y),
            CGSize::new(shown.x, shown.y),
        ));
    }
}

/// The app's icon with the text below it, in the middle of a card, and the
/// icon's own layer. A card too low for both keeps the text, and one too low
/// for that keeps the title.
fn blank(
    scene: &CardScene,
    icon: Option<&Icon>,
    scale: f64,
) -> (Retained<CALayer>, Option<Retained<CALayer>>) {
    const PAD: f64 = 10.0;
    let size = scene.frame.size();
    let blank = plain(CGRect::new(CGPoint::ZERO, CGSize::new(size.x, size.y)));
    let (text, height) = text(scene, size.x - 2.0 * PAD, size.y - 2.0 * PAD, scale);
    let width = (size.y - height - TEXT_GAP - 2.0 * PAD)
        .min(size.y / 3.0)
        .min(LARGE_ICON);
    let width = if width < SMALLEST_ICON { 0.0 } else { width };
    let gap = if width > 0.0 { TEXT_GAP } else { 0.0 };
    let bottom = ((size.y - width - gap - height) / 2.0).round();
    let icon = (width > 0.0).then(|| {
        let at = CGPoint::new((size.x - width) / 2.0, bottom + height + gap);
        icon_layer(icon, CGRect::new(at, CGSize::new(width, width)))
    });
    if let Some(icon) = &icon {
        blank.addSublayer(icon);
    }
    for line in text {
        // SAFETY: a plain read of a constant.
        line.setAlignmentMode(unsafe { kCAAlignmentCenter });
        line.setPosition(CGPoint::new(size.x / 2.0, line.position().y + bottom));
        blank.addSublayer(&line);
    }
    (blank, icon)
}

/// The app's icon and the text over the bottom of a card's picture, on a shade
/// that fades out upward, and the icon's own layer.
fn caption(
    scene: &CardScene,
    icon: Option<&Icon>,
    scale: f64,
) -> (Retained<CALayer>, Retained<CALayer>) {
    const PAD: f64 = 10.0;
    let size = scene.frame.size();
    let frame = CGRect::new(
        CGPoint::ZERO,
        CGSize::new(size.x, CAPTION_HEIGHT.min(size.y)),
    );
    let caption = plain(frame);
    let shade = [(0.0, 0.0), (0.45, 0.62), (1.0, 0.84)];
    caption.addSublayer(&gradient(
        frame,
        &shade.map(|(at, alpha)| (at, color(0.0, 0.0, 0.0, alpha))),
    ));
    let left = PAD + CAPTION_ICON + 8.0;
    let (text, height) = text(scene, size.x - left - PAD, size.y - 2.0 * PAD, scale);
    let middle = PAD + CAPTION_ICON.max(height) / 2.0;
    let at = CGPoint::new(PAD, middle - CAPTION_ICON / 2.0);
    let icon = icon_layer(
        icon,
        CGRect::new(at, CGSize::new(CAPTION_ICON, CAPTION_ICON)),
    );
    caption.addSublayer(&icon);
    for line in text {
        let at = line.position();
        let bottom = (middle - height / 2.0).round();
        line.setPosition(CGPoint::new(at.x + left, at.y + bottom));
        caption.addSublayer(&line);
    }
    (caption, icon)
}

/// The app's name with the window's title below it, or the one there is when
/// they are the same or one is missing.
fn lines(title: &str, app: &str) -> (Option<String>, String) {
    match (title, app) {
        ("", app) => (None, app.to_string()),
        (title, app) if app.is_empty() || app == title => (None, title.to_string()),
        (title, app) => (Some(app.to_string()), title.to_string()),
    }
}

/// The text of a card in lines `width` wide, up from 0, and its height. The
/// app's name gives way when both lines are higher than `most`.
fn text(scene: &CardScene, width: f64, most: f64, scale: f64) -> (Vec<Retained<CATextLayer>>, f64) {
    const LINE_GAP: f64 = 2.0;
    // SAFETY: plain reads of constants.
    let (bold, regular) = unsafe { (NSFontWeightSemibold, NSFontWeightRegular) };
    let line = |text: &str, size, weight, white, bottom| {
        let line = text_line(text, size, weight, white, scale);
        let height = line.bounds().size.height;
        let size = CGSize::new(width.max(1.0), height);
        line.setFrame(CGRect::new(CGPoint::new(0.0, bottom), size));
        (line, bottom + height)
    };
    let (app, title) = lines(&scene.title, &scene.app);
    let Some(app) = app else {
        let (title, height) = line(&title, 15.0, bold, 1.0, 0.0);
        return (vec![title], height);
    };
    let (title, low) = line(&title, 13.0, regular, 0.9, 0.0);
    let (app, high) = line(&app, 15.0, bold, 1.0, low + LINE_GAP);
    if high > most {
        return (vec![title], low);
    }
    (vec![title, app], high)
}

/// One line of white text, as high as its font.
pub(super) fn text_line(
    string: &str,
    size: f64,
    weight: NSFontWeight,
    white: f64,
    scale: f64,
) -> Retained<CATextLayer> {
    let font = NSFont::systemFontOfSize_weight(size, weight);
    let height = (font.ascender() - font.descender()).ceil();
    let text = CATextLayer::new();
    text.setFrame(CGRect::new(CGPoint::ZERO, CGSize::new(1.0, height)));
    // SAFETY: the layer takes a string, and `NSFont` is toll-free bridged to
    // the `CTFont` it takes.
    unsafe {
        text.setString(Some(&NSString::from_str(string)));
        text.setFont(Some(&*(&raw const *font).cast::<CFType>()));
        text.setTruncationMode(kCATruncationEnd);
    }
    text.setFontSize(size);
    text.setForegroundColor(Some(&color(1.0, 1.0, 1.0, white)));
    text.setContentsScale(scale);
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_card_names_the_app_and_the_title_once_each() {
        let both = (Some("Mail".to_string()), "Inbox".to_string());
        assert_eq!(lines("Inbox", "Mail"), both);
        for (title, app) in [("Mail", "Mail"), ("", "Mail"), ("Mail", "")] {
            assert_eq!(lines(title, app), (None, "Mail".to_string()));
        }
    }
}
