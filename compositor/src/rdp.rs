//! The RDP side: an IronRDP server on vsock that presents Wayland toplevels as RemoteApp windows.
//!
//! Windows are Enhanced RemoteApp windows: each has a RAIL window order for its frame and a graphics
//! pipeline surface mapped to it for its content ([MS-RDPEGFX] 2.2.2.20). A client that connects
//! without RemoteApp gets a desktop instead: one graphics pipeline surface on its output, which the
//! windows are drawn on (see [`crate::desktop`]).
//!
//! [MS-RDPEGFX]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpegfx

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::Context as _;
use ironrdp_acceptor::{Acceptor, RemoteAppCapabilities};
use ironrdp_egfx::pdu::{CapabilitiesAdvertisePdu, CapabilitySet, PixelFormat};
use ironrdp_egfx::server::{FrameSubmissionError, GraphicsPipelineHandler};
use ironrdp_gfxredir::pdu::{
    CreateBufferPdu, GfxRedirPdu, OpenPoolPdu, PIXEL_FORMAT_ARGB_8888, PresentBufferPdu, Rect32,
};
use ironrdp_pdu::gcc::ChannelName;
use ironrdp_pdu::geometry::ExclusiveRectangle;
use ironrdp_pdu::input::fast_path::SynchronizeFlags;
use ironrdp_pdu::rdp::capability_sets::{Rail, RailSupportLevel, WindowList, WindowSupportLevel};
use ironrdp_pdu::window::{
    DesktopOrder, IconInfo, IconSource, MonitoredDesktop, ResizeMargins, ShowState, WindowIcon, WindowOrder,
    WindowOrderBody, WindowPoint, WindowSize, WindowState, WindowStyle, WindowingOrder,
};
use ironrdp_rail::pdu::{
    ClientStatusPdu, GetApplicationIdResponsePdu, LocalMoveSizePdu, MinMaxInfoPdu, MoveSizeType,
    PowerDisplayRequestPdu, RailPdu, SystemCommand,
};
use ironrdp_server::{
    ConnectionHandler, ConnectionInfo, ConnectionSource, DesktopSize, DisplayContext, DisplayUpdate, EgfxServerMessage,
    GfxContext, GfxServerFactory, GfxServerHandle, IncomingConnection, KeyboardEvent, LargePointer, MouseEvent,
    RGBAPointer, RdpServer, RdpServerDisplay, RdpServerDisplayUpdates, RdpServerInputHandler, ServerEvent,
    ServerEventSender, ServerResult, StaticChannelFactory, TextInputServerHandle, TransportTls, WindowingOrders,
};
use tokio::sync::Semaphore;
use tokio::sync::mpsc::{self, UnboundedReceiver, UnboundedSender};
use tokio_vsock::{VMADDR_CID_ANY, VsockAddr, VsockListener, VsockStream};
use tracing::{debug, info, trace, warn};

use crate::clipboard::Clipboard;
use crate::gfxredir::{GfxRedirEvent, GfxRedirServer, SharedBuffer};
use crate::rail::{MARKER_WINDOW_ID, RailEvent, RailServer};
use crate::{CursorShape, Extents, InputEvent, Listener, Rect, WindowEvent, WindowShow};

type InputSender = smithay::reexports::calloop::channel::Sender<InputEvent>;

/// The window ID MS-RDPERP reserves for the desktop.
const DESKTOP_WINDOW_ID: u32 = 0xFFFF_FFFF;

/// `WS_POPUP | WS_VISIBLE | WS_CLIPSIBLINGS | WS_GROUP | WS_TABSTOP | WS_THICKFRAME | WS_CAPTION`, the
/// style WSLg's compositor gives normal windows.
const NORMAL_WINDOW_STYLE: u32 = 0x94C7_0000;
/// `WS_POPUP | WS_VISIBLE | WS_CLIPSIBLINGS | WS_GROUP | WS_TABSTOP`: a fullscreen window has no
/// frame.
const FULLSCREEN_WINDOW_STYLE: u32 = 0x9403_0000;
/// `WS_EX_LAYERED`.
const WINDOW_EXTENDED_STYLE: u32 = 0x0008_0000;
/// `WS_POPUP | WS_VISIBLE | WS_CLIPSIBLINGS`: a pop-up has no frame of its own.
const POPUP_WINDOW_STYLE: u32 = 0x9400_0000;
/// `WS_EX_LAYERED | WS_EX_TOOLWINDOW`: no taskbar button for a pop-up.
const POPUP_EXTENDED_STYLE: u32 = 0x0008_0080;
/// Damage rectangles a window collects before its whole content is sent instead.
const MAX_PENDING_RECTS: usize = 32;
/// How long after the button that ended a local move or resize the client has to report where the
/// window went, before the server ends the move with the position it has.
const MOVE_SIZE_END_GRACE: Duration = Duration::from_millis(300);
/// How long after one of our windows is deactivated, with none of ours activated, the user is taken
/// to have gone to another app, which closes open menus.
const OTHER_APP_ACTIVATION_DELAY: Duration = Duration::from_millis(150);
/// How long window content waits for graphics redirection before it uses the graphics pipeline.
const REDIRECTION_WAIT: Duration = Duration::from_secs(2);
/// RAIL PDUs the session may have queued for the client at once.
const MAX_QUEUED_RAIL_PDUS: usize = 64;
/// How long without input before the session is idle and lets the client's display sleep, as
/// Weston's default `idle-time`.
const IDLE_TIME: Duration = Duration::from_secs(300);
/// How often the distro's desktop entries are checked for installed or removed apps.
const APP_LIST_POLL: Duration = Duration::from_secs(2);

/// Runs the RDP server until it fails.
pub(crate) async fn run(
    listener: Listener,
    windows: UnboundedReceiver<WindowEvent>,
    input: InputSender,
    launch_env: Vec<(String, String)>,
) -> anyhow::Result<()> {
    let (rail_tx, rail_rx) = mpsc::unbounded_channel();
    let (connected_tx, connected_rx) = mpsc::unbounded_channel();
    let (redraw_tx, redraw_rx) = mpsc::unbounded_channel();
    let (text_input_tx, text_input_replies) = mpsc::unbounded_channel();
    let text_input = TextInputServerHandle::new(Box::new(crate::text_input::Handler::new(text_input_tx)));
    let gfx = Arc::new(Mutex::new(None::<GfxServerHandle>));
    let clipboard = Clipboard::new(input.clone());
    let (pointer_tx, pointer_rx) = mpsc::unbounded_channel();
    let playback = crate::settings::bool_setting("WESTON_RDP_AUDIO_PLAYBACK", true);
    let capture = crate::settings::bool_setting("WESTON_RDP_AUDIO_CAPTURE", true);
    let audio = (playback || capture).then(crate::audio::Audio::start).flatten();
    let clipboard_enabled = crate::settings::bool_setting("WESTON_RDP_CLIPBOARD", true);
    let activity = Arc::new(Mutex::new(Instant::now()));
    let desktop = Arc::new(Mutex::new(DesktopSize {
        width: 1920,
        height: 1080,
    }));
    let desktop_mode = Arc::new(AtomicBool::new(false));
    let reactivating = Arc::new(AtomicBool::new(false));

    let mut server = RdpServer::builder()
        .with_addr(([0, 0, 0, 0], 3389))
        .with_no_security()
        .with_input_handler(Input {
            events: input.clone(),
            activity: Arc::clone(&activity),
        })
        .with_display_handler(Display {
            size: Arc::clone(&desktop),
            input: input.clone(),
            gfx: Arc::clone(&gfx),
            pointer: Arc::new(tokio::sync::Mutex::new(pointer_rx)),
            updates: pointer_tx.clone(),
            redraw: redraw_tx,
            desktop_mode: Arc::clone(&desktop_mode),
            reactivating: Arc::clone(&reactivating),
        })
        .with_remote_app(Some(RemoteAppCapabilities {
            rail: Rail {
                support_level: RailSupportLevel::SUPPORTED
                    | RailSupportLevel::SHELL_INTEGRATION_SUPPORTED
                    | RailSupportLevel::LANGUAGE_IME_SYNC_SUPPORTED
                    | RailSupportLevel::HANDSHAKE_EX_SUPPORTED,
            },
            window_list: WindowList {
                support_level: WindowSupportLevel::SupportedEx,
                num_icon_caches: 3,
                num_icon_cache_entries: 12,
            },
        }))
        .with_connection_handler(Some(Box::new(Connection {
            input: input.clone(),
            connected: connected_tx,
            desktop_mode,
        })))
        .with_static_channel_factory(Box::new(RailFactory { events: rail_tx }))
        .with_dynamic_channel_factory(Box::new(text_input.clone()))
        .with_gfx_factory(Some(Box::new(GfxFactory)))
        .with_cliprdr_factory(clipboard_enabled.then(|| clipboard.factory()))
        .with_sound_factory(
            audio
                .as_ref()
                .filter(|_| playback)
                .map(crate::audio::Audio::sound_factory),
        )
        .with_rdpeai_factory(
            audio
                .as_ref()
                .filter(|_| capture)
                .map(crate::audio::Audio::rdpeai_factory),
        )
        .with_honor_client_desktop_size(Some(DesktopSize {
            width: 8192,
            height: 8192,
        }))
        .build();

    let events = server.event_sender().clone();
    let (redirection_tx, redirection_rx) = mpsc::unbounded_channel();
    tokio::spawn(
        Session {
            launch_env,
            activity,
            reactivating,
            ..Session::new(
                events,
                gfx,
                desktop,
                clipboard,
                input,
                redirection_tx,
                pointer_tx,
                crate::text_input::TextInput::new(text_input),
            )
        }
        .run(Receivers {
            windows,
            rail: rail_rx,
            redirection: redirection_rx,
            text_input_replies,
            connected: connected_rx,
            redraw: redraw_rx,
        }),
    );

    let mut source = VsockSource::new(listener)?;
    server.serve(&mut source).await.context("serve RDP")
}

/// Accepts RDP connections on a vsock listener.
struct VsockSource {
    listener: VsockListener,
}

impl VsockSource {
    fn new(listener: Listener) -> anyhow::Result<Self> {
        let listener = match listener {
            Listener::VsockPort(port) => {
                info!(port, "Listening for RDP on vsock");
                VsockListener::bind(VsockAddr::new(VMADDR_CID_ANY, port)).context("bind the vsock listener")?
            }
            Listener::InheritedVsock(fd) => {
                info!(fd, "Listening for RDP on the vsock socket from WSLGd");
                // SAFETY: WSLGd passes the descriptor of a listening AF_VSOCK socket that this process
                // owns from now on.
                let fd = unsafe { <std::os::fd::OwnedFd as std::os::fd::FromRawFd>::from_raw_fd(fd) };
                VsockListener::from(fd)
            }
        };
        Ok(Self { listener })
    }
}

#[async_trait::async_trait]
impl ConnectionSource for VsockSource {
    type Stream = VsockStream;

    async fn accept(&mut self) -> std::io::Result<Option<IncomingConnection<Self::Stream>>> {
        let (stream, peer) = self.listener.accept().await?;
        info!(cid = peer.cid(), port = peer.port(), "RDP client connected");
        Ok(Some(IncomingConnection::new(stream, TransportTls::Managed, None)))
    }
}

struct RailFactory {
    events: UnboundedSender<RailEvent>,
}

impl StaticChannelFactory for RailFactory {
    fn attach(&self, acceptor: &mut Acceptor) {
        acceptor.attach_static_channel(RailServer::new(self.events.clone()));
    }
}

struct GfxFactory;

impl ServerEventSender for GfxFactory {
    fn set_sender(&mut self, _sender: UnboundedSender<ServerEvent>) {}
}

impl GfxServerFactory for GfxFactory {
    fn build_gfx_handler(&self, _ctx: GfxContext) -> Box<dyn GraphicsPipelineHandler> {
        Box::new(GfxHandler)
    }
}

struct GfxHandler;

impl GraphicsPipelineHandler for GfxHandler {
    fn capabilities_advertise(&mut self, _pdu: &CapabilitiesAdvertisePdu) {}

    fn on_ready(&mut self, negotiated: &CapabilitySet) {
        info!(?negotiated, "Graphics pipeline ready");
    }
}

/// A client connected, for RemoteApp windows or for a desktop.
#[derive(Debug)]
struct Connected {
    /// Whether the client asked for RemoteApp (`INFO_RAIL`, [MS-RDPBCGR] 2.2.1.11.1.1).
    ///
    /// [MS-RDPBCGR]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpbcgr
    remote_app: bool,
    /// The program the client asked to start instead of a shell, if any; run on a desktop.
    alternate_shell: String,
}

/// Hands what the client says of itself when it connects to the Wayland side and the session.
struct Connection {
    input: InputSender,
    connected: UnboundedSender<Connected>,
    /// Shared with the display, which resizes the desktop only for a desktop client.
    desktop_mode: Arc<AtomicBool>,
}

