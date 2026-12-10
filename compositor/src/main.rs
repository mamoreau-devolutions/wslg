//! WSLg compositor: a headless Wayland compositor that shows each toplevel window as a RemoteApp
//! window of the RDP client on the Windows host, or, for a client that connects without RemoteApp,
//! draws them all on one desktop.
//!
//! The Wayland side runs on the main thread in Smithay's event loop. The RDP side runs on a Tokio
//! runtime in its own thread. They talk through channels: window events flow from Wayland to RDP,
//! and input flows from RDP to Wayland.

mod applist;
mod audio;
mod clipboard;
mod decoration;
mod desktop;
mod gfxredir;
mod keymap;
mod rail;
mod rdp;
mod scale;
mod settings;
mod text_input;
mod wayland;
mod xcursor;

use anyhow::Context as _;
use tracing_subscriber::EnvFilter;

/// A change to a window, sent from the Wayland side to the RDP side.
///
/// Positions are those of the window surface's top-left corner on the desktop.
#[derive(Debug)]
pub(crate) enum WindowEvent {
    /// A new window at `x`, `y`. A pop-up (menu, tooltip) has no frame or taskbar button, and
    /// usually names the window it belongs to as `parent`. A `decorated` window (an X11 window
    /// that leaves its decorations to the window manager) shows a title bar above its content,
    /// whose clicks the Wayland side handles.
    Created {
        id: u32,
        title: String,
        x: i32,
        y: i32,
        parent: Option<u32>,
        popup: bool,
        decorated: bool,
    },
    Title {
        id: u32,
        title: String,
    },
    /// The app the window belongs to: its Wayland app ID, or its X11 class.
    AppId {
        id: u32,
        app_id: String,
    },
    /// New content: `width * height` pixels, 4 bytes each, in B, G, R, A byte order. `damage` lists
    /// the rectangles that changed since the previous content; an empty list means all of it.
    /// `extents` is how far the content reaches beyond the window's surface, for subsurfaces
    /// outside it, such as client-side title bars. `frame` is the window within the content,
    /// without the shadows its app draws around it, when it has some.
    Content {
        id: u32,
        width: u32,
        height: u32,
        pixels: Vec<u8>,
        damage: Vec<Rect>,
        extents: Extents,
        frame: Option<Rect>,
    },
    Moved {
        id: u32,
        x: i32,
        y: i32,
    },
    Shown {
        id: u32,
        show: WindowShow,
    },
    /// The window asked to be moved or resized with the pointer. For a move, `x`, `y` is the
    /// pointer's offset from the window's top-left corner; for a resize, the pointer position.
    /// Sizes of zero are unconstrained.
    MoveSizeStart {
        id: u32,
        kind: ironrdp_rail::pdu::MoveSizeType,
        x: i32,
        y: i32,
        min_size: (u32, u32),
        max_size: (u32, u32),
    },
    /// A Linux app set the clipboard, with this content.
    ClipboardOffer {
        content: ClipboardContent,
    },
    /// A Linux app pastes what the RDP client copied, into this pipe, as `kind`.
    ClipboardPaste {
        fd: std::os::fd::OwnedFd,
        kind: ClipboardKind,
    },
    /// The window is a dialog of `owner`, or of nothing.
    Owner {
        id: u32,
        owner: Option<u32>,
    },
    /// The pointer's shape over the app's windows changed.
    Cursor(CursorShape),
    /// The button that started an interactive move or resize was released.
    MoveSizeReleased {
        id: u32,
    },
    /// The app hid the window (a null buffer): it shows again with its next content.
    Unmapped {
        id: u32,
    },
    Destroyed {
        id: u32,
    },
    /// The windows from the bottom up, as they stack.
    Stack {
        ids: Vec<u32>,
    },
    /// From now on, positions and pixels sent are in client pixels, `scale` of them to a logical
    /// pixel of the apps.
    Scale {
        scale: f64,
    },
    /// Where the app with the keyboard takes text, while it reports its text cursor; `None` when
    /// no app does.
    TextInput(Option<TextInputArea>),
}

/// An app's text cursor: `x`, `y` from the top-left corner of window `id`'s surface.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct TextInputArea {
    pub(crate) id: u32,
    pub(crate) x: i32,
    pub(crate) y: i32,
    pub(crate) width: u32,
    pub(crate) height: u32,
}

/// What a clipboard holds that the other side can take.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct ClipboardContent {
    pub(crate) text: bool,
    pub(crate) image: bool,
}

/// How a Linux app takes clipboard data.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ClipboardKind {
    Text,
    /// An `image/png` file.
    Png,
    /// An `image/bmp` file.
    Bmp,
}

