//! Draws the window overview over every display and takes the pictures its
//! cards show (miri#809).

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use bevy::ecs::entity::Entity;
use bevy::math::{DVec2, IVec2};
use block2::RcBlock;
use objc2::rc::Retained;
use objc2::runtime::AnyObject;
use objc2::{MainThreadMarker, MainThreadOnly as _};
use objc2_app_kit::{
    NSAppearance, NSAppearanceCustomization as _, NSAppearanceNameDarkAqua, NSColor, NSPanel,
    NSView, NSVisualEffectBlendingMode, NSVisualEffectMaterial, NSVisualEffectState,
    NSVisualEffectView, NSWindowCollectionBehavior, NSWorkspace,
};
use objc2_core_foundation::{CFRetained, CGPoint, CGRect, CGSize};
use objc2_core_graphics::{CGColor, CGDirectDisplayID};
use objc2_foundation::{NSArray, NSNumber, NSPoint, NSRect, NSString, NSValue, ns_string};
use objc2_quartz_core::{
    CABasicAnimation, CACurrentMediaTime, CAGradientLayer, CALayer, CAMediaTiming as _,
    CAMediaTimingFunction, CASpringAnimation, CATransaction, kCAFillModeBackwards,
    kCAMediaTimingFunctionEaseInEaseOut,
};
use tracing::debug;

use crate::ecs::overview::layout::DRect;
use crate::ecs::overview::{CardHit, CardScene, Motion, OverviewScreen, RowScene, Scene};
use crate::ecs::slice_photos::Photo;
use crate::events::{Event, EventSender};
use crate::manager::move_to_space;
use crate::platform::cocoa_ui::{OverlayLevel, cocoa_frame, make_layer_panel, scale_at};
use crate::platform::input::{set_overview_desktops, set_overview_open};
use crate::platform::{WinID, WorkspaceId};
use crate::screen_capture::{
    CaptureOptions, CaptureTarget, WindowFilterCache, capture_wallpaper,
    preflight_screen_capture_access, share,
};

mod bar;
mod card;
mod icons;
mod keys;
mod live;
mod map;
mod stage;
mod texts;

use bar::{BarLayers, Media, Parts, Photos};
use card::CardLayers;
use icons::Icons;
use keys::{Keys, SpokenCard};
use live::{Live, Wanted};
use map::MapLayers;
use stage::{Stage, Way};
use texts::Texts;

/// How long the spring takes to respond at Miri's own animation speed, in
/// seconds. Critically damped, so nothing overshoots.
const RESPONSE: f64 = 0.3;
const MIRI_SPEED: f64 = 14.0;

fn color(red: f64, green: f64, blue: f64, alpha: f64) -> CFRetained<CGColor> {
    CGColor::new_srgb(red, green, blue, alpha)
}

/// The overview on one desktop of a display.
struct Panel {
    window: Retained<NSPanel>,
    /// Its desktop is not the one the display shows.
    beside: bool,
    size: DVec2,
    scale: f64,
    /// Holds everything the overview draws.
    canvas: Retained<CALayer>,
    /// The stop that the display shows, and its cards.
    stop: Entity,
    stage: Stage,
    /// The stages of earlier desktops that still slide away.
    leaving: Vec<(Retained<CALayer>, Way)>,
    bar: Option<BarLayers>,
    map: Option<MapLayers>,
    cards: HashMap<WinID, CardLayers>,
    selected: Option<WinID>,
}

#[derive(Clone, Copy)]
struct PresentedCard {
    window: WinID,
    floating: bool,
    selected: bool,
    /// Core Animation sibling index inside its holder (`shelf` or `strip`);
    /// higher indices paint on top of lower ones.
    order: usize,
    frame: CGRect,
}

fn sublayer_order(holder: &CALayer) -> HashMap<*const CALayer, usize> {
    // SAFETY: plain read of the holder's current back-to-front sublayer list.
    unsafe { holder.sublayers() }
        .into_iter()
        .flat_map(|layers| layers.into_iter().enumerate())
        .map(|(index, layer)| (Retained::as_ptr(&layer), index))
        .collect()
}

fn contains_cg(rect: CGRect, point: CGPoint) -> bool {
    rect.origin.x.is_finite()
        && rect.origin.y.is_finite()
        && rect.size.width.is_finite()
        && rect.size.height.is_finite()
        && point.x >= rect.origin.x
        && point.x < rect.origin.x + rect.size.width
        && point.y >= rect.origin.y
        && point.y < rect.origin.y + rect.size.height
}

