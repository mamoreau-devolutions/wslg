//! Clipboard bridge between the Wayland selection and the RDP clipboard ([MS-RDPECLIP]), for text
//! and images.
//!
//! Copying in a Linux app advertises Unicode text, and a device-independent bitmap for an image, to
//! the RDP client, which asks for one when the user pastes on Windows; it is then read from the
//! Linux app through a pipe. Copying on Windows makes the compositor own the Wayland selection; when
//! a Linux app pastes, the data is requested from the RDP client and written into the pipe the app
//! gave.
//!
//! Line endings follow each side's convention: LF on Linux, CRLF on Windows. Images are PNG or BMP
//! files on Linux, as WSLg's Weston offers them, and `CF_DIB` on Windows.
//!
//! [MS-RDPECLIP]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpeclip

use std::collections::VecDeque;
use std::fs::File;
use std::io::{Read as _, Write as _};
use std::os::fd::{AsRawFd as _, FromRawFd as _, OwnedFd};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use ironrdp_cliprdr::backend::{ClipboardMessage, CliprdrBackend, CliprdrBackendFactory};
use ironrdp_cliprdr::pdu::{
    ClipboardFormat, ClipboardFormatId, ClipboardGeneralCapabilityFlags, FileContentsRequest, FileContentsResponse,
    FormatDataRequest, FormatDataResponse, LockDataId,
};
use ironrdp_core::{IntoOwned as _, impl_as_any};
use ironrdp_server::{CliprdrServerFactory, ServerEvent, ServerEventSender};
use tokio::sync::mpsc::UnboundedSender;
use tracing::{debug, warn};

use crate::{ClipboardContent, ClipboardKind, InputEvent};

type InputSender = smithay::reexports::calloop::channel::Sender<InputEvent>;

/// How long a Linux app may take to hand over what it copied.
const READ_TIMEOUT: Duration = Duration::from_secs(2);
/// The largest image taken from either side, in pixels (64 MiB of 32-bit pixels).
const MAX_IMAGE_PIXELS: u64 = 16 * 1024 * 1024;
/// `BITMAPINFOHEADER`'s size.
const BITMAP_INFO_HEADER_SIZE: usize = 40;
/// `BITMAPFILEHEADER`'s size.
const BITMAP_FILE_HEADER_SIZE: usize = 14;
/// `BI_RGB`: uncompressed pixels.
const BI_RGB: u32 = 0;
/// `BI_BITFIELDS`: uncompressed pixels laid out by color masks.
const BI_BITFIELDS: u32 = 3;

#[derive(Debug, Default)]
struct Shared {
    /// What the Linux selection holds.
    linux: ClipboardContent,
    /// Pipes of Linux apps waiting for what the RDP client copied, oldest first.
    pastes: VecDeque<(OwnedFd, ClipboardKind)>,
}

/// The clipboard state shared by the Wayland side, the session and the connection's backend.
#[derive(Debug, Clone)]
pub(crate) struct Clipboard {
    shared: Arc<Mutex<Shared>>,
    server: Arc<Mutex<Option<UnboundedSender<ServerEvent>>>>,
    input: InputSender,
}

impl Clipboard {
    pub(crate) fn new(input: InputSender) -> Self {
        Self {
            shared: Arc::default(),
            server: Arc::default(),
            input,
        }
    }

    pub(crate) fn factory(&self) -> Box<dyn CliprdrServerFactory> {
        Box::new(Factory(self.clone()))
    }

    /// The Wayland selection changed: advertise what it holds to the RDP client.
    ///
    /// Like WSLg's Weston, nothing is advertised when the selection holds nothing the client
    /// takes, or is cleared: an empty format list would empty the Windows clipboard.
    pub(crate) fn linux_selection_changed(&self, content: ClipboardContent) {
        self.shared.lock().expect("clipboard lock").linux = content;
        if content != ClipboardContent::default() {
            self.send(ClipboardMessage::SendInitiateCopy(formats(content)));
        }
    }

    /// A Linux app pastes what the RDP client copied, into `fd`, as `kind`.
    pub(crate) fn paste(&self, fd: OwnedFd, kind: ClipboardKind) {
        self.shared.lock().expect("clipboard lock").pastes.push_back((fd, kind));
        let format = match kind {
            ClipboardKind::Text => ClipboardFormatId::CF_UNICODETEXT,
            ClipboardKind::Png | ClipboardKind::Bmp => ClipboardFormatId::CF_DIB,
        };
        self.send(ClipboardMessage::SendInitiatePaste(format));
    }

