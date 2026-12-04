//! The Linux app list, sent to the client's Start menu over WSLg's RemoteApplicationList dynamic
//! channel, which the client's WSLDVCPlugin turns into shortcuts that run the apps.
//!
//! The protocol is WSLg's own (`rdpapplist/rdpapplist_protocol.h`, version 4): every PDU starts
//! with a command ID and its total length, both 32-bit little-endian, and strings are a 16-bit
//! byte length followed by UTF-16LE without a terminator. The server sends its capabilities; once
//! the client answers with its language, the server sends every app in one sync, so that the
//! client removes shortcuts of apps that are gone. When apps are installed or removed while the
//! client is connected, removed apps are deleted and the whole list goes again in a new sync.
//!
//! Apps come from the desktop entries of the user distro, whose root WSLg mounts at
//! `/mnt/wslg/distro` in the system distro: in WSLg's folders, and in the distro's absolute paths
//! `WESTON_RDPRAIL_SHELL_APP_LIST_PATH` lists, separated by colons.

use std::collections::HashMap;
use std::fs::File;
use std::io::BufReader;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use ironrdp_core::{Encode, EncodeResult, WriteCursor, ensure_size, impl_as_any};
use ironrdp_dvc::{DvcEncode, DvcMessage, DvcProcessor, DvcServerProcessor};
use ironrdp_pdu::PduResult;
use tokio::sync::mpsc::UnboundedSender;
use tracing::{debug, info, warn};

pub(crate) const CHANNEL_NAME: &str = "Microsoft::Windows::RDS::RemoteApplicationList";

const VERSION: u16 = 4;
const CMD_CAPS: u32 = 1;
const CMD_UPDATE_APPLIST: u32 = 2;
const CMD_DELETE_APPLIST: u32 = 3;
const CMD_ASSOCIATE_WINDOW_ID: u32 = 5;

const FIELD_ID: u32 = 0x0000_0001;
const FIELD_EXECPATH: u32 = 0x0000_0004;
const FIELD_DESC: u32 = 0x0000_0008;
const FIELD_ICON: u32 = 0x0000_0010;
const FIELD_WORKINGDIR: u32 = 0x0000_0040;
const FIELD_WINDOW_ID: u32 = 0x0000_0080;
const HINT_NEWID: u32 = 0x0001_0000;
const HINT_SYNC: u32 = 0x0010_0000;
const HINT_SYNC_START: u32 = 0x0020_0000;
const HINT_SYNC_END: u32 = 0x0040_0000;

const ICON_FORMAT_BMP: u32 = 2;
const ICON_SIZE: u32 = 32;
/// The client keeps each string in a `MAX_PATH` array of UTF-16 units, terminator included.
const MAX_STRING_BYTES: usize = 518;

/// Folders of icon themes, relative to the distro root, by precedence: the XDG data directories'
/// `icons` folders, and those of Flatpak and Snap.
const ICON_FOLDERS: [&str; 4] = [
    "usr/local/share/icons",
    "usr/share/icons",
    "var/lib/flatpak/exports/share/icons",
    "var/lib/snapd/desktop/icons",
];

/// The folder of unthemed icons, relative to the distro root.
const PIXMAPS_FOLDER: &str = "usr/share/pixmaps";

/// The theme every app installs its icons into, and which every theme falls back to.
const FALLBACK_THEME: &str = "hicolor";

/// Folders of desktop entries, relative to the distro root (those WSLg's Weston reads).
const APPLICATION_FOLDERS: [&str; 4] = [
    "usr/share/applications",
    "usr/local/share/applications",
    "var/lib/snapd/desktop/applications",
    "var/lib/flatpak/exports/share/applications",
];

/// An app from a desktop entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct App {
    /// The desktop file ID, which names the shortcut's icon.
    pub(crate) id: String,
    /// `Name`, by locale; the empty locale is the untranslated name.
    pub(crate) names: HashMap<String, String>,
    /// `Exec` without field codes.
    pub(crate) exec: String,
    pub(crate) working_dir: Option<String>,
    /// A 32x32 icon as a 32-bit device-independent bitmap with its mask, as an icon file holds it.
    pub(crate) icon: Option<Vec<u8>>,
}

impl App {
    /// The name in `language` (`ll_CC`), falling back to the language alone, then to the default.
    fn name(&self, language: &str) -> Option<&str> {
        let short = language.split('_').next().unwrap_or_default();
        [language, short, ""]
            .iter()
            .find_map(|locale| self.names.get(*locale))
            .map(String::as_str)
    }
}

/// The user distro's root seen from the system distro, or `/` elsewhere.
pub(crate) fn distro_root() -> PathBuf {
    let mounted = Path::new("/mnt/wslg/distro");
    if mounted.join("usr").is_dir() {
        mounted.to_path_buf()
    } else {
        PathBuf::from("/")
    }
}

/// The folders of desktop entries under the distro `root`: WSLg's, then the distro's absolute
/// paths in `WESTON_RDPRAIL_SHELL_APP_LIST_PATH`.
fn application_folders(root: &Path) -> Vec<PathBuf> {
    let extra = std::env::var("WESTON_RDPRAIL_SHELL_APP_LIST_PATH").unwrap_or_default();
    APPLICATION_FOLDERS
        .iter()
        .copied()
        .chain(extra.split(':').filter_map(|folder| folder.strip_prefix('/')))
        .map(|folder| root.join(folder))
        .collect()
}