/// Hit-tests presented card bounds in front-to-back order (shelf above strip,
/// selected card above siblings, then Core Animation sibling paint order),
/// converting top-down `point` into Core Animation coordinates.
fn hit_presented(
    size: DVec2,
    strip_pos: CGPoint,
    cards: impl IntoIterator<Item = PresentedCard>,
    point: DVec2,
) -> Option<WinID> {
    let point_ca = CGPoint::new(point.x, size.y - point.y);
    let strip_origin = if strip_pos.x.is_finite() && strip_pos.y.is_finite() {
        CGPoint::new(strip_pos.x - size.x / 2.0, strip_pos.y - size.y / 2.0)
    } else {
        CGPoint::ZERO
    };
    let strip_point = CGPoint::new(point_ca.x - strip_origin.x, point_ca.y - strip_origin.y);
    let mut best: Option<((bool, bool, usize), WinID)> = None;
    for card in cards {
        let target = if card.floating { point_ca } else { strip_point };
        if !contains_cg(card.frame, target) {
            continue;
        }
        let rank = (card.floating, card.selected, card.order);
        if best.is_none_or(|(best_rank, _)| rank > best_rank) {
            best = Some((rank, card.window));
        }
    }
    best.map(|(_, window)| window)
}

pub struct OverviewScreenOS {
    mtm: MainThreadMarker,
    events: EventSender,
    panels: HashMap<(CGDirectDisplayID, WorkspaceId), Panel>,
    /// The desktops that macOS let no panel on while they are not shown.
    refused: HashSet<(CGDirectDisplayID, WorkspaceId)>,
    keys: Option<Keys>,
    filters: WindowFilterCache,
    live: Live,
    /// How the overview opened. A selection moves this way also while the
    /// row follows a scroll at once.
    motion: Motion,
    /// Set once the pictures asked for so far are no longer wanted.
    unwanted: Arc<AtomicBool>,
    photos: Photos,
    icons: Icons,
    texts: Texts,
}

impl OverviewScreenOS {
    pub fn new(mtm: MainThreadMarker, events: EventSender) -> Self {
        Self {
            mtm,
            live: Live::new(mtm, events.clone()),
            icons: Icons::new(events.clone()),
            texts: Texts::new(),
            events,
            panels: HashMap::new(),
            refused: HashSet::new(),
            keys: None,
            filters: WindowFilterCache::default(),
            motion: Motion::Instant,
            unwanted: Arc::default(),
            photos: Photos::default(),
        }
    }

    /// Takes no more of the pictures asked for so far.
    fn cancel_photos(&mut self) {
        self.filters.forget(None);
        self.photos = Photos::default();
        std::mem::take(&mut self.unwanted).store(true, Ordering::Relaxed);
    }

    fn scale_of(&self, display: CGDirectDisplayID) -> f64 {
        let mut panels = self.panels.iter();
        let panel = panels.find(|((id, _), _)| *id == display);
        panel.map_or(1.0, |(_, panel)| panel.scale)
    }

    /// Shows the icons that were made since the last call.
    fn show_icons(&mut self) {
        let arrived = self.icons.arrived();
        if arrived.is_empty() || self.panels.is_empty() {
            return;
        }
        let icons = arrived
            .into_iter()
            .filter_map(|pid| Some((pid, self.icons.get(pid)?)));
        transact(
            || {
                for (pid, icon) in icons {
                    for panel in self.panels.values() {
                        let cards = panel.cards.values();
                        for card in cards.filter(|card| card.scene.pid == pid) {
                            card.set_icon(icon, self.motion);
                        }
                        if let Some(map) = &panel.map {
                            map.set_icon(pid, icon, self.motion);
                        }
                        if let Some(bar) = &panel.bar {
                            bar.set_icon(pid, icon, self.motion);
                        }
                    }
                }
            },
            None,
        );
    }

    fn describe(&mut self, scene: &Scene) {
        let mut spoken = Vec::new();
        for row in &scene.rows {
            for card in &row.cards {
                let pan = if card.floating { 0.0 } else { row.pan };
                let min = card.frame.min - DVec2::new(pan, 0.0) + row.bounds.min.as_dvec2();
                let on_screen = bevy::math::IRect::from_corners(
                    min.as_ivec2(),
                    (min + card.frame.size()).as_ivec2(),
                );
                spoken.push(SpokenCard {
                    window: card.window,
                    label: spoken_label(&card.title, &card.app),
                    frame: cocoa_frame(self.mtm, on_screen),
                });
            }
        }
        if let Some(keys) = &mut self.keys {
            keys.describe(&spoken, scene.selected);
        }
    }
}

fn spoken_label(title: &str, app: &str) -> String {
    match (title, app) {
        ("", app) => app.to_string(),
        (title, "") => title.to_string(),
        (title, app) if title == app => title.to_string(),
        (title, app) => format!("{title}, {app}"),
    }
}

/// The bottom-left based rectangle, in a layer `height` points high, of one
/// measured down from its top.
fn flipped(frame: DRect, height: f64) -> CGRect {
    let size = frame.size();
    CGRect::new(
        CGPoint::new(frame.min.x, height - frame.max.y),
        CGSize::new(size.x, size.y),
    )
}

fn plain(frame: CGRect) -> Retained<CALayer> {
    let layer = CALayer::new();
    layer.setFrame(frame);
    layer
}

/// The colours of a gradient, as its layer takes them.
fn colors(colors: &[CFRetained<CGColor>]) -> Retained<NSArray> {
    let colors = colors.iter().map(|color| (**color).as_ref());
    NSArray::from_slice(&colors.collect::<Vec<&AnyObject>>())
}