/// What the pointer looks like.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum CursorShape {
    /// The client's own default pointer.
    Default,
    Hidden,
    /// An image: `width * height` pixels, 4 bytes each in B, G, R, A order, bottom row first.
    Image {
        width: u32,
        height: u32,
        hot_x: u32,
        hot_y: u32,
        pixels: Vec<u8>,
    },
}

/// How far a window's content reaches beyond its surface on each side, in pixels.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Extents {
    pub(crate) left: u32,
    pub(crate) top: u32,
    pub(crate) right: u32,
    pub(crate) bottom: u32,
}

/// A rectangle of a window's content.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Rect {
    pub(crate) x: u32,
    pub(crate) y: u32,
    pub(crate) width: u32,
    pub(crate) height: u32,
}

impl Rect {
    /// The part of this rectangle inside `other`, if any.
    pub(crate) fn intersection(self, other: Rect) -> Option<Rect> {
        let (left, top) = (self.x.max(other.x), self.y.max(other.y));
        let right = (self.x + self.width).min(other.x + other.width);
        let bottom = (self.y + self.height).min(other.y + other.height);
        (left < right && top < bottom).then(|| Rect {
            x: left,
            y: top,
            width: right - left,
            height: bottom - top,
        })
    }

    /// The smallest rectangle holding all of `rects`.
    pub(crate) fn bounds(rects: &[Rect]) -> Option<Rect> {
        rects.iter().copied().reduce(|a, b| {
            let (left, top) = (a.x.min(b.x), a.y.min(b.y));
            let right = (a.x + a.width).max(b.x + b.width);
            let bottom = (a.y + a.height).max(b.y + b.height);
            Rect {
                x: left,
                y: top,
                width: right - left,
                height: bottom - top,
            }
        })
    }
}

/// A monitor of the client, in client pixels on its desktop, with exclusive right and bottom edges.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ClientMonitor {
    pub(crate) left: i32,
    pub(crate) top: i32,
    pub(crate) right: i32,
    pub(crate) bottom: i32,
    pub(crate) primary: bool,
}

impl ClientMonitor {
    /// The monitor of `monitors` nearest a point in client pixels: the one holding it, else the
    /// closest.
    pub(crate) fn nearest(monitors: &[Self], x: i32, y: i32) -> Option<&Self> {
        monitors.iter().min_by_key(|monitor| {
            let dx = i64::from((monitor.left - x).max(x - (monitor.right - 1)).max(0));
            let dy = i64::from((monitor.top - y).max(y - (monitor.bottom - 1)).max(0));
            dx * dx + dy * dy
        })
    }

    /// The client desktop's top-left corner from the primary monitor's, which pointer input is
    /// relative to: negative with a monitor left of or above the primary.
    pub(crate) fn desktop_origin(monitors: &[Self]) -> (i32, i32) {
        let left = monitors.iter().map(|monitor| monitor.left).min().unwrap_or(0);
        let top = monitors.iter().map(|monitor| monitor.top).min().unwrap_or(0);
        (left.min(0), top.min(0))
    }

    /// The width and height `monitors` span from [`Self::desktop_origin`], in client pixels; none
    /// without monitors. X11 apps see this as their screen, since X11 positions start at that
    /// origin; the desktop size a client reports may cover its primary monitor only.
    pub(crate) fn desktop_extent(monitors: &[Self]) -> Option<(u32, u32)> {
        let (left, top) = Self::desktop_origin(monitors);
        let right = monitors.iter().map(|monitor| monitor.right).max()?;
        let bottom = monitors.iter().map(|monitor| monitor.bottom).max()?;
        Some((
            u32::try_from(right - left).unwrap_or(0),
            u32::try_from(bottom - top).unwrap_or(0),
        ))
    }
}

/// How a toplevel window is shown.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WindowShow {
    Normal,
    Minimized,
    Maximized,
    /// Covering the whole desktop without a frame.
    Fullscreen,
}

