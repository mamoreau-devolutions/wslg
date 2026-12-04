//! HiDPI. Wayland and X11 apps work in logical pixels; the RDP client works in its own pixels.
//!
//! As with WSLg's Weston, apps draw for a whole-number output scale, and a logical pixel is
//! `client` client pixels: the output scale, or with fractional scaling the exact factor, such as
//! 1.5, to which content drawn at the output scale is resized.

use crate::settings::{bool_setting, int_setting};

/// How the client's pixels relate to the apps' logical pixels.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct ClientScale {
    /// The whole-number scale apps draw at: the Wayland output's scale.
    pub(crate) output: u32,
    /// Client pixels per logical pixel.
    pub(crate) client: f64,
}

impl Default for ClientScale {
    fn default() -> Self {
        Self { output: 1, client: 1.0 }
    }
}

/// The scale for a client whose desktop scale factor is `desktop_scale_factor` percent, picked as
/// WSLg's Weston picks it ([`scale_for`]), unless `WESTON_RDP_HI_DPI_SCALING` is false.
pub(crate) fn client_scale(desktop_scale_factor: Option<u32>) -> ClientScale {
    if !bool_setting("WESTON_RDP_HI_DPI_SCALING", true) {
        return ClientScale::default();
    }
    scale_for(
        desktop_scale_factor,
        int_setting("WESTON_RDP_DEBUG_DESKTOP_SCALING_FACTOR", 0),
        bool_setting("WESTON_RDP_FRACTIONAL_HI_DPI_SCALING", false),
        bool_setting("WESTON_RDP_FRACTIONAL_HI_DPI_SCALING_ROUNDUP", false),
    )
}

/// Weston's `disp_get_client_scale_from_monitor`: a factor of 0 is 100%; a debug factor (100 to
/// 500) stands in for the client's, fractions included; with fractional scaling the factor is used
/// as it is; otherwise it is rounded down to a whole number (150% is 1, 200% is 2), or to the
/// nearest with `round_up`. The output scale is the whole part.
fn scale_for(desktop_scale_factor: Option<u32>, debug: i64, fractional: bool, round_up: bool) -> ClientScale {
    let Some(factor) = desktop_scale_factor.filter(|factor| *factor != 0) else {
        return ClientScale::default();
    };
    let client = if (100..=500).contains(&debug) {
        f64::from(u32::try_from(debug).unwrap_or(100)) / 100.0
    } else if fractional {
        f64::from(factor) / 100.0
    } else if round_up {
        f64::from(factor.saturating_add(50) / 100)
    } else {
        f64::from(factor / 100)
    };
    let client = client.clamp(1.0, 5.0);
    #[expect(clippy::cast_possible_truncation, clippy::cast_sign_loss, reason = "between 1 and 5")]
    let output = client.floor() as u32;
    ClientScale { output, client }
}

/// Resizes `width` by `height` B, G, R, A pixels to `to_width` by `to_height`: by whole numbers each
/// pixel takes the source pixel nearest to it, so edges stay sharp, and by fractions it blends the
/// four nearest (the pixels are premultiplied, so blending them is exact).
pub(crate) fn resample(pixels: &[u8], width: u32, height: u32, to_width: u32, to_height: u32) -> Vec<u8> {
    if (width, height) == (to_width, to_height) {
        return pixels.to_vec();
    }
    let row_bytes = to_width as usize * 4;
    if width == 0 || height == 0 || pixels.len() < width as usize * 4 * height as usize {
        return vec![0; row_bytes * to_height as usize];
    }
    let whole = |from: u32, to: u32| to.is_multiple_of(from) || from.is_multiple_of(to);
    if whole(width, to_width) && whole(height, to_height) {
        nearest(pixels, width, height, to_width, to_height)
    } else {
        bilinear(pixels, width, height, to_width, to_height)
    }
}

fn nearest(pixels: &[u8], width: u32, height: u32, to_width: u32, to_height: u32) -> Vec<u8> {
    let source_row = width as usize * 4;
    let row_bytes = to_width as usize * 4;
    let mut resampled = Vec::with_capacity(row_bytes * to_height as usize);
    let columns: Vec<usize> = (0..u64::from(to_width))
        .map(|x| usize::try_from(x * u64::from(width) / u64::from(to_width)).unwrap_or(0) * 4)
        .collect();
    let mut previous: Option<(usize, usize)> = None;
    for y in 0..u64::from(to_height) {
        let source_y = usize::try_from(y * u64::from(height) / u64::from(to_height)).unwrap_or(0);
        let start = resampled.len();
        match previous {
            // Rows from the same source row are the same.
            Some((row, previous_start)) if row == source_y => {
                resampled.extend_from_within(previous_start..previous_start + row_bytes);
            }
            _ => {
                let row = &pixels[source_y * source_row..(source_y + 1) * source_row];
                for &column in &columns {
                    resampled.extend_from_slice(&row[column..column + 4]);
                }
            }
        }
        previous = Some((source_y, start));
    }
    resampled
}

/// Where each target pixel along an axis of `to` pixels samples a source axis of `from` pixels:
/// the first source pixel and the weight of the next, in 256ths.
fn taps(from: u32, to: u32) -> Vec<(usize, usize, u32)> {
    let last = from.saturating_sub(1) as usize;
    (0..to)
        .map(|target| {
            // The source position of the target pixel's center.
            let position = ((f64::from(target) + 0.5) * f64::from(from) / f64::from(to) - 0.5).max(0.0);
            #[expect(clippy::cast_possible_truncation, clippy::cast_sign_loss, reason = "within the axis")]
            let first = (position.floor() as usize).min(last);
            #[expect(
                clippy::cast_possible_truncation,
                clippy::cast_sign_loss,
                reason = "between 0 and 256"
            )]
            let weight = ((position - position.floor()) * 256.0).round() as u32;
            (first, (first + 1).min(last), weight.min(256))
        })
        .collect()
}

