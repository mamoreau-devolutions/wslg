//! Cursors from Xcursor themes, for the compositor's own pointer shapes: the resize arrows over the
//! edges of the windows it frames.
//!
//! An Xcursor file starts with `Xcur`, its header size, version and table of contents; each entry
//! gives a chunk's type, its nominal size and its position. An image chunk holds its header size,
//! type, nominal size, version, width, height, hotspot and delay, then `width * height` 32-bit
//! premultiplied ARGB pixels (all little-endian), as libXcursor reads them.

use std::path::PathBuf;

const MAGIC: &[u8; 4] = b"Xcur";
const IMAGE_TYPE: u32 = 0xFFFD_0002;
const IMAGE_HEADER_SIZE: usize = 36;
/// The largest image accepted, in pixels on each side.
const MAX_SIZE: u32 = 384;

/// A cursor image: `width * height` pixels, 4 bytes each in B, G, R, A order, top row first.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Cursor {
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) hot_x: u32,
    pub(crate) hot_y: u32,
    pub(crate) pixels: Vec<u8>,
}

/// The cursor `names` (the first one found) of the theme in `XCURSOR_THEME`, or of Adwaita or the
/// default theme, at the nominal size nearest `size`. Themes are looked for in the system distro,
/// where WSLg's Weston finds them, then in the user distro.
pub(crate) fn load(names: &[&str], size: u32) -> Option<Cursor> {
    let theme = std::env::var("XCURSOR_THEME").ok().filter(|theme| !theme.is_empty());
    let themes = theme
        .iter()
        .map(String::as_str)
        .chain(["Adwaita", "default", "whiteglass"]);
    let roots = ["/usr/share/icons", "/mnt/wslg/distro/usr/share/icons"];
    themes
        .flat_map(|theme| {
            roots
                .iter()
                .map(move |root| PathBuf::from(root).join(theme).join("cursors"))
        })
        .flat_map(|folder| names.iter().map(move |name| folder.join(name)))
        .find_map(|path| parse(&std::fs::read(path).ok()?, size))
}

/// The image of an Xcursor file at the nominal size nearest `size`.
pub(crate) fn parse(file: &[u8], size: u32) -> Option<Cursor> {
    let u32_at = |offset: usize| -> Option<u32> {
        let bytes = file.get(offset..offset.checked_add(4)?)?;
        Some(u32::from_le_bytes(bytes.try_into().ok()?))
    };
    if file.get(..4)? != MAGIC {
        return None;
    }
    let header_size = usize::try_from(u32_at(4)?).ok()?;
    let entries = usize::try_from(u32_at(12)?).ok()?;
    let mut best: Option<(u32, usize)> = None;
    for entry in 0..entries.min(1024) {
        let offset = header_size.checked_add(entry.checked_mul(12)?)?;
        let (kind, nominal, position) = (u32_at(offset)?, u32_at(offset + 4)?, u32_at(offset + 8)?);
        if kind != IMAGE_TYPE {
            continue;
        }
        let distance = nominal.abs_diff(size);
        // The first image of the nearest size: animated cursors have several.
        if best.is_none_or(|(best_distance, _)| distance < best_distance) {
            best = Some((distance, usize::try_from(position).ok()?));
        }
    }
    let (_, position) = best?;
    if u32_at(position + 4)? != IMAGE_TYPE {
        return None;
    }
    let (width, height) = (u32_at(position + 16)?, u32_at(position + 20)?);
    let (hot_x, hot_y) = (u32_at(position + 24)?, u32_at(position + 28)?);
    if width == 0 || height == 0 || width > MAX_SIZE || height > MAX_SIZE || hot_x >= width || hot_y >= height {
        return None;
    }
    let start = position.checked_add(IMAGE_HEADER_SIZE)?;
    let length = usize::try_from(width * height * 4).ok()?;
    let pixels = file.get(start..start.checked_add(length)?)?.to_vec();
    Some(Cursor {
        width,
        height,
        hot_x,
        hot_y,
        pixels,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An Xcursor file with one `size` by `size` image per nominal size in `sizes`, each pixel
    /// holding its nominal size.
    fn file(sizes: &[u32]) -> Vec<u8> {
        let mut out = MAGIC.to_vec();
        for value in [16, 0x1_0000, u32::try_from(sizes.len()).unwrap()] {
            out.extend(value.to_le_bytes());
        }
        let mut position = 16 + 12 * sizes.len();
        let mut images = Vec::new();
        for &size in sizes {
            for value in [IMAGE_TYPE, size, u32::try_from(position).unwrap()] {
                out.extend(value.to_le_bytes());
            }
            let mut image = Vec::new();
            for value in [36, IMAGE_TYPE, size, 1, size, size, size / 2, 1, 0] {
                image.extend(u32::to_le_bytes(value));
            }
            for _ in 0..size * size {
                image.extend(size.to_le_bytes());
            }
            position += image.len();
            images.extend(image);
        }
        out.extend(images);
        out
    }

    #[test]
    fn picks_the_nearest_size() {
        let file = file(&[24, 32, 48]);
        let cursor = parse(&file, 44).expect("an image");
        assert_eq!(
            (cursor.width, cursor.height, cursor.hot_x, cursor.hot_y),
            (48, 48, 24, 1)
        );
        assert_eq!(&cursor.pixels[..4], &48u32.to_le_bytes());
        assert_eq!(parse(&file, 1).map(|cursor| cursor.width), Some(24));
    }

    #[test]
    fn rejects_what_is_not_a_cursor() {
        assert!(parse(b"not a cursor", 24).is_none());
        let mut truncated = file(&[24]);
        truncated.truncate(truncated.len() - 1);
        assert!(parse(&truncated, 24).is_none());
    }
}