    fn send(&self, message: ClipboardMessage) {
        if let Some(server) = self.server.lock().expect("clipboard server lock").as_ref() {
            let _ = server.send(ServerEvent::Clipboard(message));
        }
    }
}

fn formats(content: ClipboardContent) -> Vec<ClipboardFormat> {
    let mut formats = Vec::new();
    if content.text {
        formats.push(ClipboardFormat::new(ClipboardFormatId::CF_UNICODETEXT));
    }
    if content.image {
        formats.push(ClipboardFormat::new(ClipboardFormatId::CF_DIB));
    }
    formats
}

struct Factory(Clipboard);

impl CliprdrBackendFactory for Factory {
    fn build_cliprdr_backend(&self) -> Box<dyn CliprdrBackend> {
        Box::new(Backend(self.0.clone()))
    }
}

impl ServerEventSender for Factory {
    fn set_sender(&mut self, sender: UnboundedSender<ServerEvent>) {
        *self.0.server.lock().expect("clipboard server lock") = Some(sender);
    }
}

impl CliprdrServerFactory for Factory {}

#[derive(Debug)]
struct Backend(Clipboard);

impl_as_any!(Backend);

impl CliprdrBackend for Backend {
    fn temporary_directory(&self) -> &str {
        "/tmp"
    }

    fn client_capabilities(&self) -> ClipboardGeneralCapabilityFlags {
        ClipboardGeneralCapabilityFlags::empty()
    }

    fn on_ready(&mut self) {}

    fn on_request_format_list(&mut self) {
        let content = self.0.shared.lock().expect("clipboard lock").linux;
        // An empty list would empty the Windows clipboard; see `linux_selection_changed`.
        if content != ClipboardContent::default() {
            self.0.send(ClipboardMessage::SendInitiateCopy(formats(content)));
        }
    }

    fn on_process_negotiated_capabilities(&mut self, _capabilities: ClipboardGeneralCapabilityFlags) {}

    fn on_remote_copy(&mut self, available_formats: &[ClipboardFormat]) {
        let has = |id| available_formats.iter().any(|format| format.id() == id);
        let content = ClipboardContent {
            text: has(ClipboardFormatId::CF_UNICODETEXT),
            // Windows synthesizes CF_DIB from the other bitmap formats, so clients list it.
            image: has(ClipboardFormatId::CF_DIB),
        };
        debug!(text = content.text, image = content.image, "The RDP client copied");
        let _ = self.0.input.send(InputEvent::RemoteClipboard { content });
    }

    fn on_format_data_request(&mut self, request: FormatDataRequest) {
        let image = match request.format {
            ClipboardFormatId::CF_UNICODETEXT => false,
            ClipboardFormatId::CF_DIB => true,
            _ => {
                self.0.send(ClipboardMessage::SendFormatData(
                    FormatDataResponse::new_error().into_owned(),
                ));
                return;
            }
        };
        let Some((read, write)) = pipe() else {
            self.0.send(ClipboardMessage::SendFormatData(
                FormatDataResponse::new_error().into_owned(),
            ));
            return;
        };
        let _ = self.0.input.send(InputEvent::ReadSelection { fd: write, image });
        let clipboard = self.0.clone();
        std::thread::spawn(move || {
            let response = match read_all(read) {
                Some(bytes) if image => match linux_image_to_dib(&bytes) {
                    Some(dib) => {
                        debug!(bytes = dib.len(), "Sending a copied Linux image");
                        FormatDataResponse::new_data(dib).into_owned()
                    }
                    None => {
                        warn!("A Linux app copied an image that does not decode");
                        FormatDataResponse::new_error().into_owned()
                    }
                },
                Some(bytes) => {
                    let text = to_windows_text(&String::from_utf8_lossy(&bytes));
                    debug!(characters = text.chars().count(), "Sending copied Linux text");
                    FormatDataResponse::new_unicode_string(&text).into_owned()
                }
                None => FormatDataResponse::new_error().into_owned(),
            };
            clipboard.send(ClipboardMessage::SendFormatData(response));
        });
    }

