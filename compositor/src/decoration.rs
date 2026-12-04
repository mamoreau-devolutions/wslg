//! Title bars for X11 windows that leave their decorations to the window manager, as WSLg's
//! Weston draws them: the title, and minimize, maximize and close buttons.
//!
//! The bar is drawn above the window's content in the RemoteApp window; clicks on it go to the
//! compositor (`TitleHit`), not to the app.

use std::sync::OnceLock;

/// The title bar's height, in logical pixels: client pixels at 100%.
pub(crate) const TITLE_HEIGHT: u32 = 32;
/// Each button's width, in pixels at 100%.
const BUTTON_WIDTH: u32 = 46;
/// The title's size, in pixels at 100%.
const FONT_SIZE: f32 = 14.0;
/// Fonts tried for the title, in the system distro and then the user distro.
const FONTS: [&str; 4] = [
    "/usr/share/fonts/FreeSansBold.ttf",
    "/usr/share/fonts/FreeSans.ttf",
    "/mnt/wslg/distro/usr/share/fonts/truetype/dejavu/DejaVuSans-Bold.ttf",
    "/mnt/wslg/distro/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf",
];

/// What a point of a title bar does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TitleHit {
    /// Dragging moves the window; a double click maximizes or restores it.
    Caption,
    Minimize,
    Maximize,
    Close,
}

/// What a point at `x` (from the bar's left edge) of a bar `width` pixels wide does.
pub(crate) fn hit(x: i32, width: u32) -> TitleHit {
    let from_right = i64::from(width) - i64::from(x);
    let button = i64::from(BUTTON_WIDTH);
    match from_right {
        value if value <= 0 => TitleHit::Caption,
        value if value <= button => TitleHit::Close,
        value if value <= 2 * button => TitleHit::Maximize,
        value if value <= 3 * button => TitleHit::Minimize,
        _ => TitleHit::Caption,
    }
}

/// The height of a title bar drawn `scale` times as large as at 100%, in pixels.
pub(crate) fn height(scale: f64) -> u32 {
    crate::scale::up_size(TITLE_HEIGHT, scale.max(1.0))
}

/// A title bar `width` pixels wide, as B, G, R, A rows from the top, drawn `scale` times as large
/// as at 100%: [`height`] rows.
pub(crate) fn render(width: u32, title: &str, active: bool, maximized: bool, scale: f64) -> Vec<u8> {
    let (background, foreground) = if active {
        ([0xEB, 0xEB, 0xEB], [0x36, 0x34, 0x2E])
    } else {
        ([0xF6, 0xF6, 0xF6], [0x8F, 0x8E, 0x8B])
    };
    let scale = scale.max(1.0);
    // `count` 100% pixels, in pixels.
    let unit = |count: u32| crate::scale::up_size(count, scale) as usize;
    let width = usize::try_from(width).unwrap_or(0);
    let height = height(scale) as usize;
    let stroke = unit(1).max(1);
    let mut bar = Bar {
        width,
        height,
        scale,
        stroke,
        pixels: [background[0], background[1], background[2], 0xFF].repeat(width * height),
    };
    // A line under the bar separates it from the content.
    bar.fill(0, height - stroke, width, stroke, [0xC0, 0xC0, 0xC0]);

    // Buttons from the right: close, maximize or restore, minimize. Their glyphs are drawn in
    // 100% pixels, each a stroke square.
    let center_y = height / 2;
    let button = unit(BUTTON_WIDTH);
    if width >= 3 * button {
        let close = width - button / 2;
        for offset in 0..9 {
            bar.dot(
                close - unit(4) + unit(offset),
                center_y - unit(4) + unit(offset),
                foreground,
            );
            bar.dot(
                close + unit(4) - unit(offset),
                center_y - unit(4) + unit(offset),
                foreground,
            );
        }
        let maximize = width - button - button / 2;
        if maximized {
            bar.outline(maximize - unit(2), center_y - unit(5), 7, 7, foreground);
            bar.outline(maximize - unit(5), center_y - unit(2), 7, 7, foreground);
        } else {
            bar.outline(maximize - unit(4), center_y - unit(4), 9, 9, foreground);
        }
        let minimize = width - 2 * button - button / 2;
        bar.fill(minimize - unit(4), center_y + unit(3), unit(9), stroke, foreground);
    }

    // The title, centered in the space left of the buttons.
    let room = width.saturating_sub(3 * button + unit(16));
    if let Some(font) = font()
        && room > 0
    {
        bar.text(font, title, room, foreground);
    }
    bar.pixels
}

fn font() -> Option<&'static fontdue::Font> {
    static FONT: OnceLock<Option<fontdue::Font>> = OnceLock::new();
    FONT.get_or_init(|| {
        FONTS.iter().find_map(|path| {
            let bytes = std::fs::read(path).ok()?;
            fontdue::Font::from_bytes(bytes, fontdue::FontSettings::default()).ok()
        })
    })
    .as_ref()
}