/// When each folder of desktop entries, and each entry, last changed: a different stamp means
/// the apps may have changed.
pub(crate) fn folders_stamp(root: &Path) -> Vec<(PathBuf, Option<SystemTime>)> {
    let modified = |path: &Path| std::fs::metadata(path).and_then(|metadata| metadata.modified()).ok();
    let mut stamp = Vec::new();
    for folder in application_folders(root) {
        stamp.push((folder.clone(), modified(&folder)));
        let Ok(entries) = std::fs::read_dir(&folder) else {
            continue;
        };
        let mut files: Vec<PathBuf> = entries.flatten().map(|entry| entry.path()).collect();
        files.sort();
        stamp.extend(files.into_iter().map(|path| {
            let time = modified(&path);
            (path, time)
        }));
    }
    stamp
}

/// Reads the apps the user distro offers, sorted by ID.
pub(crate) fn scan(root: &Path) -> Vec<App> {
    let mut apps: HashMap<String, App> = HashMap::new();
    for folder in application_folders(root) {
        let Ok(entries) = std::fs::read_dir(folder) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().is_none_or(|extension| extension != "desktop") {
                continue;
            }
            let Some(id) = path.file_stem().and_then(|stem| stem.to_str()).map(str::to_owned) else {
                continue;
            };
            // The first folder listing an ID wins, as with XDG data directories.
            if apps.contains_key(&id) {
                continue;
            }
            let Ok(text) = std::fs::read_to_string(&path) else {
                continue;
            };
            if let Some(mut app) = parse_desktop_entry(&id, &text) {
                app.icon = entry_icon(root, &id, &text).or_else(default_icon);
                apps.insert(id, app);
            }
        }
    }
    let mut apps: Vec<App> = apps.into_values().collect();
    apps.sort_by(|a, b| a.id.cmp(&b.id));
    apps
}

/// The value of `key` in the `[Desktop Entry]` group.
fn desktop_value(text: &str, key: &str) -> Option<String> {
    desktop_entry(text)
        .into_iter()
        .find(|(name, _)| name == key)
        .map(|(_, value)| value)
}

/// The keys and values of the `[Desktop Entry]` group, in order.
fn desktop_entry(text: &str) -> Vec<(String, String)> {
    let mut in_entry = false;
    let mut pairs = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        if line.starts_with('[') {
            in_entry = line == "[Desktop Entry]";
            continue;
        }
        if !in_entry || line.starts_with('#') {
            continue;
        }
        if let Some((key, value)) = line.split_once('=') {
            pairs.push((key.trim().to_owned(), unescape(value.trim())));
        }
    }
    pairs
}

/// Resolves the desktop entry escapes `\s`, `\n`, `\t`, `\r` and `\\`.
fn unescape(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    let mut chars = value.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('s') => out.push(' '),
            Some('n') => out.push('\n'),
            Some('t') => out.push('\t'),
            Some('r') => out.push('\r'),
            Some(other) => out.push(other),
            None => out.push('\\'),
        }
    }
    out
}

/// The app a desktop entry describes, if it is one to show in a menu.
fn parse_desktop_entry(id: &str, text: &str) -> Option<App> {
    let pairs = desktop_entry(text);
    let get = |key: &str| {
        pairs
            .iter()
            .find(|(name, _)| name == key)
            .map(|(_, value)| value.as_str())
    };
    let is_true = |key: &str| get(key).is_some_and(|value| value.eq_ignore_ascii_case("true"));
    if get("Type") != Some("Application") || is_true("NoDisplay") || is_true("Hidden") || is_true("Terminal") {
        return None;
    }
    // Entries limited to particular desktops do not belong to WSLg.
    if get("OnlyShowIn").is_some() {
        return None;
    }
    let exec = strip_field_codes(get("Exec")?);
    if exec.is_empty() {
        return None;
    }
    let mut names = HashMap::new();
    for (key, value) in &pairs {
        if key == "Name" {
            names.insert(String::new(), value.clone());
        } else if let Some(locale) = key.strip_prefix("Name[").and_then(|rest| rest.strip_suffix(']')) {
            // Drop encodings and modifiers: `sr_RS@latin` and `de_DE.UTF-8` become `sr_RS`, `de_DE`.
            let locale = locale.split(['.', '@']).next().unwrap_or(locale);
            names.insert(locale.to_owned(), value.clone());
        }
    }
    if !names.contains_key("") {
        return None;
    }
    Some(App {
        id: id.to_owned(),
        names,
        exec,
        working_dir: get("Path").filter(|path| !path.is_empty()).map(str::to_owned),
        icon: None,
    })
}