impl ConnectionHandler for Connection {
    fn on_connection_info(&mut self, info: &ConnectionInfo) {
        let remote_app = info
            .client_info_flags
            .contains(ironrdp_pdu::rdp::client_info::ClientInfoFlags::RAIL);
        info!(remote_app, "Client connected");
        self.desktop_mode.store(!remote_app, Ordering::Release);
        let _ = self.input.send(InputEvent::DesktopMode { enabled: !remote_app });
        let _ = self.connected.send(Connected {
            remote_app,
            alternate_shell: info.alternate_shell.clone(),
        });
        info!(
            layout = format_args!("{:08X}", info.keyboard_layout),
            keyboard_type = info.keyboard_type.0,
            subtype = info.keyboard_subtype,
            scale = ?info.desktop_scale_factor,
            "Client keyboard"
        );
        let _ = self.input.send(InputEvent::KeyboardLayout {
            layout: info.keyboard_layout,
            keyboard: Some((info.keyboard_type.0, info.keyboard_subtype)),
        });
        let monitors: Vec<crate::ClientMonitor> = info
            .client_monitors
            .iter()
            .map(|monitor| crate::ClientMonitor {
                left: monitor.left,
                top: monitor.top,
                // TS_MONITOR_DEF edges are inclusive.
                right: monitor.right.saturating_add(1),
                bottom: monitor.bottom.saturating_add(1),
                primary: monitor.flags.contains(ironrdp_pdu::gcc::MonitorFlags::PRIMARY),
            })
            .collect();
        info!(?monitors, "Client monitors");
        let _ = self.input.send(InputEvent::Monitors { monitors });
        let scale = crate::scale::client_scale(info.desktop_scale_factor);
        info!(output = scale.output, client = scale.client, "Scale for the client");
        let _ = self.input.send(InputEvent::Scale { scale });
    }
}

/// The desktop the client asked for; window content goes through the graphics pipeline instead.
struct Display {
    /// Shared with the session, which checks the client's work area against it.
    size: Arc<Mutex<DesktopSize>>,
    /// Where the output learns the desktop size.
    input: InputSender,
    gfx: Arc<Mutex<Option<GfxServerHandle>>>,
    /// Pointer shapes from the session.
    pointer: Arc<tokio::sync::Mutex<UnboundedReceiver<DisplayUpdate>>>,
    /// Where a desktop resize by reactivation goes, after the pointer shapes already queued.
    updates: UnboundedSender<DisplayUpdate>,
    /// Where the session learns that a desktop client wants its screen drawn again, or resized.
    redraw: UnboundedSender<Redraw>,
    /// Whether the client has a desktop, which it can resize, rather than RemoteApp windows.
    desktop_mode: Arc<AtomicBool>,
    /// Set from a resize by reactivation until the client is active again; the session sends no
    /// graphics meanwhile.
    reactivating: Arc<AtomicBool>,
}

/// Why a desktop client's screen is drawn again.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Redraw {
    /// The client asked for an area again.
    Area,
    /// The client is active, at first or after a resize; its graphics pipeline starts over.
    Activated,
    /// The desktop has a new size, which the session gives the client by resetting the graphics
    /// pipeline.
    Resized,
}

/// The desktop size for the monitor layout a client asks for: its primary monitor, or its first
/// one, as the desktop shows one monitor. `None` for a layout without monitors.
///
/// Each monitor is `(primary, width, height)`; sizes are clamped to what an RDP desktop takes.
fn layout_size(monitors: impl IntoIterator<Item = (bool, u32, u32)>) -> Option<DesktopSize> {
    let monitors: Vec<_> = monitors.into_iter().collect();
    let &(_, width, height) = monitors
        .iter()
        .find(|(primary, ..)| *primary)
        .or_else(|| monitors.first())?;
    let clamp = |value: u32| u16::try_from(value.clamp(200, 8192)).expect("at most 8192");
    Some(DesktopSize {
        width: clamp(width),
        height: clamp(height),
    })
}

#[async_trait::async_trait]
impl RdpServerDisplay for Display {
    async fn size(&mut self) -> DesktopSize {
        *self.size.lock().expect("desktop size lock")
    }

    async fn request_initial_size(&mut self, client_size: DesktopSize) -> DesktopSize {
        *self.size.lock().expect("desktop size lock") = client_size;
        let _ = self.input.send(InputEvent::Desktop {
            width: u32::from(client_size.width),
            height: u32::from(client_size.height),
        });
        client_size
    }

    async fn updates(&mut self, ctx: DisplayContext) -> ServerResult<Box<dyn RdpServerDisplayUpdates>> {
        *self.gfx.lock().expect("gfx handle lock") = ctx.gfx_handle.clone();
        // Called again once a resize's Deactivation-Reactivation Sequence is done.
        self.reactivating.store(false, Ordering::Release);
        let _ = self.redraw.send(Redraw::Activated);
        Ok(Box::new(PointerUpdates {
            pointer: Arc::clone(&self.pointer),
        }))
    }

    /// Resizes a desktop to the client's new monitor layout ([MS-RDPEDISP] 2.2.2.2).
    /// RemoteApp windows follow the client's work area instead.
    ///
    /// While the graphics pipeline carries the desktop, the session resets it at the new size,
    /// which is how the client learns the size ([MS-RDPEDISP] 1.3, Reset Graphics, [MS-RDPEGFX]
    /// 2.2.2.14).
    /// Otherwise a Deactivation-Reactivation Sequence tells the client.
    ///
    /// [MS-RDPEDISP]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpedisp
    /// [MS-RDPEGFX]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpegfx
    fn request_layout(&mut self, layout: ironrdp_displaycontrol::pdu::DisplayControlMonitorLayout) {
        if !self.desktop_mode.load(Ordering::Acquire) {
            debug!(?layout, "Ignoring a monitor layout for RemoteApp");
            return;
        }
        let monitors = layout.monitors().iter().map(|monitor| {
            let (width, height) = monitor.dimensions();
            (monitor.is_primary(), width, height)
        });
        let Some(size) = layout_size(monitors) else {
            warn!(?layout, "Ignoring a monitor layout without monitors");
            return;
        };
        let pipeline_ready = self
            .gfx
            .lock()
            .expect("gfx handle lock")
            .as_ref()
            .is_some_and(|gfx| gfx.lock().expect("gfx lock").is_ready());
        info!(
            width = size.width,
            height = size.height,
            pipeline_ready,
            "Resizing the desktop"
        );
        if !pipeline_ready {
            // Before the size changes, so that the session does not draw the new size on the old desktop.
            self.reactivating.store(true, Ordering::Release);
        }
        *self.size.lock().expect("desktop size lock") = size;
        let _ = self.input.send(InputEvent::Desktop {
            width: u32::from(size.width),
            height: u32::from(size.height),
        });
        if pipeline_ready {
            let _ = self.redraw.send(Redraw::Resized);
        } else {
            let _ = self.updates.send(DisplayUpdate::Resize(size));
        }
    }

    fn request_redraw(&mut self, area: ironrdp_pdu::geometry::InclusiveRectangle) {
        debug!(?area, "Client asked for the desktop again");
        let _ = self.redraw.send(Redraw::Area);
    }
}

/// Pointer shapes; window content goes through the graphics pipeline instead.
struct PointerUpdates {
    pointer: Arc<tokio::sync::Mutex<UnboundedReceiver<DisplayUpdate>>>,
}

#[async_trait::async_trait]
impl RdpServerDisplayUpdates for PointerUpdates {
    async fn next_update(&mut self) -> ServerResult<Option<DisplayUpdate>> {
        Ok(self.pointer.lock().await.recv().await)
    }
}

/// Forwards client input to the Wayland side.
struct Input {
    events: InputSender,
    /// When the client last sent input, which keeps the session awake.
    activity: Arc<Mutex<Instant>>,
}

impl Input {
    fn send(&self, event: InputEvent) {
        *self.activity.lock().expect("activity lock") = Instant::now();
        let _ = self.events.send(event);
    }
}

/// Linux input event code of a mouse button (`linux/input-event-codes.h`).
fn button_code(button: ironrdp_server::MouseButton) -> Option<u32> {
    match button {
        ironrdp_server::MouseButton::Left => Some(0x110),
        ironrdp_server::MouseButton::Right => Some(0x111),
        ironrdp_server::MouseButton::Middle => Some(0x112),
        ironrdp_server::MouseButton::X1 => Some(0x113),
        ironrdp_server::MouseButton::X2 => Some(0x114),
        _ => None,
    }
}

impl RdpServerInputHandler for Input {
    fn keyboard(&mut self, event: KeyboardEvent) {
        match event {
            KeyboardEvent::Pressed { code, extended, .. } => self.send(InputEvent::Key {
                code,
                extended,
                pressed: true,
            }),
            KeyboardEvent::UnicodePressed(code) => self.send(InputEvent::Unicode { code, pressed: true }),
            KeyboardEvent::UnicodeReleased(code) => self.send(InputEvent::Unicode { code, pressed: false }),
            KeyboardEvent::Released { code, extended, .. } => self.send(InputEvent::Key {
                code,
                extended,
                pressed: false,
            }),
            KeyboardEvent::Synchronize(flags) => self.send(InputEvent::LockKeys {
                caps: flags.contains(SynchronizeFlags::CAPS_LOCK),
                num: flags.contains(SynchronizeFlags::NUM_LOCK),
            }),
        }
    }

    fn mouse(&mut self, event: MouseEvent) {
        match event {
            MouseEvent::Move { x, y } => self.send(InputEvent::PointerMove { x, y }),
            MouseEvent::Button { x, y, button, pressed } => {
                self.send(InputEvent::PointerMove { x, y });
                if let Some(button) = button_code(button) {
                    self.send(InputEvent::Button { button, pressed });
                }
            }
            MouseEvent::VerticalScroll { value } => self.send(InputEvent::Wheel { vertical: true, value }),
            MouseEvent::HorizontalScroll { value } => self.send(InputEvent::Wheel { vertical: false, value }),
            other => debug!(event = ?other, "Unhandled mouse input"),
        }
    }
}

/// What the session knows of one window.
///
/// Its position, size and pixels are those of the client's window: for a decorated window, the
/// title bar and the content under it.
struct Window {
    title: String,
    /// Whether the window shows a title bar the compositor draws, above `content`.
    decorated: bool,
    /// The session's scale, which the title bar is drawn at.
    scale: f64,
    /// Whether the client asked for the window's app, so that its window exists there.
    app_id_requested: bool,
    /// Whether the client's app list ties the client's window to its app.
    associated: bool,
    /// The app's own content of a decorated window, which the title bar is drawn above.
    content: Option<(u32, u32, Vec<u8>)>,
    /// Whether the client shows the window as active, which its title bar follows.
    active: bool,
    /// Where the app's surface is; the client's window reaches beyond it by the title bar and
    /// `extents`.
    root: (i32, i32),
    /// How far the app's content reaches beyond its surface (client-side title bars).
    extents: Extents,
    /// The shadows the app draws around its window that the client's window leaves out, if any.
    shadow: Extents,
    /// Where the app's shadows were, kept in the window's surface but transparent, outside the
    /// window the client is told about: the client resizes the window from there. The client draws
    /// the surface from the top left of its resize margins, so they must be part of it.
    band: Extents,
    /// The app the window belongs to, whose icon it shows.
    app_id: String,
    x: i32,
    y: i32,
    width: u32,
    height: u32,
    /// The window a pop-up belongs to.
    parent: Option<u32>,
    popup: bool,
    show: WindowShow,
    pixels: Option<Vec<u8>>,
    /// Graphics pipeline surface showing the window, and its size.
    surface: Option<(u16, u32, u32)>,
    /// Whether the client has the window.
    created: bool,
    /// The window size the client was last given. With graphics redirection there is no surface
    /// whose size tells that the window changed size.
    client_size: (u32, u32),
    /// Whether the client lacks some of the latest content, and which part: `None` is all of it.
    dirty: bool,
    damage: Option<Vec<Rect>>,
    /// Whether the client needs the window's position again.
    moved: bool,
    /// The window's shared memory buffer when graphics redirection is used, with its pool and
    /// buffer IDs.
    shared: Option<(SharedBuffer, u64, u64)>,
    /// Whether the client has not acknowledged the last present yet.
    present_pending: bool,
    /// Whether the window's graphics pipeline surface got alpha (it has transparency, such as
    /// client-side shadows), which then goes with every change.
    alpha_sent: bool,
    /// Rectangles whose color reached the client but whose alpha did not yet, for lack of room.
    alpha_pending: Vec<Rect>,
}

/// Graphics redirection for the connection: whether it is available, and its channel once ready.
struct Redirection {
    mount: Option<PathBuf>,
    channel_id: Option<u32>,
    requested: bool,
    /// Until when window content waits for the channel before using the graphics pipeline.
    deadline: Option<Instant>,
    events: UnboundedSender<GfxRedirEvent>,
    permits: Arc<Semaphore>,
    next_id: u64,
}

impl Redirection {
    fn next_id(&mut self) -> u64 {
        self.next_id += 1;
        self.next_id
    }
}

/// The desktop a desktop client is shown: what is drawn on it, and the part the client lacks.
struct DesktopView {
    canvas: crate::desktop::Canvas,
    /// The graphics pipeline surface on the client's output, once created.
    surface: Option<u16>,
    /// What each window covered when last drawn, which is drawn again when it moves or goes.
    drawn: HashMap<u32, Rect>,
    /// Parts of the desktop drawn but not sent yet.
    unsent: Vec<Rect>,
}

impl DesktopView {
    fn new(size: (u32, u32)) -> Self {
        let canvas = crate::desktop::Canvas::new(size.0, size.1);
        let whole = canvas.bounds();
        Self {
            canvas,
            surface: None,
            drawn: HashMap::new(),
            unsent: vec![whole],
        }
    }
}

/// A desktop rectangle encoded for the graphics pipeline.
enum DesktopTile {
    Planar(Vec<u8>),
    Raw(Vec<u8>),
}

/// What the session listens to.
struct Receivers {
    windows: UnboundedReceiver<WindowEvent>,
    rail: UnboundedReceiver<RailEvent>,
    redirection: UnboundedReceiver<GfxRedirEvent>,
    text_input_replies: UnboundedReceiver<()>,
    connected: UnboundedReceiver<Connected>,
    redraw: UnboundedReceiver<Redraw>,
}

/// A move or resize the client performs locally ([MS-RDPERP] 1.3.2.5).
///
/// [MS-RDPERP]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdperp
struct MoveSize {
    id: u32,
    kind: MoveSizeType,
    /// When the button that ended it was released.
    released: Option<Instant>,
}