    fn on_format_data_response(&mut self, response: FormatDataResponse<'_>) {
        let Some((fd, kind)) = self.0.shared.lock().expect("clipboard lock").pastes.pop_front() else {
            return;
        };
        if response.is_error() {
            return;
        }
        let data = match kind {
            ClipboardKind::Text => match response.to_unicode_string() {
                Ok(text) => to_linux_text(&text).into_bytes(),
                Err(error) => {
                    warn!(%error, "The RDP client sent text that does not decode");
                    return;
                }
            },
            // Converting an image takes a while: it happens on the writing thread.
            ClipboardKind::Png | ClipboardKind::Bmp => response.data().to_vec(),
        };
        std::thread::spawn(move || {
            let data = match kind {
                ClipboardKind::Text => Some(data),
                ClipboardKind::Png => {
                    dib_to_rgba(&data).and_then(|(width, height, rgba)| encode_png(width, height, &rgba))
                }
                ClipboardKind::Bmp => dib_to_bmp(&data),
            };
            let Some(data) = data else {
                warn!("The RDP client sent an image that does not decode");
                return;
            };
            if let Err(error) = File::from(fd).write_all(&data) {
                debug!(%error, "A Linux app stopped reading pasted data");
            }
        });
    }

    fn on_file_contents_request(&mut self, _request: FileContentsRequest) {}

    fn on_file_contents_response(&mut self, _response: FileContentsResponse<'_>) {}

    fn on_lock(&mut self, _data_id: LockDataId) {}

    fn on_unlock(&mut self, _data_id: LockDataId) {}
}

fn pipe() -> Option<(OwnedFd, OwnedFd)> {
    let mut fds = [0; 2];
    // SAFETY: `fds` has room for the two descriptors `pipe2` writes.
    if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) } != 0 {
        warn!("Could not create a pipe for the clipboard");
        return None;
    }
    // SAFETY: `pipe2` succeeded, so both descriptors are open and owned by nobody else.
    Some(unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) })
}

/// Reads `fd` until the writer closes it, giving up after [`READ_TIMEOUT`].
fn read_all(fd: OwnedFd) -> Option<Vec<u8>> {
    let deadline = Instant::now() + READ_TIMEOUT;
    let mut file = File::from(fd);
    let mut bytes = Vec::new();
    let mut chunk = [0u8; 16 * 1024];
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        let mut poll = libc::pollfd {
            fd: file.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        let timeout = i32::try_from(remaining.as_millis()).unwrap_or(i32::MAX);
        // SAFETY: `poll` points to one valid `pollfd` for the duration of the call.
        if unsafe { libc::poll(&raw mut poll, 1, timeout) } <= 0 {
            warn!("A Linux app did not hand over the text it copied in time");
            return None;
        }
        match file.read(&mut chunk) {
            Ok(0) => return Some(bytes),
            Ok(read) => bytes.extend_from_slice(&chunk[..read]),
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
            Err(error) => {
                warn!(%error, "Could not read the text a Linux app copied");
                return None;
            }
        }
    }
}

/// Turns the PNG or BMP file a Linux app copied into a `CF_DIB`: a 32-bit `BITMAPINFOHEADER`
/// bitmap.
fn linux_image_to_dib(file: &[u8]) -> Option<Vec<u8>> {
    if file.starts_with(b"BM") {
        // A BMP file is a file header, then the DIB.
        let dib = file.get(BITMAP_FILE_HEADER_SIZE..)?;
        let (width, height, rgba) = dib_to_rgba(dib)?;
        return Some(rgba_to_dib(width, height, &rgba));
    }
    let (width, height, rgba) = decode_png(file)?;
    Some(rgba_to_dib(width, height, &rgba))
}

/// Decodes a PNG file to 8-bit RGBA.
fn decode_png(file: &[u8]) -> Option<(u32, u32, Vec<u8>)> {
    let mut decoder = png::Decoder::new(std::io::Cursor::new(file));
    decoder.set_transformations(png::Transformations::normalize_to_color8() | png::Transformations::ALPHA);
    let mut reader = decoder.read_info().ok()?;
    let (width, height) = (reader.info().width, reader.info().height);
    if u64::from(width) * u64::from(height) > MAX_IMAGE_PIXELS {
        return None;
    }
    let mut pixels = vec![0; reader.output_buffer_size()];
    let frame = reader.next_frame(&mut pixels).ok()?;
    let pixels = &pixels[..frame.buffer_size()];
    let rgba = match frame.color_type {
        png::ColorType::Rgba => pixels.to_vec(),
        png::ColorType::GrayscaleAlpha => pixels
            .as_chunks::<2>()
            .0
            .iter()
            .flat_map(|&[gray, alpha]| [gray, gray, gray, alpha])
            .collect(),
        _ => return None,
    };
    Some((width, height, rgba))
}

fn encode_png(width: u32, height: u32, rgba: &[u8]) -> Option<Vec<u8>> {
    let mut file = Vec::new();
    {
        let mut encoder = png::Encoder::new(&mut file, width, height);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder.write_header().ok()?;
        writer.write_image_data(rgba).ok()?;
    }
    Some(file)
}