/// A gradient down `frame`, from colours and how far down each one is.
fn gradient(frame: CGRect, stops: &[(f64, CFRetained<CGColor>)]) -> Retained<CAGradientLayer> {
    let layer = CAGradientLayer::new();
    layer.setFrame(frame);
    let shades = stops.iter().map(|(_, color)| color.clone());
    // SAFETY: the layer takes an array of `CGColor`.
    unsafe { layer.setColors(Some(&colors(&shades.collect::<Vec<_>>()))) };
    let places = stops.iter().map(|(at, _)| NSNumber::new_f64(*at));
    layer.setLocations(Some(&NSArray::from_retained_slice(
        &places.collect::<Vec<_>>(),
    )));
    // A layer's y axis points up.
    layer.setStartPoint(CGPoint::new(0.5, 1.0));
    layer.setEndPoint(CGPoint::new(0.5, 0.0));
    layer
}

/// A view that shows what is on the display below the overview, blurred and
/// dark. The window server draws it, so it needs no permission.
fn blurred_desktop(mtm: MainThreadMarker, frame: NSRect) -> Retained<NSVisualEffectView> {
    let view = NSVisualEffectView::initWithFrame(NSVisualEffectView::alloc(mtm), frame);
    // SAFETY: a plain read of a constant.
    let dark = NSAppearance::appearanceNamed(unsafe { NSAppearanceNameDarkAqua });
    view.setAppearance(dark.as_deref());
    view.setMaterial(NSVisualEffectMaterial::FullScreenUI);
    view.setBlendingMode(NSVisualEffectBlendingMode::BehindWindow);
    // The engine is never the active app.
    view.setState(NSVisualEffectState::Active);
    view
}

fn centre(frame: CGRect) -> CGPoint {
    CGPoint::new(
        frame.origin.x + frame.size.width / 2.0,
        frame.origin.y + frame.size.height / 2.0,
    )
}

/// Where a card is when it covers its window: its centre and how much it is
/// scaled each way.
fn over_window(real: CGRect, card: CGSize) -> (CGPoint, f64, f64) {
    (
        centre(real),
        real.size.width / card.width.max(1.0),
        real.size.height / card.height.max(1.0),
    )
}

fn spring(
    key: &NSString,
    from: &AnyObject,
    to: &AnyObject,
    speed: f64,
) -> Retained<CASpringAnimation> {
    let response = RESPONSE * MIRI_SPEED / speed;
    let omega = std::f64::consts::TAU / response;
    let animation = CASpringAnimation::animationWithKeyPath(Some(key));
    animation.setMass(1.0);
    animation.setStiffness(omega * omega);
    animation.setDamping(2.0 * omega);
    // SAFETY: both values are of the type the key path takes.
    unsafe {
        animation.setFromValue(Some(from));
        animation.setToValue(Some(to));
    }
    animation.setDuration(animation.settlingDuration());
    // SAFETY: a plain read of a constant.
    animation.setFillMode(unsafe { kCAFillModeBackwards });
    animation
}

fn animate(layer: &CALayer, key: &NSString, from: &AnyObject, to: &AnyObject, motion: Motion) {
    match motion {
        Motion::Instant => layer.removeAnimationForKey(key),
        Motion::Spring(speed) => {
            layer.addAnimation_forKey(&spring(key, from, to, speed), Some(key));
        }
    }
}

/// Lets `layer` start `offset` away from its value and spring to it. Core
/// Animation adds this to the springs that still run on the layer, so one
/// that gets a new target keeps its speed and turns toward it.
fn settle(layer: &CALayer, key: &NSString, offset: &AnyObject, zero: &AnyObject, motion: Motion) {
    if let Motion::Spring(speed) = motion {
        let animation = spring(key, offset, zero, speed);
        animation.setAdditive(true);
        layer.addAnimation_forKey(&animation, None);
    }
}

/// Moves `layer` to `to` from where it was going, or from `from`.
fn move_layer(layer: &CALayer, from: Option<CGPoint>, to: CGPoint, motion: Motion) {
    let from = from.unwrap_or_else(|| layer.position());
    layer.setPosition(to);
    if from != to {
        let value = |x, y| NSValue::new(NSPoint::new(x, y));
        let offset = value(from.x - to.x, from.y - to.y);
        let zero = value(0.0, 0.0);
        settle(layer, ns_string!("position"), &offset, &zero, motion);
    }
}

/// Scales `layer` to `to` from the scale it was going to, or from `from`.
fn scale_layer(layer: &CALayer, from: Option<(f64, f64)>, to: (f64, f64), motion: Motion) {
    let from = from.unwrap_or_else(|| {
        let now = layer.transform();
        (now.m11, now.m22)
    });
    let axes = [
        (ns_string!("transform.scale.x"), from.0, to.0),
        (ns_string!("transform.scale.y"), from.1, to.1),
    ];
    for (key, from, to) in axes {
        // SAFETY: the key path takes a number.
        unsafe {
            let () = objc2::msg_send![layer, setValue: &*NSNumber::new_f64(to), forKeyPath: key];
        }
        if (from - to).abs() > 1e-6 {
            let (offset, zero) = (NSNumber::new_f64(from - to), NSNumber::new_f64(0.0));
            settle(layer, key, &offset, &zero, motion);
        }
    }
}