/// Removes the field codes (`%f`, `%U`, ...) of an `Exec` value; `%%` becomes `%`.
fn strip_field_codes(exec: &str) -> String {
    let mut out = String::with_capacity(exec.len());
    let mut chars = exec.chars();
    while let Some(c) = chars.next() {
        if c != '%' {
            out.push(c);
            continue;
        }
        if let Some('%') = chars.next() {
            out.push('%');
        }
    }
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Finds a PNG icon named `name` and converts it, or `None` (the client then uses its default).
/// WSLg's icon for apps without one of their own (`WSL2_DEFAULT_APP_ICON`, a PNG in the system
/// distro), as Weston uses it: the client's taskbar pins only apps with an icon.
pub(crate) fn default_icon() -> Option<Vec<u8>> {
    let path = PathBuf::from(std::env::var_os("WSL2_DEFAULT_APP_ICON")?);
    let (width, height, rgba) = decode_png(&path)?;
    Some(icon_bitmap(&scale(&rgba, width, height, ICON_SIZE)))
}

/// The icon of the desktop entry `id` with contents `text`: its `Icon`, or for a snap whose icon is
/// inside the snap (mounted in the user's distro only, out of the system distro's reach), an icon
/// named after the snap, which Ubuntu's packages often install too.
fn entry_icon(root: &Path, id: &str, text: &str) -> Option<Vec<u8>> {
    find_icon(root, desktop_value(text, "Icon").as_deref()).or_else(|| {
        let (snap, _) = id.split_once('_')?;
        find_icon(root, Some(snap))
    })
}

/// Finds the icon `name` names, a path or an icon theme name, and converts it.
fn find_icon(root: &Path, name: Option<&str>) -> Option<Vec<u8>> {
    let name = name?.trim();
    if name.is_empty() {
        return None;
    }
    if let Some(absolute) = name.strip_prefix('/') {
        return load_icon(&root.join(absolute), ICON_SIZE);
    }
    if name.contains('/') {
        return None;
    }
    // Names should have no extension, but some desktop entries give one.
    let name = [".png", ".svg", ".svgz", ".xpm"]
        .iter()
        .find_map(|extension| name.strip_suffix(extension))
        .unwrap_or(name);
    icon_candidates(root, name)
        .into_iter()
        .find_map(|candidate| load_icon(&candidate.path, ICON_SIZE))
}

/// A file of an icon, and the size its folder is for: `None` for scalable icons.
#[derive(Debug, Clone, PartialEq, Eq)]
struct IconCandidate {
    path: PathBuf,
    size: Option<u32>,
}

impl IconCandidate {
    /// How well the icon fits a `size` pixel icon, lowest best: that size exactly, then a scalable
    /// icon, then the nearest larger size (scaling down loses least), then the nearest smaller.
    fn fit(&self, size: u32) -> u32 {
        match self.size {
            Some(own) if own == size => 0,
            None => 1,
            Some(own) if own > size => 2 + (own - size),
            Some(own) => 10_000 + (size - own),
        }
    }
}

/// The files that may hold the icon theme icon `name`, best first, as the freedesktop.org icon
/// theme specification looks them up without knowing the user's theme: the fallback theme's in
/// every icon folder, then unthemed icons, then other themes'.
fn icon_candidates(root: &Path, name: &str) -> Vec<IconCandidate> {
    let mut themed = Vec::new();
    let mut others = Vec::new();
    for folder in ICON_FOLDERS {
        let Ok(themes) = std::fs::read_dir(root.join(folder)) else {
            continue;
        };
        let mut themes: Vec<PathBuf> = themes.flatten().map(|theme| theme.path()).collect();
        themes.sort();
        for theme in themes {
            let fallback = theme.file_name().is_some_and(|theme| theme == FALLBACK_THEME);
            let found = theme_icons(&theme, name);
            if fallback {
                themed.extend(found);
            } else {
                others.extend(found);
            }
        }
    }
    let by_fit = |candidates: &mut Vec<IconCandidate>| candidates.sort_by_key(|candidate| candidate.fit(ICON_SIZE));
    by_fit(&mut themed);
    by_fit(&mut others);
    let pixmaps = root.join(PIXMAPS_FOLDER);
    let unthemed = ["png", "svg", "svgz"].into_iter().map(|extension| IconCandidate {
        path: pixmaps.join(format!("{name}.{extension}")),
        size: None,
    });
    themed
        .into_iter()
        .chain(unthemed)
        .chain(others)
        .filter(|candidate| candidate.path.is_file())
        .collect()
}

/// The app icons `name` of the theme in `theme`: in its size folders (`48x48`, `48x48@2`,
/// `scalable`), under `apps`.
fn theme_icons(theme: &Path, name: &str) -> Vec<IconCandidate> {
    let Ok(folders) = std::fs::read_dir(theme) else {
        return Vec::new();
    };
    let mut icons = Vec::new();
    for folder in folders.flatten() {
        let Some(folder_name) = folder.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        let size = if folder_name == "scalable" {
            None
        } else {
            let Some(size) = folder_size(&folder_name) else {
                continue;
            };
            Some(size)
        };
        let apps = folder.path().join("apps");
        for extension in ["png", "svg", "svgz"] {
            let path = apps.join(format!("{name}.{extension}"));
            if path.is_file() {
                icons.push(IconCandidate { path, size });
            }
        }
    }
    icons
}

/// The pixel size of an icon theme folder named `48x48`, or `48x48@2` for twice that.
fn folder_size(name: &str) -> Option<u32> {
    let (size, factor) = name
        .split_once('@')
        .map_or((name, Some("1")), |(size, factor)| (size, Some(factor)));
    let (width, height) = size.split_once('x')?;
    let (width, factor) = (width.parse::<u32>().ok()?, factor?.parse::<u32>().ok()?);
    (height.parse::<u32>().ok()? == width).then(|| width.saturating_mul(factor))
}

/// Loads the icon file at `path`, a PNG or SVG, as a `size` pixel icon bitmap.
fn load_icon(path: &Path, size: u32) -> Option<Vec<u8>> {
    let extension = path.extension()?.to_str()?.to_ascii_lowercase();
    let rgba = match extension.as_str() {
        "png" => {
            let (width, height, rgba) = decode_png(path)?;
            scale(&rgba, width, height, size)
        }
        "svg" | "svgz" => render_svg(path, size)?,
        _ => return None,
    };
    Some(icon_bitmap(&rgba))
}

/// Renders the SVG file at `path` to `size` by `size` RGBA pixels, centered and keeping its aspect.
fn render_svg(path: &Path, size: u32) -> Option<Vec<u8>> {
    use resvg::{tiny_skia, usvg};

    let data = std::fs::read(path).ok()?;
    let tree = usvg::Tree::from_data(&data, &usvg::Options::default()).ok()?;
    let mut pixmap = tiny_skia::Pixmap::new(size, size)?;
    let target = f32::from(u16::try_from(size).ok()?);
    let (width, height) = (tree.size().width(), tree.size().height());
    let factor = (target / width).min(target / height);
    let transform = tiny_skia::Transform::from_row(
        factor,
        0.0,
        0.0,
        factor,
        (target - width * factor) / 2.0,
        (target - height * factor) / 2.0,
    );
    resvg::render(&tree, transform, &mut pixmap.as_mut());
    Some(
        pixmap
            .pixels()
            .iter()
            .flat_map(|pixel| {
                let color = pixel.demultiply();
                [color.red(), color.green(), color.blue(), color.alpha()]
            })
            .collect(),
    )
}

/// The icon of the app a window belongs to, as the same 32x32 icon bitmap as the app list's.
///
/// `app_id` is the window's Wayland app ID or X11 class. Like desktop shells, this takes the desktop
/// entry named after it (`org.gnome.TextEditor`, or `gedit` for `org.gnome.gedit`) or whose
/// `StartupWMClass` it is, and failing that an icon named after it.
pub(crate) fn window_icon(root: &Path, app_id: &str) -> Option<Vec<u8>> {
    if app_id.is_empty() || app_id.contains('/') {
        return None;
    }
    let mut partial = None;
    for folder in APPLICATION_FOLDERS {
        let Ok(entries) = std::fs::read_dir(root.join(folder)) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().is_none_or(|extension| extension != "desktop") {
                continue;
            }
            let Some(id) = path.file_stem().and_then(|stem| stem.to_str()) else {
                continue;
            };
            let exact = id.eq_ignore_ascii_case(app_id);
            let last_part = id
                .rsplit_once('.')
                .is_some_and(|(_, last)| last.eq_ignore_ascii_case(app_id));
            let Ok(text) = std::fs::read_to_string(&path) else {
                continue;
            };
            let class = desktop_value(&text, "StartupWMClass").is_some_and(|class| class.eq_ignore_ascii_case(app_id));
            if !(exact || class || last_part) {
                continue;
            }
            let Some(icon) = entry_icon(root, id, &text) else {
                continue;
            };
            if exact || class {
                return Some(icon);
            }
            partial.get_or_insert(icon);
        }
    }
    partial.or_else(|| find_icon(root, Some(app_id)))
}