/// A 32-bit, bottom-up `BITMAPINFOHEADER` bitmap of RGBA pixels.
fn rgba_to_dib(width: u32, height: u32, rgba: &[u8]) -> Vec<u8> {
    let row = usize::try_from(width).unwrap_or(0) * 4;
    let mut dib = Vec::with_capacity(BITMAP_INFO_HEADER_SIZE + rgba.len());
    dib.extend_from_slice(&u32::try_from(BITMAP_INFO_HEADER_SIZE).unwrap_or(40).to_le_bytes());
    dib.extend_from_slice(&i32::try_from(width).unwrap_or(0).to_le_bytes());
    dib.extend_from_slice(&i32::try_from(height).unwrap_or(0).to_le_bytes());
    dib.extend_from_slice(&1u16.to_le_bytes()); // planes
    dib.extend_from_slice(&32u16.to_le_bytes()); // bits per pixel
    dib.extend_from_slice(&BI_RGB.to_le_bytes());
    dib.extend_from_slice(&u32::try_from(rgba.len()).unwrap_or(0).to_le_bytes());
    dib.extend_from_slice(&[0; 16]); // resolution and palette sizes
    if row > 0 {
        for line in rgba.chunks_exact(row).rev() {
            for &[r, g, b, a] in line.as_chunks::<4>().0 {
                dib.extend_from_slice(&[b, g, r, a]);
            }
        }
    }
    dib
}

/// Decodes a `CF_DIB` (a `BITMAPINFOHEADER` or later header, then pixels) of 24 or 32 bits per
/// pixel to top-down RGBA.
fn dib_to_rgba(dib: &[u8]) -> Option<(u32, u32, Vec<u8>)> {
    let u32_at = |offset: usize| {
        dib.get(offset..offset + 4)
            .map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    };
    let header_size = usize::try_from(u32_at(0)?).ok()?;
    if header_size < BITMAP_INFO_HEADER_SIZE {
        return None;
    }
    let width = i32::from_le_bytes(dib.get(4..8)?.try_into().ok()?);
    let height = i32::from_le_bytes(dib.get(8..12)?.try_into().ok()?);
    let bits = u16::from_le_bytes(dib.get(14..16)?.try_into().ok()?);
    let compression = u32_at(16)?;
    let colors_used = u32_at(32)?;
    let top_down = height < 0;
    let (width, height) = (width.unsigned_abs(), height.unsigned_abs());
    if width == 0 || height == 0 || u64::from(width) * u64::from(height) > MAX_IMAGE_PIXELS {
        return None;
    }
    let bytes_per_pixel = match (bits, compression) {
        (24, BI_RGB) => 3,
        // BI_BITFIELDS 32-bit bitmaps from Windows use the usual B, G, R masks.
        (32, BI_RGB | BI_BITFIELDS) => 4,
        _ => return None,
    };
    // Color masks follow a plain BITMAPINFOHEADER with BI_BITFIELDS; later headers hold them.
    let masks = if compression == BI_BITFIELDS && header_size == BITMAP_INFO_HEADER_SIZE {
        12
    } else {
        0
    };
    let palette = usize::try_from(colors_used).ok()? * 4;
    let pixels = dib.get(header_size + masks + palette..)?;
    let (width_px, height_px) = (usize::try_from(width).ok()?, usize::try_from(height).ok()?);
    let stride = (width_px * usize::from(bits)).div_ceil(32) * 4;
    if pixels.len() < stride * height_px {
        return None;
    }
    let mut rgba = Vec::with_capacity(width_px * height_px * 4);
    let mut any_alpha = false;
    for y in 0..height_px {
        let source_row = if top_down { y } else { height_px - 1 - y };
        let line = &pixels[source_row * stride..source_row * stride + width_px * bytes_per_pixel];
        for pixel in line.chunks_exact(bytes_per_pixel) {
            let alpha = if bytes_per_pixel == 4 { pixel[3] } else { 0xFF };
            any_alpha |= bytes_per_pixel == 4 && alpha != 0;
            rgba.extend_from_slice(&[pixel[2], pixel[1], pixel[0], alpha]);
        }
    }
    // A 32-bit bitmap whose alpha is all zero has no alpha: it is opaque.
    if bytes_per_pixel == 4 && !any_alpha {
        for pixel in rgba.as_chunks_mut::<4>().0 {
            pixel[3] = 0xFF;
        }
    }
    Some((width, height, rgba))
}

