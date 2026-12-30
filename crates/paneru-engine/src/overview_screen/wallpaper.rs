//! The desktop picture behind the cards of the window overview. With Screen
//! Recording permission it is a photo of the desktop picture alone, and
//! otherwise it comes from the picture's file. Neither asks the user anything.

use std::path::{Path, PathBuf};

use bevy::math::{DVec2, IVec2};
use objc2::AllocAnyThread as _;
use objc2::rc::Retained;
use objc2_app_kit::{NSImage, NSScreen, NSWorkspace};
use objc2_core_foundation::{CFRetained, CGPoint, CGRect, CGSize};
use objc2_core_graphics::{
    CGBitmapContextCreate, CGBitmapContextCreateImage, CGBitmapInfo, CGColorSpace, CGContext,
    CGDirectDisplayID, CGDisplayBounds, CGImage, CGImageAlphaInfo, CGInterpolationQuality,
};
use objc2_foundation::NSString;
use objc2_screen_capture_kit::{SCShareableContent, SCWindow};

use crate::ecs::slice_photos::Picture;
use crate::screen_capture::{
    CaptureOptions, capture, desktop_independent_filter, shareable_windows, with_shareable_content,
};

/// How wide the blurred picture is, in pixels, as it has no detail to lose,
/// and how far each round of its blur reaches.
const WIDTH: f64 = 160.0;
const REACH: usize = 7;
/// The part of macOS that shows the desktop picture.
const AGENT: &str = "com.apple.wallpaper.agent";
/// The brightest a part of the picture may be, of 255, so white text stands
/// out from the glass over it.
pub(super) const BRIGHTEST: u8 = 132;

/// A blurred desktop picture, made off the main thread.
#[derive(Clone)]
pub(super) struct Wallpaper(pub(super) CFRetained<CGImage>);

// SAFETY: a `CGImage` never changes, and may be used and released on any
// thread.
unsafe impl Send for Wallpaper {}

/// The file of the desktop picture on `screen`, if macOS names one that the
/// engine may read without asking the user.
pub(super) fn file(screen: &NSScreen) -> Option<PathBuf> {
    let path = NSWorkspace::sharedWorkspace()
        .desktopImageURLForScreen(screen)?
        .path()?;
    let path = PathBuf::from(path.to_string());
    let home = std::env::var_os("HOME").map(PathBuf::from)?;
    may_read(&path, &home).then_some(path)
}

/// Whether macOS lets an app read `path` without a permission question.
fn may_read(path: &Path, home: &Path) -> bool {
    const ASKS: [&str; 7] = [
        "Desktop",
        "Documents",
        "Downloads",
        "Library/Mobile Documents",
        "Library/CloudStorage",
        "Library/Containers",
        "Library/Group Containers",
    ];
    let in_library = path.components().any(|part| {
        Path::new(part.as_os_str())
            .extension()
            .is_some_and(|extension| extension == "photoslibrary")
    });
    path.is_absolute()
        && !in_library
        && !path.starts_with("/Volumes")
        && !ASKS
            .iter()
            .any(|folder| path.starts_with(home.join(folder)))
}

/// Photographs the desktop picture of `display` and nothing else, then hands
/// it to `done`, or `None` when macOS does not show one as its own window.
/// The caller makes sure that macOS allows it, as it would ask the user
/// otherwise.
pub(super) fn photograph(
    display: CGDirectDisplayID,
    done: impl Fn(Option<Wallpaper>) + Send + 'static,
) {
    let bounds = CGDisplayBounds(display);
    with_shareable_content(
        move |content| wallpaper_window(content, bounds).is_some(),
        move |found| {
            let window = found
                .ok()
                .and_then(|found| wallpaper_window(found.content(), bounds));
            let Some(window) = window else {
                done(None);
                return;
            };
            let filter = desktop_independent_filter(&window);
            let height = (WIDTH * bounds.size.height / bounds.size.width.max(1.0)).round();
            let size = DVec2::new(WIDTH, height).as_ivec2().max(IVec2::ONE);
            let options = CaptureOptions {
                check_blank: true,
                digest: false,
                sample_edge_color: false,
            };
            capture(&filter, size, 1.0, options, move |photo| {
                done(photo.ok().and_then(|photo| match &photo.image {
                    Picture::Image(image) => soft(image),
                    Picture::Shared(_) => None,
                }));
            });
        },
    );
}

/// The window that macOS shows the desktop picture in on the display with
/// `bounds`.
fn wallpaper_window(content: &SCShareableContent, bounds: CGRect) -> Option<Retained<SCWindow>> {
    shareable_windows(content).iter().find(|window| {
        // SAFETY: plain reads of a valid `SCWindow` from `content`.
        unsafe {
            window.isOnScreen()
                && window.frame() == bounds
                && window
                    .owningApplication()
                    .is_some_and(|app| app.bundleIdentifier().to_string() == AGENT)
        }
    })
}

/// Reads the picture at `path`. Takes a while for a large one, so it runs off
/// the main thread.
pub(super) fn load(path: &Path) -> Option<Wallpaper> {
    let path = NSString::from_str(path.to_str()?);
    objc2::rc::autoreleasepool(|_| {
        let image: Retained<NSImage> = NSImage::initWithContentsOfFile(NSImage::alloc(), &path)?;
        // SAFETY: a null rectangle, context and hints ask for the image as it
        // is.
        let image = unsafe {
            image.CGImageForProposedRect_context_hints(std::ptr::null_mut(), None, None)
        }?;
        soft(&image)
    })
}

