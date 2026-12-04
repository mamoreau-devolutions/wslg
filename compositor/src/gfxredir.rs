//! RemoteApp graphics redirection ("VAIL"): window content in shared memory the Windows host maps,
//! instead of pixels sent through the graphics pipeline.
//!
//! WSLg's system distro has a mount (`WSL2_SHARED_MEMORY_MOUNT_POINT`) whose files the client can
//! open as Windows sections. Each window gets a file there holding its pixels; the server tells
//! the client about it (Open Pool, Create Buffer) and, after each update, which part changed
//! (Present Buffer). The client acknowledges each present; until then the buffer is not written,
//! so the client never reads a half-updated window. The PDUs are those of `ironrdp-gfxredir`.

use std::ffi::CString;
use std::os::fd::{AsRawFd as _, FromRawFd as _, OwnedFd};
use std::path::{Path, PathBuf};

use ironrdp_core::{Decode as _, ReadCursor, impl_as_any};
use ironrdp_dvc::{DvcMessage, DvcProcessor, DvcServerProcessor};
use ironrdp_gfxredir::pdu::GfxRedirPdu;
use ironrdp_pdu::PduResult;
use tokio::sync::mpsc::UnboundedSender;
use tracing::{debug, info, warn};

/// What the channel reports to the session.
#[derive(Debug)]
pub(crate) enum GfxRedirEvent {
    /// Capabilities are confirmed: windows can be presented on `channel_id`.
    Ready {
        channel_id: u32,
    },
    /// The client presented the window's buffer, which may be written again.
    Ack {
        window_id: u64,
    },
    Closed,
}

/// Server side of the channel for one connection.
#[derive(Debug)]
pub(crate) struct GfxRedirServer {
    events: UnboundedSender<GfxRedirEvent>,
}

impl GfxRedirServer {
    pub(crate) fn new(events: UnboundedSender<GfxRedirEvent>) -> Self {
        Self { events }
    }
}

impl_as_any!(GfxRedirServer);

impl DvcProcessor for GfxRedirServer {
    fn channel_name(&self) -> &str {
        ironrdp_gfxredir::CHANNEL_NAME
    }

    fn start(&mut self, _channel_id: u32) -> PduResult<Vec<DvcMessage>> {
        // The client speaks first, with its capabilities.
        Ok(Vec::new())
    }

    fn process(&mut self, channel_id: u32, payload: &[u8]) -> PduResult<Vec<DvcMessage>> {
        let pdu = match GfxRedirPdu::decode(&mut ReadCursor::new(payload)) {
            Ok(pdu) => pdu,
            Err(error) => {
                warn!(%error, "Ignoring a graphics redirection PDU that does not decode");
                return Ok(Vec::new());
            }
        };
        match pdu {
            GfxRedirPdu::CapsAdvertise(caps) => {
                // The newest version the client offers, as WSLg's compositor selects.
                let Some(selected) = caps.into_iter().max_by_key(|set| set.version) else {
                    warn!("The client offers no graphics redirection capabilities");
                    return Ok(Vec::new());
                };
                info!(version = selected.version, "Graphics redirection ready");
                let _ = self.events.send(GfxRedirEvent::Ready { channel_id });
                Ok(vec![Box::new(GfxRedirPdu::CapsConfirm(selected))])
            }
            GfxRedirPdu::PresentBufferAck { window_id, .. } => {
                let _ = self.events.send(GfxRedirEvent::Ack { window_id });
                Ok(Vec::new())
            }
            other => {
                debug!(pdu = ?other, "Unhandled graphics redirection PDU");
                Ok(Vec::new())
            }
        }
    }

    fn close(&mut self, _channel_id: u32) {
        let _ = self.events.send(GfxRedirEvent::Closed);
    }
}

impl DvcServerProcessor for GfxRedirServer {}

/// The shared memory mount WSLGd names, if any.
pub(crate) fn mount_point() -> Option<PathBuf> {
    std::env::var_os("WSL2_SHARED_MEMORY_MOUNT_POINT")
        .map(PathBuf::from)
        .filter(|path| path.is_dir())
}

/// A window's pixels in a shared memory file, mapped into this process.
#[derive(Debug)]
pub(crate) struct SharedBuffer {
    path: PathBuf,
    _file: OwnedFd,
    address: *mut u8,
    size: usize,
    /// The section name the client opens: the file name, a braced GUID.
    pub(crate) name: String,
    pub(crate) width: u32,
    pub(crate) height: u32,
}

// SAFETY: the mapping belongs to this value alone and is only accessed through `&mut self`.
unsafe impl Send for SharedBuffer {}