/// Decodes a PNG file to 8-bit RGBA.
fn decode_png(path: &Path) -> Option<(u32, u32, Vec<u8>)> {
    let mut decoder = png::Decoder::new(BufReader::new(File::open(path).ok()?));
    decoder.set_transformations(png::Transformations::normalize_to_color8());
    let mut reader = decoder.read_info().ok()?;
    let mut buffer = vec![0; reader.output_buffer_size()];
    let info = reader.next_frame(&mut buffer).ok()?;
    let pixels = &buffer[..info.buffer_size()];
    let rgba: Vec<u8> = match info.color_type {
        png::ColorType::Rgba => pixels.to_vec(),
        png::ColorType::Rgb => pixels
            .as_chunks::<3>()
            .0
            .iter()
            .flat_map(|p| [p[0], p[1], p[2], 0xFF])
            .collect(),
        png::ColorType::GrayscaleAlpha => pixels
            .as_chunks::<2>()
            .0
            .iter()
            .flat_map(|p| [p[0], p[0], p[0], p[1]])
            .collect(),
        png::ColorType::Grayscale => pixels.iter().flat_map(|&g| [g, g, g, 0xFF]).collect(),
        png::ColorType::Indexed => return None,
    };
    Some((info.width, info.height, rgba))
}

/// Scales RGBA pixels to `size` by `size`, averaging the source pixels each target pixel covers.
fn scale(rgba: &[u8], width: u32, height: u32, size: u32) -> Vec<u8> {
    let mut out = Vec::with_capacity((size * size * 4) as usize);
    for ty in 0..size {
        let (y0, y1) = (
            ty * height / size,
            ((ty + 1) * height).div_ceil(size).max(ty * height / size + 1),
        );
        for tx in 0..size {
            let (x0, x1) = (
                tx * width / size,
                ((tx + 1) * width).div_ceil(size).max(tx * width / size + 1),
            );
            let mut sum = [0u32; 4];
            let mut count = 0;
            for y in y0..y1.min(height) {
                for x in x0..x1.min(width) {
                    let i = ((y * width + x) * 4) as usize;
                    for (total, value) in sum.iter_mut().zip(&rgba[i..i + 4]) {
                        *total += u32::from(*value);
                    }
                    count += 1;
                }
            }
            let count = count.max(1);
            out.extend(sum.map(|total| u8::try_from(total / count).unwrap_or(u8::MAX)));
        }
    }
    out
}