/// Turns window events into window orders and graphics pipeline frames for the connected client.
struct Session {
    events: UnboundedSender<ServerEvent>,
    input: InputSender,
    gfx: Arc<Mutex<Option<GfxServerHandle>>>,
    /// The client's desktop size.
    desktop: Arc<Mutex<DesktopSize>>,
    clipboard: Clipboard,
    windows: BTreeMap<u32, Window>,
    rail_ready: bool,
    rail_permits: Arc<Semaphore>,
    move_size: Option<MoveSize>,
    /// Whether the app list channel was requested for this connection.
    applist_requested: bool,
    /// Whether the app list channel was opened for this connection.
    applist_opened: bool,
    /// The app list channel and the client's language, once the client has the list.
    applist_channel: Option<(u32, String)>,
    applist_events: UnboundedSender<crate::applist::AppListEvent>,
    applist_receiver: Option<UnboundedReceiver<crate::applist::AppListEvent>>,
    applist_permits: Arc<Semaphore>,
    /// The distro's apps, once read.
    apps: Option<Vec<crate::applist::App>>,
    /// The environment of programs the client launches.
    launch_env: Vec<(String, String)>,
    /// When the client last sent input (or, with `WESTON_RDP_DISPLAY_POWER_BY_SCREENUPDATE`, a
    /// window last changed): the session is idle `IDLE_TIME` after.
    activity: Arc<Mutex<Instant>>,
    /// Whether the client takes Power Display Requests, and the last one sent.
    power_display: bool,
    /// Whether the client resizes windows from resize margins at their edges.
    resize_margins: bool,
    display_active: Option<bool>,
    pointer: UnboundedSender<DisplayUpdate>,
    /// The latest pointer shape, sent again to a new connection.
    cursor: Option<CursorShape>,
    redirection: Redirection,
    /// When the client deactivated one of our windows without activating another yet.
    deactivated: Option<Instant>,
    /// The client's work area, as left, top, right and bottom.
    work_area: (i32, i32, i32, i32),
    /// Client pixels per logical pixel of the apps.
    scale: f64,
    /// The windows from the bottom up, and whether the client needs their order again.
    stack: Vec<u32>,
    stack_dirty: bool,
    /// App icons by app ID, once looked up; `None` while looking or when the app has none.
    icons: HashMap<String, Option<Arc<Vec<u8>>>>,
    /// Where icon lookups report, and where the session reads them once it runs.
    icon_results: UnboundedSender<(String, Option<Vec<u8>>)>,
    icon_receiver: Option<UnboundedReceiver<(String, Option<Vec<u8>>)>>,
    /// WSLg's icon for windows of apps whose own icon is unknown or unreadable.
    default_icon: Option<Arc<Vec<u8>>>,
    start: Instant,
    /// The text input channels, and where the app with the keyboard takes text.
    text_input: crate::text_input::TextInput,
    text_input_area: Option<crate::TextInputArea>,
    /// Whether the client connected for a desktop rather than RemoteApp windows.
    desktop_mode: bool,
    /// The desktop drawn for a desktop client.
    view: Option<DesktopView>,
    /// Set while the client resizes its desktop, when it takes no graphics.
    reactivating: Arc<AtomicBool>,
    /// Whether the client is active again, with a graphics pipeline that has to be reset.
    reset_view: bool,
    /// Whether the desktop has a new size that the graphics pipeline has yet to give the client.
    graphics_resize: bool,
}

impl Session {
    #[expect(clippy::too_many_arguments, reason = "the handles the server was built with")]
    fn new(
        events: UnboundedSender<ServerEvent>,
        gfx: Arc<Mutex<Option<GfxServerHandle>>>,
        desktop: Arc<Mutex<DesktopSize>>,
        clipboard: Clipboard,
        input: InputSender,
        redirection_events: UnboundedSender<GfxRedirEvent>,
        pointer: UnboundedSender<DisplayUpdate>,
        text_input: crate::text_input::TextInput,
    ) -> Self {
        let (icon_results, icon_receiver) = mpsc::unbounded_channel();
        let (applist_events, applist_receiver) = mpsc::unbounded_channel();
        Self {
            events,
            input,
            gfx,
            desktop,
            clipboard,
            windows: BTreeMap::new(),
            rail_ready: false,
            rail_permits: Arc::new(Semaphore::new(MAX_QUEUED_RAIL_PDUS)),
            move_size: None,
            applist_requested: false,
            applist_opened: false,
            applist_channel: None,
            applist_events,
            applist_receiver: Some(applist_receiver),
            applist_permits: Arc::new(Semaphore::new(MAX_QUEUED_RAIL_PDUS)),
            apps: None,
            launch_env: Vec::new(),
            activity: Arc::new(Mutex::new(Instant::now())),
            power_display: false,
            resize_margins: false,
            display_active: None,
            pointer,
            cursor: None,
            redirection: Redirection {
                mount: crate::gfxredir::mount_point()
                    .filter(|_| crate::settings::bool_setting("WESTON_RDP_SHARED_MEMORY", true)),
                channel_id: None,
                requested: false,
                deadline: None,
                events: redirection_events,
                permits: Arc::new(Semaphore::new(MAX_QUEUED_RAIL_PDUS)),
                next_id: 0,
            },
            deactivated: None,
            work_area: (0, 0, 1920, 1080),
            scale: 1.0,
            stack: Vec::new(),
            stack_dirty: false,
            icons: HashMap::new(),
            icon_results,
            icon_receiver: Some(icon_receiver),
            default_icon: crate::applist::default_icon().map(Arc::new),
            start: Instant::now(),
            text_input,
            text_input_area: None,
            desktop_mode: false,
            view: None,
            reactivating: Arc::new(AtomicBool::new(false)),
            reset_view: false,
            graphics_resize: false,
        }
    }

    async fn run(mut self, receivers: Receivers) {
        let Receivers {
            mut windows,
            mut rail,
            mut redirection,
            mut text_input_replies,
            mut connected,
            mut redraw,
        } = receivers;
        let mut icons = self.icon_receiver.take().expect("a session runs once");
        let mut applist = self.applist_receiver.take().expect("a session runs once");
        let (apps_tx, mut apps) = mpsc::unbounded_channel();
        tokio::spawn(watch_apps(apps_tx));
        let mut tick = tokio::time::interval(Duration::from_millis(50));
        loop {
            tokio::select! {
                Some(event) = windows.recv() => {
                    // Everything the Wayland side sent since goes before the next flush: a window's
                    // newer content replaces its older content, which is then never encoded, so
                    // an app drawing faster than its frames can be sent does not build a backlog.
                    self.on_window_event(event);
                    while let Ok(event) = windows.try_recv() {
                        self.on_window_event(event);
                    }
                }
                Some((app_id, icon)) = icons.recv() => self.on_icon(app_id, icon),
                Some(list) = apps.recv() => self.on_apps(list),
                Some(crate::applist::AppListEvent::Ready { channel_id, language }) = applist.recv() => {
                    self.applist_channel = Some((channel_id, language));
                    self.associate_windows();
                }
                Some(event) = rail.recv() => self.on_rail_event(event),
                Some(event) = redirection.recv() => self.on_redirection_event(event),
                Some(()) = text_input_replies.recv() => self.text_input.flush(&self.events),
                Some(event) = connected.recv() => self.on_connected(event),
                Some(reason) = redraw.recv() => match reason {
                    Redraw::Area => {
                        if let Some(view) = &mut self.view {
                            view.unsent = vec![view.canvas.bounds()];
                        }
                    }
                    Redraw::Activated => self.reset_view = true,
                    Redraw::Resized => self.graphics_resize = true,
                },
                _ = tick.tick() => {
                    self.end_stale_move_size();
                    self.update_display_power();
                    if self.deactivated.is_some_and(|at| at.elapsed() >= OTHER_APP_ACTIVATION_DELAY) {
                        self.deactivated = None;
                        let _ = self.input.send(InputEvent::DismissPopups);
                    }
                }
            }
            self.flush();
        }
    }

    /// A client connected. A RemoteApp client gets its windows once its RemoteApp handshake is done;
    /// a desktop client gets the desktop drawn from now on, and the program it asked to start.
    fn on_connected(&mut self, connected: Connected) {
        self.desktop_mode = !connected.remote_app;
        // A new connection has a new graphics pipeline, without the old desktop surface.
        self.view = None;
        if !self.desktop_mode {
            return;
        }
        info!("Desktop session");
        self.rail_ready = false;
        self.move_size = None;
        for window in self.windows.values_mut() {
            window.created = false;
            window.app_id_requested = false;
            window.associated = false;
            window.surface = None;
            window.shared = None;
            window.present_pending = false;
            window.dirty = window.pixels.is_some();
            window.damage = None;
        }
        self.follow_active_window();
        if let Some(shape) = self.cursor.clone() {
            self.send_cursor(shape);
        }
        let shell = connected.alternate_shell.trim();
        if !shell.is_empty() {
            self.launch(shell, "");
        }
    }

    /// On a desktop the topmost window is the active one, which the title bars the compositor
    /// draws show; with RemoteApp the client says which is.
    fn follow_active_window(&mut self) {
        let top = self.stack.iter().rev().copied().find(|id| {
            self.windows
                .get(id)
                .is_some_and(|window| !window.popup && window.show != WindowShow::Minimized)
        });
        for (&id, window) in &mut self.windows {
            let active = Some(id) == top;
            if window.decorated && window.active != active {
                window.active = active;
                recompose(window);
            }
        }
    }

    fn on_rail_event(&mut self, event: RailEvent) {
        match event {
            RailEvent::ClientStatus { flags } => {
                self.power_display = flags & ClientStatusPdu::POWER_DISPLAY_REQUEST != 0;
                self.resize_margins = flags & ClientStatusPdu::WINDOW_RESIZE_MARGIN != 0;
            }
            RailEvent::Ready => {
                info!("RemoteApp session ready");
                self.rail_ready = true;
                self.display_active = None;
                self.move_size = None;
                self.applist_requested = false;
                self.applist_opened = false;
                self.applist_channel = None;
                self.redirection.channel_id = None;
                self.redirection.requested = false;
                self.redirection.deadline = None;
                for window in self.windows.values_mut() {
                    window.created = false;
                    window.app_id_requested = false;
                    window.associated = false;
                    window.surface = None;
                    window.shared = None;
                    window.present_pending = false;
                    window.dirty = window.pixels.is_some();
                    window.damage = None;
                }
                self.send_orders(desktop_activation_orders());
                if let Some(shape) = self.cursor.clone() {
                    self.send_cursor(shape);
                }
            }
            RailEvent::Execute { program, arguments } => self.launch(&program, &arguments),
            RailEvent::GetAppId { window_id } => {
                let Some(window) = self
                    .windows
                    .get_mut(&window_id)
                    .filter(|window| !window.app_id.is_empty())
                else {
                    debug!(window_id, "No app ID for the window");
                    return;
                };
                // The client has the window now: its app list can find it, as with WSLg's Weston.
                window.app_id_requested = true;
                let application_id = window.app_id.clone();
                self.send_rail(RailPdu::GetApplicationIdResponse(GetApplicationIdResponsePdu {
                    window_id,
                    application_id,
                }));
                self.associate_windows();
            }
            RailEvent::Activate { window_id, active } => {
                debug!(window_id, active, "Window activation");
                if let Some(window) = self.windows.get_mut(&window_id)
                    && window.decorated
                    && window.active != active
                {
                    window.active = active;
                    recompose(window);
                }
                if active {
                    self.deactivated = None;
                    let _ = self.input.send(InputEvent::Activate { id: window_id });
                } else {
                    // Activation moving between a window and its pop-up deactivates one of them
                    // first; only when none of ours follows did the user go to another app.
                    self.deactivated = Some(Instant::now());
                }
            }
            RailEvent::SystemCommand { window_id, command } => {
                debug!(window_id, ?command, "Window command");
                let id = window_id;
                let event = match command {
                    SystemCommand::Close => InputEvent::Close { id },
                    SystemCommand::Minimize => InputEvent::Minimize { id },
                    SystemCommand::Maximize => InputEvent::Maximize { id },
                    SystemCommand::Restore => InputEvent::Restore { id },
                    _ => return,
                };
                let _ = self.input.send(event);
            }
            RailEvent::WindowMove { window_id, rectangle } => {
                let Some(window) = self.windows.get_mut(&window_id) else {
                    return;
                };
                let (x, y) = (i32::from(rectangle.left), i32::from(rectangle.top));
                let width = u32::try_from(i32::from(rectangle.right) - x).unwrap_or(0);
                let height = u32::try_from(i32::from(rectangle.bottom) - y).unwrap_or(0);
                debug!(window_id, x, y, width, height, "Client moved a window");
                // The client already shows the window there, resize margins included (MS-RDPERP
                // 3.2.5.1.6). The app's surface is inside it, under the title bar and within the
                // content's extents.
                window.x = x;
                window.y = y;
                let (left, top) = window.origin_offset();
                let (grow_width, grow_height) = window.frame_growth();
                window.root = (x + left, y + top);
                let (width, height) = (shrink(width, grow_width), shrink(height, grow_height));
                if width > 0 && height > 0 {
                    let _ = self.input.send(InputEvent::Place {
                        id: window_id,
                        x: window.root.0,
                        y: window.root.1,
                        width,
                        height,
                    });
                }
                let (x, y) = window.offset();
                if let Some(move_size) = self.move_size.take_if(|move_size| move_size.id == window_id) {
                    self.end_move_size(&move_size, x, y);
                }
            }
            RailEvent::DisplayChange { width, height } => {
                if width == 0 || height == 0 {
                    return;
                }
                let previous = std::mem::replace(
                    &mut *self.desktop.lock().expect("desktop size lock"),
                    DesktopSize { width, height },
                );
                if (previous.width, previous.height) != (width, height)
                    && let Some(gfx) = self.gfx()
                {
                    // The graphics pipeline's output follows the desktop. Resetting it drops the
                    // window surfaces, which the next flush creates again.
                    let mut server = gfx.lock().expect("gfx lock");
                    if server.is_ready() {
                        server.resize(width, height);
                        drop(server);
                        for window in self.windows.values_mut() {
                            window.surface = None;
                            window.dirty = window.pixels.is_some();
                            window.damage = None;
                        }
                    }
                }
                let _ = self.input.send(InputEvent::Desktop {
                    width: u32::from(width),
                    height: u32::from(height),
                });
            }
            RailEvent::KeyboardLayout { layout } => {
                let _ = self.input.send(InputEvent::KeyboardLayout { layout, keyboard: None });
            }
            RailEvent::WorkArea {
                left,
                top,
                right,
                bottom,
            } => {
                // msrdc re-sends its system parameters for every new window, and for a pop-up it
                // reported a work area the size of the pop-up's parent (0,0-432,332 under a
                // 432x332 window). A work area is a monitor minus its taskbar, so one under half
                // the desktop in either direction is not one.
                let desktop = *self.desktop.lock().expect("desktop size lock");
                let (width, height) = (right.saturating_sub(left), bottom.saturating_sub(top));
                if width < desktop.width / 2 || height < desktop.height / 2 {
                    debug!(left, top, right, bottom, ?desktop, "Ignoring an implausible work area");
                    return;
                }
                self.work_area = (i32::from(left), i32::from(top), i32::from(right), i32::from(bottom));
                let _ = self.input.send(InputEvent::WorkArea {
                    x: i32::from(left),
                    y: i32::from(top),
                    width: u32::from(right.saturating_sub(left)),
                    height: u32::from(bottom.saturating_sub(top)),
                });
            }
        }
    }

