//! Desktop mode: for a client that connects without RemoteApp, the compositor draws every window
//! into one desktop image, which the graphics pipeline shows as the client's whole screen
//! ([MS-RDPEGFX] 2.2.2.22 RDPGFX_MAP_SURFACE_TO_OUTPUT_PDU), instead of a surface per RemoteApp
//! window.
//!
//! [MS-RDPEGFX]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpegfx

use crate::Rect;

/// The color behind the windows, in B, G, R, A byte order.
const BACKGROUND: [u8; 4] = [0x4A, 0x32, 0x24, 0xFF];

/// A window as the desktop shows it: its premultiplied B, G, R, A pixels, `width * height` of them,
/// with their top-left corner at `x`, `y` on the desktop.
pub(crate) struct Layer<'a> {
    pub(crate) x: i32,
    pub(crate) y: i32,
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) pixels: &'a [u8],
}

impl Layer<'_> {
    /// The part of the desktop the layer covers, if any.
    pub(crate) fn area(&self, desktop: (u32, u32)) -> Option<Rect> {
        clip(self.x, self.y, self.width, self.height, desktop)
    }
}

/// The part of a `width` by `height` rectangle at `x`, `y` that lies on a desktop of size `desktop`,
/// if any.
pub(crate) fn clip(x: i32, y: i32, width: u32, height: u32, desktop: (u32, u32)) -> Option<Rect> {
    let (left, top) = (i64::from(x).max(0), i64::from(y).max(0));
    let right = (i64::from(x) + i64::from(width)).min(i64::from(desktop.0));
    let bottom = (i64::from(y) + i64::from(height)).min(i64::from(desktop.1));
    if left >= right || top >= bottom {
        return None;
    }
    let to_u32 = |value: i64| u32::try_from(value).expect("within the desktop");
    Some(Rect {
        x: to_u32(left),
        y: to_u32(top),
        width: to_u32(right - left),
        height: to_u32(bottom - top),
    })
}

/// The desktop image the client is sent, in B, G, R, A byte order with opaque pixels.
pub(crate) struct Canvas {
    width: u32,
    height: u32,
    pixels: Vec<u8>,
}

impl Canvas {
    pub(crate) fn new(width: u32, height: u32) -> Self {
        Self {
            width,
            height,
            pixels: BACKGROUND.repeat(width as usize * height as usize),
        }
    }