/// Turns `ICON_SIZE` square RGBA pixels into an icon bitmap: bottom-up B, G, R, A rows, then an
/// all-zero AND mask, since alpha does the masking.
fn icon_bitmap(rgba: &[u8]) -> Vec<u8> {
    let size = ICON_SIZE as usize;
    let mask_row = size.div_ceil(32) * 4;
    let mut bits = Vec::with_capacity(size * size * 4 + mask_row * size);
    for row in (0..size).rev() {
        for pixel in rgba[row * size * 4..(row + 1) * size * 4].as_chunks::<4>().0 {
            bits.extend_from_slice(&[pixel[2], pixel[1], pixel[0], pixel[3]]);
        }
    }
    bits.resize(bits.len() + mask_row * size, 0);
    bits
}

/// One encoded PDU of the channel.
struct Pdu(Vec<u8>);

impl Encode for Pdu {
    fn encode(&self, dst: &mut WriteCursor<'_>) -> EncodeResult<()> {
        ensure_size!(in: dst, size: self.0.len());
        dst.write_slice(&self.0);
        Ok(())
    }

    fn name(&self) -> &'static str {
        "RDPAPPLIST"
    }

    fn size(&self) -> usize {
        self.0.len()
    }
}

impl DvcEncode for Pdu {}

/// Builds a PDU: the header, then `body`.
fn pdu(command: u32, body: &[u8]) -> Vec<u8> {
    let length = u32::try_from(8 + body.len()).expect("app list PDUs are small");
    let mut out = Vec::with_capacity(8 + body.len());
    out.extend_from_slice(&command.to_le_bytes());
    out.extend_from_slice(&length.to_le_bytes());
    out.extend_from_slice(body);
    out
}

/// Appends a string as its byte length and UTF-16LE, or returns `false` when it is too long.
fn push_string(out: &mut Vec<u8>, value: &str) -> bool {
    let bytes: Vec<u8> = value.encode_utf16().flat_map(u16::to_le_bytes).collect();
    if bytes.len() > MAX_STRING_BYTES {
        return false;
    }
    out.extend_from_slice(&u16::try_from(bytes.len()).expect("checked above").to_le_bytes());
    out.extend_from_slice(&bytes);
    true
}

fn caps_pdu(provider: &str, unique_id: &str) -> Vec<u8> {
    let mut body = VERSION.to_le_bytes().to_vec();
    push_string(&mut body, provider);
    push_string(&mut body, unique_id);
    pdu(CMD_CAPS, &body)
}

/// The update PDU of one app, in sync mode, or `None` when the client would reject it.
fn update_pdu(app: &App, language: &str, sync_flags: u32) -> Option<Vec<u8>> {
    let name = app.name(language)?;
    // The client builds shortcut paths and command lines from these.
    if name.contains("..") || name.contains('"') || name.contains(['/', '\\']) {
        return None;
    }
    if app.working_dir.as_deref().is_some_and(|dir| dir.contains('"')) || app.id.contains(['/', '\\', '"']) {
        return None;
    }
    let mut flags = FIELD_ID | FIELD_EXECPATH | FIELD_DESC | HINT_NEWID | HINT_SYNC | sync_flags;
    if app.working_dir.is_some() {
        flags |= FIELD_WORKINGDIR;
    }
    if app.icon.is_some() {
        flags |= FIELD_ICON;
    }
    let mut body = flags.to_le_bytes().to_vec();
    let mut ok = push_string(&mut body, &app.id) && push_string(&mut body, &app.exec);
    if let Some(dir) = &app.working_dir {
        ok &= push_string(&mut body, dir);
    }
    ok &= push_string(&mut body, name);
    if !ok {
        return None;
    }
    if let Some(bits) = &app.icon {
        for value in [
            0,
            ICON_SIZE,
            ICON_SIZE,
            ICON_SIZE * 4,
            32,
            ICON_FORMAT_BMP,
            u32::try_from(bits.len()).ok()?,
        ] {
            body.extend_from_slice(&value.to_le_bytes());
        }
        body.extend_from_slice(bits);
    }
    Some(pdu(CMD_UPDATE_APPLIST, &body))
}

/// The update PDUs of every app the client accepts, the first starting the sync and the last
/// ending it.
fn sync_pdus(apps: &[App], language: &str) -> Vec<Vec<u8>> {
    let accepted: Vec<&App> = apps
        .iter()
        .filter(|app| update_pdu(app, language, 0).is_some())
        .collect();
    let last = accepted.len().saturating_sub(1);
    accepted
        .iter()
        .enumerate()
        .filter_map(|(index, app)| {
            let mut flags = 0;
            if index == 0 {
                flags |= HINT_SYNC_START;
            }
            if index == last {
                flags |= HINT_SYNC_END;
            }
            update_pdu(app, language, flags)
        })
        .collect()
}

/// The app a window with `app_id` (a Wayland app ID or X11 class) belongs to: the one with that
/// desktop file ID, ignoring case, or whose reverse-DNS ID ends with it.
pub(crate) fn find_app<'a>(apps: &'a [App], app_id: &str) -> Option<&'a App> {
    apps.iter()
        .find(|app| app.id == app_id)
        .or_else(|| apps.iter().find(|app| app.id.eq_ignore_ascii_case(app_id)))
        .or_else(|| {
            apps.iter().find(|app| {
                app.id
                    .rsplit('.')
                    .next()
                    .is_some_and(|last| last.eq_ignore_ascii_case(app_id))
            })
        })
}