    /// Deletes a window on the client, with its graphics pipeline surface or shared buffer.
    fn delete_client_window(
        &mut self,
        id: u32,
        surface: Option<(u16, u32, u32)>,
        shared: Option<(SharedBuffer, u64, u64)>,
    ) {
        if let (Some((surface_id, _, _)), Some(gfx)) = (surface, self.gfx()) {
            gfx.lock().expect("gfx lock").delete_surface(surface_id);
        }
        if let Some((_, pool_id, buffer_id)) = shared {
            self.send_redirection(vec![
                GfxRedirPdu::DestroyBuffer { buffer_id },
                GfxRedirPdu::ClosePool { pool_id },
            ]);
        }
        self.send_orders(vec![WindowingOrder::Window(WindowOrder {
            window_id: id,
            is_new: false,
            body: WindowOrderBody::Deleted,
        })]);
    }

    /// Shows a looked-up app icon on the app's windows the client has.
    fn on_icon(&mut self, app_id: String, icon: Option<Vec<u8>>) {
        let Some(icon) = icon.map(Arc::new) else {
            return;
        };
        if self.rail_ready {
            let orders: Vec<_> = self
                .windows
                .iter()
                .filter(|(_, window)| window.created && window.app_id == app_id)
                .flat_map(|(&id, _)| icon_orders(id, &icon))
                .collect();
            if !orders.is_empty() {
                self.send_orders(orders);
            }
        }
        self.icons.insert(app_id, Some(icon));
    }

    /// Follows a new output scale. Windows keep their logical size, so their last content is
    /// resized until their apps draw again, and title bars are drawn at the new scale; the Wayland
    /// side sends their new positions.
    fn set_scale(&mut self, scale: f64) {
        let (scale, previous) = (scale.max(1.0), self.scale);
        if scale == previous {
            return;
        }
        self.scale = scale;
        let resize = |value: u32| crate::scale::up_size(value, scale / previous);
        for window in self.windows.values_mut() {
            window.scale = scale;
            let extents = window.extents;
            window.extents = Extents {
                left: resize(extents.left),
                top: resize(extents.top),
                right: resize(extents.right),
                bottom: resize(extents.bottom),
            };
            let shadow = window.shadow;
            window.shadow = Extents {
                left: resize(shadow.left),
                top: resize(shadow.top),
                right: resize(shadow.right),
                bottom: resize(shadow.bottom),
            };
            let band = window.band;
            window.band = Extents {
                left: resize(band.left),
                top: resize(band.top),
                right: resize(band.right),
                bottom: resize(band.bottom),
            };
            if let Some((width, height, content)) = &mut window.content {
                *content = crate::scale::resample(content, *width, *height, resize(*width), resize(*height));
                (*width, *height) = (resize(*width), resize(*height));
                recompose(window);
            } else if let Some(pixels) = &mut window.pixels {
                let (width, height) = (window.width, window.height);
                *pixels = crate::scale::resample(pixels, width, height, resize(width), resize(height));
                (window.width, window.height) = (resize(width), resize(height));
                window.dirty = true;
                window.damage = None;
            }
            window.reframe();
        }
    }

    fn on_window_event(&mut self, event: WindowEvent) {
        match event {
            WindowEvent::Created {
                id,
                title,
                x,
                y,
                parent,
                popup,
                decorated,
            } => {
                let title_height = if decorated { title_bar_height(self.scale) } else { 0 };
                let root = (x, y);
                let y = y - title_height;
                self.windows.insert(
                    id,
                    Window {
                        title,
                        decorated,
                        scale: self.scale,
                        app_id_requested: false,
                        associated: false,
                        content: None,
                        active: true,
                        root,
                        extents: Extents::default(),
                        app_id: String::new(),
                        x,
                        y,
                        width: 0,
                        height: 0,
                        parent,
                        popup,
                        show: WindowShow::Normal,
                        pixels: None,
                        surface: None,
                        created: false,
                        client_size: (0, 0),
                        dirty: false,
                        damage: None,
                        moved: false,
                        shared: None,
                        present_pending: false,
                        alpha_sent: false,
                        alpha_pending: Vec::new(),
                        shadow: Extents::default(),
                        band: Extents::default(),
                    },
                );
            }
            WindowEvent::Title { id, title } => {
                if let Some(window) = self.windows.get_mut(&id) {
                    window.title = title;
                    recompose(window);
                    if window.created && self.rail_ready {
                        let order = title_order(id, window);
                        self.send_orders(vec![order]);
                    }
                }
            }
            WindowEvent::AppId { id, app_id } => {
                let Some(window) = self.windows.get_mut(&id) else {
                    return;
                };
                window.app_id.clone_from(&app_id);
                match self.icons.get(&app_id) {
                    Some(Some(icon)) => {
                        if window.created && self.rail_ready {
                            let orders = icon_orders(id, icon);
                            self.send_orders(orders);
                        }
                    }
                    // Being looked up, or there is none.
                    Some(None) => {}
                    None => {
                        self.icons.insert(app_id.clone(), None);
                        let results = self.icon_results.clone();
                        tokio::task::spawn_blocking(move || {
                            let icon = crate::applist::window_icon(&crate::applist::distro_root(), &app_id);
                            debug!(%app_id, found = icon.is_some(), "Window icon lookup");
                            // An app whose icon the system distro cannot read, such as a snap's
                            // (mounted in the user's distro only), shows WSLg's default icon.
                            let icon = icon.or_else(crate::applist::default_icon);
                            let _ = results.send((app_id, icon));
                        });
                    }
                }
            }
            WindowEvent::Content {
                id,
                width,
                height,
                pixels,
                damage,
                extents,
                frame,
            } => {
                static SCREEN_UPDATES: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
                if *SCREEN_UPDATES
                    .get_or_init(|| crate::settings::bool_setting("WESTON_RDP_DISPLAY_POWER_BY_SCREENUPDATE", false))
                {
                    // Windows that change, as with a video playing, keep the client's display on.
                    *self.activity.lock().expect("activity lock") = Instant::now();
                }
                let margins = self.resize_margins && !crate::settings::window_shadow_remoting();
                if let Some(window) = self.windows.get_mut(&id) {
                    let strip = strips_shadows(margins, window.show);
                    // A normal window keeps its shadows' place as resize margins; a maximized or
                    // fullscreen one, or a pop-up, has none.
                    let banded = margins && !window.popup && window.show == WindowShow::Normal;
                    let mut band = Extents::default();
                    let (pixels, width, height, damage, shadow) = match frame.filter(|_| strip) {
                        Some(frame) if banded => {
                            let whole = damage.is_empty();
                            let damage: Vec<Rect> =
                                damage.into_iter().filter_map(|rect| rect.intersection(frame)).collect();
                            if !whole && damage.is_empty() {
                                // Only the shadows changed.
                                return;
                            }
                            band = Extents {
                                left: frame.x,
                                top: frame.y,
                                right: width - frame.x - frame.width,
                                bottom: height - frame.y - frame.height,
                            };
                            let mut pixels = pixels;
                            clear_outside(&mut pixels, width, frame);
                            (pixels, width, height, damage, Extents::default())
                        }
                        Some(frame) => {
                            let cropped = crop(&pixels, width, frame);
                            let whole = damage.is_empty();
                            let damage: Vec<Rect> = damage
                                .into_iter()
                                .filter_map(|rect| rect.intersection(frame))
                                .map(|rect| Rect {
                                    x: rect.x - frame.x,
                                    y: rect.y - frame.y,
                                    ..rect
                                })
                                .collect();
                            if !whole && damage.is_empty() {
                                // Only the shadows changed.
                                return;
                            }
                            let shadow = Extents {
                                left: frame.x,
                                top: frame.y,
                                right: width - frame.x - frame.width,
                                bottom: height - frame.y - frame.height,
                            };
                            (cropped, frame.width, frame.height, damage, shadow)
                        }
                        None => (pixels, width, height, damage, Extents::default()),
                    };
                    let reband = window.band != band;
                    window.band = band;
                    if window.extents != extents || window.shadow != shadow {
                        window.extents = extents;
                        window.shadow = shadow;
                        window.reframe();
                    } else if reband {
                        window.moved = true;
                    }
                    let title_height = window.title_offset();
                    let (pixels, height, damage) = if title_height > 0 {
                        let bar = crate::decoration::render(
                            width,
                            &window.title,
                            window.active,
                            window.show == WindowShow::Maximized,
                            window.scale,
                        );
                        let composed = crate::decoration::compose(&bar, &pixels);
                        window.content = Some((width, height, pixels));
                        let offset = title_height.unsigned_abs();
                        let damage = damage
                            .into_iter()
                            .map(|rect| Rect {
                                y: rect.y + offset,
                                ..rect
                            })
                            .collect();
                        (composed, height + offset, damage)
                    } else {
                        (pixels, height, damage)
                    };
                    let resized = (width, height) != (window.width, window.height);
                    window.width = width;
                    window.height = height;
                    window.pixels = Some(pixels);
                    window.dirty = true;
                    if resized || damage.is_empty() {
                        window.damage = None;
                    } else if let Some(pending) = &mut window.damage {
                        pending.extend(damage);
                        if pending.len() > MAX_PENDING_RECTS {
                            *pending = Rect::bounds(pending).into_iter().collect();
                        }
                    }
                }
            }
            WindowEvent::Moved { id, x, y } => {
                if let Some(window) = self.windows.get_mut(&id) {
                    window.root = (x, y);
                    window.reframe();
                }
            }
            WindowEvent::Shown { id, show } => {
                if let Some(window) = self.windows.get_mut(&id) {
                    // A fullscreen window loses its title bar, and gets it back after.
                    window.show = show;
                    window.reframe();
                    if window.decorated {
                        recompose(window);
                    }
                    let order = (window.created && self.rail_ready).then(|| show_order(id, window));
                    if let Some(order) = order {
                        self.send_orders(vec![order]);
                    }
                }
            }
            WindowEvent::MoveSizeStart {
                id,
                kind,
                x,
                y,
                min_size,
                max_size,
            } => {
                if !self.rail_ready || !self.windows.get(&id).is_some_and(|window| window.created) {
                    return;
                }
                // The client moves its window, title bar and extents included, from where the
                // pointer is in the window without its resize margins.
                let (left, top, grow_width, grow_height) = self.windows.get(&id).map_or((0, 0, 0, 0), |window| {
                    let (left, top) = window.origin_offset();
                    let (width, height) = window.frame_growth();
                    let to_i32 = |value: u32| i32::try_from(value).unwrap_or(i32::MAX);
                    (
                        left - to_i32(window.band.left),
                        top - to_i32(window.band.top),
                        width,
                        height,
                    )
                });
                let (x, y) = if kind == MoveSizeType::Move {
                    (x + left, y + top)
                } else {
                    (x, y)
                };
                let grow = |size: (u32, u32)| {
                    (
                        if size.0 == 0 {
                            0
                        } else {
                            shrink(size.0, -grow_width).max(1)
                        },
                        if size.1 == 0 {
                            0
                        } else {
                            shrink(size.1, -grow_height).max(1)
                        },
                    )
                };
                let (min_size, max_size) = (grow(min_size), grow(max_size));
                // The client must have the window where the server has it before it moves it.
                self.flush();
                let (left, top, right, bottom) = self.work_area;
                let axis = |value: u32, unconstrained: i16| {
                    if value == 0 {
                        unconstrained
                    } else {
                        clamp_i16(i64::from(value))
                    }
                };
                let values = [
                    clamp_i16(i64::from(right - left)),
                    clamp_i16(i64::from(bottom - top)),
                    clamp_i16(i64::from(left)),
                    clamp_i16(i64::from(top)),
                    axis(min_size.0, 1),
                    axis(min_size.1, 1),
                    axis(max_size.0, i16::MAX),
                    axis(max_size.1, i16::MAX),
                ];
                self.send_rail(RailPdu::MinMaxInfo(MinMaxInfoPdu { window_id: id, values }));
                self.send_rail(RailPdu::LocalMoveSize(LocalMoveSizePdu {
                    window_id: id,
                    is_start: true,
                    move_size_type: kind,
                    x: clamp_i16(i64::from(x)),
                    y: clamp_i16(i64::from(y)),
                }));
                self.move_size = Some(MoveSize {
                    id,
                    kind,
                    released: None,
                });
            }
            WindowEvent::Owner { id, owner } => {
                if let Some(window) = self.windows.get_mut(&id)
                    && window.parent != owner
                {
                    window.parent = owner;
                    if window.created && self.rail_ready {
                        self.send_orders(vec![owner_order(id, owner)]);
                    }
                }
            }
            WindowEvent::Cursor(shape) => {
                if self.cursor.as_ref() != Some(&shape) {
                    self.cursor = Some(shape.clone());
                    self.send_cursor(shape);
                }
            }
            WindowEvent::ClipboardOffer { content } => self.clipboard.linux_selection_changed(content),
            WindowEvent::ClipboardPaste { fd, kind } => self.clipboard.paste(fd, kind),
            WindowEvent::MoveSizeReleased { id } => {
                if let Some(move_size) = &mut self.move_size
                    && move_size.id == id
                {
                    move_size.released = Some(Instant::now());
                }
            }
            WindowEvent::Unmapped { id } => {
                if self.move_size.as_ref().is_some_and(|move_size| move_size.id == id) {
                    self.move_size = None;
                }
                let Some(window) = self.windows.get_mut(&id) else {
                    return;
                };
                let created = std::mem::take(&mut window.created);
                window.app_id_requested = false;
                window.associated = false;
                let surface = window.surface.take();
                let shared = window.shared.take();
                window.pixels = None;
                window.dirty = false;
                window.damage = None;
                window.present_pending = false;
                // The client forgets the window until its next content creates it again.
                if created && self.rail_ready {
                    self.delete_client_window(id, surface, shared);
                }
            }
            WindowEvent::Scale { scale } => self.set_scale(scale),
            WindowEvent::TextInput(area) => self.text_input_area = area,
            WindowEvent::Stack { ids } => {
                self.stack = ids;
                self.stack_dirty = true;
                if self.desktop_mode {
                    self.follow_active_window();
                }
            }
            WindowEvent::Destroyed { id } => {
                if self.move_size.as_ref().is_some_and(|move_size| move_size.id == id) {
                    self.move_size = None;
                }
                if let Some(window) = self.windows.remove(&id)
                    && window.created
                    && self.rail_ready
                {
                    self.delete_client_window(id, window.surface, window.shared);
                }
            }
        }
    }

