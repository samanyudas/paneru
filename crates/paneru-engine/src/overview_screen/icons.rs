//! The icons of the apps on the cards. macOS takes many milliseconds to make
//! one, so each is made once, off the main thread, and kept for the next
//! opening.

use std::collections::{HashMap, HashSet};
use std::sync::mpsc::{Receiver, Sender, channel};

use objc2::rc::Retained;
use objc2_app_kit::NSRunningApplication;
use objc2_core_foundation::{CFRetained, CGPoint, CGRect, CGSize};
use objc2_core_graphics::CGImage;
use objc2_quartz_core::{CALayer, kCAFilterTrilinear};

use super::card::{LARGE_ICON, tint};
use super::wallpaper::resized;
use super::{Motion, fade_layer, plain};
use crate::events::{Event, EventSender};
use crate::platform::Pid;

/// How wide an icon is, in pixels: enough for the largest one on a display
/// with two pixels to a point.
const WIDTH: f64 = 2.0 * LARGE_ICON;

/// An app's icon and its main colour.
#[derive(Clone)]
pub(super) struct Icon {
    image: CFRetained<CGImage>,
    pub(super) tint: tint::Rgb,
}

// SAFETY: a `CGImage` never changes, and may be used and released on any
// thread.
unsafe impl Send for Icon {}

type Made = (Pid, Icon);

impl Icon {
    /// The icon of the app with process id `pid`. Asks macOS and waits.
    fn of(pid: Pid) -> Option<Self> {
        objc2::rc::autoreleasepool(|_| {
            let icon =
                NSRunningApplication::runningApplicationWithProcessIdentifier(pid)?.icon()?;
            let mut place = CGRect::new(CGPoint::ZERO, CGSize::new(WIDTH, WIDTH));
            // SAFETY: `place` outlives the call, and no context and hints are
            // valid.
            let image =
                unsafe { icon.CGImageForProposedRect_context_hints(&raw mut place, None, None) }?;
            let image = resized(&image, WIDTH, |_, _| ())?;
            let tint = tint::of(&image);
            Some(Self { image, tint })
        })
    }
}

pub(super) struct Icons {
    known: HashMap<Pid, Icon>,
    /// The apps whose icon was asked for, also those that have none.
    asked: HashSet<Pid>,
    made: (Sender<Made>, Receiver<Made>),
    events: EventSender,
}

impl Icons {
    pub(super) fn new(events: EventSender) -> Self {
        Self {
            known: HashMap::new(),
            asked: HashSet::new(),
            made: channel(),
            events,
        }
    }

    pub(super) fn get(&self, pid: Pid) -> Option<&Icon> {
        self.known.get(&pid)
    }

    /// Lets go of the icon of every app but `apps`.
    pub(super) fn keep(&mut self, apps: &HashSet<Pid>) {
        self.known.retain(|pid, _| apps.contains(pid));
        self.asked.retain(|pid| apps.contains(pid));
    }

    /// Makes the icons of `apps` that were not asked for yet. Each one is
    /// announced with [`Event::OverviewReady`].
    pub(super) fn load(&mut self, apps: &HashSet<Pid>) {
        let new = apps
            .iter()
            .copied()
            .filter(|pid| self.asked.insert(*pid))
            .collect::<Vec<_>>();
        if new.is_empty() {
            return;
        }
        let made = self.made.0.clone();
        let events = self.events.clone();
        std::thread::spawn(move || {
            for pid in new {
                if let Some(icon) = Icon::of(pid)
                    && made.send((pid, icon)).is_ok()
                {
                    _ = events.send(Event::OverviewReady);
                }
            }
        });
    }

    /// The apps whose icon was made since the last call.
    pub(super) fn arrived(&mut self) -> Vec<Pid> {
        let mut apps = Vec::new();
        while let Ok((pid, icon)) = self.made.1.try_recv() {
            if self.asked.contains(&pid) {
                self.known.insert(pid, icon);
                apps.push(pid);
            }
        }
        apps
    }
}

/// A layer for an app's icon, empty until it has one.
pub(super) fn icon_layer(icon: Option<&Icon>, frame: CGRect) -> Retained<CALayer> {
    let layer = plain(frame);
    // One picture serves every size, so a small one needs a smooth reduction.
    // SAFETY: a plain read of a constant.
    layer.setMinificationFilter(unsafe { kCAFilterTrilinear });
    if let Some(icon) = icon {
        set_icon(&layer, icon, Motion::Instant);
    }
    layer
}

/// Shows `icon` in a layer that had none.
pub(super) fn set_icon(layer: &CALayer, icon: &Icon, motion: Motion) {
    // SAFETY: a layer takes a `CGImage` as its contents.
    unsafe { layer.setContents(Some((*icon.image).as_ref())) };
    fade_layer(layer, 0.0, 1.0, motion);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_icon_is_kept_while_its_app_is_shown_and_asked_for_once() {
        let (events, _received) = EventSender::new();
        let mut icons = Icons::new(events);
        let icon = Icon {
            image: blank(),
            tint: [0.0; 3],
        };
        // No process has a negative id, so macOS has no icon for these.
        let shown = HashSet::from([-7, -8]);
        icons.load(&shown);
        assert_eq!(icons.asked, shown);
        icons.made.0.send((-7, icon.clone())).unwrap();
        assert_eq!(icons.arrived(), [-7]);
        assert!(icons.get(-7).is_some() && icons.get(-8).is_none());

        icons.keep(&HashSet::from([-8]));
        assert!(icons.get(-7).is_none());
        icons.made.0.send((-7, icon)).unwrap();
        assert!(icons.arrived().is_empty(), "a closed app's icon stays away");
        assert_eq!(icons.asked, HashSet::from([-8]));
    }

    fn blank() -> CFRetained<CGImage> {
        let space = objc2_core_graphics::CGColorSpace::new_device_rgb().expect("a colour space");
        // SAFETY: Core Graphics makes room for the pixels itself.
        let context = unsafe {
            objc2_core_graphics::CGBitmapContextCreate(
                std::ptr::null_mut(),
                1,
                1,
                8,
                4,
                Some(&space),
                objc2_core_graphics::CGImageAlphaInfo::PremultipliedLast.0,
            )
        }
        .expect("a context");
        objc2_core_graphics::CGBitmapContextCreateImage(Some(&context)).expect("an image")
    }
}
