//! The icons of the apps on the cards. macOS takes many milliseconds to make
//! one, so each is made once, off the main thread, and kept for the next
//! opening.

use std::collections::{HashMap, HashSet};
use std::sync::mpsc::{Receiver, Sender, channel};

use objc2::rc::Retained;
use objc2_app_kit::NSRunningApplication;
use objc2_core_foundation::{CFRetained, CGPoint, CGRect, CGSize};
use objc2_core_graphics::{
    CGBitmapContextCreate, CGBitmapContextCreateImage, CGBitmapInfo, CGColorSpace, CGContext,
    CGImage, CGImageAlphaInfo, CGInterpolationQuality,
};
use objc2_quartz_core::{CALayer, kCAFilterTrilinear};

use super::card::{LARGE_ICON, tint};
use super::{Motion, PART, fade_layer, plain};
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
            let image = resized(&image, WIDTH)?;
            let tint = tint::of(&image);
            Some(Self { image, tint })
        })
    }
}

pub(super) struct Icons {
    /// The icon of each app macOS was asked about, or `None` if it has none.
    known: HashMap<Pid, Option<Icon>>,
    /// The apps macOS is still asked about.
    waiting: HashSet<Pid>,
    wanted: Sender<Pid>,
    made: Receiver<(Pid, Option<Icon>)>,
}

impl Icons {
    pub(super) fn new(events: EventSender) -> Self {
        Self::made_by(Icon::of, events)
    }

    /// Icons that one thread gets from `find`, one after the other. Each one
    /// is announced with [`Event::OverviewReady`].
    fn made_by(find: impl Fn(Pid) -> Option<Icon> + Send + 'static, events: EventSender) -> Self {
        let (wanted, wishes) = channel::<Pid>();
        let (answers, made) = channel();
        std::thread::spawn(move || {
            for pid in wishes {
                if answers.send((pid, find(pid))).is_err() {
                    return;
                }
                _ = events.send(Event::OverviewReady);
            }
        });
        Self {
            known: HashMap::new(),
            waiting: HashSet::new(),
            wanted,
            made,
        }
    }

    pub(super) fn get(&self, pid: Pid) -> Option<&Icon> {
        self.known.get(&pid)?.as_ref()
    }

    /// Lets go of the icon of every app but `apps`, and has the missing ones
    /// made.
    pub(super) fn show(&mut self, apps: &HashSet<Pid>) {
        self.known.retain(|pid, _| apps.contains(pid));
        for pid in apps {
            if !self.known.contains_key(pid) && self.waiting.insert(*pid) {
                _ = self.wanted.send(*pid);
            }
        }
    }

    /// The apps macOS answered for since the last call.
    pub(super) fn arrived(&mut self) -> Vec<Pid> {
        let made = self.made.try_iter();
        made.map(|(pid, icon)| {
            self.waiting.remove(&pid);
            self.known.insert(pid, icon);
            pid
        })
        .collect()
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
    fade_layer(layer, Some(0.0), 1.0, &PART, motion);
}

/// Draws `image` resized to `to` pixels wide into an RGBA buffer and passes the
/// pixels and row width to `inspect` without allocating an output `CGImage`.
pub(super) fn sample_resized<R>(
    image: &CGImage,
    to: f64,
    inspect: impl FnOnce(&[u8], usize) -> R,
) -> Option<R> {
    with_resized(image, to, |pixels, width, _| inspect(pixels, width))
}

/// `image` made `to` pixels wide.
fn resized(image: &CGImage, to: f64) -> Option<CFRetained<CGImage>> {
    // This copies the pixels.
    with_resized(image, to, |_, _, context| {
        CGBitmapContextCreateImage(Some(context))
    })?
}

fn with_resized<R>(
    image: &CGImage,
    to: f64,
    finish: impl FnOnce(&[u8], usize, &CGContext) -> R,
) -> Option<R> {
    #[expect(
        clippy::cast_precision_loss,
        reason = "a picture has far fewer pixels than an f64 can count"
    )]
    let (width, height) = (
        CGImage::width(Some(image)).max(1) as f64,
        CGImage::height(Some(image)).max(1) as f64,
    );
    let size = CGSize::new(to, (to * height / width).round().clamp(1.0, 4.0 * to));
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "both sides are between 1 and 640"
    )]
    let (width, height) = (size.width as usize, size.height as usize);
    let mut pixels = vec![0_u8; width * height * 4];
    let space = CGColorSpace::new_device_rgb()?;
    // SAFETY: `pixels` is as large as the sizes say and outlives the context.
    let context = unsafe {
        CGBitmapContextCreate(
            pixels.as_mut_ptr().cast(),
            width,
            height,
            8,
            width * 4,
            Some(&space),
            CGBitmapInfo::from_bits_retain(CGImageAlphaInfo::PremultipliedLast.0).0,
        )
    }?;
    CGContext::set_interpolation_quality(Some(&context), CGInterpolationQuality::High);
    CGContext::draw_image(
        Some(&context),
        CGRect::new(CGPoint::ZERO, size),
        Some(image),
    );
    let out = finish(&pixels, width, &context);
    drop(context);
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_app_is_asked_about_once_and_its_icon_kept_while_it_is_shown() {
        let (events, received) = EventSender::new();
        let (asked, questions) = channel();
        let (answer, answers) = channel::<()>();
        let mut icons = Icons::made_by(
            move |pid| {
                asked.send(pid).unwrap();
                answers.recv().ok()?;
                (pid == 7).then(|| Icon {
                    image: blank(),
                    tint: [0.0; 3],
                })
            },
            events,
        );
        let answered = |icons: &mut Icons| {
            answer.send(()).unwrap();
            let wait = std::time::Duration::from_secs(10);
            received.recv_timeout(wait).expect("an announcement");
            icons.arrived()
        };

        // The app goes away and comes back before macOS answered.
        icons.show(&HashSet::from([7]));
        icons.show(&HashSet::new());
        icons.show(&HashSet::from([7]));
        assert_eq!(answered(&mut icons), [7]);
        assert!(icons.get(7).is_some());

        icons.show(&HashSet::from([7, 8]));
        assert_eq!(answered(&mut icons), [8]);
        icons.show(&HashSet::from([7, 8]));
        assert!(icons.get(7).is_some() && icons.get(8).is_none());

        icons.show(&HashSet::new());
        assert!(icons.get(7).is_none());
        drop((icons, answer));
        assert_eq!(questions.iter().collect::<Vec<_>>(), [7, 8]);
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