    /// Ends a local move or resize whose button was released without the client reporting where
    /// the window went, at the position the server has.
    fn end_stale_move_size(&mut self) {
        let Some(move_size) = self
            .move_size
            .take_if(|move_size| move_size.released.is_some_and(|at| at.elapsed() >= MOVE_SIZE_END_GRACE))
        else {
            return;
        };
        if let Some(window) = self.windows.get(&move_size.id) {
            let (x, y) = window.offset();
            self.end_move_size(&move_size, x, y);
        }
    }

    fn end_move_size(&self, move_size: &MoveSize, x: i32, y: i32) {
        self.send_rail(RailPdu::LocalMoveSize(LocalMoveSizePdu {
            window_id: move_size.id,
            is_start: false,
            move_size_type: move_size.kind,
            x: clamp_i16(i64::from(x)),
            y: clamp_i16(i64::from(y)),
        }));
    }

    fn gfx(&self) -> Option<GfxServerHandle> {
        self.gfx.lock().expect("gfx handle lock").clone()
    }

    /// Draws the parts of the desktop that changed and sends them, for a desktop client: where windows
    /// changed content, and where they appeared, moved, went or changed places in the stack.
    fn flush_desktop(&mut self) {
        let Some(gfx) = self.gfx() else {
            return;
        };
        if self.reactivating.load(Ordering::Acquire) || !gfx.lock().expect("gfx lock").is_ready() {
            return;
        }
        let desktop = *self.desktop.lock().expect("desktop size lock");
        let size = (u32::from(desktop.width), u32::from(desktop.height));
        // A view the client may no longer have, after a resize, is drawn again from scratch on a
        // reset graphics pipeline.
        let reset = std::mem::take(&mut self.reset_view);
        // Taken only once the pipeline is ready, so that a resize waits for it rather than being lost.
        let graphics_resize = std::mem::take(&mut self.graphics_resize);
        let mut stale_view = false;
        if self
            .view
            .as_ref()
            .is_some_and(|view| reset || graphics_resize || view.canvas.size() != size)
        {
            stale_view = self.view.take().is_some_and(|view| view.surface.is_some());
        }
        let Self {
            windows,
            stack,
            stack_dirty,
            view,
            pointer,
            ..
        } = self;
        let view = view.get_or_insert_with(|| DesktopView::new(size));

        let mut damage = Vec::new();
        view.drawn.retain(|id, area| {
            let kept = windows.contains_key(id);
            if !kept {
                damage.push(*area);
            }
            kept
        });
        for (&id, window) in windows.iter_mut() {
            let area = if window.pixels.is_some() && window.show != WindowShow::Minimized {
                crate::desktop::clip(window.x, window.y, window.width, window.height, size)
            } else {
                None
            };
            let previous = match area {
                Some(area) => view.drawn.insert(id, area),
                None => view.drawn.remove(&id),
            };
            if previous != area {
                damage.extend(previous);
                damage.extend(area);
            } else if window.dirty
                && let Some(area) = area
            {
                match window.damage.take() {
                    None => damage.push(area),
                    Some(rects) => damage.extend(rects.iter().filter_map(|rect| {
                        let offset = |value: u32| i32::try_from(value).unwrap_or(i32::MAX);
                        crate::desktop::clip(
                            window.x.saturating_add(offset(rect.x)),
                            window.y.saturating_add(offset(rect.y)),
                            rect.width,
                            rect.height,
                            size,
                        )
                    })),
                }
            }
            window.dirty = false;
            window.damage = Some(Vec::new());
        }
        if std::mem::take(stack_dirty) {
            damage.extend(view.drawn.values().copied());
        }
        if damage.len() > MAX_PENDING_RECTS {
            damage = Rect::bounds(&damage).into_iter().collect();
        }

        if !damage.is_empty() {
            let mut order: Vec<u32> = stack.iter().copied().filter(|id| windows.contains_key(id)).collect();
            for &id in windows.keys() {
                if !order.contains(&id) {
                    order.push(id);
                }
            }
            let layers: Vec<crate::desktop::Layer<'_>> = order
                .iter()
                .filter_map(|id| {
                    let window = windows.get(id).filter(|window| window.show != WindowShow::Minimized)?;
                    Some(crate::desktop::Layer {
                        x: window.x,
                        y: window.y,
                        width: window.width,
                        height: window.height,
                        pixels: window.pixels.as_deref()?,
                    })
                })
                .collect();
            for &rect in &damage {
                view.canvas.paint(rect, &layers);
            }
            view.unsent.extend(damage);
            if view.unsent.len() > MAX_PENDING_RECTS {
                view.unsent = Rect::bounds(&view.unsent).into_iter().collect();
            }
        }

        {
            let mut server = gfx.lock().expect("gfx lock");
            if view.surface.is_none() {
                let (Ok(width), Ok(height)) = (u16::try_from(size.0), u16::try_from(size.1)) else {
                    return;
                };
                if stale_view || graphics_resize {
                    // Deletes the old surface and gives the client the new output size (Reset
                    // Graphics, [MS-RDPEGFX] 2.2.2.14).
                    server.resize(width, height);
                } else {
                    server.set_output_dimensions(width, height);
                }
                if graphics_resize {
                    // Only once the Reset Graphics PDU is queued, so that the server finds its
                    // pipeline at the new size; it then resizes its own encoders and goes on, rather
                    // than reactivating the client.
                    let _ = pointer.send(DisplayUpdate::GraphicsResize(desktop));
                }
                let Some(surface_id) = server.create_surface_with_format(width, height, PixelFormat::XRgb) else {
                    warn!("Could not create the desktop surface");
                    return;
                };
                server.map_surface_to_output(surface_id, 0, 0);
                view.surface = Some(surface_id);
                view.unsent = vec![view.canvas.bounds()];
            }
            if view.unsent.is_empty() || server.frames_in_flight() >= server.max_frames_in_flight().max(1) {
                drop(server);
                self.flush_gfx(&gfx);
                return;
            }
        }

        // Encoding happens outside the graphics pipeline's lock, which the connection also needs.
        let rects = std::mem::take(&mut view.unsent);
        let tiles: Vec<(Rect, DesktopTile)> = rects
            .into_iter()
            .map(|rect| {
                let pixels = view.canvas.crop(rect);
                let tile = match (u16::try_from(rect.width), u16::try_from(rect.height)) {
                    (Ok(width), Ok(height)) => match encode_planar(&pixels, width, height) {
                        Some(planar) => DesktopTile::Planar(planar),
                        None => DesktopTile::Raw(pixels),
                    },
                    _ => DesktopTile::Raw(pixels),
                };
                (rect, tile)
            })
            .collect();
        let surface_id = view.surface.expect("created above");
        let timestamp = u32::try_from(self.start.elapsed().as_millis()).unwrap_or(u32::MAX);
        let mut unsent = Vec::new();
        {
            let mut server = gfx.lock().expect("gfx lock");
            let mut tiles = tiles.into_iter();
            for (rect, tile) in tiles.by_ref() {
                let region = ExclusiveRectangle {
                    left: clamp_u16(rect.x),
                    top: clamp_u16(rect.y),
                    right: clamp_u16(rect.x + rect.width),
                    bottom: clamp_u16(rect.y + rect.height),
                };
                let sent = match tile {
                    DesktopTile::Planar(planar) => server.try_send_planar_region(surface_id, planar, region, timestamp),
                    DesktopTile::Raw(pixels) => {
                        server.try_send_uncompressed_region(surface_id, &pixels, region, timestamp)
                    }
                };
                match sent {
                    Ok(_) => {}
                    Err(FrameSubmissionError::InvalidFrame) => {
                        warn!(?rect, "Dropping a desktop rectangle the surface cannot take");
                    }
                    Err(_) => {
                        unsent.push(rect);
                        break;
                    }
                }
            }
            unsent.extend(tiles.map(|(rect, _)| rect));
        }
        if let Some(view) = &mut self.view {
            view.unsent = unsent;
        }
        self.flush_gfx(&gfx);
    }

