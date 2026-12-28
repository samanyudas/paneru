//! The tint of a card's glass: the main colour of its app's icon, dark enough
//! for white text.

use objc2_core_foundation::CFRetained;
use objc2_core_graphics::CGColor;

use super::super::wallpaper::resized;
use super::super::{color, icon};
use crate::platform::Pid;

type Rgb = [f64; 3];

/// How wide an icon is, in pixels, when its colours are counted.
const SAMPLE: f64 = 32.0;
/// The luminance and the strongest channel that a tint has at most.
const BRIGHTEST: f64 = 0.15;
const STRONGEST: f64 = 0.78;
/// How solid the glass is at the top and the bottom of a card, and how much of
/// the tint's brightness the bottom keeps.
const TOP: f64 = 0.60;
const BOTTOM: f64 = 0.74;
const FALL: f64 = 0.5;
/// The tint for an icon with no colour of its own.
const GREY: Rgb = [0.52, 0.55, 0.60];

/// The colours of the glass at the top and the bottom of a card of the app
/// with process id `pid`.
pub(super) fn glass(pid: Pid) -> [CFRetained<CGColor>; 2] {
    // SAFETY: a null rectangle, context and hints ask for the image as it is.
    let image = icon(pid).and_then(|icon| unsafe {
        icon.CGImageForProposedRect_context_hints(std::ptr::null_mut(), None, None)
    });
    let mut main = GREY;
    if let Some(image) = image {
        _ = resized(&image, SAMPLE, |pixels, _| main = main_colour(pixels));
    }
    stops(dark(main)).map(|([red, green, blue], alpha)| color(red, green, blue, alpha))
}

fn stops(tint: Rgb) -> [(Rgb, f64); 2] {
    [(tint, TOP), (tint.map(|channel| channel * FALL), BOTTOM)]
}

/// The mean of the pixels in the widest band of hues, or [`GREY`] when few
/// pixels have a hue. The pixels are four premultiplied bytes each.
fn main_colour(pixels: &[u8]) -> Rgb {
    const BANDS: usize = 12;
    let mut bands = [([0.0; 3], 0.0); BANDS];
    let mut solid = 0.0;
    for pixel in pixels.as_chunks::<4>().0 {
        let [red, green, blue, alpha] = [0, 1, 2, 3].map(|at| f64::from(pixel[at]) / 255.0);
        solid += alpha;
        if alpha < 0.5 {
            continue;
        }
        let rgb = [red, green, blue].map(|channel| channel / alpha);
        let high = rgb.iter().copied().fold(0.0, f64::max);
        let spread = high - rgb.iter().copied().fold(1.0, f64::min);
        if spread < 0.15 {
            continue;
        }
        let [red, green, blue] = rgb;
        let sixth = if red >= high {
            ((green - blue) / spread).rem_euclid(6.0)
        } else if green >= high {
            (blue - red) / spread + 2.0
        } else {
            (red - green) / spread + 4.0
        };
        #[expect(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "a sixth is from 0 to 6"
        )]
        let (sum, weight) = &mut bands[(sixth * 2.0) as usize % BANDS];
        for (sum, channel) in sum.iter_mut().zip(rgb) {
            *sum += channel * spread;
        }
        *weight += spread;
    }
    let (sum, weight) = bands
        .into_iter()
        .max_by(|(_, a), (_, b)| a.total_cmp(b))
        .unwrap_or_default();
    if weight <= solid * 0.06 {
        return GREY;
    }
    sum.map(|channel| channel / weight)
}

fn dark(rgb: Rgb) -> Rgb {
    let strongest = rgb.iter().copied().fold(0.01, f64::max);
    let keep = (BRIGHTEST / luminance(rgb).max(0.001))
        .powf(1.0 / 2.4)
        .min(STRONGEST / strongest)
        .min(1.0);
    rgb.map(|channel| channel * keep)
}

/// The relative luminance of an sRGB colour, as WCAG defines it.
fn luminance(rgb: Rgb) -> f64 {
    let [red, green, blue] = rgb.map(|channel| {
        if channel <= 0.04045 {
            channel / 12.92
        } else {
            ((channel + 0.055) / 1.055).powf(2.4)
        }
    });
    0.2126 * red + 0.7152 * green + 0.0722 * blue
}

#[cfg(test)]
mod tests {
    use super::super::super::wallpaper::BRIGHTEST as BEHIND;
    use super::*;

    fn icon(parts: &[([u8; 4], usize)]) -> Vec<u8> {
        let pixels = parts.iter().flat_map(|(pixel, count)| vec![*pixel; *count]);
        pixels.flatten().collect()
    }

    #[test]
    fn the_tint_is_the_colour_most_of_the_icon_has() {
        let clear = ([0, 0, 0, 0], 50);
        let white = ([255, 255, 255, 255], 60);
        let blue = ([20, 145, 240, 255], 30);
        let red = ([230, 40, 40, 255], 5);
        let [r, g, b] = main_colour(&icon(&[clear, white, blue, red]));
        assert!(b > 0.9 && g > 0.5 && r < 0.1, "{r} {g} {b}");
        let neutral = icon(&[white, ([20, 20, 20, 255], 60)]);
        assert_eq!(main_colour(&neutral), GREY);
        assert_eq!(main_colour(&[]), GREY);
    }

    #[test]
    fn white_text_stands_out_from_any_tint_over_a_white_desktop_picture() {
        let behind = f64::from(BEHIND) / 255.0;
        for step in 0..512 {
            let part = |shift: u32| f64::from((step >> shift) & 7) / 7.0;
            let tint = dark([part(0), part(3), part(6)]);
            let [top, bottom] = stops(tint)
                .map(|(rgb, alpha)| rgb.map(|channel| channel * alpha + behind * (1.0 - alpha)));
            // The text is in the middle of a card, or below it.
            let middle = std::array::from_fn(|at| f64::midpoint(top[at], bottom[at]));
            for seen in [middle, bottom] {
                let contrast = 1.05 / (luminance(seen) + 0.05);
                assert!(contrast >= 4.5, "{contrast} for {seen:?}");
            }
        }
    }
}
