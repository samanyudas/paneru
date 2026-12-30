//! Draws the window overview over every display and takes the pictures its
//! cards show (miri#809).

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};

use bevy::math::{DVec2, IVec2};
use block2::RcBlock;
use objc2::rc::Retained;
use objc2::runtime::AnyObject;
use objc2::{MainThreadMarker, MainThreadOnly as _};
use objc2_app_kit::{
    NSAppearance, NSAppearanceCustomization as _, NSAppearanceNameDarkAqua, NSColor, NSPanel,
    NSScreen, NSView, NSVisualEffectBlendingMode, NSVisualEffectMaterial, NSVisualEffectState,
    NSVisualEffectView, NSWorkspace,
};
use objc2_core_foundation::{CFRetained, CGPoint, CGRect, CGSize};
use objc2_core_graphics::{CGColor, CGDirectDisplayID};
use objc2_foundation::{NSArray, NSNumber, NSPoint, NSRect, NSString, NSValue, ns_string};
use objc2_quartz_core::{
    CAGradientLayer, CALayer, CAMediaTiming as _, CASpringAnimation, CATransaction,
    kCAFillModeBackwards, kCAGravityResizeAspectFill,
};

use crate::ecs::overview::layout::DRect;
use crate::ecs::overview::{CardScene, Motion, OverviewScreen, RowScene, Scene};
use crate::ecs::slice_photos::Photo;
use crate::events::{Event, EventSender};
use crate::platform::WinID;
use crate::platform::cocoa_ui::{OverlayLevel, cocoa_frame, make_layer_panel, scale_at};
use crate::platform::input::set_overview_open;
use crate::screen_capture::{
    CaptureOptions, CaptureTarget, WindowFilterCache, preflight_screen_capture_access, share,
};

mod card;
mod icons;
mod keys;
mod live;
mod map;
mod wallpaper;

use card::CardLayers;
use icons::Icons;
use keys::{Keys, SpokenCard};
use live::{Live, Wanted};
use map::MapLayers;
use wallpaper::Wallpaper;

/// How long the spring takes to respond at Miri's own animation speed, in
/// seconds. Critically damped, so nothing overshoots.
const RESPONSE: f64 = 0.3;
const MIRI_SPEED: f64 = 14.0;

fn color(red: f64, green: f64, blue: f64, alpha: f64) -> CFRetained<CGColor> {
    CGColor::new_srgb(red, green, blue, alpha)
}

/// The overview on one display.
struct Panel {
    window: Retained<NSPanel>,
    size: DVec2,
    scale: f64,
    /// Holds everything the overview draws.
    canvas: Retained<CALayer>,
    /// The desktop picture, blurred, behind everything. Empty while there is
    /// none, which leaves the blurred desktop itself.
    backdrop: Retained<CALayer>,
    /// The display itself, as a sheet of glass behind the cards of what it
    /// shows now.
    screen: Retained<CALayer>,
    /// Holds `screen` and the strip's cards, and moves as the row pans.
    strip: Retained<CALayer>,
    shelf: Retained<CALayer>,
    map: Option<MapLayers>,
    cards: HashMap<WinID, CardLayers>,
}

pub struct OverviewScreenOS {
    mtm: MainThreadMarker,
    events: EventSender,
    panels: HashMap<CGDirectDisplayID, Panel>,
    keys: Option<Keys>,
    filters: WindowFilterCache,
    live: Live,
    /// How the overview opened.
    motion: Motion,
    /// Set once the pictures asked for so far are no longer wanted.
    unwanted: Arc<AtomicBool>,
    /// The last desktop picture of each display, for the next opening to start
    /// with.
    wallpapers: HashMap<CGDirectDisplayID, Wallpaper>,
    loaded: (Sender<LoadedWallpaper>, Receiver<LoadedWallpaper>),
    icons: Icons,
}

type LoadedWallpaper = (CGDirectDisplayID, Option<Wallpaper>);