/// The PDU that ties the client's window `window_id` to an app, so that the client's taskbar can
/// pin and relaunch it: by the app's desktop file ID when it is in `apps`, with its command line
/// and name, as WSLg's Weston sends it.
pub(crate) fn associate_message(window_id: u32, app_id: &str, apps: &[App], language: &str) -> Option<DvcMessage> {
    let app = find_app(apps, app_id);
    let id = app.map_or(app_id, |app| app.id.as_str());
    let description = app.and_then(|app| app.name(language)).unwrap_or(app_id);
    let mut flags = FIELD_ID | FIELD_WINDOW_ID | FIELD_DESC;
    if app.is_some() {
        flags |= FIELD_EXECPATH;
    }
    let mut body = flags.to_le_bytes().to_vec();
    body.extend_from_slice(&window_id.to_le_bytes());
    let mut ok = push_string(&mut body, id);
    if let Some(app) = app {
        ok &= push_string(&mut body, &app.exec);
    }
    ok &= push_string(&mut body, description);
    ok.then(|| Box::new(Pdu(pdu(CMD_ASSOCIATE_WINDOW_ID, &body))) as DvcMessage)
}

/// The PDU that removes the shortcut of the app `id` from the client. A sync cannot: one with no
/// apps left has no PDU to carry its start and end.
pub(crate) fn delete_message(id: &str) -> Option<DvcMessage> {
    let mut body = FIELD_ID.to_le_bytes().to_vec();
    push_string(&mut body, id).then(|| Box::new(Pdu(pdu(CMD_DELETE_APPLIST, &body))) as DvcMessage)
}

/// The PDUs of a sync of `apps`, for a client in `language`.
pub(crate) fn sync_messages(apps: &[App], language: &str) -> Vec<DvcMessage> {
    sync_pdus(apps, language)
        .into_iter()
        .map(|pdu| Box::new(Pdu(pdu)) as DvcMessage)
        .collect()
}

/// What the channel tells the session.
#[derive(Debug)]
pub(crate) enum AppListEvent {
    /// The client has the list, in `language`; later changes go on `channel_id`.
    Ready { channel_id: u32, language: String },
}

/// Server side of the channel for one connection.
#[derive(Debug)]
pub(crate) struct AppListServer {
    provider: String,
    unique_id: String,
    apps: Vec<App>,
    events: UnboundedSender<AppListEvent>,
    channel_id: u32,
}

impl AppListServer {
    pub(crate) fn new(
        provider: String,
        unique_id: String,
        apps: Vec<App>,
        events: UnboundedSender<AppListEvent>,
    ) -> Self {
        Self {
            provider,
            unique_id,
            apps,
            events,
            channel_id: 0,
        }
    }
}

impl_as_any!(AppListServer);

impl DvcProcessor for AppListServer {
    fn channel_name(&self) -> &str {
        CHANNEL_NAME
    }

    fn start(&mut self, channel_id: u32) -> PduResult<Vec<DvcMessage>> {
        self.channel_id = channel_id;
        Ok(vec![Box::new(Pdu(caps_pdu(&self.provider, &self.unique_id)))])
    }

    fn process(&mut self, _channel_id: u32, payload: &[u8]) -> PduResult<Vec<DvcMessage>> {
        // Client caps: header, version (2 bytes), then the language as a 32-byte C string.
        let command = payload
            .get(..4)
            .map(|bytes| u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]));
        if command != Some(CMD_CAPS) || payload.len() < 8 + 2 + 32 {
            warn!(?command, "Ignoring an app list PDU from the client");
            return Ok(Vec::new());
        }
        let version = u16::from_le_bytes([payload[8], payload[9]]);
        let language_bytes = &payload[10..42];
        let end = language_bytes
            .iter()
            .position(|&b| b == 0)
            .unwrap_or(language_bytes.len());
        let language = String::from_utf8_lossy(&language_bytes[..end]).into_owned();
        let messages = sync_messages(&self.apps, &language);
        info!(version, %language, apps = messages.len(), "Sending the app list");
        let _ = self.events.send(AppListEvent::Ready {
            channel_id: self.channel_id,
            language,
        });
        Ok(messages)
    }
}

impl DvcServerProcessor for AppListServer {}

/// The provider name (the distro) and its unique ID (WSLg's service GUID), if both are known.
pub(crate) fn provider() -> Option<(String, String)> {
    let distro = std::env::var("WSL2_DISTRO_NAME")
        .or_else(|_| std::env::var("WSL_DISTRO_NAME"))
        .ok()?;
    let unique_id = std::env::var("WSLG_SERVICE_ID").ok()?;
    // The client rejects provider names it cannot put in a path.
    if distro.is_empty() || distro.contains(['"', ' ']) || distro.contains("..") {
        debug!(%distro, "Not sending the app list for this distro name");
        return None;
    }
    Some((distro, unique_id))
}

#[cfg(test)]
mod tests {
    use super::*;

    const ENTRY: &str = "[Desktop Entry]\nType=Application\nName=Text Editor\nName[fr]=Éditeur de texte\nExec=gedit %U\nIcon=gedit\n\n[Desktop Action new]\nName=New Window\nExec=gedit --new-window\n";