/// When a fade starts and how long it takes, in seconds at Miri's own
/// animation speed.
struct Fade {
    wait: f64,
    length: f64,
}

/// A part of the overview that comes or goes.
const PART: Fade = Fade {
    wait: 0.0,
    length: 0.15,
};
/// The whole overview comes while the cards are still about where their
/// windows are, and goes once they are there again. In between it hides the
/// windows, so nothing is on screen twice.
const OPENING: Fade = Fade {
    wait: 0.0,
    length: 0.1,
};
const CLOSING: Fade = Fade {
    wait: 0.16,
    length: 0.14,
};

/// Fades `layer` to `to` from the opacity it was going to, or from `from`.
fn fade_layer(layer: &CALayer, from: Option<f32>, to: f32, fade: &Fade, motion: Motion) {
    let from = from.unwrap_or_else(|| layer.opacity());
    layer.setOpacity(to);
    let Motion::Spring(speed) = motion else {
        return;
    };
    if (from - to).abs() < f32::EPSILON {
        return;
    }
    let pace = MIRI_SPEED / speed;
    let animation = CABasicAnimation::animationWithKeyPath(Some(ns_string!("opacity")));
    // SAFETY: the key path takes numbers.
    unsafe {
        animation.setFromValue(Some(&NSNumber::new_f32(from - to)));
        animation.setToValue(Some(&NSNumber::new_f32(0.0)));
    }
    animation.setAdditive(true);
    animation.setDuration(fade.length * pace);
    if fade.wait > 0.0 {
        animation.setBeginTime(CACurrentMediaTime() + fade.wait * pace);
    }
    // SAFETY: plain reads of constants.
    unsafe {
        animation.setFillMode(kCAFillModeBackwards);
        animation.setTimingFunction(Some(&CAMediaTimingFunction::functionWithName(
            kCAMediaTimingFunctionEaseInEaseOut,
        )));
    }
    layer.addAnimation_forKey(&animation, None);
}

impl Panel {
    fn new(mtm: MainThreadMarker, row: &RowScene, texts: &Texts, beside: bool) -> Option<Self> {
        let window = make_layer_panel(
            mtm,
            cocoa_frame(mtm, row.bounds),
            OverlayLevel::Overview,
            false,
            &NSColor::clearColor(),
            true,
        );
        // It stays on its desktop, and slides away and back with it. One that
        // is `Transient`, the default at this level, goes to the shown one.
        window.setCollectionBehavior(
            NSWindowCollectionBehavior::Stationary
                | NSWindowCollectionBehavior::IgnoresCycle
                | NSWindowCollectionBehavior::FullScreenAuxiliary,
        );
        let id = WinID::try_from(window.windowNumber()).ok()?;
        if beside && !move_to_space(id, row.space) {
            debug!("no overview on desktop {}, which is not shown", row.space);
            return None;
        }
        let content = window.contentView()?;
        content.addSubview(&blurred_desktop(mtm, content.bounds()));
        // Above the blur, as a view's own layers are below its subviews.
        let canvas = NSView::initWithFrame(NSView::alloc(mtm), content.bounds());
        canvas.setWantsLayer(true);
        content.addSubview(&canvas);
        let canvas = canvas.layer()?;
        canvas.setMasksToBounds(true);
        // The blur of a white window is too bright for white text on glass.
        canvas.setBackgroundColor(Some(&color(0.0, 0.0, 0.0, 0.2)));
        let size = row.bounds.size().as_dvec2();
        let scale = scale_at(mtm, row.bounds);
        let stage = Stage::new(size, row.screen.size(), texts, scale);
        canvas.addSublayer(&stage.layer);
        Some(Self {
            window,
            beside,
            canvas,
            size,
            scale,
            stop: row.stop,
            stage,
            leaving: Vec::new(),
            bar: None,
            map: None,
            cards: HashMap::new(),
            selected: None,
        })
    }

    /// Where the strip layer is with its row panned by `pan`.
    fn panned(&self, pan: f64) -> CGPoint {
        CGPoint::new(self.size.x / 2.0 - pan, self.size.y / 2.0)
    }

    /// Puts away the stage of the old desktop and slides in an empty one for
    /// that of `row`.
    fn change_stage(&mut self, row: &RowScene, texts: &Texts, way: Way, speed: f64) {
        // One that goes the other way would cross the new one.
        self.leaving.retain(|(layer, other)| {
            let stays = *other == way && layer.superlayer().is_some();
            if !stays {
                layer.removeFromSuperlayer();
            }
            stays
        });
        let stage = Stage::new(self.size, row.screen.size(), texts, self.scale);
        self.canvas.addSublayer(&stage.layer);
        self.leaving
            .push((stage.slide_in(&self.stage, way, speed), way));
        self.stage = stage;
        self.cards.clear();
        self.map = None;
    }