/// A BMP file of a `CF_DIB`: a file header in front of it.
fn dib_to_bmp(dib: &[u8]) -> Option<Vec<u8>> {
    // Normalize to a plain 32-bit bitmap, whose pixels follow the header directly.
    let (width, height, rgba) = dib_to_rgba(dib)?;
    let dib = rgba_to_dib(width, height, &rgba);
    let size = u32::try_from(BITMAP_FILE_HEADER_SIZE + dib.len()).ok()?;
    let offset = u32::try_from(BITMAP_FILE_HEADER_SIZE + BITMAP_INFO_HEADER_SIZE).ok()?;
    let mut file = Vec::with_capacity(BITMAP_FILE_HEADER_SIZE + dib.len());
    file.extend_from_slice(b"BM");
    file.extend_from_slice(&size.to_le_bytes());
    file.extend_from_slice(&[0; 4]);
    file.extend_from_slice(&offset.to_le_bytes());
    file.extend_from_slice(&dib);
    Some(file)
}

fn to_windows_text(text: &str) -> String {
    text.replace("\r\n", "\n").replace('\n', "\r\n")
}

fn to_linux_text(text: &str) -> String {
    text.trim_end_matches('\0').replace("\r\n", "\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn line_endings_follow_each_side() {
        assert_eq!(to_windows_text("a\nb\r\nc"), "a\r\nb\r\nc");
        assert_eq!(to_linux_text("a\r\nb\nc\0"), "a\nb\nc");
    }

    /// A 3x2 image with a distinct color per pixel, top row first.
    fn sample() -> Vec<u8> {
        [
            [255, 0, 0, 255],
            [0, 255, 0, 255],
            [0, 0, 255, 255],
            [10, 20, 30, 128],
            [40, 50, 60, 255],
            [70, 80, 90, 0],
        ]
        .concat()
    }

    #[test]
    fn png_round_trips_through_a_dib() {
        let png = encode_png(3, 2, &sample()).unwrap();
        let dib = linux_image_to_dib(&png).unwrap();
        // Bottom-up: the first pixel is the bottom row's first, as B, G, R, A.
        assert_eq!(&dib[40..44], &[30, 20, 10, 128]);
        let (width, height, rgba) = dib_to_rgba(&dib).unwrap();
        assert_eq!((width, height), (3, 2));
        assert_eq!(rgba, sample());
        let (width, height, rgba) = decode_png(&encode_png(width, height, &rgba).unwrap()).unwrap();
        assert_eq!((width, height, rgba), (3, 2, sample()));
    }

    #[test]
    fn bmp_files_and_dibs_convert_both_ways() {
        let dib = rgba_to_dib(3, 2, &sample());
        let bmp = dib_to_bmp(&dib).unwrap();
        assert_eq!(&bmp[..2], b"BM");
        assert_eq!(
            usize::try_from(u32::from_le_bytes(bmp[2..6].try_into().unwrap())).unwrap(),
            bmp.len()
        );
        assert_eq!(linux_image_to_dib(&bmp).unwrap(), dib);
    }

    #[test]
    fn opaque_24_bit_dibs_decode() {
        // 2x1, 24 bits per pixel, rows padded to 4 bytes: B, G, R of red and blue, then padding.
        let mut dib = rgba_to_dib(2, 1, &[0; 8])[..40].to_vec();
        dib[14..16].copy_from_slice(&24u16.to_le_bytes());
        dib.extend_from_slice(&[0, 0, 255, 255, 0, 0, 0, 0]);
        let (width, height, rgba) = dib_to_rgba(&dib).unwrap();
        assert_eq!((width, height), (2, 1));
        assert_eq!(rgba, [255, 0, 0, 255, 0, 0, 255, 255]);
    }

    #[test]
    fn zero_alpha_32_bit_dibs_are_opaque() {
        let dib = rgba_to_dib(1, 1, &[1, 2, 3, 0]);
        assert_eq!(dib_to_rgba(&dib).unwrap().2, [1, 2, 3, 255]);
    }

    #[test]
    fn malformed_dibs_are_rejected() {
        assert!(dib_to_rgba(&[]).is_none());
        let mut dib = rgba_to_dib(4, 4, &[0; 64]);
        dib.truncate(60);
        assert!(dib_to_rgba(&dib).is_none());
        assert!(linux_image_to_dib(b"not an image").is_none());
    }

    #[test]
    fn reads_a_pipe_until_its_writer_closes() {
        let (read, write) = pipe().expect("pipe");
        std::thread::spawn(move || File::from(write).write_all(b"copied"));
        assert_eq!(read_all(read).as_deref(), Some(&b"copied"[..]));
    }
}