    #[test]
    fn parses_a_desktop_entry() {
        let app = parse_desktop_entry("org.gnome.gedit", ENTRY).expect("an app");
        assert_eq!(app.exec, "gedit");
        assert_eq!(app.name("fr_CA"), Some("Éditeur de texte"));
        assert_eq!(app.name("en_US"), Some("Text Editor"));
        assert_eq!(desktop_value(ENTRY, "Icon").as_deref(), Some("gedit"));
    }

    #[test]
    fn skips_hidden_and_terminal_entries() {
        for extra in ["NoDisplay=true", "Terminal=true", "Hidden=true", "OnlyShowIn=GNOME;"] {
            let text = ENTRY.replacen("Type=Application\n", &format!("Type=Application\n{extra}\n"), 1);
            assert_eq!(parse_desktop_entry("x", &text), None, "{extra}");
        }
    }

    #[test]
    fn strips_field_codes() {
        assert_eq!(strip_field_codes("foo --bar %F %% %i"), "foo --bar %");
    }

    // oracle: WSLDVCPlugin's ReadAppListUpdate (WSLDVCCallback.cpp) field order.
    #[test]
    fn encodes_an_update_as_the_client_reads_it() {
        let app = App {
            id: "a".to_owned(),
            names: HashMap::from([(String::new(), "B".to_owned())]),
            exec: "c".to_owned(),
            working_dir: None,
            icon: None,
        };
        let pdu = update_pdu(&app, "en_US", HINT_SYNC_START | HINT_SYNC_END).expect("encodes");
        let flags = FIELD_ID | FIELD_EXECPATH | FIELD_DESC | HINT_NEWID | HINT_SYNC | HINT_SYNC_START | HINT_SYNC_END;
        let mut expected = vec![2, 0, 0, 0, 24, 0, 0, 0];
        expected.extend_from_slice(&flags.to_le_bytes());
        expected.extend_from_slice(&[2, 0, b'a', 0, 2, 0, b'c', 0, 2, 0, b'B', 0]);
        assert_eq!(pdu, expected);
    }

    #[test]
    fn icon_bitmaps_are_bottom_up_bgra_with_a_mask() {
        let mut rgba = vec![0u8; (ICON_SIZE * ICON_SIZE * 4) as usize];
        rgba[..4].copy_from_slice(&[1, 2, 3, 4]); // top-left pixel
        let bits = icon_bitmap(&rgba);
        assert_eq!(bits.len(), (ICON_SIZE * ICON_SIZE * 4 + ICON_SIZE * 4) as usize);
        let bottom_up_top_row = ((ICON_SIZE - 1) * ICON_SIZE * 4) as usize;
        assert_eq!(&bits[bottom_up_top_row..bottom_up_top_row + 4], &[3, 2, 1, 4]);
    }

    fn write_png(path: &Path, size: u32, rgba: [u8; 4]) {
        let mut png = Vec::new();
        {
            let mut encoder = png::Encoder::new(&mut png, size, size);
            encoder.set_color(png::ColorType::Rgba);
            encoder.set_depth(png::BitDepth::Eight);
            let mut writer = encoder.write_header().unwrap();
            writer
                .write_image_data(&rgba.repeat(usize::try_from(size * size).unwrap()))
                .unwrap();
        }
        std::fs::write(path, png).unwrap();
    }