    /// Hit-tests every card's live presentation bounds (animated pan, position,
    /// and scale including selected-card lift) in top-down display coordinates.
    fn hit_card(&self, point: DVec2) -> Option<WinID> {
        let point = point - DVec2::new(self.stage.offset(), 0.0);
        // SAFETY: main-thread read of the live presentation layer Core
        // Animation shows for `strip` and each card layer.
        let strip_pos = unsafe { self.stage.strip.presentationLayer() }
            .unwrap_or_else(|| self.stage.strip.clone())
            .position();
        let strip_order = sublayer_order(&self.stage.strip);
        let shelf_order = sublayer_order(&self.stage.shelf);
        let selected = self.selected;
        let cards = self.cards.iter().map(|(&window, card)| {
            // SAFETY: main-thread read of the card's live presentation layer.
            let frame = unsafe { card.layer.presentationLayer() }
                .unwrap_or_else(|| card.layer.clone())
                .frame();
            let order = if card.scene.floating {
                &shelf_order
            } else {
                &strip_order
            }
            .get(&Retained::as_ptr(&card.layer))
            .copied()
            .unwrap_or(0);
            PresentedCard {
                window,
                floating: card.scene.floating,
                selected: selected == Some(window),
                order,
                frame,
            }
        });
        hit_presented(self.size, strip_pos, cards, point)
    }

    /// The whole display in the strip's layer.
    fn whole(&self, pan: f64) -> CGRect {
        CGRect::new(
            CGPoint::new(pan, 0.0),
            CGSize::new(self.size.x, self.size.y),
        )
    }

    /// The frame of `card`'s window in the layer the card is in.
    fn real(&self, card: &CardScene, row: &RowScene) -> CGRect {
        let pan = if card.floating { 0.0 } else { row.pan };
        let origin = (card.real.min - row.bounds.min).as_dvec2() + DVec2::new(pan, 0.0);
        flipped(DRect::new(origin, card.real.size().as_dvec2()), self.size.y)
    }

    fn show(
        &mut self,
        row: &RowScene,
        media: Media,
        motion: Motion,
        opening: bool,
        marking: Motion,
    ) {
        let (mut motion, mut marking) = (motion, marking);
        let from = std::mem::replace(&mut self.stop, row.stop);
        if let Some(way) = Way::between(&row.bar, from, row.stop)
            && let Motion::Spring(speed) = motion
        {
            self.change_stage(row, media.texts, way, speed);
            (motion, marking) = (Motion::Instant, Motion::Instant);
        }
        self.stage.empty.setHidden(!row.cards.is_empty());
        self.selected = row.selected;
        self.cards.retain(|window, card| {
            let keep = row.cards.iter().any(|shown| shown.window == *window);
            if !keep {
                card.layer.removeFromSuperlayer();
            }
            keep
        });
        let pan_motion = if opening { Motion::Instant } else { motion };
        move_layer(&self.stage.strip, None, self.panned(row.pan), pan_motion);
        let screen = flipped(row.screen, self.size.y);
        let (from, x, y) = over_window(self.whole(row.pan), screen.size);
        let from = opening.then_some(from);
        move_layer(&self.stage.screen, from, centre(screen), motion);
        if opening {
            scale_layer(&self.stage.screen, Some((x, y)), (1.0, 1.0), motion);
        }
        for scene in &row.cards {
            let real = self.real(scene, row);
            let place = flipped(scene.frame, self.size.y);
            let old = self.cards.remove(&scene.window);
            let is_new = old.is_none();
            let card = self.update(old, scene, media.icons);
            if is_new && let Some(photo) = media.photos.windows.get(&scene.window) {
                // A small one from the bar will do until its own is there.
                card.set_picture(Some(photo.contents()));
            }
            // A card that comes while the overview is open appears in place.
            let from = (opening && is_new).then(|| over_window(real, place.size));
            let card_motion = if is_new && !opening {
                Motion::Instant
            } else {
                motion
            };
            move_layer(
                &card.layer,
                from.map(|(from, ..)| from),
                centre(place),
                card_motion,
            );
            let marking = if is_new { card_motion } else { marking };
            let to = card.select(row.selected == Some(scene.window), marking);
            let from = from.map(|(_, x, y)| (x, y));
            scale_layer(&card.layer, from, (to, to), marking);
            self.cards.insert(scene.window, card);
        }
        self.show_map(row, media.icons, marking);
        if !self.bar.as_ref().is_some_and(|bar| bar.draws(&row.bar)) {
            if let Some(old) = self.bar.take() {
                old.layer.removeFromSuperlayer();
            }
            let parts = Parts {
                media,
                wallpaper: media.photos.wallpapers.get(&row.display),
                scale: self.scale,
            };
            let bar = BarLayers::new(&row.bar, &parts, self.size.y);
            self.canvas.addSublayer(&bar.layer);
            self.bar = Some(bar);
        }
    }