    /// Sends the position and content of every changed window the client can show.
    fn flush(&mut self) {
        self.flush_text_input();
        if self.desktop_mode {
            self.flush_desktop();
            return;
        }
        if !self.rail_ready {
            return;
        }
        let Some(gfx) = self.gfx() else {
            return;
        };
        if !gfx.lock().expect("gfx lock").is_ready() {
            return;
        }
        if !self.applist_requested {
            // Dynamic channels can be opened now that the graphics pipeline runs on one.
            self.applist_requested = true;
            self.open_applist();
        }
        if !self.redirection.requested && self.redirection.mount.is_some() {
            self.redirection.requested = true;
            self.redirection.deadline = Some(Instant::now() + REDIRECTION_WAIT);
            let events = self.redirection.events.clone();
            let factory = move |_channel_id: u32| -> Box<dyn ironrdp_dvc::DvcServerProcessor> {
                Box::new(GfxRedirServer::new(events))
            };
            let _ = self.events.send(ServerEvent::CreateDynamicChannel(Box::new(factory)));
        }
        // Like WSLg's Weston, show windows only once graphics redirection is up, unless the
        // client does not take it in time.
        let redirect = self.redirection.channel_id.is_some();
        COPY_MODE.store(!redirect, std::sync::atomic::Ordering::Relaxed);
        if !redirect
            && self
                .redirection
                .deadline
                .is_some_and(|deadline| Instant::now() < deadline)
        {
            return;
        }
        let mut redirection_pdus = Vec::new();
        let mount = self.redirection.mount.clone();
        // Whole-window frames are encoded before taking the graphics pipeline's lock, which the
        // connection also needs to handle the client's messages.
        let mut planar = std::collections::HashMap::new();
        if !redirect {
            for (&id, window) in &self.windows {
                let Some(pixels) = window.pixels.as_deref().filter(|_| window.dirty) else {
                    continue;
                };
                let resized = window
                    .surface
                    .is_some_and(|(_, w, h)| (w, h) != (window.width, window.height));
                let whole = window.surface.is_none() || resized || window.damage.is_none();
                if whole
                    && let (Ok(width), Ok(height)) = (u16::try_from(window.width), u16::try_from(window.height))
                    && let Some(encoded) = encode_planar(pixels, width, height)
                {
                    planar.insert(id, encoded);
                }
            }
        }

        let mut orders = Vec::new();
        let timestamp = u32::try_from(self.start.elapsed().as_millis()).unwrap_or(u32::MAX);
        {
            let mut server = gfx.lock().expect("gfx lock");
            // The graphics pipeline's output is the client's desktop, not the first window: the
            // Reset Graphics PDU before the first surface carries it, and clients size their
            // desktop from it.
            let desktop = *self.desktop.lock().expect("desktop size lock");
            server.set_output_dimensions(desktop.width, desktop.height);
            for (&id, window) in &mut self.windows {
                if window.pixels.is_none() {
                    continue;
                }
                let (Ok(width), Ok(height)) = (u16::try_from(window.width), u16::try_from(window.height)) else {
                    warn!(id, "Window too large to present");
                    window.dirty = false;
                    continue;
                };

                let resized = window
                    .surface
                    .is_some_and(|(_, w, h)| (w, h) != (window.width, window.height));
                if !window.created {
                    orders.push(new_window_order(id, window));
                    // A window that names no app shows WSLg's default icon; one that does gets its
                    // app's icon, or the default, once looked up.
                    let icon = match self.icons.get(&window.app_id) {
                        Some(Some(icon)) => Some(icon),
                        _ if window.app_id.is_empty() && !window.popup => self.default_icon.as_ref(),
                        _ => None,
                    };
                    if let Some(icon) = icon {
                        orders.extend(icon_orders(id, icon));
                    }
                    window.created = true;
                    window.client_size = window.size();
                    window.moved = false;
                    // The client's z-order names it from now on.
                    self.stack_dirty = true;
                } else if window.moved || window.client_size != window.size() {
                    // An app may resize its window without moving it, as an X11 app growing to its
                    // minimum size right after mapping does.
                    orders.push(geometry_order(id, window));
                    window.client_size = window.size();
                    window.moved = false;
                }
                if !window.dirty {
                    continue;
                }
                if redirect {
                    if let Some(mount) = mount.as_deref() {
                        present_shared(id, window, mount, &mut self.redirection, &mut redirection_pdus);
                    }
                    continue;
                }

                if resized {
                    window.alpha_pending.clear();
                } else if let Some((surface_id, _, _)) = window.surface
                    && !window.alpha_pending.is_empty()
                {
                    let pixels = window.pixels.as_deref().expect("checked above");
                    for rect in std::mem::take(&mut window.alpha_pending) {
                        send_alpha(
                            &mut server,
                            surface_id,
                            pixels,
                            window.width,
                            rect,
                            &mut window.alpha_sent,
                            &mut window.alpha_pending,
                            timestamp,
                        );
                    }
                }

                if window.surface.is_none() || resized {
                    if let Some((old, _, _)) = window.surface.take() {
                        server.delete_surface(old);
                    }
                    let Some(surface_id) = server.create_surface_with_format(width, height, PixelFormat::ARgb) else {
                        warn!(id, "Could not create a surface");
                        continue;
                    };
                    server.map_surface_to_window(surface_id, u64::from(id), window.width, window.height);
                    window.surface = Some((surface_id, window.width, window.height));
                    window.damage = None;
                    window.alpha_sent = false;
                }

                let (surface_id, _, _) = window.surface.expect("created above");
                let pixels = window.pixels.as_deref().expect("checked above");
                match window.damage.take() {
                    None => {
                        // The whole window: planar keeps alpha and compresses flat areas well.
                        let sent = match planar.remove(&id) {
                            Some(planar) => {
                                debug!(
                                    id,
                                    raw = pixels.len(),
                                    planar = planar.len(),
                                    "Whole-window planar frame"
                                );
                                server.send_planar_frame(surface_id, &planar, width, height, timestamp)
                            }
                            None => server.send_uncompressed_frame(surface_id, pixels, width, height, timestamp),
                        };
                        if sent.is_some() {
                            window.damage = Some(Vec::new());
                            let whole = Rect {
                                x: 0,
                                y: 0,
                                width: window.width,
                                height: window.height,
                            };
                            let pixels = window.pixels.as_deref().expect("checked above");
                            send_alpha(
                                &mut server,
                                surface_id,
                                pixels,
                                window.width,
                                whole,
                                &mut window.alpha_sent,
                                &mut window.alpha_pending,
                                timestamp,
                            );
                            window.dirty = !window.alpha_pending.is_empty();
                        }
                    }
                    Some(rects) => {
                        let mut unsent = Vec::new();
                        for (index, rect) in rects.iter().enumerate() {
                            let region = ExclusiveRectangle {
                                left: clamp_u16(rect.x),
                                top: clamp_u16(rect.y),
                                right: clamp_u16(rect.x + rect.width),
                                bottom: clamp_u16(rect.y + rect.height),
                            };
                            // Color and alpha go together, so that transparent parts never show
                            // black in between.
                            let needs_alpha = window.alpha_sent || has_transparency(pixels, window.width, *rect);
                            if needs_alpha && server.frames_in_flight() + 2 > server.max_frames_in_flight().max(2) {
                                unsent.extend_from_slice(&rects[index..]);
                                break;
                            }
                            let bytes = crop(pixels, window.width, *rect);
                            match server.try_send_uncompressed_region(surface_id, &bytes, region, timestamp) {
                                Ok(_) => send_alpha(
                                    &mut server,
                                    surface_id,
                                    pixels,
                                    window.width,
                                    *rect,
                                    &mut window.alpha_sent,
                                    &mut window.alpha_pending,
                                    timestamp,
                                ),
                                Err(FrameSubmissionError::InvalidFrame) => {
                                    warn!(id, ?rect, "Dropping a damage rectangle the surface cannot take");
                                }
                                Err(_) => {
                                    unsent.extend_from_slice(&rects[index..]);
                                    break;
                                }
                            }
                        }
                        window.dirty = !unsent.is_empty() || !window.alpha_pending.is_empty();
                        window.damage = Some(unsent);
                    }
                }
            }
        }

        if std::mem::take(&mut self.stack_dirty) {
            orders.extend(self.z_order());
        }
        if !orders.is_empty() {
            self.send_orders(orders);
        }
        self.associate_windows();
        if !redirection_pdus.is_empty() {
            self.send_redirection(redirection_pdus);
        }
        self.flush_gfx(&gfx);
    }

    fn on_redirection_event(&mut self, event: GfxRedirEvent) {
        match event {
            GfxRedirEvent::Ready { channel_id } => {
                self.redirection.channel_id = Some(channel_id);
                // Windows shown through the graphics pipeline while waiting move over.
                if let Some(gfx) = self.gfx() {
                    let mut server = gfx.lock().expect("gfx lock");
                    for window in self.windows.values_mut() {
                        if let Some((surface_id, _, _)) = window.surface.take() {
                            server.delete_surface(surface_id);
                        }
                        window.dirty = window.pixels.is_some();
                        window.damage = None;
                    }
                }
            }
            GfxRedirEvent::Ack { window_id } => {
                if let Some(window) = u32::try_from(window_id).ok().and_then(|id| self.windows.get_mut(&id)) {
                    window.present_pending = false;
                }
            }
            GfxRedirEvent::Closed => {
                info!("Graphics redirection closed; using the graphics pipeline");
                self.redirection.channel_id = None;
                self.redirection.deadline = None;
                for window in self.windows.values_mut() {
                    window.shared = None;
                    window.present_pending = false;
                    window.dirty = window.pixels.is_some();
                    window.damage = None;
                }
            }
        }
    }

    fn send_cursor(&self, shape: CursorShape) {
        let update = match shape {
            CursorShape::Default => DisplayUpdate::DefaultPointer,
            CursorShape::Hidden => DisplayUpdate::HidePointer,
            CursorShape::Image {
                width,
                height,
                hot_x,
                hot_y,
                pixels,
            } => {
                let (Ok(width), Ok(height)) = (u16::try_from(width), u16::try_from(height)) else {
                    return;
                };
                let (hot_x, hot_y) = (
                    clamp_u16(hot_x).min(width.saturating_sub(1)),
                    clamp_u16(hot_y).min(height.saturating_sub(1)),
                );
                if width <= 96 && height <= 96 {
                    DisplayUpdate::RGBAPointer(RGBAPointer {
                        cache_index: 0,
                        width,
                        height,
                        hot_x,
                        hot_y,
                        data: pixels,
                    })
                } else {
                    DisplayUpdate::LargePointer(LargePointer {
                        cache_index: 0,
                        width,
                        height,
                        hot_x,
                        hot_y,
                        data: pixels,
                    })
                }
            }
        };
        debug!(?update, "Pointer shape");
        let _ = self.pointer.send(update);
    }

    /// Sends graphics redirection PDUs, after everything queued before them.
    fn send_redirection(&self, pdus: Vec<GfxRedirPdu>) {
        let Some(channel_id) = self.redirection.channel_id else {
            return;
        };
        let messages: Vec<ironrdp_dvc::DvcMessage> = pdus
            .into_iter()
            .map(|pdu| Box::new(pdu) as ironrdp_dvc::DvcMessage)
            .collect();
        self.send_dvc(channel_id, messages, &self.redirection.permits);
    }

    /// Tells the client's input method where the app with the keyboard takes text: at its text
    /// cursor, on the screen the client's windows are placed on.
    fn flush_text_input(&mut self) {
        let target = self.text_input_area.and_then(|area| {
            let window = self
                .windows
                .get(&area.id)
                .filter(|window| window.created && self.rail_ready)?;
            Some(crate::text_input::Target {
                window_id: area.id,
                app_name: window.app_id.clone(),
                bounds: crate::text_input::bounds(
                    window.root.0.saturating_add(area.x),
                    window.root.1.saturating_add(area.y),
                    area.width,
                    area.height,
                ),
            })
        });
        if self.text_input.update(target.as_ref()) {
            self.text_input.flush(&self.events);
        }
    }

    /// Sends PDUs on a dynamic channel, after everything queued before them, unless `permits` has
    /// too many batches queued already.
    fn send_dvc(&self, channel_id: u32, messages: Vec<ironrdp_dvc::DvcMessage>, permits: &Arc<Semaphore>) {
        let Ok(permit) = Arc::clone(permits).try_acquire_owned() else {
            warn!(channel_id, "Too many dynamic channel batches queued; dropping one");
            return;
        };
        let batch = ironrdp_dvc::encode_dvc_messages(channel_id, messages, ironrdp_svc::ChannelFlags::empty())
            .map_err(|error| error.to_string())
            .and_then(|messages| {
                ironrdp_dvc::DvcMessageBatch::try_new(channel_id, messages).map_err(|error| error.to_string())
            });
        let batch = match batch {
            Ok(batch) => batch,
            Err(error) => {
                warn!(%error, channel_id, "Could not encode dynamic channel PDUs");
                return;
            }
        };
        let (completion, done) = tokio::sync::oneshot::channel();
        let event = ServerEvent::DynamicChannelWithCompletion {
            batch,
            completion,
            permit,
            is_current: Box::new(|| true),
        };
        if self.events.send(event).is_err() {
            return;
        }
        // The server skips a write whose completion nobody waits for.
        tokio::spawn(async move {
            let _ = done.await;
        });
    }

    fn flush_gfx(&self, gfx: &GfxServerHandle) {
        let mut server = gfx.lock().expect("gfx lock");
        let Some(channel_id) = server.channel_id() else {
            return;
        };
        let output = server.drain_output();
        if output.is_empty() {
            return;
        }
        match ironrdp_dvc::encode_dvc_messages(channel_id, output, ironrdp_svc::ChannelFlags::empty()) {
            Ok(messages) => {
                let _ = self
                    .events
                    .send(ServerEvent::Egfx(EgfxServerMessage::SendMessages { messages }));
            }
            Err(error) => warn!(%error, "Could not encode graphics pipeline messages"),
        }
    }

    fn send_orders(&self, orders: Vec<WindowingOrder>) {
        trace!(?orders, "Window orders");
        let (request, done) = WindowingOrders::new(orders);
        if self.events.send(ServerEvent::WindowingOrders(request)).is_err() {
            return;
        }
        // The server skips a request whose completion nobody waits for.
        tokio::spawn(async move {
            match done.await {
                Ok(Ok(_)) => {}
                Ok(Err(error)) => warn!(%error, "Window orders failed"),
                Err(_) => debug!("Window orders were dropped"),
            }
        });
    }

    /// The client's windows from the top down, as WSLg's Weston sends them unless
    /// `WESTON_RDP_WINDOW_ZORDER_SYNC` is false, so that the client stacks its windows the same way;
    /// the topmost is the active window.
    fn z_order(&self) -> Option<WindowingOrder> {
        static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        if !*ENABLED.get_or_init(|| crate::settings::bool_setting("WESTON_RDP_WINDOW_ZORDER_SYNC", true)) {
            return None;
        }
        let mut ids: Vec<u32> = self
            .stack
            .iter()
            .rev()
            .copied()
            .filter(|id| {
                self.windows
                    .get(id)
                    .is_some_and(|window| window.created && window.show != WindowShow::Minimized)
            })
            .collect();
        let active_window_id = *ids.first()?;
        debug!(?ids, "Window z-order, top first");
        ids.push(MARKER_WINDOW_ID);
        Some(WindowingOrder::Desktop(DesktopOrder::ActivelyMonitored(
            MonitoredDesktop {
                active_window_id: Some(active_window_id),
                z_order: Some(ids),
                ..MonitoredDesktop::default()
            },
        )))
    }

    /// Ties the client's windows to their apps in the client's app list, once both are known and the
    /// client asked for the window's app.
    fn associate_windows(&mut self) {
        let (Some((channel_id, language)), Some(apps)) = (&self.applist_channel, &self.apps) else {
            return;
        };
        let channel_id = *channel_id;
        let mut messages = Vec::new();
        for (&id, window) in &mut self.windows {
            if window.associated || !window.created || !window.app_id_requested || window.app_id.is_empty() {
                continue;
            }
            window.associated = true;
            debug!(id, app_id = %window.app_id, "Tying the window to its app");
            messages.extend(crate::applist::associate_message(id, &window.app_id, apps, language));
        }
        if !messages.is_empty() {
            self.send_dvc(channel_id, messages, &self.applist_permits);
        }
    }

    /// Tells the client whether its display should stay on, as WSLg's Weston does: while the
    /// session is active, and not once it has been idle for `IDLE_TIME`.
    fn update_display_power(&mut self) {
        if !self.rail_ready || !self.power_display {
            return;
        }
        let active = self.activity.lock().expect("activity lock").elapsed() < IDLE_TIME;
        if self.display_active != Some(active) {
            self.display_active = Some(active);
            debug!(active, "Power display request");
            self.send_rail(RailPdu::PowerDisplayRequest(PowerDisplayRequestPdu { active }));
        }
    }