    #[test]
    fn finds_window_icons_by_app_id_and_class() {
        let root = std::env::temp_dir().join(format!("wslg-window-icon-{}", std::process::id()));
        let applications = root.join("usr/share/applications");
        let icons = root.join("usr/share/icons/hicolor/32x32/apps");
        std::fs::create_dir_all(&applications).unwrap();
        std::fs::create_dir_all(&icons).unwrap();
        write_png(&icons.join("editor.png"), 32, [255, 0, 0, 255]);
        std::fs::write(
            applications.join("org.example.Editor.desktop"),
            "[Desktop Entry]\nType=Application\nName=Editor\nExec=editor\nIcon=editor\nStartupWMClass=xeditor\n",
        )
        .unwrap();

        for app_id in [
            "org.example.Editor",
            "ORG.EXAMPLE.EDITOR",
            "xeditor",
            "Editor",
            "editor",
        ] {
            let icon = window_icon(&root, app_id).unwrap_or_else(|| panic!("no icon for {app_id}"));
            // Bottom-up B, G, R, A: the first pixel is red.
            assert_eq!(&icon[..4], &[0, 0, 255, 255], "{app_id}");
        }
        assert!(window_icon(&root, "other").is_none());
        assert!(window_icon(&root, "").is_none());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn scans_a_distro_root_with_a_png_icon() {
        let root = std::env::temp_dir().join(format!("applist-test-{}", std::process::id()));
        let applications = root.join("usr/share/applications");
        let icons = root.join("usr/share/icons/hicolor/48x48/apps");
        std::fs::create_dir_all(&applications).unwrap();
        std::fs::create_dir_all(&icons).unwrap();
        std::fs::write(applications.join("org.gnome.gedit.desktop"), ENTRY).unwrap();
        std::fs::write(
            applications.join("hidden.desktop"),
            ENTRY.replace("Type=Application", "Type=Link"),
        )
        .unwrap();
        let mut png = Vec::new();
        {
            let mut encoder = png::Encoder::new(&mut png, 48, 48);
            encoder.set_color(png::ColorType::Rgba);
            encoder.set_depth(png::BitDepth::Eight);
            let mut writer = encoder.write_header().unwrap();
            writer
                .write_image_data(&[0x40, 0x80, 0xC0, 0xFF].repeat(48 * 48))
                .unwrap();
        }
        std::fs::write(icons.join("gedit.png"), png).unwrap();

        let apps = scan(&root);
        std::fs::remove_dir_all(&root).unwrap();
        assert_eq!(apps.len(), 1);
        let icon = apps[0].icon.as_ref().expect("the icon was found");
        // Opaque B, G, R, A, as the 48x48 source was uniform.
        assert_eq!(&icon[..4], &[0xC0, 0x80, 0x40, 0xFF]);
        let pdus = sync_pdus(&apps, "en_US");
        assert_eq!(pdus.len(), 1);
        let flags = u32::from_le_bytes([pdus[0][8], pdus[0][9], pdus[0][10], pdus[0][11]]);
        assert_eq!(
            flags & (FIELD_ICON | HINT_SYNC_START | HINT_SYNC_END),
            FIELD_ICON | HINT_SYNC_START | HINT_SYNC_END
        );
    }

    #[test]
    fn scaling_averages() {
        let rgba = [0, 0, 0, 0, 255, 255, 255, 255].repeat(2);
        assert_eq!(scale(&rgba, 2, 2, 1), vec![127, 127, 127, 127]);
    }

    /// A fresh distro root for one test.
    fn test_root(name: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!("wslg-icons-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        root
    }

    /// The first pixel of an icon bitmap (its bottom-left), as R, G, B, A.
    fn first_pixel(icon: &[u8]) -> [u8; 4] {
        [icon[2], icon[1], icon[0], icon[3]]
    }

    #[test]
    fn icon_folder_sizes() {
        assert_eq!(folder_size("48x48"), Some(48));
        assert_eq!(folder_size("24x24@2"), Some(48));
        assert_eq!(folder_size("scalable"), None);
        assert_eq!(folder_size("48x32"), None);
        assert_eq!(folder_size("symbolic"), None);
    }

    #[test]
    fn renders_svg_only_icons() {
        let root = test_root("svg");
        let scalable = root.join("usr/share/icons/hicolor/scalable/apps");
        std::fs::create_dir_all(&scalable).unwrap();
        std::fs::write(
            scalable.join("com.example.app.svg"),
            r##"<svg xmlns="http://www.w3.org/2000/svg" width="64" height="64"><rect width="64" height="64" fill="#00ff00"/></svg>"##,
        )
        .unwrap();

        let icon = find_icon(&root, Some("com.example.app")).expect("an icon from the SVG");
        assert_eq!(first_pixel(&icon), [0, 255, 0, 255]);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn prefers_the_icon_size_closest_above_32() {
        let root = test_root("sizes");
        let hicolor = root.join("usr/share/icons/hicolor");
        for (size, color) in [(16, [255, 0, 0, 255]), (48, [0, 0, 255, 255]), (256, [0, 255, 0, 255])] {
            let apps = hicolor.join(format!("{size}x{size}/apps"));
            std::fs::create_dir_all(&apps).unwrap();
            write_png(&apps.join("app.png"), size, color);
        }

        let icon = find_icon(&root, Some("app.png")).expect("an icon");
        assert_eq!(first_pixel(&icon), [0, 0, 255, 255], "the 48 pixel icon");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn prefers_the_fallback_theme_over_others() {
        let root = test_root("themes");
        let icons = root.join("usr/share/icons");
        for (theme, color) in [("Adwaita", [255, 0, 0, 255]), ("hicolor", [0, 0, 255, 255])] {
            let apps = icons.join(theme).join("32x32/apps");
            std::fs::create_dir_all(&apps).unwrap();
            write_png(&apps.join("app.png"), 32, color);
        }
        let only_other = icons.join("Adwaita/48x48/apps");
        std::fs::create_dir_all(&only_other).unwrap();
        write_png(&only_other.join("other.png"), 48, [255, 0, 0, 255]);

        assert_eq!(first_pixel(&find_icon(&root, Some("app")).unwrap()), [0, 0, 255, 255]);
        assert_eq!(first_pixel(&find_icon(&root, Some("other")).unwrap()), [255, 0, 0, 255]);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn snaps_fall_back_to_an_icon_named_after_the_snap() {
        let root = test_root("snap");
        let applications = root.join("var/lib/snapd/desktop/applications");
        let icons = root.join("usr/share/icons/hicolor/32x32/apps");
        std::fs::create_dir_all(&applications).unwrap();
        std::fs::create_dir_all(&icons).unwrap();
        write_png(&icons.join("firefox.png"), 32, [255, 0, 0, 255]);
        // The snap's own icon is inside the snap, which the system distro cannot see.
        std::fs::write(
            applications.join("firefox_firefox.desktop"),
            "[Desktop Entry]
Type=Application
Name=Firefox
Exec=firefox
Icon=/snap/firefox/current/default256.png
",
        )
        .unwrap();

        let icon = window_icon(&root, "firefox_firefox").expect("the icon named after the snap");
        assert_eq!(first_pixel(&icon), [255, 0, 0, 255]);
        let _ = std::fs::remove_dir_all(&root);
    }
}