    fn show_map(&mut self, row: &RowScene, icons: &Icons, motion: Motion) {
        let Some(map) = &row.map else {
            if let Some(old) = self.map.take() {
                old.layer.removeFromSuperlayer();
            }
            return;
        };
        if !self.map.as_ref().is_some_and(|old| old.draws(map)) {
            let new = MapLayers::new(map, icons, self.size.y);
            self.stage.layer.addSublayer(&new.layer);
            if let Some(old) = self.map.replace(new) {
                old.layer.removeFromSuperlayer();
            }
        }
        if let Some(map) = &self.map {
            map.select(row.selected, self.size.y, motion);
        }
    }

    /// The layers for `scene`, from `old` where nothing they draw changed.
    fn update(&self, old: Option<CardLayers>, scene: &CardScene, icons: &Icons) -> CardLayers {
        let icon = icons.get(scene.pid);
        let new = match old {
            Some(mut old) if old.draws(scene) => {
                old.scene = scene.clone();
                old.crop();
                return old;
            }
            Some(old) => old.rebuilt(scene, icon, self.scale),
            None => CardLayers::new(scene, icon, self.scale),
        };
        self.holder(scene).addSublayer(&new.layer);
        new.crop();
        new
    }

    fn holder(&self, scene: &CardScene) -> &CALayer {
        if scene.floating {
            &self.stage.shelf
        } else {
            &self.stage.strip
        }
    }

    /// Sends the cards to their windows as `row` has them, and clears away
    /// everything else.
    fn leave(&self, row: Option<&RowScene>, motion: Motion) {
        let map = self.map.as_ref().map(|map| &map.layer);
        let bar = self.bar.as_ref().map(|bar| &bar.layer);
        for part in [&self.stage.screen].into_iter().chain(map).chain(bar) {
            fade_layer(part, None, 0.0, &PART, motion);
        }
        for card in self.cards.values() {
            card.unmark(motion);
        }
        if let Some(row) = row {
            let size = self.stage.screen.bounds().size;
            let (to, x, y) = over_window(self.whole(row.pan), size);
            move_layer(&self.stage.screen, None, to, motion);
            scale_layer(&self.stage.screen, None, (x, y), motion);
        }
        for scene in row.into_iter().flat_map(|row| &row.cards) {
            let (Some(card), Some(row)) = (self.cards.get(&scene.window), row) else {
                continue;
            };
            let (to, x, y) = over_window(self.real(scene, row), card.layer.bounds().size);
            move_layer(&card.layer, None, to, motion);
            scale_layer(&card.layer, None, (x, y), motion);
        }
    }

    fn root(&self) -> Option<Retained<CALayer>> {
        self.window.contentView()?.layer()
    }
}

/// Runs `changes` in one transaction with no implicit animation, and `after`
/// once its animations are over.
fn transact(changes: impl FnOnce(), after: Option<Box<dyn Fn()>>) {
    CATransaction::begin();
    CATransaction::setDisableActions(true);
    if let Some(after) = after {
        let block = RcBlock::new(after);
        // SAFETY: Core Animation copies the block and runs it on this thread.
        unsafe { CATransaction::setCompletionBlock(Some(&block)) };
    }
    changes();
    CATransaction::commit();
}

impl OverviewScreen for OverviewScreenOS {
    fn may_photograph(&self) -> bool {
        preflight_screen_capture_access()
    }

    fn reduces_motion(&self) -> bool {
        NSWorkspace::sharedWorkspace().accessibilityDisplayShouldReduceMotion()
    }

    fn hit_card(
        &self,
        display: CGDirectDisplayID,
        space: WorkspaceId,
        point: DVec2,
    ) -> Option<CardHit> {
        let panel = self.panels.get(&(display, space))?;
        (!panel.beside).then(|| panel.hit_card(point).map_or(CardHit::Miss, CardHit::Card))
    }

    fn take_keyboard(&mut self) {
        if let Some(keys) = &self.keys {
            keys.take_keyboard();
        }
    }