fn bilinear(pixels: &[u8], width: u32, height: u32, to_width: u32, to_height: u32) -> Vec<u8> {
    let source_row = width as usize * 4;
    let columns = taps(width, to_width);
    let rows = taps(height, to_height);
    let mut resampled = Vec::with_capacity(to_width as usize * 4 * to_height as usize);
    for &(top, bottom, down) in &rows {
        let (top, bottom) = (&pixels[top * source_row..], &pixels[bottom * source_row..]);
        for &(left, right, across) in &columns {
            for channel in 0..4 {
                let at = |row: &[u8], column: usize| u32::from(row[column * 4 + channel]);
                let upper = at(top, left) * (256 - across) + at(top, right) * across;
                let lower = at(bottom, left) * (256 - across) + at(bottom, right) * across;
                let value = (upper * (256 - down) + lower * down + (1 << 15)) >> 16;
                resampled.push(u8::try_from(value).unwrap_or(u8::MAX));
            }
        }
    }
    resampled
}

/// `value` logical pixels in client pixels.
pub(crate) fn up(value: i32, scale: f64) -> i32 {
    #[expect(clippy::cast_possible_truncation, reason = "a desktop coordinate")]
    let scaled = (f64::from(value) * scale).round() as i32;
    scaled
}

/// A size of `value` logical pixels in client pixels.
pub(crate) fn up_size(value: u32, scale: f64) -> u32 {
    #[expect(clippy::cast_possible_truncation, clippy::cast_sign_loss, reason = "a window size")]
    let scaled = (f64::from(value) * scale).round() as u32;
    scaled
}

/// `value` client pixels in logical pixels, rounded down.
pub(crate) fn down(value: i32, scale: f64) -> i32 {
    #[expect(clippy::cast_possible_truncation, reason = "a desktop coordinate")]
    let scaled = (f64::from(value) / scale.max(1.0)).floor() as i32;
    scaled
}

/// A size of `value` client pixels in logical pixels, to the nearest, and at least 1 for any.
pub(crate) fn down_size(value: u32, scale: f64) -> u32 {
    #[expect(clippy::cast_possible_truncation, clippy::cast_sign_loss, reason = "a window size")]
    let scaled = (f64::from(value) / scale.max(1.0)).round() as u32;
    if value > 0 { scaled.max(1) } else { 0 }
}

#[cfg(test)]
mod tests {
    use super::{ClientScale, resample, scale_for};

    fn scale(output: u32, client: f64) -> ClientScale {
        ClientScale { output, client }
    }

    #[test]
    fn whole_scales_like_weston() {
        assert_eq!(scale_for(None, 0, false, false), scale(1, 1.0));
        assert_eq!(scale_for(Some(0), 200, false, false), scale(1, 1.0));
        assert_eq!(scale_for(Some(100), 0, false, false), scale(1, 1.0));
        assert_eq!(scale_for(Some(150), 0, false, false), scale(1, 1.0));
        assert_eq!(scale_for(Some(150), 0, false, true), scale(2, 2.0));
        assert_eq!(scale_for(Some(200), 0, false, false), scale(2, 2.0));
        assert_eq!(scale_for(Some(250), 0, false, false), scale(2, 2.0));
        assert_eq!(scale_for(Some(300), 0, false, false), scale(3, 3.0));
        assert_eq!(scale_for(Some(100), 200, false, false), scale(2, 2.0));
        assert_eq!(scale_for(Some(200), 50, false, false), scale(2, 2.0));
    }

    #[test]
    fn fractional_scales_like_weston() {
        assert_eq!(scale_for(Some(150), 0, true, false), scale(1, 1.5));
        assert_eq!(scale_for(Some(250), 0, true, false), scale(2, 2.5));
        // Fractional scaling leaves no rounding up to do.
        assert_eq!(scale_for(Some(150), 0, true, true), scale(1, 1.5));
        // A debug factor keeps its fraction.
        assert_eq!(scale_for(Some(100), 125, false, false), scale(1, 1.25));
    }

    #[test]
    fn doubles_pixels() {
        let pixels = [1, 1, 1, 1, 2, 2, 2, 2, 3, 3, 3, 3, 4, 4, 4, 4];
        let doubled = resample(&pixels, 2, 2, 4, 4);
        let row = |a: u8, b: u8| [[a; 4], [a; 4], [b; 4], [b; 4]].concat();
        assert_eq!(doubled, [row(1, 2), row(1, 2), row(3, 4), row(3, 4)].concat());
        assert_eq!(resample(&doubled, 4, 4, 2, 2), pixels);
    }

    #[test]
    fn blends_by_fractions() {
        // A black and a white pixel, one and a half times as wide: black, grey, white.
        let pixels = [0, 0, 0, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF];
        let resampled = resample(&pixels, 2, 1, 3, 1);
        assert_eq!(resampled.len(), 12);
        assert_eq!(&resampled[..4], &[0, 0, 0, 0xFF]);
        assert_eq!(&resampled[8..], &[0xFF; 4]);
        assert!((0x70..0x90).contains(&resampled[4]), "{resampled:?}");
        // Opaque stays opaque.
        assert_eq!(resampled[7], 0xFF);
    }
}