/// Input from the RDP client, sent from the RDP side to the Wayland side.
#[derive(Debug)]
pub(crate) enum InputEvent {
    /// The client asks to close a window.
    Close {
        id: u32,
    },
    Minimize {
        id: u32,
    },
    Maximize {
        id: u32,
    },
    Restore {
        id: u32,
    },
    /// The client moved or resized a window to this rectangle on the desktop.
    Place {
        id: u32,
        x: i32,
        y: i32,
        width: u32,
        height: u32,
    },
    /// The part of the desktop not covered by the taskbar, where maximized windows go.
    WorkArea {
        x: i32,
        y: i32,
        width: u32,
        height: u32,
    },
    /// A key, by its scan code set 1 code.
    Key {
        code: u8,
        extended: bool,
        pressed: bool,
    },
    /// The pointer moved to `x`, `y` on the desktop.
    PointerMove {
        x: u16,
        y: u16,
    },
    /// A pointer button, by its Linux input event code.
    Button {
        button: u32,
        pressed: bool,
    },
    /// Wheel rotation, in 1/120 of a notch; positive is away from the user.
    Wheel {
        vertical: bool,
        value: i16,
    },
    /// The RDP client copied this content.
    RemoteClipboard {
        content: ClipboardContent,
    },
    /// Read the Linux clipboard's text, or its image, into this pipe.
    ReadSelection {
        fd: std::os::fd::OwnedFd,
        image: bool,
    },
    /// A character typed as Unicode rather than as a key, such as from a client's input method.
    Unicode {
        code: u16,
        pressed: bool,
    },
    /// The user went to another app: open menus close and no window is active.
    DismissPopups,
    /// The client activated a window.
    Activate {
        id: u32,
    },
    /// The client's monitors, when it has more than one.
    Monitors {
        monitors: Vec<ClientMonitor>,
    },
    /// The client's desktop, which the output matches, is this size.
    Desktop {
        width: u32,
        height: u32,
    },
    /// The client's keyboard layout, a Windows keyboard layout ID. The keyboard's type and subtype
    /// from Client Core Data come with the first one, and stay until the next connection.
    KeyboardLayout {
        layout: u32,
        keyboard: Option<(u32, u32)>,
    },
    /// The state of the client's lock keys.
    LockKeys {
        caps: bool,
        num: bool,
    },
    /// The scale for the client's desktop scale factor.
    Scale {
        scale: crate::scale::ClientScale,
    },
    /// The client connected for a whole desktop (`true`) or for RemoteApp windows. On a desktop the
    /// compositor moves and resizes windows itself, and maximized windows fill the desktop.
    DesktopMode {
        enabled: bool,
    },
}

/// Where the RDP server accepts its client.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Listener {
    /// A listening `AF_VSOCK` socket inherited from WSLGd (`USE_VSOCK=<fd>`).
    InheritedVsock(i32),
    /// A new `AF_VSOCK` listener on this port.
    VsockPort(u32),
}

struct Args {
    socket_name: String,
    listener: Listener,
    /// The X display Xwayland serves, if X11 apps are supported.
    xwayland_display: Option<u32>,
}

impl Args {
    fn parse() -> anyhow::Result<Self> {
        let mut socket_name = "wayland-0".to_owned();
        let mut vsock_port = None;
        let mut xwayland_display = None;
        let mut args = std::env::args().skip(1);
        while let Some(arg) = args.next() {
            if let Some(name) = arg.strip_prefix("--socket=") {
                socket_name = name.to_owned();
                continue;
            }
            match arg.as_str() {
                "--socket" => socket_name = args.next().context("--socket needs a name")?,
                // WSLg's X display is :0, where user distros find it.
                "--xwayland" => xwayland_display = Some(0),
                "--xwayland-display" => {
                    xwayland_display = Some(args.next().context("--xwayland-display needs a number")?.parse()?);
                }
                "--vsock-port" => {
                    vsock_port = Some(args.next().context("--vsock-port needs a port")?.parse()?);
                }
                other => anyhow::bail!("unknown argument {other}"),
            }
        }
        let inherited = std::env::var("USE_VSOCK")
            .ok()
            .and_then(|fd| fd.parse::<i32>().ok())
            .filter(|fd| *fd > 0);
        let listener = match (inherited, vsock_port) {
            (Some(fd), _) => Listener::InheritedVsock(fd),
            (None, Some(port)) => Listener::VsockPort(port),
            (None, None) => anyhow::bail!("give --vsock-port or a listening socket in USE_VSOCK"),
        };
        Ok(Self {
            socket_name,
            listener,
            xwayland_display,
        })
    }
}

fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new(settings::log_filter())))
        // WSLGd keeps the stderr of the processes it launches and drops their stdout.
        .with_writer(std::io::stderr)
        .with_ansi(false)
        .init();

    if std::env::args().nth(1).as_deref() == Some("--list-apps") {
        // Diagnostics: the apps the app list would send, from this distro or the mounted one.
        for app in applist::scan(&applist::distro_root()) {
            let name = app.names.get("").cloned().unwrap_or_default();
            println!("{}	{}	{}	icon={}", app.id, name, app.exec, app.icon.is_some());
        }
        return Ok(());
    }
    let args = Args::parse()?;
    let (window_tx, window_rx) = tokio::sync::mpsc::unbounded_channel();
    let (input_tx, input_rx) = smithay::reexports::calloop::channel::channel();

    let listener = args.listener;
    // Programs the client launches (RAIL Execute) show on this compositor.
    let mut launch_env = vec![("WAYLAND_DISPLAY".to_owned(), args.socket_name.clone())];
    if let Some(display) = args.xwayland_display {
        launch_env.push(("DISPLAY".to_owned(), format!(":{display}")));
    }
    std::thread::Builder::new()
        .name("rdp".to_owned())
        .spawn(move || {
            let runtime = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .expect("create the RDP runtime");
            if let Err(error) = runtime.block_on(rdp::run(listener, window_rx, input_tx, launch_env)) {
                tracing::error!(%error, "RDP server stopped");
            }
        })
        .context("start the RDP thread")?;

    wayland::run(
        &args.socket_name,
        args.xwayland_display,
        window_tx,
        input_rx,
        notify_ready,
    )
}