    /// Opens the app list channel once the connection can take it and the apps are read.
    fn open_applist(&mut self) {
        if !self.applist_requested || self.applist_opened {
            return;
        }
        if !crate::settings::bool_setting("WESTON_RDP_APPLIST", true) {
            return;
        }
        let Some(apps) = self.apps.clone() else {
            return;
        };
        let Some((provider, unique_id)) = crate::applist::provider() else {
            debug!("No distro name or service ID: no app list");
            return;
        };
        self.applist_opened = true;
        let events = self.applist_events.clone();
        let factory = move |_channel_id: u32| -> Box<dyn ironrdp_dvc::DvcServerProcessor> {
            Box::new(crate::applist::AppListServer::new(provider, unique_id, apps, events))
        };
        let _ = self.events.send(ServerEvent::CreateDynamicChannel(Box::new(factory)));
    }

    /// The distro's apps, read for the first time or changed: a client that has the list gets it
    /// again, in a new sync that adds and removes shortcuts.
    fn on_apps(&mut self, apps: Vec<crate::applist::App>) {
        if self.apps.as_ref() == Some(&apps) {
            return;
        }
        info!(apps = apps.len(), first = self.apps.is_none(), "The distro's apps");
        let messages = self.applist_channel.as_ref().map(|(channel_id, language)| {
            let removed = self
                .apps
                .iter()
                .flatten()
                .filter(|old| !apps.iter().any(|app| app.id == old.id));
            let mut messages: Vec<_> = removed
                .filter_map(|app| crate::applist::delete_message(&app.id))
                .collect();
            messages.extend(crate::applist::sync_messages(&apps, language));
            (*channel_id, messages)
        });
        self.apps = Some(apps);
        match messages {
            Some((channel_id, messages)) if !messages.is_empty() => {
                self.send_dvc(channel_id, messages, &self.applist_permits);
            }
            Some(_) => {}
            None => self.open_applist(),
        }
    }

    /// Runs a program the client asked for (RAIL Execute) as WSLg's Weston does: in the system
    /// distro, through the shell, showing on this compositor.
    fn launch(&self, program: &str, arguments: &str) {
        if program.is_empty() {
            return;
        }
        let command = if arguments.is_empty() {
            program.to_owned()
        } else {
            format!("{program} {arguments}")
        };
        info!(%command, "Launching for the client");
        let child = tokio::process::Command::new("/bin/sh")
            .arg("-c")
            .arg(format!("exec {command}"))
            .envs(self.launch_env.iter().map(|(name, value)| (name, value)))
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .spawn();
        match child {
            // The runtime reaps it once it exits.
            Ok(child) => drop(child),
            Err(error) => warn!(%error, %command, "Could not launch"),
        }
    }

    /// Sends a server-initiated PDU on the RAIL channel, after everything queued before it.
    fn send_rail(&self, pdu: RailPdu) {
        let Ok(permit) = Arc::clone(&self.rail_permits).try_acquire_owned() else {
            warn!(?pdu, "Too many RAIL PDUs queued; dropping one");
            return;
        };
        let payload = match ironrdp_core::encode_vec(&pdu) {
            Ok(payload) => payload,
            Err(error) => {
                warn!(%error, ?pdu, "Could not encode a RAIL PDU");
                return;
            }
        };
        debug!(?pdu, "RAIL PDU to the client");
        let (completion, done) = tokio::sync::oneshot::channel();
        let event = ServerEvent::StaticChannelWithCompletion {
            name: ChannelName::from_static(b"rail\0\0\0\0"),
            payload,
            completion,
            permit,
            is_current: Box::new(|| true),
        };
        if self.events.send(event).is_err() {
            return;
        }
        // The server skips a write whose completion nobody waits for.
        tokio::spawn(async move {
            if done.await.is_err() {
                debug!("A RAIL PDU was not sent");
            }
        });
    }
}

/// Copies a window's changed pixels into its shared memory buffer, creating the buffer first if the
/// window has none of its size, and presents them, unless the client still has the last present.
fn present_shared(
    id: u32,
    window: &mut Window,
    mount: &Path,
    redirection: &mut Redirection,
    pdus: &mut Vec<GfxRedirPdu>,
) {
    if window.present_pending {
        // Damage keeps accumulating until the client acknowledges.
        return;
    }
    let Some(pixels) = window.pixels.as_deref() else {
        return;
    };
    let (width, height) = (window.width, window.height);
    if window
        .shared
        .as_ref()
        .is_none_or(|(buffer, _, _)| (buffer.width, buffer.height) != (width, height))
    {
        if let Some((_, pool_id, buffer_id)) = window.shared.take() {
            pdus.push(GfxRedirPdu::DestroyBuffer { buffer_id });
            pdus.push(GfxRedirPdu::ClosePool { pool_id });
        }
        let buffer = match SharedBuffer::create(mount, width, height) {
            Ok(buffer) => buffer,
            Err(error) => {
                warn!(id, %error, "Could not create a shared memory buffer");
                window.dirty = false;
                return;
            }
        };
        let (pool_id, buffer_id) = (redirection.next_id(), redirection.next_id());
        pdus.push(GfxRedirPdu::OpenPool(OpenPoolPdu {
            pool_id,
            pool_size: u64::try_from(buffer.size()).unwrap_or(u64::MAX),
            section_name: buffer.name.clone(),
        }));
        pdus.push(GfxRedirPdu::CreateBuffer(CreateBufferPdu {
            pool_id,
            buffer_id,
            offset: 0,
            stride: width * 4,
            width,
            height,
            format: PIXEL_FORMAT_ARGB_8888,
        }));
        window.shared = Some((buffer, pool_id, buffer_id));
        window.damage = None;
    }
    let (buffer, _, buffer_id) = window.shared.as_mut().expect("created above");
    let rects = window.damage.take().unwrap_or_else(|| {
        vec![Rect {
            x: 0,
            y: 0,
            width,
            height,
        }]
    });
    window.damage = Some(Vec::new());
    window.dirty = false;
    let Some(bounds) = rects.iter().copied().reduce(|a, b| {
        let (left, top) = (a.x.min(b.x), a.y.min(b.y));
        let (right, bottom) = ((a.x + a.width).max(b.x + b.width), (a.y + a.height).max(b.y + b.height));
        Rect {
            x: left,
            y: top,
            width: right - left,
            height: bottom - top,
        }
    }) else {
        return;
    };
    for rect in &rects {
        buffer.copy(pixels, rect.x, rect.y, rect.x + rect.width, rect.y + rect.height);
    }
    pdus.push(GfxRedirPdu::PresentBuffer(PresentBufferPdu {
        // Zero turns off audio and video synchronization on the client, as WSLg's Weston does.
        timestamp: 0,
        present_id: redirection.next_id(),
        window_id: u64::from(id),
        buffer_id: *buffer_id,
        orientation: 0,
        target_width: width,
        target_height: height,
        dirty_rect: Rect32 {
            left: bounds.x,
            top: bounds.y,
            width: bounds.width,
            height: bounds.height,
        },
        // Windows have alpha, so no part is declared opaque.
        opaque_rects: Vec::new(),
    }));
    window.present_pending = true;
}

fn clamp_i16(value: i64) -> i16 {
    i16::try_from(value.clamp(i64::from(i16::MIN), i64::from(i16::MAX))).expect("clamped")
}

fn clamp_u16(value: u32) -> u16 {
    u16::try_from(value).unwrap_or(u16::MAX)
}

/// Encodes B, G, R, A pixels as an RLE planar bitmap with its alpha plane ([MS-RDPEGDI] 2.2.2.5.1),
/// or `None` when the encoding does not fit in the uncompressed size, which is then sent instead.
///
/// [MS-RDPEGDI]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpegdi
fn encode_planar(pixels: &[u8], width: u16, height: u16) -> Option<Vec<u8>> {
    let (width, height) = (usize::from(width), usize::from(height));
    let mut planar = vec![0; pixels.len() + 2];
    let length = ironrdp_graphics::rdp6::BitmapStreamEncoder::new(width, height)
        .encode_bitmap_alpha::<ironrdp_graphics::rdp6::BgrAChannels>(pixels, &mut planar, true)
        .ok()?;
    planar.truncate(length);
    Some(planar)
}

/// Copies the rows of `rect` out of tightly packed pixels `width` wide.
/// Reads the distro's apps, and again whenever its desktop entries change, for the session.
async fn watch_apps(apps: UnboundedSender<Vec<crate::applist::App>>) {
    let mut stamp = None;
    let mut poll = tokio::time::interval(APP_LIST_POLL);
    loop {
        poll.tick().await;
        let previous = stamp.clone();
        let read = tokio::task::spawn_blocking(move || {
            let root = crate::applist::distro_root();
            let current = crate::applist::folders_stamp(&root);
            (previous.as_ref() != Some(&current)).then(|| {
                let list = crate::applist::scan(&root);
                (current, list)
            })
        })
        .await;
        if let Ok(Some((current, list))) = read {
            stamp = Some(current);
            if apps.send(list).is_err() {
                return;
            }
        }
    }
}

/// Sends the opacity of `rect` of a window's content after its color, when the window has
/// transparency: graphics pipeline surfaces of RemoteApp windows take alpha only from the Alpha
/// codec ([MS-RDPEGFX] 3.3.5.1), and are opaque otherwise, which shows transparent client-side
/// shadows as black.
///
/// `pixels` is the window's content, `width` pixels wide; `alpha_sent` says whether its surface has
/// alpha already, so that a region becoming opaque reaches it too. A rectangle the link has no room
/// for yet goes to `pending`.
#[expect(clippy::too_many_arguments, reason = "the window's surface state, borrowed apart")]
fn send_alpha(
    server: &mut ironrdp_egfx::server::GraphicsPipelineServer,
    surface_id: u16,
    pixels: &[u8],
    width: u32,
    rect: Rect,
    alpha_sent: &mut bool,
    pending: &mut Vec<Rect>,
    timestamp: u32,
) {
    let alpha: Vec<u8> = crop(pixels, width, rect).into_iter().skip(3).step_by(4).collect();
    if !*alpha_sent && alpha.iter().all(|&value| value == 0xFF) {
        return;
    }
    let region = ExclusiveRectangle {
        left: clamp_u16(rect.x),
        top: clamp_u16(rect.y),
        right: clamp_u16(rect.x + rect.width),
        bottom: clamp_u16(rect.y + rect.height),
    };
    match server.try_send_alpha_region(surface_id, &alpha, region, timestamp) {
        Ok(_) => *alpha_sent = true,
        Err(FrameSubmissionError::Backpressured { .. }) => {
            pending.push(rect);
            if pending.len() > MAX_PENDING_RECTS {
                *pending = Rect::bounds(pending).into_iter().collect();
            }
        }
        Err(error) => debug!(?error, ?rect, "Could not send a window's alpha"),
    }
}

/// Makes every pixel of a `width`-wide B, G, R, A image outside `frame` fully transparent.
fn clear_outside(pixels: &mut [u8], width: u32, frame: Rect) {
    let stride = width as usize * 4;
    let (left, right) = (frame.x as usize * 4, (frame.x + frame.width) as usize * 4);
    let (top, bottom) = (frame.y as usize, (frame.y + frame.height) as usize);
    for (row, line) in pixels.chunks_mut(stride).enumerate() {
        if row < top || row >= bottom {
            line.fill(0);
        } else {
            let len = line.len();
            line[..left.min(len)].fill(0);
            line[right.min(len)..].fill(0);
        }
    }
}

/// Whether any pixel of `rect` of `pixels`, `width` pixels wide, is not opaque.
fn has_transparency(pixels: &[u8], width: u32, rect: Rect) -> bool {
    let stride = width as usize * 4;
    (rect.y..rect.y + rect.height).any(|row| {
        let start = row as usize * stride + rect.x as usize * 4;
        pixels[start..start + rect.width as usize * 4]
            .iter()
            .skip(3)
            .step_by(4)
            .any(|&alpha| alpha != 0xFF)
    })
}

fn crop(pixels: &[u8], width: u32, rect: Rect) -> Vec<u8> {
    let stride = width as usize * 4;
    let row_bytes = rect.width as usize * 4;
    let mut bytes = Vec::with_capacity(row_bytes * rect.height as usize);
    for row in rect.y..rect.y + rect.height {
        let start = row as usize * stride + rect.x as usize * 4;
        bytes.extend_from_slice(&pixels[start..start + row_bytes]);
    }
    bytes
}

/// The Desktop Information orders WSLg's compositor sends once RemoteApp starts: the desktop is
/// monitored, and only the marker window is in the z-order.
fn desktop_activation_orders() -> Vec<WindowingOrder> {
    vec![
        WindowingOrder::Desktop(DesktopOrder::ActivelyMonitored(MonitoredDesktop {
            hooked: true,
            arc_began: true,
            ..MonitoredDesktop::default()
        })),
        WindowingOrder::Desktop(DesktopOrder::ActivelyMonitored(MonitoredDesktop {
            active_window_id: Some(DESKTOP_WINDOW_ID),
            z_order: Some(vec![MARKER_WINDOW_ID]),
            ..MonitoredDesktop::default()
        })),
        WindowingOrder::Desktop(DesktopOrder::ActivelyMonitored(MonitoredDesktop {
            arc_completed: true,
            ..MonitoredDesktop::default()
        })),
    ]
}

fn window_rect(window: &Window) -> ExclusiveRectangle {
    let clamp = |value: i64| u16::try_from(value.max(0)).unwrap_or(u16::MAX);
    let (x, y) = window.offset();
    let (width, height) = window.size();
    ExclusiveRectangle {
        left: clamp(i64::from(x)),
        top: clamp(i64::from(y)),
        right: clamp(i64::from(x) + i64::from(width)),
        bottom: clamp(i64::from(y) + i64::from(height)),
    }
}