struct Bar {
    width: usize,
    height: usize,
    scale: f64,
    /// A 100% pixel's size, in pixels.
    stroke: usize,
    pixels: Vec<u8>,
}

impl Bar {
    /// A 100% pixel: a stroke square.
    fn dot(&mut self, x: usize, y: usize, color: [u8; 3]) {
        self.fill(x, y, self.stroke, self.stroke, color);
    }

    fn blend(&mut self, x: usize, y: usize, color: [u8; 3], coverage: u8) {
        if x >= self.width || y >= self.height {
            return;
        }
        let index = (y * self.width + x) * 4;
        let coverage = u16::from(coverage);
        for (target, &source) in self.pixels[index..index + 3].iter_mut().zip(&color) {
            let mixed = (u16::from(source) * coverage + u16::from(*target) * (0xFF - coverage)) / 0xFF;
            *target = u8::try_from(mixed).unwrap_or(0xFF);
        }
    }

    fn fill(&mut self, x: usize, y: usize, width: usize, height: usize, color: [u8; 3]) {
        for row in y..y + height {
            for column in x..x + width {
                self.blend(column, row, color, 0xFF);
            }
        }
    }

    /// A rectangle's outline `width` by `height` 100% pixels, one 100% pixel thick.
    fn outline(&mut self, x: usize, y: usize, width: u32, height: u32, color: [u8; 3]) {
        let stroke = self.stroke;
        let width = crate::scale::up_size(width, self.scale) as usize;
        let height = crate::scale::up_size(height, self.scale) as usize;
        self.fill(x, y, width, stroke, color);
        self.fill(x, y + height - stroke, width, stroke, color);
        self.fill(x, y, stroke, height, color);
        self.fill(x + width - stroke, y, stroke, height, color);
    }

    /// Draws `text` centered in the `room` pixels left of the buttons, cut with an ellipsis
    /// when it does not fit.
    fn text(&mut self, font: &fontdue::Font, text: &str, room: usize, color: [u8; 3]) {
        #[expect(clippy::cast_possible_truncation, reason = "a small scale")]
        let size = FONT_SIZE * self.scale as f32;
        let advance = |c: char| font.metrics(c, size).advance_width;
        let ellipsis = advance('…');
        let mut shown = String::new();
        let mut width = 0.0f32;
        let total: f32 = text.chars().map(advance).sum();
        let limit = room as f32;
        if total <= limit {
            shown.push_str(text);
            width = total;
        } else {
            for c in text.chars() {
                let next = advance(c);
                if width + next + ellipsis > limit {
                    break;
                }
                shown.push(c);
                width += next;
            }
            shown.push('…');
            width += ellipsis;
        }
        let line = font.horizontal_line_metrics(size);
        let ascent = line.map_or(size * 0.8, |line| line.ascent);
        let descent = line.map_or(-size * 0.2, |line| line.descent);
        let baseline = ((self.height as f32 + ascent + descent) / 2.0).round();
        #[expect(clippy::cast_possible_truncation, reason = "a small scale")]
        let mut pen = ((room as f32 - width) / 2.0).max(0.0) + 8.0 * self.scale as f32;
        for c in shown.chars() {
            let (metrics, coverage) = font.rasterize(c, size);
            let left = (pen + metrics.xmin as f32).round();
            let top = baseline - metrics.height as f32 - metrics.ymin as f32;
            for row in 0..metrics.height {
                for column in 0..metrics.width {
                    let alpha = coverage[row * metrics.width + column];
                    let (x, y) = (left + column as f32, top + row as f32);
                    if alpha > 0 && x >= 0.0 && y >= 0.0 {
                        self.blend(x as usize, y as usize, color, alpha);
                    }
                }
            }
            pen += metrics.advance_width;
        }
    }
}

/// `bar` rows above `content` rows, both `width` pixels wide.
pub(crate) fn compose(bar: &[u8], content: &[u8]) -> Vec<u8> {
    let mut pixels = Vec::with_capacity(bar.len() + content.len());
    pixels.extend_from_slice(bar);
    pixels.extend_from_slice(content);
    pixels
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn buttons_sit_at_the_right() {
        assert_eq!(hit(10, 400), TitleHit::Caption);
        assert_eq!(hit(399, 400), TitleHit::Close);
        assert_eq!(hit(400 - 46 - 1, 400), TitleHit::Maximize);
        assert_eq!(hit(400 - 2 * 46 - 1, 400), TitleHit::Minimize);
        assert_eq!(hit(400 - 3 * 46 - 1, 400), TitleHit::Caption);
    }

    #[test]
    fn bars_have_their_size_whatever_the_title() {
        for scale in [1.0, 1.5, 2.0, 3.0] {
            for width in [0, 10, 200, 1000] {
                let bar = render(
                    width,
                    "A rather long title that will not fit in a narrow bar",
                    true,
                    false,
                    scale,
                );
                assert_eq!(bar.len(), width as usize * height(scale) as usize * 4);
            }
        }
    }
}