/// Tells WSLGd the compositor accepts clients, by connecting to the `SOCK_SEQPACKET` socket it
/// names in `WSLGD_NOTIFY_SOCKET`, as Weston's `wslgd-notify` module does.
fn notify_ready() {
    let Ok(path) = std::env::var("WSLGD_NOTIFY_SOCKET") else {
        return;
    };
    let Ok(path) = std::ffi::CString::new(path) else {
        return;
    };
    let mut address = libc::sockaddr_un {
        sun_family: libc::AF_UNIX as libc::sa_family_t,
        sun_path: [0; 108],
    };
    let bytes = path.as_bytes_with_nul();
    if bytes.len() > address.sun_path.len() {
        tracing::warn!("WSLGD_NOTIFY_SOCKET is too long");
        return;
    }
    for (target, byte) in address.sun_path.iter_mut().zip(bytes) {
        *target = *byte as libc::c_char;
    }
    // SAFETY: plain socket calls on a socket this function owns; `address` is a valid
    // `sockaddr_un` that outlives the call.
    unsafe {
        let fd = libc::socket(libc::AF_UNIX, libc::SOCK_SEQPACKET | libc::SOCK_CLOEXEC, 0);
        if fd < 0 {
            tracing::warn!("Could not create the WSLGd notify socket");
            return;
        }
        let connected = libc::connect(
            fd,
            (&raw const address).cast(),
            std::mem::size_of::<libc::sockaddr_un>() as libc::socklen_t,
        );
        if connected < 0 {
            tracing::warn!("Could not notify WSLGd that the compositor is ready");
        } else {
            tracing::info!("Notified WSLGd that the compositor is ready");
        }
        libc::close(fd);
    }
}

#[cfg(test)]
mod tests {
    use super::ClientMonitor;

    /// A primary monitor at 125%, one to its right and one to its left, as on the developer's desk.
    const MONITORS: [ClientMonitor; 3] = [
        ClientMonitor {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1200,
            primary: true,
        },
        ClientMonitor {
            left: 1920,
            top: 0,
            right: 3840,
            bottom: 1080,
            primary: false,
        },
        ClientMonitor {
            left: -1920,
            top: 0,
            right: 0,
            bottom: 1080,
            primary: false,
        },
    ];

    #[test]
    fn windows_belong_to_the_monitor_under_their_center() {
        let left_of = |x, y| ClientMonitor::nearest(&MONITORS, x, y).map(|monitor| monitor.left);
        assert_eq!(left_of(100, 100), Some(0));
        assert_eq!(left_of(2500, 300), Some(1920));
        assert_eq!(left_of(-1000, 300), Some(-1920));
        // Below the shorter side monitors, the nearest one.
        assert_eq!(left_of(-500, 1150), Some(-1920));
        assert_eq!(left_of(-10, 1150), Some(0));
        assert_eq!(left_of(100, 5000), Some(0));
        assert_eq!(ClientMonitor::nearest(&[], 0, 0), None);
    }

    #[test]
    fn pointer_input_starts_at_the_desktop_corner() {
        assert_eq!(ClientMonitor::desktop_origin(&MONITORS), (-1920, 0));
        assert_eq!(ClientMonitor::desktop_origin(&MONITORS[..2]), (0, 0));
        assert_eq!(ClientMonitor::desktop_origin(&[]), (0, 0));
    }

    // From the left monitor's left edge (-1920) to the right one's (3840), and down to the
    // tallest's bottom (1200); msrdc reported only the primary's 1920x1200 as its desktop.
    #[test]
    fn x11_screen_spans_every_monitor() {
        assert_eq!(ClientMonitor::desktop_extent(&MONITORS), Some((5760, 1200)));
        assert_eq!(ClientMonitor::desktop_extent(&MONITORS[..1]), Some((1920, 1200)));
        assert_eq!(ClientMonitor::desktop_extent(&[]), None);
    }
}