    fn show(&mut self, scene: &Scene, motion: Motion) {
        let opening = self.keys.is_none();
        if opening {
            self.motion = motion;
            // Icons that came after the last closing are used from the start.
            self.icons.arrived();
        }
        let shown = scene.rows.iter().map(|row| (row, false));
        let beside = scene.beside.iter().map(|row| (row, true));
        let rows = shown.chain(beside).collect::<Vec<_>>();
        let cards = rows.iter().flat_map(|(row, _)| &row.cards);
        let tabs = rows.iter().flat_map(|(row, _)| &row.bar.tabs);
        let small = tabs.flat_map(|tab| &tab.picture.windows);
        let apps = cards.map(|card| card.pid);
        let apps = apps.chain(small.map(|window| window.pid));
        let apps = apps.collect::<HashSet<_>>();
        self.icons.show(&apps);
        self.panels.retain(|place, panel| {
            let keep = rows
                .iter()
                .any(|(row, _)| (row.display, row.space) == *place);
            if !keep {
                panel.window.orderOut(None);
            }
            keep
        });
        for (row, beside) in rows {
            let place = (row.display, row.space);
            let is_new = !self.panels.contains_key(&place);
            if is_new {
                if beside && self.refused.contains(&place) {
                    continue;
                }
                let Some(panel) = Panel::new(self.mtm, row, &self.texts, beside) else {
                    self.refused.insert(place);
                    continue;
                };
                self.panels.insert(place, panel);
            }
            let Some(panel) = self.panels.get_mut(&place) else {
                continue;
            };
            if panel.beside != beside {
                panel.beside = beside;
                // A window on all desktops has a card on each, and its live
                // picture goes to the one that is shown.
                self.live.stop_all();
            }
            let opening = opening && !beside;
            // One that comes while the overview is open appears in place.
            let at_once = beside || (is_new && !opening);
            let motion = if at_once { Motion::Instant } else { motion };
            transact(
                || {
                    let marking = self.motion;
                    let media = Media {
                        icons: &self.icons,
                        texts: &self.texts,
                        photos: &self.photos,
                    };
                    panel.show(row, media, motion, opening, marking);
                    if opening && let Some(root) = panel.root() {
                        fade_layer(&root, Some(0.0), 1.0, &OPENING, motion);
                    }
                },
                None,
            );
            if is_new {
                panel.window.orderFrontRegardless();
            }
        }
        if opening {
            let at = scene
                .rows
                .first()
                .map_or(NSRect::ZERO, |row| cocoa_frame(self.mtm, row.bounds))
                .origin;
            let keys = Keys::new(self.mtm, self.events.clone(), at);
            keys.take_keyboard();
            self.keys = Some(keys);
            set_overview_open(true);
        }
        set_overview_desktops(scene.rows.iter().any(|row| row.bar.tabs.len() > 1));
        self.describe(scene);
    }

    fn hide(&mut self, scene: &Scene, motion: Motion) {
        set_overview_open(false);
        // Gives the keyboard back at once, while the cards still move.
        self.keys = None;
        self.live.stop_all();
        self.cancel_photos();
        self.refused.clear();
        for (place, panel) in self.panels.drain() {
            if motion == Motion::Instant || panel.beside {
                panel.window.orderOut(None);
                continue;
            }
            panel.window.setIgnoresMouseEvents(true);
            let mut rows = scene.rows.iter();
            let row = rows.find(|row| (row.display, row.space) == place);
            let window = panel.window.clone();
            transact(
                || {
                    panel.leave(row, motion);
                    if let Some(root) = panel.root() {
                        fade_layer(&root, Some(1.0), 0.0, &CLOSING, motion);
                    }
                },
                Some(Box::new(move || window.orderOut(None))),
            );
        }
    }

    fn has_panel(&self, display: CGDirectDisplayID, space: WorkspaceId) -> bool {
        self.panels.contains_key(&(display, space))
    }

    fn photograph(
        &mut self,
        window: WinID,
        size: IVec2,
        display: CGDirectDisplayID,
        generation: u32,
    ) {
        let events = self.events.clone();
        let unwanted = self.unwanted.clone();
        let late = unwanted.clone();
        let scale = self.scale_of(display);
        self.filters.capture_window(
            CaptureTarget {
                window,
                size,
                scale,
                reuse_filter: true,
            },
            CaptureOptions {
                check_blank: true,
                digest: false,
                sample_edge_color: false,
            },
            move || unwanted.load(Ordering::Relaxed),
            move |result| {
                if late.load(Ordering::Relaxed) {
                    return;
                }
                _ = events.send(Event::OverviewPhoto {
                    window_id: window,
                    generation,
                    result: result.map(share),
                });
            },
        );
    }

    fn photograph_wallpaper(&mut self, display: CGDirectDisplayID, size: IVec2, generation: u32) {
        let events = self.events.clone();
        let unwanted = self.unwanted.clone();
        let late = unwanted.clone();
        capture_wallpaper(
            display,
            size,
            self.scale_of(display),
            move || unwanted.load(Ordering::Relaxed),
            move |result| {
                if late.load(Ordering::Relaxed) {
                    return;
                }
                _ = events.send(Event::OverviewWallpaper {
                    display_id: display,
                    generation,
                    result: result.map(share),
                });
            },
        );
    }

    fn set_wallpaper(&mut self, display: CGDirectDisplayID, photo: &Photo) {
        let panels = self.panels.iter().filter(|((id, _), _)| *id == display);
        for bar in panels.filter_map(|(_, panel)| panel.bar.as_ref()) {
            transact(|| bar.set_wallpaper(&photo.image), None);
        }
        let photo = photo.image.clone();
        self.photos.wallpapers.insert(display, photo);
    }

    fn set_photo(&mut self, window: WinID, photo: &Photo) {
        for bar in self.panels.values().filter_map(|panel| panel.bar.as_ref()) {
            transact(|| bar.set_photo(window, &photo.image), None);
        }
        self.photos.windows.insert(window, photo.image.clone());
        // A late still must not cover a picture that is live, which only one
        // on the shown desktop is.
        let live = self.live.is_live(window);
        let panels = self.panels.values().filter(|panel| panel.beside || !live);
        for card in panels.filter_map(|panel| panel.cards.get(&window)) {
            transact(|| card.set_picture(Some(photo.image.contents())), None);
        }
    }