fn geometry_state(window: &Window) -> WindowState {
    let (x, y) = window.offset();
    let (width, height) = window.size();
    let band = window.band;
    let margins = band != Extents::default();
    WindowState {
        client_offset: Some(WindowPoint { x: 0, y: 0 }),
        client_area_size: Some(WindowSize { width, height }),
        window_offset: Some(WindowPoint { x, y }),
        client_delta: Some(WindowPoint { x: 0, y: 0 }),
        window_size: Some(WindowSize { width, height }),
        window_rects: Some(vec![window_rect(window)]),
        visible_offset: Some(WindowPoint { x: 0, y: 0 }),
        visibility_rects: Some(vec![window_rect(window)]),
        resize_margin_x: margins.then_some(ResizeMargins {
            start: band.left,
            end: band.right,
        }),
        resize_margin_y: margins.then_some(ResizeMargins {
            start: band.top,
            end: band.bottom,
        }),
        ..WindowState::default()
    }
}

/// Whether the client's window leaves out the app's shadows: like WSLg's Weston, when it resizes
/// from `margins` instead, and while maximized or fullscreen.
fn strips_shadows(margins: bool, show: WindowShow) -> bool {
    margins || matches!(show, WindowShow::Maximized | WindowShow::Fullscreen)
}

/// `size` less `by`, which may be negative, and at least zero.
fn shrink(size: u32, by: i32) -> u32 {
    u32::try_from(i64::from(size) - i64::from(by)).unwrap_or(0)
}

/// The height of the title bars the compositor draws, in client pixels.
fn title_bar_height(scale: f64) -> i32 {
    i32::try_from(crate::decoration::height(scale)).unwrap_or(0)
}

impl Window {
    /// How far the client's window reaches above the app's content: the title bar's height.
    fn title_offset(&self) -> i32 {
        if self.decorated && self.show != WindowShow::Fullscreen {
            title_bar_height(self.scale)
        } else {
            0
        }
    }

    /// How far the client's window reaches left of and above the app's surface: negative when
    /// it leaves out shadows there.
    /// Where the window the client is told about is, without the resize margins.
    fn offset(&self) -> (i32, i32) {
        let to_i32 = |value: u32| i32::try_from(value).unwrap_or(i32::MAX);
        (self.x + to_i32(self.band.left), self.y + to_i32(self.band.top))
    }

    /// The size of the window the client is told about, without the resize margins.
    fn size(&self) -> (u32, u32) {
        (
            self.width.saturating_sub(self.band.left + self.band.right),
            self.height.saturating_sub(self.band.top + self.band.bottom),
        )
    }

    fn origin_offset(&self) -> (i32, i32) {
        let to_i32 = |value: u32| i32::try_from(value).unwrap_or(i32::MAX);
        (
            to_i32(self.extents.left) - to_i32(self.shadow.left),
            to_i32(self.extents.top) - to_i32(self.shadow.top) + self.title_offset(),
        )
    }

    /// How much wider and taller the client's window is than the app's surface: negative when it
    /// leaves out shadows.
    fn frame_growth(&self) -> (i32, i32) {
        let to_i32 = |value: u32| i32::try_from(value).unwrap_or(i32::MAX);
        (
            to_i32(self.extents.left + self.extents.right) - to_i32(self.shadow.left + self.shadow.right),
            to_i32(self.extents.top + self.extents.bottom) - to_i32(self.shadow.top + self.shadow.bottom)
                + self.title_offset(),
        )
    }

    /// Places the client's window around the app's surface.
    fn reframe(&mut self) {
        let (left, top) = self.origin_offset();
        let (x, y) = (self.root.0 - left, self.root.1 - top);
        if (x, y) != (self.x, self.y) {
            self.x = x;
            self.y = y;
            self.moved = true;
        }
    }
}

/// Draws a decorated window's title bar again over its last content, as its title, activation or
/// show state changed.
fn recompose(window: &mut Window) {
    let Some((width, height, content)) = &window.content else {
        return;
    };
    let offset = window.title_offset().unsigned_abs();
    let pixels = if offset > 0 {
        let bar = crate::decoration::render(
            *width,
            &window.title,
            window.active,
            window.show == WindowShow::Maximized,
            window.scale,
        );
        crate::decoration::compose(&bar, content)
    } else {
        content.clone()
    };
    window.width = *width;
    window.height = height + offset;
    window.pixels = Some(pixels);
    window.dirty = true;
    window.damage = None;
}

fn show_state(show: WindowShow) -> ShowState {
    match show {
        // The client shows a fullscreen window as a normal one without a frame.
        WindowShow::Normal | WindowShow::Fullscreen => ShowState::Show,
        WindowShow::Minimized => ShowState::Minimized,
        WindowShow::Maximized => ShowState::Maximized,
    }
}

/// The style of a window: pop-ups have no frame, and fullscreen windows lose theirs.
fn window_style(window: &Window) -> WindowStyle {
    let (style, extended_style) = if window.popup {
        (POPUP_WINDOW_STYLE, POPUP_EXTENDED_STYLE)
    } else if window.show == WindowShow::Fullscreen {
        (FULLSCREEN_WINDOW_STYLE, WINDOW_EXTENDED_STYLE)
    } else {
        (NORMAL_WINDOW_STYLE, WINDOW_EXTENDED_STYLE)
    };
    WindowStyle { style, extended_style }
}

/// Whether windows go through the graphics pipeline (copy mode) rather than graphics redirection.
static COPY_MODE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// The title the client shows: like WSLg's Weston, a window's title names its distro unless
/// `WESTON_RDP_APPEND_DISTRONAME_TITLE` is false, and warns of copy mode unless
/// `WESTON_RDP_COPY_WARNING_TITLE` is false (on by default except on ARM, as in Weston).
fn client_title(window: &Window) -> String {
    static WARN: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    let title = distro_title(window);
    let warn = *WARN.get_or_init(|| {
        let default = !cfg!(any(target_arch = "arm", target_arch = "aarch64"));
        crate::settings::bool_setting("WESTON_RDP_COPY_WARNING_TITLE", default)
    });
    if warn && !window.popup && COPY_MODE.load(std::sync::atomic::Ordering::Relaxed) {
        format!("[WARN:COPY MODE] {title}")
    } else {
        title
    }
}

fn distro_title(window: &Window) -> String {
    static DISTRO: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    let distro = DISTRO.get_or_init(|| {
        let enabled = std::env::var("WESTON_RDP_APPEND_DISTRONAME_TITLE")
            .map(|value| !matches!(value.to_ascii_lowercase().as_str(), "false" | "0" | "no" | "off"))
            .unwrap_or(true);
        enabled
            .then(|| {
                std::env::var("WSL2_DISTRO_NAME")
                    .or_else(|_| std::env::var("WSL_DISTRO_NAME"))
                    .ok()
            })
            .flatten()
            .filter(|name| !name.is_empty())
    });
    match distro {
        Some(distro) if !window.popup && !window.title.is_empty() => format!("{} ({distro})", window.title),
        _ => window.title.clone(),
    }
}

/// A new window, with the fields WSLg's compositor sends for one. A pop-up is owned by its parent,
/// which keeps it above the parent and off the taskbar.
fn new_window_order(id: u32, window: &Window) -> WindowingOrder {
    let owner = window.parent.unwrap_or(DESKTOP_WINDOW_ID);
    WindowingOrder::Window(WindowOrder {
        window_id: id,
        is_new: true,
        body: WindowOrderBody::State(Box::new(WindowState {
            owner_window_id: Some(owner),
            style: Some(window_style(window)),
            show_state: Some(show_state(window.show)),
            title: Some(client_title(window)),
            taskbar_button: (!window.popup).then_some(0),
            ..geometry_state(window)
        })),
    })
}

/// The window's small and big icons, both from the app's 32x32 icon bitmap (bottom-up B, G, R, A
/// rows, then the AND mask), which the client scales.
fn icon_orders(id: u32, icon: &[u8]) -> Vec<WindowingOrder> {
    const SIZE: u16 = 32;
    let color_bytes = usize::from(SIZE) * usize::from(SIZE) * 4;
    if icon.len() <= color_bytes {
        return Vec::new();
    }
    let (color, mask) = icon.split_at(color_bytes);
    [false, true]
        .into_iter()
        .map(|big| {
            WindowingOrder::Window(WindowOrder {
                window_id: id,
                is_new: false,
                body: WindowOrderBody::Icon(WindowIcon {
                    big,
                    overlay: false,
                    icon: IconSource::Icon(IconInfo {
                        // Not cached: each window sends its icons once.
                        cache_entry: 0xFFFF,
                        cache_id: 0xFF,
                        bpp: 32,
                        width: SIZE,
                        height: SIZE,
                        bits_mask: mask.to_vec(),
                        color_table: Vec::new(),
                        bits_color: color.to_vec(),
                    }),
                }),
            })
        })
        .collect()
}

fn owner_order(id: u32, owner: Option<u32>) -> WindowingOrder {
    WindowingOrder::Window(WindowOrder {
        window_id: id,
        is_new: false,
        body: WindowOrderBody::State(Box::new(WindowState {
            owner_window_id: Some(owner.unwrap_or(DESKTOP_WINDOW_ID)),
            ..WindowState::default()
        })),
    })
}

/// The window's show state, with its style, which fullscreen changes.
fn show_order(id: u32, window: &Window) -> WindowingOrder {
    WindowingOrder::Window(WindowOrder {
        window_id: id,
        is_new: false,
        body: WindowOrderBody::State(Box::new(WindowState {
            style: Some(window_style(window)),
            show_state: Some(show_state(window.show)),
            ..WindowState::default()
        })),
    })
}

fn geometry_order(id: u32, window: &Window) -> WindowingOrder {
    WindowingOrder::Window(WindowOrder {
        window_id: id,
        is_new: false,
        body: WindowOrderBody::State(Box::new(geometry_state(window))),
    })
}

fn title_order(id: u32, window: &Window) -> WindowingOrder {
    WindowingOrder::Window(WindowOrder {
        window_id: id,
        is_new: false,
        body: WindowOrderBody::State(Box::new(WindowState {
            title: Some(client_title(window)),
            ..WindowState::default()
        })),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    // The desktop shows one monitor: the primary one, wherever it is in the layout, or else the
    // first; sizes outside 200 to 8192 (MS-RDPEDISP 2.2.2.2.1) are clamped.
    #[test]
    fn layout_size_takes_the_primary_monitor() {
        let size = |monitors: &[(bool, u32, u32)]| layout_size(monitors.iter().copied()).map(|s| (s.width, s.height));
        assert_eq!(size(&[(false, 1280, 720), (true, 1600, 900)]), Some((1600, 900)));
        assert_eq!(size(&[(false, 1280, 720), (false, 1600, 900)]), Some((1280, 720)));
        assert_eq!(size(&[(true, 100, 9000)]), Some((200, 8192)));
        assert_eq!(size(&[]), None);
    }

    #[test]
    fn planar_frames_decode_to_the_window_colors() {
        // A flat window with a stripe, as B, G, R, A: what compresses well.
        let (width, height) = (64u16, 32u16);
        let mut pixels = Vec::new();
        for _ in 0..height {
            for x in 0..width {
                let pixel = if x < 8 {
                    [0x10, 0x20, 0x30, 0xFF]
                } else {
                    [0xFF, 0x80, 0x00, 0x40]
                };
                pixels.extend_from_slice(&pixel);
            }
        }
        let planar = encode_planar(&pixels, width, height).expect("encodes");
        assert!(planar.len() < pixels.len() / 4, "flat content compresses");

        let mut rgb = Vec::new();
        ironrdp_graphics::rdp6::BitmapStreamDecoder::default()
            .decode_bitmap_stream_to_rgb24(&planar, &mut rgb, usize::from(width), usize::from(height))
            .expect("decodes");
        let expected: Vec<u8> = pixels
            .as_chunks::<4>()
            .0
            .iter()
            .flat_map(|p| [p[2], p[1], p[0]])
            .collect();
        assert_eq!(rgb, expected);
    }

    #[test]
    fn crop_copies_the_rows_of_a_rectangle() {
        let pixels: Vec<u8> = (0..4 * 3 * 4).map(|value| value as u8).collect();
        let rect = Rect {
            x: 1,
            y: 1,
            width: 2,
            height: 2,
        };
        assert_eq!(
            crop(&pixels, 4, rect),
            [20, 21, 22, 23, 24, 25, 26, 27, 36, 37, 38, 39, 40, 41, 42, 43]
        );
    }

    // Weston's should_strip_window_shadow: shadows are remoted unless the client takes resize
    // margins in their place, or the window is maximized or fullscreen.
    #[test]
    fn shadows_are_left_out_for_margins_or_maximized_and_fullscreen_windows() {
        assert!(!strips_shadows(false, WindowShow::Normal));
        assert!(!strips_shadows(false, WindowShow::Minimized));
        assert!(strips_shadows(false, WindowShow::Maximized));
        assert!(strips_shadows(false, WindowShow::Fullscreen));
        assert!(strips_shadows(true, WindowShow::Normal));
    }

    // MS-RDPERP 1.3.4: resize margins are a transparent region around the window graphics.
    #[test]
    fn clear_outside_leaves_only_the_frame_opaque() {
        let mut pixels = vec![0xff; 4 * 3 * 4];
        let frame = Rect {
            x: 1,
            y: 1,
            width: 2,
            height: 1,
        };
        clear_outside(&mut pixels, 4, frame);
        let opaque: Vec<(usize, usize)> = (0..3)
            .flat_map(|y| (0..4).map(move |x| (x, y)))
            .filter(|&(x, y)| pixels[(y * 4 + x) * 4..][..4] == [0xff; 4])
            .collect();
        assert_eq!(opaque, [(1, 1), (2, 1)]);
        assert!(pixels.chunks(4).filter(|p| *p != [0xff; 4]).all(|p| p == [0; 4]));
    }
}