impl SharedBuffer {
    /// Creates a `width` by `height` ARGB buffer in `mount`.
    pub(crate) fn create(mount: &Path, width: u32, height: u32) -> std::io::Result<Self> {
        let pixels = usize::try_from(width).unwrap_or(0) * usize::try_from(height).unwrap_or(0) * 4;
        // The share takes whole pages: other sizes fail to allocate (EINVAL).
        let size = pixels.div_ceil(PAGE_SIZE) * PAGE_SIZE;
        if size == 0 {
            return Err(std::io::Error::other("empty buffer"));
        }
        let guid = std::fs::read_to_string("/proc/sys/kernel/random/uuid")?;
        let name = format!("{{{}}}", guid.trim());
        let path = mount.join(&name);
        let c_path = CString::new(path.as_os_str().as_encoded_bytes()).map_err(std::io::Error::other)?;
        // SAFETY: `c_path` is a valid C string; the flags create a new file only.
        let fd = unsafe {
            libc::open(
                c_path.as_ptr(),
                libc::O_CREAT | libc::O_EXCL | libc::O_RDWR | libc::O_CLOEXEC,
                0o600,
            )
        };
        if fd < 0 {
            return Err(step_error("open"));
        }
        // SAFETY: `open` returned a descriptor nobody else owns.
        let file = unsafe { OwnedFd::from_raw_fd(fd) };
        let cleanup = |error: std::io::Error| {
            let _ = std::fs::remove_file(&path);
            error
        };
        let length = libc::off_t::try_from(size)
            .map_err(std::io::Error::other)
            .map_err(cleanup)?;
        // SAFETY: plain calls on the descriptor owned above.
        if unsafe { libc::fallocate(file.as_raw_fd(), 0, 0, length) } != 0
            // SAFETY: as above.
            && unsafe { libc::ftruncate(file.as_raw_fd(), length) } != 0
        {
            return Err(cleanup(step_error("allocate")));
        }
        // SAFETY: maps `size` bytes of a file at least that long, shared so the host sees writes.
        let address = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                size,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                file.as_raw_fd(),
                0,
            )
        };
        if address == libc::MAP_FAILED {
            return Err(cleanup(step_error("mmap")));
        }
        Ok(Self {
            path,
            _file: file,
            address: address.cast(),
            size,
            name,
            width,
            height,
        })
    }

    pub(crate) fn size(&self) -> usize {
        self.size
    }

    /// Copies rows `top..bottom`, columns `left..right` of tightly packed `pixels` (the buffer's
    /// size) into the buffer.
    pub(crate) fn copy(&mut self, pixels: &[u8], left: u32, top: u32, right: u32, bottom: u32) {
        let stride = self.width as usize * 4;
        if pixels.len() != self.width as usize * self.height as usize * 4 {
            return;
        }
        // SAFETY: the mapping is `size` bytes long and lives as long as `self`.
        let buffer = unsafe { std::slice::from_raw_parts_mut(self.address, self.size) };
        let (start, end) = (left as usize * 4, right.min(self.width) as usize * 4);
        for row in top as usize..bottom.min(self.height) as usize {
            let offset = row * stride;
            buffer[offset + start..offset + end].copy_from_slice(&pixels[offset + start..offset + end]);
        }
    }
}

const PAGE_SIZE: usize = 4096;

/// The last OS error, naming the step that failed.
fn step_error(step: &str) -> std::io::Error {
    let error = std::io::Error::last_os_error();
    std::io::Error::new(error.kind(), format!("{step}: {error}"))
}

impl Drop for SharedBuffer {
    fn drop(&mut self) {
        // SAFETY: unmaps exactly the mapping `create` made.
        unsafe { libc::munmap(self.address.cast(), self.size) };
        let _ = std::fs::remove_file(&self.path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shared_buffers_hold_copied_pixels_and_clean_up() {
        let mount = std::env::temp_dir().join(format!("gfxredir-test-{}", std::process::id()));
        std::fs::create_dir_all(&mount).unwrap();
        let mut buffer = SharedBuffer::create(&mount, 2, 2).unwrap();
        assert!(buffer.name.starts_with('{') && buffer.name.ends_with('}') && buffer.name.len() == 38);
        let pixels: Vec<u8> = (0..16).collect();
        buffer.copy(&pixels, 1, 1, 2, 2);
        let path = mount.join(&buffer.name);
        let on_disk = std::fs::read(&path).unwrap();
        assert_eq!(&on_disk[12..16], &pixels[12..16]);
        assert!(on_disk[..12].iter().all(|&byte| byte == 0));
        drop(buffer);
        assert!(!path.exists());
        std::fs::remove_dir_all(&mount).unwrap();
    }
}