    fn set_live(&mut self, windows: &[WinID]) {
        self.live.retain(|window| windows.contains(&window));
        let wanted = windows
            .iter()
            .filter(|window| !self.live.has(**window))
            .filter_map(|window| {
                let (panel, card) = self
                    .panels
                    .values()
                    .filter(|panel| !panel.beside)
                    .find_map(|panel| Some((panel, panel.cards.get(window)?)))?;
                let real = card.scene.real.size().as_dvec2().max(DVec2::ONE);
                let shown = card.scene.frame.size();
                let scale = (shown.x / real.x).max(shown.y / real.y).min(1.0);
                let (blank, caption) = (card.blank.clone(), card.caption.clone());
                Some(Wanted {
                    window: *window,
                    layer: card.picture.clone(),
                    pixels: (real * scale * panel.scale).round().as_ivec2(),
                    on_first: Box::new(move || {
                        blank.setHidden(true);
                        caption.setHidden(false);
                    }),
                })
            })
            .collect();
        self.live.start(wanted);
    }

    fn clear_photos(&mut self) {
        self.cancel_photos();
        transact(
            || {
                for card in self.panels.values().flat_map(|panel| panel.cards.values()) {
                    card.set_picture(None);
                }
                for bar in self.panels.values().filter_map(|panel| panel.bar.as_ref()) {
                    bar.clear_photos();
                }
            },
            None,
        );
    }

    fn ready(&mut self) {
        self.live.poll();
        self.show_icons();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn voiceover_reads_the_title_then_the_app_once_each() {
        assert_eq!(spoken_label("Inbox", "Mail"), "Inbox, Mail");
        assert_eq!(spoken_label("Mail", "Mail"), "Mail");
        assert_eq!(spoken_label("", "Mail"), "Mail");
        assert_eq!(spoken_label("Inbox", ""), "Inbox");
    }

    #[test]
    fn a_card_starts_exactly_over_its_window() {
        let window = DRect::new(DVec2::new(100.0, 50.0), DVec2::new(800.0, 600.0));
        let real = flipped(window, 900.0);
        let (at, x, y) = over_window(real, CGSize::new(400.0, 200.0));
        assert!((real.origin.y - 250.0).abs() < f64::EPSILON);
        assert!((at.x - 500.0).abs() < f64::EPSILON);
        assert!((at.y - 550.0).abs() < f64::EPSILON);
        assert!((x - 2.0).abs() < f64::EPSILON && (y - 3.0).abs() < f64::EPSILON);
    }

    #[test]
    fn hit_presented_respects_strip_pan_lifted_scale_and_z_order() {
        let size = DVec2::new(1000.0, 800.0);
        // Strip panned left by 200 pt -> strip_pos.x = 500 - 200 = 300.
        let strip_pos = CGPoint::new(300.0, 400.0);
        // Unscaled strip card at x=[400..600], y_top=[300..500] -> CA y=[300..500].
        // Selected card lifted by 10% -> CA rect x=[390..610], y=[290..510],
        // visibly at top-down x=[190..410], y=[290..510].
        let selected_card = PresentedCard {
            window: 1,
            floating: false,
            selected: true,
            order: 0,
            frame: CGRect::new(CGPoint::new(390.0, 290.0), CGSize::new(220.0, 220.0)),
        };
        // Unselected neighbour overlapping the lifted rim at CA x=[602..802].
        let neighbour = PresentedCard {
            window: 2,
            floating: false,
            selected: false,
            order: 1,
            frame: CGRect::new(CGPoint::new(602.0, 300.0), CGSize::new(200.0, 200.0)),
        };
        // Two overlapping unselected floating shelf cards (higher sibling order
        // paints on top even when passed later in iteration order).
        let shelf_back = PresentedCard {
            window: 9,
            floating: true,
            selected: false,
            order: 0,
            frame: CGRect::new(CGPoint::new(700.0, 650.0), CGSize::new(120.0, 100.0)),
        };
        let shelf_front = PresentedCard {
            window: 10,
            floating: true,
            selected: false,
            order: 1,
            frame: CGRect::new(CGPoint::new(720.0, 650.0), CGSize::new(120.0, 100.0)),
        };
        let cards = [neighbour, selected_card, shelf_back, shelf_front];
        // Outer enlarged top-left rim of selected card (outside unscaled [200..400, 300..500]).
        assert_eq!(
            hit_presented(size, strip_pos, cards, DVec2::new(195.0, 295.0)),
            Some(1)
        );
        // Overlap between selected card's lifted right edge and neighbour: selected wins.
        assert_eq!(
            hit_presented(size, strip_pos, cards, DVec2::new(405.0, 400.0)),
            Some(1)
        );
        // Floating shelf hit ignores strip pan, and front sibling beats back sibling.
        assert_eq!(
            hit_presented(size, strip_pos, cards, DVec2::new(750.0, 100.0)),
            Some(10)
        );
        assert_eq!(
            hit_presented(size, strip_pos, cards, DVec2::new(710.0, 100.0)),
            Some(9)
        );
        // Outside all presented bounds misses.
        assert_eq!(
            hit_presented(size, strip_pos, cards, DVec2::new(50.0, 400.0)),
            None
        );
    }
}