/// `image` made small, blurred and darker.
fn soft(image: &CGImage) -> Option<Wallpaper> {
    let image = resized(image, WIDTH, |pixels, width| {
        blur(pixels, width);
        darken(pixels);
    })?;
    Some(Wallpaper(image))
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

/// `image` made `to` pixels wide, after `change` had its pixels, four bytes
/// each, and the number of them in a row.
pub(super) fn resized(
    image: &CGImage,
    to: f64,
    change: impl FnOnce(&mut [u8], usize),
) -> Option<CFRetained<CGImage>> {
    with_resized(image, to, |pixels, width, context| {
        change(pixels, width);
        // This copies the pixels.
        CGBitmapContextCreateImage(Some(context))
    })?
}

fn with_resized<R>(
    image: &CGImage,
    to: f64,
    finish: impl FnOnce(&mut [u8], usize, &CGContext) -> R,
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
    let out = finish(&mut pixels, width, &context);
    drop(context);
    Some(out)
}

/// Blurs a picture with `width` pixels in a row. Three rounds of plain means
/// look like a Gaussian blur.
fn blur(pixels: &mut [u8], width: usize) {
    let height = pixels.len() / 4 / width;
    let mut scratch = Vec::with_capacity(width.max(height));
    for _ in 0..3 {
        for row in 0..height {
            blur_line(pixels, row * width, 1, width, &mut scratch);
        }
        for column in 0..width {
            blur_line(pixels, column, width, height, &mut scratch);
        }
    }
}

/// Makes each of the `length` pixels from `first`, `step` apart, the mean of
/// those within [`REACH`]. The pixel at an end stands for those past it.
fn blur_line(
    pixels: &mut [u8],
    first: usize,
    step: usize,
    length: usize,
    scratch: &mut Vec<usize>,
) {
    for channel in 0..4 {
        let at = |index: usize| (first + index * step) * 4 + channel;
        scratch.clear();
        scratch.extend((0..length).map(|index| usize::from(pixels[at(index)])));
        for index in 0..length {
            let sum = (0..=2 * REACH)
                .map(|near| scratch[(index + near).saturating_sub(REACH).min(length - 1)])
                .sum::<usize>();
            pixels[at(index)] = u8::try_from(sum / (2 * REACH + 1)).unwrap_or(u8::MAX);
        }
    }
}

/// Makes a bright picture as dark as it takes for no part of it to be brighter
/// than [`BRIGHTEST`], and leaves a dark one alone.
fn darken(pixels: &mut [u8]) {
    let (pixels, _) = pixels.as_chunks_mut::<4>();
    let brightness = |pixel: &[u8; 4]| {
        let [red, green, blue, _] = pixel.map(u32::from);
        (54 * red + 183 * green + 19 * blue) / 256
    };
    let brightest = pixels.iter().map(brightness).max().unwrap_or(0);
    if brightest <= u32::from(BRIGHTEST) {
        return;
    }
    for value in pixels.iter_mut().flat_map(|pixel| &mut pixel[..3]) {
        let darker = u32::from(*value) * u32::from(BRIGHTEST) / brightest;
        *value = u8::try_from(darker).unwrap_or(u8::MAX);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_blur_spreads_an_edge_and_keeps_an_even_picture() {
        let mut even = vec![90_u8; 40 * 30 * 4];
        blur(&mut even, 40);
        assert!(even.iter().all(|value| *value == 90));

        let mut edge = (0..40 * 30)
            .flat_map(|pixel| [if pixel % 40 < 20 { 0 } else { 255 }; 4])
            .collect::<Vec<u8>>();
        blur(&mut edge, 40);
        let row = edge[..160].iter().step_by(4).copied().collect::<Vec<_>>();
        assert!(row.is_sorted(), "{row:?}");
        assert!(row[0] < 5 && row[39] > 250, "{row:?}");
        assert!(row.windows(2).all(|pair| pair[1] - pair[0] < 30), "{row:?}");
    }

    #[test]
    fn only_a_bright_picture_gets_darker_and_it_keeps_its_contrast() {
        let plum = [146, 34, 112, 255].repeat(8);
        let mut dark = plum.clone();
        darken(&mut dark);
        assert_eq!(dark, plum);
        let mut bright = [[255, 255, 255, 255], [120, 120, 120, 255]].concat();
        darken(&mut bright);
        assert_eq!(bright, [132, 132, 132, 255, 62, 62, 62, 255]);
    }

    #[test]
    fn a_picture_behind_a_permission_question_is_left_alone() {
        let home = Path::new("/Users/someone");
        let may = |path: &str| may_read(Path::new(path), home);
        assert!(may("/System/Library/Desktop Pictures/Tahoe.heic"));
        assert!(may("/Users/someone/Pictures/beach.jpg"));
        assert!(may("/Users/someone/Library/Application Support/a.png"));
        for asks in [
            "/Users/someone/Desktop/a.png",
            "/Users/someone/Documents/a.png",
            "/Users/someone/Downloads/sub/a.png",
            "/Users/someone/Library/Mobile Documents/a.png",
            "/Users/someone/Library/Containers/app/a.png",
            "/Users/someone/Pictures/Photos Library.photoslibrary/a.heic",
            "/Volumes/Disk/a.png",
            "a.png",
        ] {
            assert!(!may(asks), "{asks}");
        }
    }
}