impl OverviewScreenOS {
    pub fn new(mtm: MainThreadMarker, events: EventSender) -> Self {
        Self {
            mtm,
            live: Live::new(mtm, events.clone()),
            icons: Icons::new(events.clone()),
            events,
            panels: HashMap::new(),
            keys: None,
            filters: WindowFilterCache::default(),
            motion: Motion::Instant,
            unwanted: Arc::default(),
            wallpapers: HashMap::new(),
            loaded: channel(),
        }
    }

    /// Takes no more of the pictures asked for so far.
    fn cancel_photos(&mut self) {
        self.filters.forget(None);
        std::mem::take(&mut self.unwanted).store(true, Ordering::Relaxed);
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
                    }
                }
            },
            None,
        );
    }

    /// Shows the desktop picture that `display` had last, and gets the one it
    /// has now.
    fn load_wallpaper(&self, display: CGDirectDisplayID) {
        self.show_wallpaper(display);
        let file = ns_screen(self.mtm, display).and_then(|screen| wallpaper::file(&screen));
        let loaded = self.loaded.0.clone();
        let events = self.events.clone();
        let done = move |photo: Option<Wallpaper>| {
            let picture = photo.or_else(|| wallpaper::load(file.as_deref()?));
            if loaded.send((display, picture)).is_ok() {
                _ = events.send(Event::OverviewReady);
            }
        };
        if self.may_photograph() {
            wallpaper::photograph(display, done);
        } else {
            std::thread::spawn(move || done(None));
        }
    }

    fn show_wallpaper(&self, display: CGDirectDisplayID) {
        if let Some(panel) = self.panels.get(&display) {
            let picture = self.wallpapers.get(&display);
            // SAFETY: a layer takes a `CGImage` as its contents.
            unsafe {
                panel
                    .backdrop
                    .setContents(picture.map(|picture| (*picture.0).as_ref()));
            };
        }
    }

    fn card(&self, window: WinID) -> Option<&CardLayers> {
        self.panels
            .values()
            .find_map(|panel| panel.cards.get(&window))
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

fn ns_screen(mtm: MainThreadMarker, display: CGDirectDisplayID) -> Option<Retained<NSScreen>> {
    NSScreen::screens(mtm).iter().find(|screen| {
        screen
            .deviceDescription()
            .objectForKey(ns_string!("NSScreenNumber"))
            .and_then(|number| number.downcast::<NSNumber>().ok())
            .is_some_and(|number| number.unsignedIntValue() == display)
    })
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

/// Moves `layer` to `to` from where it shows now, or from `from`. One that is
/// already on its way there keeps going, in step with its scale.
fn move_layer(layer: &CALayer, from: Option<CGPoint>, to: CGPoint, motion: Motion) {
    if from.is_none() && layer.position() == to {
        return;
    }
    // SAFETY: a main-thread read of what Core Animation shows now.
    let shown = unsafe { layer.presentationLayer() };
    let from = from.unwrap_or_else(|| shown.map_or(layer.position(), |shown| shown.position()));
    layer.setPosition(to);
    if motion == Motion::Instant || from != to {
        let value = |point: CGPoint| NSValue::new(NSPoint::new(point.x, point.y));
        animate(
            layer,
            ns_string!("position"),
            &value(from),
            &value(to),
            motion,
        );
    }
}

/// Scales `layer` to `to` from how it shows now, or from `from`.
fn scale_layer(layer: &CALayer, from: Option<(f64, f64)>, to: (f64, f64), motion: Motion) {
    // SAFETY: a main-thread read of what Core Animation shows now.
    let shown = unsafe { layer.presentationLayer() };
    let from = from.unwrap_or_else(|| {
        let now = shown.map_or(layer.transform(), |shown| shown.transform());
        (now.m11, now.m22)
    });
    let axes = [
        (ns_string!("transform.scale.x"), from.0, to.0),
        (ns_string!("transform.scale.y"), from.1, to.1),
    ];
    for (key, from, to) in axes {
        let (from, to) = (NSNumber::new_f64(from), NSNumber::new_f64(to));
        // SAFETY: the key path takes a number.
        unsafe {
            let () = objc2::msg_send![layer, setValue: &*to, forKeyPath: key];
        }
        animate(layer, key, &from, &to, motion);
    }
}

fn fade_layer(layer: &CALayer, from: f32, to: f32, motion: Motion) {
    layer.setOpacity(to);
    animate(
        layer,
        ns_string!("opacity"),
        &NSNumber::new_f32(from),
        &NSNumber::new_f32(to),
        motion,
    );
}

impl Panel {
    fn new(mtm: MainThreadMarker, row: &RowScene) -> Option<Self> {
        let window = make_layer_panel(
            mtm,
            cocoa_frame(mtm, row.bounds),
            OverlayLevel::Overview,
            false,
            &NSColor::clearColor(),
            true,
        );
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
        let whole = CGRect::new(CGPoint::ZERO, CGSize::new(size.x, size.y));
        let backdrop = plain(whole);
        // SAFETY: a plain read of a constant.
        backdrop.setContentsGravity(unsafe { kCAGravityResizeAspectFill });
        let strip = plain(whole);
        let shelf = plain(whole);
        let place = row.screen.size();
        let screen = plain(CGRect::new(CGPoint::ZERO, CGSize::new(place.x, place.y)));
        screen.setCornerRadius(card::RADIUS + 4.0);
        screen.setBackgroundColor(Some(&color(1.0, 1.0, 1.0, 0.12)));
        screen.setBorderWidth(1.0);
        screen.setBorderColor(Some(&color(1.0, 1.0, 1.0, 0.22)));
        screen.setZPosition(-1.0);
        strip.addSublayer(&screen);
        for layer in [&backdrop, &strip, &shelf] {
            canvas.addSublayer(layer);
        }
        Some(Self {
            window,
            canvas,
            size,
            scale: scale_at(mtm, row.bounds),
            backdrop,
            screen,
            strip,
            shelf,
            map: None,
            cards: HashMap::new(),
        })
    }

    /// Where the strip layer is with its row panned by `pan`.
    fn panned(&self, pan: f64) -> CGPoint {
        CGPoint::new(self.size.x / 2.0 - pan, self.size.y / 2.0)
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
        selected: Option<WinID>,
        icons: &Icons,
        motion: Motion,
        opening: bool,
    ) {
        self.cards.retain(|window, card| {
            let keep = row.cards.iter().any(|shown| shown.window == *window);
            if !keep {
                card.layer.removeFromSuperlayer();
            }
            keep
        });
        let pan_motion = if opening { Motion::Instant } else { motion };
        move_layer(&self.strip, None, self.panned(row.pan), pan_motion);
        let screen = flipped(row.screen, self.size.y);
        let (from, x, y) = over_window(self.whole(row.pan), screen.size);
        let from = opening.then_some(from);
        move_layer(&self.screen, from, centre(screen), motion);
        if opening {
            scale_layer(&self.screen, Some((x, y)), (1.0, 1.0), motion);
        }
        for scene in &row.cards {
            let real = self.real(scene, row);
            let place = flipped(scene.frame, self.size.y);
            let old = self.cards.remove(&scene.window);
            let is_new = old.is_none();
            let card = self.update(old, scene, icons);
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
            let to = card.select(selected == Some(scene.window));
            if from.is_some() || (card.layer.transform().m11 - to).abs() > 1e-6 {
                let from = from.map(|(_, x, y)| (x, y));
                scale_layer(&card.layer, from, (to, to), card_motion);
            }
            self.cards.insert(scene.window, card);
        }
        self.show_map(row, selected, icons, motion);
    }

    fn show_map(&mut self, row: &RowScene, selected: Option<WinID>, icons: &Icons, motion: Motion) {
        if !self.map.as_ref().is_some_and(|map| map.draws(row)) {
            if let Some(old) = self.map.take() {
                old.layer.removeFromSuperlayer();
            }
            self.map = MapLayers::new(row, icons, self.size.y);
            if let Some(map) = &self.map {
                self.canvas.addSublayer(&map.layer);
            }
        }
        if let Some(map) = &self.map {
            map.select(selected, self.size.y, motion);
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
            &self.shelf
        } else {
            &self.strip
        }
    }

    /// Sends the cards to their windows as `row` has them.
    fn leave(&self, row: Option<&RowScene>, motion: Motion) {
        if let Some(row) = row {
            let size = self.screen.bounds().size;
            let (to, x, y) = over_window(self.whole(row.pan), size);
            move_layer(&self.screen, None, to, motion);
            scale_layer(&self.screen, None, (x, y), motion);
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

    fn show(&mut self, scene: &Scene, motion: Motion) {
        let opening = self.keys.is_none();
        if opening {
            self.motion = motion;
            // Icons that came after the last closing are used from the start.
            self.icons.arrived();
        }
        let cards = scene.rows.iter().flat_map(|row| &row.cards);
        let apps = cards.map(|card| card.pid).collect::<HashSet<_>>();
        self.icons.show(&apps);
        self.panels.retain(|display, panel| {
            let keep = scene.rows.iter().any(|row| row.display == *display);
            if !keep {
                panel.window.orderOut(None);
            }
            keep
        });
        for row in &scene.rows {
            let is_new = !self.panels.contains_key(&row.display);
            if is_new {
                let Some(panel) = Panel::new(self.mtm, row) else {
                    continue;
                };
                self.panels.insert(row.display, panel);
                self.load_wallpaper(row.display);
            }
            let Some(panel) = self.panels.get_mut(&row.display) else {
                continue;
            };
            transact(
                || {
                    panel.show(row, scene.selected, &self.icons, motion, opening);
                    if opening && let Some(root) = panel.root() {
                        fade_layer(&root, 0.0, 1.0, motion);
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
        self.describe(scene);
    }

    fn hide(&mut self, scene: &Scene, motion: Motion) {
        set_overview_open(false);
        // Gives the keyboard back at once, while the cards still move.
        self.keys = None;
        self.live.stop_all();
        self.cancel_photos();
        for (display, panel) in self.panels.drain() {
            if motion == Motion::Instant {
                panel.window.orderOut(None);
                continue;
            }
            panel.window.setIgnoresMouseEvents(true);
            let row = scene.rows.iter().find(|row| row.display == display);
            let window = panel.window.clone();
            transact(
                || {
                    panel.leave(row, motion);
                    if let Some(root) = panel.root() {
                        fade_layer(&root, 1.0, 0.0, motion);
                    }
                },
                Some(Box::new(move || window.orderOut(None))),
            );
        }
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
        let scale = self.panels.get(&display).map_or(1.0, |panel| panel.scale);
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

    fn set_photo(&mut self, window: WinID, photo: &Photo) {
        // A late still must not cover a picture that is live.
        if self.live.is_live(window) {
            return;
        }
        if let Some(card) = self.card(window) {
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
            },
            None,
        );
    }

    fn ready(&mut self) {
        self.live.poll();
        self.show_icons();
        while let Ok((display, picture)) = self.loaded.1.try_recv() {
            let old = match picture {
                Some(picture) => self.wallpapers.insert(display, picture),
                None => self.wallpapers.remove(&display),
            };
            transact(
                || {
                    self.show_wallpaper(display);
                    if old.is_none()
                        && self.wallpapers.contains_key(&display)
                        && let Some(panel) = self.panels.get(&display)
                    {
                        fade_layer(&panel.backdrop, 0.0, 1.0, self.motion);
                    }
                },
                None,
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_layer_on_its_way_is_not_stopped_by_the_same_target() {
        let layer = CALayer::new();
        let (from, to) = (CGPoint::new(900.0, 0.0), CGPoint::new(100.0, 0.0));
        let moves = || layer.animationKeys().is_some_and(|keys| !keys.is_empty());
        move_layer(&layer, Some(from), to, Motion::Spring(MIRI_SPEED));
        assert!(moves());
        move_layer(&layer, None, to, Motion::Instant);
        assert!(moves());
        move_layer(&layer, None, from, Motion::Instant);
        assert!(!moves());
    }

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
}