    pub(crate) fn size(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    /// The whole desktop.
    pub(crate) fn bounds(&self) -> Rect {
        Rect {
            x: 0,
            y: 0,
            width: self.width,
            height: self.height,
        }
    }

    /// Draws `area` again: the background, then `layers` from the bottom up, each blended over what
    /// is below it.
    pub(crate) fn paint(&mut self, area: Rect, layers: &[Layer<'_>]) {
        let Some(area) = area.intersection(self.bounds()) else {
            return;
        };
        let stride = self.width as usize * 4;
        for row in area.y..area.y + area.height {
            let start = row as usize * stride + area.x as usize * 4;
            let (pixels, _) = self.pixels[start..start + area.width as usize * 4].as_chunks_mut::<4>();
            pixels.fill(BACKGROUND);
        }
        for layer in layers {
            let Some(covered) = layer.area(self.size()).and_then(|covered| covered.intersection(area)) else {
                continue;
            };
            let layer_stride = layer.width as usize * 4;
            // Where the covered part starts within the layer.
            let from_x = usize::try_from(i64::from(covered.x) - i64::from(layer.x)).expect("inside the layer");
            let from_y = usize::try_from(i64::from(covered.y) - i64::from(layer.y)).expect("inside the layer");
            let row_bytes = covered.width as usize * 4;
            for row in 0..covered.height as usize {
                let source = (from_y + row) * layer_stride + from_x * 4;
                let target = (covered.y as usize + row) * stride + covered.x as usize * 4;
                let Some(source) = layer.pixels.get(source..source + row_bytes) else {
                    break;
                };
                blend_row(&mut self.pixels[target..target + row_bytes], source);
            }
        }
    }

    /// The pixels of `rect`, row by row.
    pub(crate) fn crop(&self, rect: Rect) -> Vec<u8> {
        let stride = self.width as usize * 4;
        let row_bytes = rect.width as usize * 4;
        let mut bytes = Vec::with_capacity(row_bytes * rect.height as usize);
        for row in rect.y..rect.y + rect.height {
            let start = row as usize * stride + rect.x as usize * 4;
            bytes.extend_from_slice(&self.pixels[start..start + row_bytes]);
        }
        bytes
    }
}

/// Blends premultiplied `source` pixels over opaque `target` ones.
fn blend_row(target: &mut [u8], source: &[u8]) {
    for (target, source) in target.as_chunks_mut::<4>().0.iter_mut().zip(source.as_chunks::<4>().0) {
        match source[3] {
            0xFF => *target = *source,
            0 => {}
            alpha => {
                let keep = u16::from(0xFF - alpha);
                for channel in 0..3 {
                    let below = (u16::from(target[channel]) * keep + 0x7F) / 0xFF;
                    target[channel] = source[channel].saturating_add(u8::try_from(below).expect("at most 0xFF"));
                }
                target[3] = 0xFF;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{BACKGROUND, Canvas, Layer, clip};
    use crate::Rect;

    fn pixel_at(canvas: &Canvas, x: u32, y: u32) -> [u8; 4] {
        let bytes = canvas.crop(Rect {
            x,
            y,
            width: 1,
            height: 1,
        });
        bytes.try_into().expect("one pixel")
    }

    // oracle: rectangle intersection with the desktop's [0, size) range on each axis.
    #[test]
    fn clipping_keeps_the_part_on_the_desktop() {
        assert_eq!(
            clip(-10, 5, 30, 10, (100, 100)),
            Some(Rect {
                x: 0,
                y: 5,
                width: 20,
                height: 10
            })
        );
        assert_eq!(
            clip(90, 95, 30, 10, (100, 100)),
            Some(Rect {
                x: 90,
                y: 95,
                width: 10,
                height: 5
            })
        );
        assert_eq!(clip(100, 0, 10, 10, (100, 100)), None);
        assert_eq!(clip(-20, 0, 10, 10, (100, 100)), None);
    }

    // oracle: painter's algorithm; the later layer is above, and uncovered pixels show the
    // background.
    #[test]
    fn layers_stack_from_the_bottom_up_over_the_background() {
        let mut canvas = Canvas::new(4, 1);
        let red = [0, 0, 0xFF, 0xFF].repeat(2);
        let blue = [0xFF, 0, 0, 0xFF].repeat(2);
        let layers = [
            Layer {
                x: 0,
                y: 0,
                width: 2,
                height: 1,
                pixels: &red,
            },
            Layer {
                x: 1,
                y: 0,
                width: 2,
                height: 1,
                pixels: &blue,
            },
        ];
        canvas.paint(canvas.bounds(), &layers);
        assert_eq!(pixel_at(&canvas, 0, 0), [0, 0, 0xFF, 0xFF]);
        assert_eq!(pixel_at(&canvas, 1, 0), [0xFF, 0, 0, 0xFF]);
        assert_eq!(pixel_at(&canvas, 2, 0), [0xFF, 0, 0, 0xFF]);
        assert_eq!(pixel_at(&canvas, 3, 0), BACKGROUND);
    }

    // oracle: premultiplied "over" (Porter-Duff), result = source + target * (1 - source alpha).
    #[test]
    fn translucent_pixels_blend_over_what_is_below() {
        let mut canvas = Canvas::new(1, 1);
        let white = [0xFF; 4];
        // Half-transparent black, premultiplied: color 0, alpha 0x80.
        let shadow = [0, 0, 0, 0x80];
        let layers = [
            Layer {
                x: 0,
                y: 0,
                width: 1,
                height: 1,
                pixels: &white,
            },
            Layer {
                x: 0,
                y: 0,
                width: 1,
                height: 1,
                pixels: &shadow,
            },
        ];
        canvas.paint(canvas.bounds(), &layers);
        // 0xFF * (0xFF - 0x80) / 0xFF = 0x7F.
        assert_eq!(pixel_at(&canvas, 0, 0), [0x7F, 0x7F, 0x7F, 0xFF]);
    }

    // oracle: painting an area leaves pixels outside it as they were.
    #[test]
    fn painting_an_area_leaves_the_rest_alone() {
        let mut canvas = Canvas::new(2, 1);
        let green = [0, 0xFF, 0, 0xFF].repeat(2);
        let layer = [Layer {
            x: 0,
            y: 0,
            width: 2,
            height: 1,
            pixels: &green,
        }];
        canvas.paint(
            Rect {
                x: 1,
                y: 0,
                width: 1,
                height: 1,
            },
            &layer,
        );
        assert_eq!(pixel_at(&canvas, 0, 0), BACKGROUND);
        assert_eq!(pixel_at(&canvas, 1, 0), [0, 0xFF, 0, 0xFF]);
    }
}
