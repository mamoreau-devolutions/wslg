//! The Wayland compositor: accepts clients, tracks windows and reads their buffers.
//!
//! Nothing is rendered here. Each committed buffer of a toplevel or pop-up is copied out of shared
//! memory and sent to the RDP side, which presents it in the matching RemoteApp window. Windows are
//! placed here, so that input from the RDP client, which comes in desktop coordinates, reaches the
//! window under it.

use std::cell::Cell;
use std::collections::HashMap;
use std::os::fd::OwnedFd;
use std::sync::Arc;
use std::time::Instant;

use anyhow::Context as _;
use ironrdp_rail::pdu::MoveSizeType;
use smithay::backend::input::{Axis, AxisSource, ButtonState, InputTime, KeyState};
use smithay::input::dnd::{DnDGrab, GrabType, Source};
use smithay::input::keyboard::{FilterResult, Keycode, XkbConfig};
use smithay::input::pointer::{AxisFrame, ButtonEvent, Focus, MotionEvent};
use smithay::input::pointer::{CursorImageStatus, CursorImageSurfaceData};
use smithay::input::{Seat, SeatHandler, SeatState};
use smithay::output::{Mode, Output, PhysicalProperties, Scale, Subpixel};
use smithay::reexports::calloop::channel::{Channel, Event as ChannelEvent};
use smithay::reexports::calloop::generic::Generic;
use smithay::reexports::calloop::timer::{TimeoutAction, Timer};
use smithay::reexports::calloop::{EventLoop, Interest, LoopHandle, Mode as TriggerMode, PostAction};
use smithay::reexports::wayland_protocols::wp::text_input::zv3::server::zwp_text_input_manager_v3::ZwpTextInputManagerV3;
use smithay::reexports::wayland_protocols::xdg::shell::server::xdg_toplevel;
use smithay::reexports::wayland_server::backend::{ClientData, ClientId, DisconnectReason};
use smithay::reexports::wayland_server::protocol::wl_callback::WlCallback;
use smithay::reexports::wayland_server::protocol::wl_shm;
use smithay::reexports::wayland_server::protocol::{wl_buffer, wl_output, wl_seat, wl_surface::WlSurface};
use smithay::reexports::wayland_server::{Client, Display, DisplayHandle, Resource};
use smithay::utils::{Logical, Point, Rectangle, SERIAL_COUNTER, Serial, Size};
use smithay::wayland::buffer::BufferHandler;
use smithay::wayland::compositor::{
    BufferAssignment, CompositorClientState, CompositorHandler, CompositorState, Damage, SubsurfaceCachedState,
    SurfaceAttributes, TraversalAction, get_parent, with_states, with_surface_tree_upward,
};
use smithay::wayland::output::{OutputHandler, OutputManagerState};
use smithay::wayland::pointer_constraints::PointerConstraintsHandler;
use smithay::wayland::selection::data_device::{
    DataDeviceHandler, DataDeviceState, WaylandDndGrabHandler, clear_data_device_selection,
    request_data_device_client_selection, set_data_device_focus, set_data_device_selection,
};
use smithay::wayland::selection::{SelectionHandler, SelectionSource, SelectionTarget};
use smithay::wayland::shell::wlr_layer::{LayerSurface, WlrLayerShellState};
use smithay::wayland::shell::xdg::{
    PopupSurface, PositionerState, SurfaceCachedState, ToplevelSurface, XdgShellHandler, XdgShellState,
    XdgToplevelSurfaceData,
};
use smithay::wayland::shm::{ShmHandler, ShmState, with_buffer_contents};
use smithay::wayland::socket::ListeningSocketSource;
use tokio::sync::mpsc::UnboundedSender;
use tracing::{debug, info, warn};

use smithay::wayland::xwayland_shell::XWaylandShellState;
use smithay::xwayland::{X11Surface, X11Wm, XWaylandClientData};

use self::xwayland::FocusTarget;
use crate::decoration::{TITLE_HEIGHT, TitleHit};
use crate::{ClipboardContent, ClipboardKind, CursorShape, Extents, InputEvent, Rect, WindowEvent, WindowShow};

mod layer;
mod text_input;
mod unicode;
mod xwayland;

/// Text types a selection is offered and read in, best first.
const TEXT_MIME_TYPES: [&str; 5] = [
    "text/plain;charset=utf-8",
    "UTF8_STRING",
    "text/plain",
    "STRING",
    "TEXT",
];
/// Image types a selection is offered and read in, best first.
const IMAGE_MIME_TYPES: [&str; 2] = ["image/png", "image/bmp"];
/// How often frame callbacks fire at most: as a display at the refresh rate would let apps draw.
fn frame_interval() -> std::time::Duration {
    std::time::Duration::from_micros(1_000_000 / u64::from(crate::settings::refresh_rate()))
}

/// The output's refresh rate, in mHz.
fn refresh_millihertz() -> i32 {
    i32::try_from(crate::settings::refresh_rate() * 1000).unwrap_or(60_000)
}
/// Damage rectangles of one commit past which the whole buffer is sent instead.
const MAX_DAMAGE_RECTS: usize = 16;

/// Sends window events to the RDP side with positions in client pixels: the Wayland side works in
/// logical pixels, `scale().client` client pixels each. Content and cursor images are read in
/// client pixels.
struct Events {
    sender: UnboundedSender<WindowEvent>,
    scale: Cell<crate::scale::ClientScale>,
}

impl Events {
    /// Client pixels per logical pixel.
    fn scale(&self) -> f64 {
        self.scale.get().client
    }

    fn send(&self, event: WindowEvent) -> Result<(), tokio::sync::mpsc::error::SendError<WindowEvent>> {
        let scale = self.scale();
        let up = |value: i32| crate::scale::up(value, scale);
        let up_size = |(width, height): (u32, u32)| {
            (
                crate::scale::up_size(width, scale),
                crate::scale::up_size(height, scale),
            )
        };
        let event = match event {
            WindowEvent::Created {
                id,
                title,
                x,
                y,
                parent,
                popup,
                decorated,
            } => WindowEvent::Created {
                id,
                title,
                x: up(x),
                y: up(y),
                parent,
                popup,
                decorated,
            },
            WindowEvent::Moved { id, x, y } => WindowEvent::Moved { id, x: up(x), y: up(y) },
            WindowEvent::TextInput(area) => WindowEvent::TextInput(area.map(|area| {
                let (width, height) = up_size((area.width, area.height));
                crate::TextInputArea {
                    x: up(area.x),
                    y: up(area.y),
                    width,
                    height,
                    ..area
                }
            })),
            WindowEvent::MoveSizeStart {
                id,
                kind,
                x,
                y,
                min_size,
                max_size,
            } => WindowEvent::MoveSizeStart {
                id,
                kind,
                x: up(x),
                y: up(y),
                min_size: up_size(min_size),
                max_size: up_size(max_size),
            },
            other => other,
        };
        self.sender.send(event)
    }
}

/// A move or resize the compositor performs itself, on a desktop, until the button is released.
/// With RemoteApp the client's window manager does it.
struct LocalDrag {
    surface: WlSurface,
    kind: MoveSizeType,
    /// Where the pointer was when the drag started.
    start: Point<f64, Logical>,
    /// The window surface's position and size when the drag started.
    x: i32,
    y: i32,
    width: i32,
    height: i32,
    /// The surface's smallest and largest sizes; zero is unconstrained.
    min_size: (u32, u32),
    max_size: (u32, u32),
}

impl LocalDrag {
    /// Where the window surface goes, and its size, with the pointer at `location`.
    fn rect_at(&self, location: Point<f64, Logical>) -> (i32, i32, u32, u32) {
        #[expect(clippy::cast_possible_truncation, reason = "a distance on the desktop")]
        let delta = (
            (location.x - self.start.x).round() as i32,
            (location.y - self.start.y).round() as i32,
        );
        drag_rect(
            self.kind,
            (self.x, self.y, self.width, self.height),
            delta,
            self.min_size,
            self.max_size,
        )
    }
}

/// Where a window at `start` (x, y, width, height) goes, and its size, when a move or resize of
/// `kind` has the pointer `delta` from where it started. Sizes stay within `min_size` and
/// `max_size`, where zero is unconstrained, and resizing from the left or top keeps the opposite
/// edge in place.
fn drag_rect(
    kind: MoveSizeType,
    start: (i32, i32, i32, i32),
    delta: (i32, i32),
    min_size: (u32, u32),
    max_size: (u32, u32),
) -> (i32, i32, u32, u32) {
    let (x, y, width, height) = start;
    let (dx, dy) = delta;
    if kind == MoveSizeType::Move {
        let to_u32 = |value: i32| u32::try_from(value).unwrap_or(1);
        return (x + dx, y + dy, to_u32(width), to_u32(height));
    }
    let (left, right, top, bottom) = match kind {
        MoveSizeType::Left => (true, false, false, false),
        MoveSizeType::Right => (false, true, false, false),
        MoveSizeType::Top => (false, false, true, false),
        MoveSizeType::Bottom => (false, false, false, true),
        MoveSizeType::TopLeft => (true, false, true, false),
        MoveSizeType::TopRight => (false, true, true, false),
        MoveSizeType::BottomLeft => (true, false, false, true),
        MoveSizeType::BottomRight => (false, true, false, true),
        _ => (false, false, false, false),
    };
    let constrain = |size: i32, min: u32, max: u32| {
        let size = u32::try_from(size).unwrap_or(0).max(min.max(1));
        if max > 0 { size.min(max) } else { size }
    };
    // Dragging the far edge grows the window by the pointer's travel; the near edge shrinks it.
    let travel = |far: bool, near: bool, delta: i32| match (far, near) {
        (true, _) => delta,
        (_, true) => -delta,
        _ => 0,
    };
    let new_width = width + travel(right, left, dx);
    let new_height = height + travel(bottom, top, dy);
    let new_width = constrain(new_width, min_size.0, max_size.0);
    let new_height = constrain(new_height, min_size.1, max_size.1);
    let to_i32 = |value: u32| i32::try_from(value).unwrap_or(i32::MAX);
    let new_x = if left { x + width - to_i32(new_width) } else { x };
    let new_y = if top { y + height - to_i32(new_height) } else { y };
    (new_x, new_y, new_width, new_height)
}

/// The pointer's shape over the parts of windows the compositor draws, instead of the app's.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FrameCursor {
    /// Over a title bar.
    Arrow,
    /// Over an edge that resizes the window this way.
    Resize(MoveSizeType),
}

struct State {
    start_time: Instant,
    display_handle: DisplayHandle,
    compositor_state: CompositorState,
    xdg_shell_state: XdgShellState,
    layer_shell_state: WlrLayerShellState,
    shm_state: ShmState,
    data_device_state: DataDeviceState,
    /// The text type of the selection a Linux app set, if it offers text.
    selection_mime: Option<String>,
    /// The image type of the selection a Linux app set, if it offers an image.
    selection_image_mime: Option<String>,
    /// Whether the selection is an X11 app's, which Xwayland serves.
    x11_selection: bool,
    _output_manager_state: OutputManagerState,
    seat_state: SeatState<State>,
    seat: Seat<State>,
    windows: HashMap<WlSurface, Window>,
    /// Windows from the bottom up; the last one is on top. A toplevel's pop-ups stay above it.
    stack: Vec<WlSurface>,
    pointer_location: Point<f64, Logical>,
    /// Where maximized windows go and pop-ups are kept: the client's desktop minus its taskbar, or
    /// on a desktop, the desktop minus the panels' exclusive zones.
    work_area: Rectangle<i32, Logical>,
    /// The client's work area in logical pixels, which is the work area with RemoteApp.
    client_area: Rectangle<i32, Logical>,
    /// The client's desktop, which the output matches and fullscreen windows cover.
    desktop: Rectangle<i32, Logical>,
    /// The client's monitors when it has several, in client pixels.
    client_monitors: Vec<crate::ClientMonitor>,
    /// Whether the left button is down, which a drag out of a maximized window needs.
    left_button_down: bool,
    /// The client's desktop size and work area, in client pixels.
    client_desktop: (u32, u32),
    client_work_area: (i32, i32, u32, u32),
    output: Output,
    /// The keyboard type and subtype from the client's Client Core Data.
    keyboard_kind: (u32, u32),
    /// Characters typed as Unicode, and the keys they went out as.
    unicode: unicode::UnicodeKeys,
    /// Apps' text inputs, which report where they take text.
    text_inputs: text_input::TextInputs,
    /// The text input area last sent.
    sent_text_input: Option<crate::TextInputArea>,
    /// Alt+F4 closed a window, so the F4 release goes nowhere.
    swallow_f4_release: bool,
    /// The last press on a title bar's caption, for double clicks.
    last_caption_press: Option<(WlSurface, Instant)>,
    /// The toplevel whose pop-ups hold a grab: a click anywhere else dismisses them.
    grab_root: Option<WlSurface>,
    /// A button press dismissed pop-ups, so its release goes nowhere.
    swallow_release: bool,
    /// The window being moved or resized interactively, until the button is released.
    move_size: Option<WlSurface>,
    xwayland_shell_state: XWaylandShellState,
    /// The X11 window manager, once Xwayland is ready.
    xwm: Option<X11Wm>,
    /// Mapped X11 windows whose surface Xwayland has not associated yet.
    x11_unassociated: Vec<X11Surface>,
    /// The X11 window that is active, which X11 pop-ups belong to.
    active_x11: Option<X11Surface>,
    /// The xdg toplevel told it is the active window.
    activated: Option<WlSurface>,
    /// The surface the pointer shows, while an app sets one.
    cursor_surface: Option<WlSurface>,
    /// Whether the app last hid the pointer, rather than showing a surface or its default.
    app_cursor_hidden: bool,
    /// The compositor's own pointer shape, while the pointer is over a title bar or a resizing
    /// edge.
    frame_cursor: Option<FrameCursor>,
    /// Resize cursors from the cursor theme, by name and scale, once loaded.
    resize_cursors: HashMap<(&'static str, u32), Option<crate::xcursor::Cursor>>,
    /// The icon of a drag in progress, which the pointer shows, and where it is from the pointer.
    dnd_icon: Option<WlSurface>,
    dnd_icon_offset: Point<i32, Logical>,
    /// The latest small image of surfaces that are not windows, which may be cursors.
    surface_pixels: HashMap<WlSurface, (u32, u32, Vec<u8>)>,
    /// The latest content of windows' subsurfaces, which shows over their window's.
    subsurface_pixels: HashMap<WlSurface, (u32, u32, Vec<u8>)>,
    /// The window surface each subsurface with content shows in.
    subsurface_roots: HashMap<WlSurface, WlSurface>,
    next_window_id: u32,
    events: Events,
    loop_handle: LoopHandle<'static, State>,
    /// Frame callbacks waiting for the next frame, which a timer fires.
    frame_callbacks: Vec<WlCallback>,
    frame_timer: bool,
    last_frame: Instant,
    /// The window IDs of the last stacking order sent, from the bottom up.
    sent_stack: Vec<u32>,
    /// Whether the client connected for a desktop rather than RemoteApp windows.
    desktop_mode: bool,
    /// The move or resize the compositor performs itself, on a desktop.
    local_drag: Option<LocalDrag>,
    /// Where the left button was last pressed: a drag starts from there, as apps ask to move only
    /// once the pointer has gone past their drag threshold.
    left_press_location: Point<f64, Logical>,
}

#[expect(clippy::large_enum_variant, reason = "one per window, so the size does not matter")]
enum Role {
    Toplevel(ToplevelSurface),
    Popup {
        popup: PopupSurface,
        parent: WlSurface,
    },
    /// An X11 window; `popup` for override-redirect windows such as menus and tooltips.
    X11 {
        surface: X11Surface,
        popup: bool,
    },
    /// A layer-shell surface: a panel, wallpaper, launcher or notification.
    Layer(LayerSurface),
}

struct Window {
    id: u32,
    role: Role,
    title: String,
    /// Desktop position of the surface's top-left corner.
    x: i32,
    y: i32,
    /// Size of the latest buffer.
    width: u32,
    height: u32,
    show: WindowShow,
    /// Position and window geometry size to return to when a maximized window is restored.
    restore: Option<(i32, i32, Size<i32, Logical>)>,
    /// The window a dialog belongs to.
    transient_for: Option<WlSurface>,
    /// Whether the window has shown content, and so has been placed.
    placed: bool,
    /// The app the window belongs to: its Wayland app ID or X11 class.
    app_id: String,
    /// The window surface's own latest content, without subsurfaces, while it has some.
    pixels: Option<(u32, u32, Vec<u8>)>,
    /// Whether the last content sent showed subsurfaces.
    composited: bool,
    /// Whether the compositor draws a title bar above the window (an X11 window that leaves its
    /// decorations to the window manager).
    decorated: bool,
    /// The area a maximized or fullscreen window fills: on the monitor it was on.
    show_area: Option<Rectangle<i32, Logical>>,
    /// The window was dragged out of being maximized, and moves with the pointer once its app has
    /// drawn it at its normal size.
    pending_move: bool,
}

impl Window {
    /// The height of the title bar above the window's surface, if it shows one.
    fn title_height(&self) -> i32 {
        if self.decorated && self.show != WindowShow::Fullscreen {
            to_i32(TITLE_HEIGHT)
        } else {
            0
        }
    }
}

impl Window {
    fn toplevel(&self) -> Option<&ToplevelSurface> {
        match &self.role {
            Role::Toplevel(toplevel) => Some(toplevel),
            Role::Popup { .. } | Role::X11 { .. } | Role::Layer(_) => None,
        }
    }
}

#[derive(Default)]
struct ClientState {
    compositor_state: CompositorClientState,
}

impl ClientData for ClientState {
    fn initialized(&self, _client_id: ClientId) {}
    fn disconnected(&self, _client_id: ClientId, _reason: DisconnectReason) {}
}

/// Runs the compositor until the event loop stops.
pub(crate) fn run(
    socket_name: &str,
    xwayland_display: Option<u32>,
    events: UnboundedSender<WindowEvent>,
    input: Channel<InputEvent>,
    on_ready: impl FnOnce(),
) -> anyhow::Result<()> {
    let mut event_loop: EventLoop<State> = EventLoop::try_new().context("create the event loop")?;
    let display: Display<State> = Display::new().context("create the Wayland display")?;
    let display_handle = display.handle();

    let compositor_state = CompositorState::new::<State>(&display_handle);
    let xdg_shell_state = XdgShellState::new::<State>(&display_handle);
    let layer_shell_state = WlrLayerShellState::new::<State>(&display_handle);
    let shm_state = ShmState::new::<State>(&display_handle, vec![]);
    let data_device_state = DataDeviceState::new::<State>(&display_handle);
    let xwayland_shell_state = XWaylandShellState::new::<State>(&display_handle);
    let output_manager_state = OutputManagerState::new_with_xdg_output::<State>(&display_handle);
    let mut seat_state = SeatState::new();
    let mut seat = seat_state.new_wl_seat(&display_handle, "seat0");
    // Clients repeat held keys themselves (the seat drops the client's own repeated presses), at
    // WSLg's Weston rate: 40 per second after 400 ms.
    seat.add_keyboard(Default::default(), 400, 40)
        .context("add the keyboard")?;
    seat.add_pointer();

    // Clients size their windows from the output, so offer one the size of a common desktop.
    let output = Output::new(
        "rdp-0".to_owned(),
        PhysicalProperties {
            size: (0, 0).into(),
            subpixel: Subpixel::Unknown,
            make: "WSLg".to_owned(),
            model: "RDP".to_owned(),
            serial_number: String::new(),
        },
    );
    let mode = Mode {
        size: (1920, 1080).into(),
        refresh: refresh_millihertz(),
    };
    output.change_current_state(Some(mode), None, None, Some((0, 0).into()));
    output.set_preferred(mode);
    let _output_global = output.create_global::<State>(&display_handle);
    display_handle.create_global::<State, ZwpTextInputManagerV3, _>(
        text_input::MANAGER_VERSION,
        text_input::TextInputManagerGlobal,
    );

    let socket = ListeningSocketSource::with_name(socket_name).context("bind the Wayland socket")?;
    info!(socket = socket_name, "Listening for Wayland clients");
    let handle = event_loop.handle();
    handle
        .insert_source(socket, |stream, _, state| {
            if let Err(error) = state
                .display_handle
                .insert_client(stream, Arc::new(ClientState::default()))
            {
                warn!(%error, "Could not add a Wayland client");
            }
        })
        .map_err(|error| anyhow::anyhow!("watch the Wayland socket: {error}"))?;
    handle
        .insert_source(
            Generic::new(display, Interest::READ, TriggerMode::Level),
            |_, display, state| {
                // SAFETY: the display stays in this source for as long as the event loop runs.
                unsafe { display.get_mut().dispatch_clients(state)? };
                Ok(PostAction::Continue)
            },
        )
        .map_err(|error| anyhow::anyhow!("watch the Wayland display: {error}"))?;
    handle
        .insert_source(input, |event, _, state| {
            if let ChannelEvent::Msg(event) = event {
                state.on_input(event);
            }
        })
        .map_err(|error| anyhow::anyhow!("watch RDP input: {error}"))?;

    let mut state = State {
        start_time: Instant::now(),
        display_handle,
        compositor_state,
        xdg_shell_state,
        layer_shell_state,
        shm_state,
        data_device_state,
        selection_mime: None,
        selection_image_mime: None,
        x11_selection: false,
        _output_manager_state: output_manager_state,
        seat_state,
        seat,
        windows: HashMap::new(),
        stack: Vec::new(),
        pointer_location: (0.0, 0.0).into(),
        work_area: Rectangle::new((0, 0).into(), (1920, 1080).into()),
        client_area: Rectangle::new((0, 0).into(), (1920, 1080).into()),
        desktop: Rectangle::new((0, 0).into(), (1920, 1080).into()),
        client_monitors: Vec::new(),
        left_button_down: false,
        client_desktop: (1920, 1080),
        client_work_area: (0, 0, 1920, 1080),
        output: output.clone(),
        keyboard_kind: (KEYBOARD_TYPE_IBM_ENHANCED, 0),
        unicode: unicode::UnicodeKeys::default(),
        text_inputs: text_input::TextInputs::default(),
        sent_text_input: None,
        swallow_f4_release: false,
        last_caption_press: None,
        grab_root: None,
        swallow_release: false,
        move_size: None,
        xwayland_shell_state,
        xwm: None,
        x11_unassociated: Vec::new(),
        active_x11: None,
        activated: None,
        cursor_surface: None,
        app_cursor_hidden: false,
        frame_cursor: None,
        resize_cursors: HashMap::new(),
        dnd_icon: None,
        dnd_icon_offset: (0, 0).into(),
        surface_pixels: HashMap::new(),
        subsurface_pixels: HashMap::new(),
        subsurface_roots: HashMap::new(),
        next_window_id: 1,
        events: Events {
            sender: events,
            scale: Cell::new(crate::scale::ClientScale::default()),
        },
        loop_handle: handle.clone(),
        frame_callbacks: Vec::new(),
        frame_timer: false,
        last_frame: Instant::now(),
        sent_stack: Vec::new(),
        desktop_mode: false,
        local_drag: None,
        left_press_location: (0.0, 0.0).into(),
    };

    if let Some(display) = xwayland_display {
        xwayland::start(&state, &handle, display)?;
    }

    on_ready();
    event_loop
        .run(None, &mut state, |state| {
            state.send_stack();
            let _ = state.display_handle.flush_clients();
        })
        .context("run the event loop")
}

impl State {
    /// Tells the RDP side how windows stack, when that changed.
    fn send_stack(&mut self) {
        self.restack();
        let ids: Vec<u32> = self
            .stack
            .iter()
            .filter_map(|surface| self.windows.get(surface).map(|window| window.id))
            .collect();
        if ids != self.sent_stack {
            self.sent_stack.clone_from(&ids);
            let _ = self.events.send(WindowEvent::Stack { ids });
        }
    }

    fn on_input(&mut self, event: InputEvent) {
        let serial = SERIAL_COUNTER.next_serial();
        let time = InputTime::now();
        match event {
            InputEvent::Key {
                code,
                extended,
                pressed,
            } => {
                let Some(keyboard) = self.seat.get_keyboard() else {
                    return;
                };
                let Some(evdev) = evdev_key_code(code, extended) else {
                    debug!(code, extended, "Ignoring a key without a Linux key code");
                    return;
                };
                let _ = keyboard;
                self.send_key(evdev, pressed, serial, time);
            }
            InputEvent::Unicode { code, pressed } => {
                if let Some(c) = self.unicode.character(code) {
                    if pressed {
                        self.press_character(c, serial, time);
                    } else {
                        self.release_character(c, serial, time);
                    }
                }
            }
            InputEvent::PointerMove { x, y } => {
                let scale = self.events.scale();
                // The position is from the client desktop's top-left corner, all monitors included
                // ([MS-RDPBCGR] 2.2.8.1.1.3.1.1.3); windows are placed from the primary monitor's,
                // as Weston does.
                let (left, top) = crate::ClientMonitor::desktop_origin(&self.client_monitors);
                let (x, y) = (f64::from(i32::from(x) + left), f64::from(i32::from(y) + top));
                self.pointer_location = (x / scale, y / scale).into();
                if let Some(drag) = &self.local_drag {
                    // The window follows the pointer; apps see no motion meanwhile.
                    let (x, y, width, height) = drag.rect_at(self.pointer_location);
                    let surface = drag.surface.clone();
                    self.place(&surface, x, y, width, height);
                    return;
                }
                // Over a title bar or a resizing edge the pointer leaves the app, and shows what
                // pressing there does.
                let frame = if self.dnd_icon.is_some() {
                    None
                } else if let Some((_, kind)) = self.resize_edge_under(self.pointer_location) {
                    Some(FrameCursor::Resize(kind))
                } else if self.title_bar_under(self.pointer_location).is_some() {
                    Some(FrameCursor::Arrow)
                } else {
                    None
                };
                self.set_frame_cursor(frame);
                let focus = if frame.is_some() {
                    None
                } else {
                    self.surface_under(self.pointer_location)
                };
                let Some(pointer) = self.seat.get_pointer() else {
                    return;
                };
                let location = self.pointer_location;
                pointer.motion(self, focus, &MotionEvent { location, serial, time });
                pointer.frame(self);
            }
            InputEvent::Button { button, pressed } => {
                if button == BTN_LEFT {
                    self.left_button_down = pressed;
                    if pressed {
                        self.left_press_location = self.pointer_location;
                    }
                }
                if pressed
                    && button == BTN_LEFT
                    && let Some((surface, kind)) = self.resize_edge_under(self.pointer_location)
                {
                    self.focus(&surface, serial);
                    self.start_move_size(&surface, kind);
                    return;
                }
                if pressed
                    && button == BTN_LEFT
                    && let Some((surface, hit)) = self.title_bar_under(self.pointer_location)
                {
                    self.on_title_bar(&surface, hit, serial);
                    return;
                }
                if pressed {
                    let under = self
                        .surface_under(self.pointer_location)
                        .map(|(surface, _)| subsurface_root(&surface).unwrap_or(surface));
                    if self.grab_root.is_some() && under.as_ref().is_none_or(|surface| !self.in_grab(surface)) {
                        // A click outside the pop-ups that hold the grab dismisses them, and does
                        // nothing else.
                        self.dismiss_popups();
                        self.swallow_release = true;
                        return;
                    }
                    if let Some(surface) = under {
                        self.focus(&surface, serial);
                    }
                } else {
                    if button == BTN_LEFT && self.local_drag.take().is_some() {
                        // The app gets the release, as after the client's own moves.
                        self.move_size = None;
                    }
                    if std::mem::take(&mut self.swallow_release) {
                        return;
                    }
                    if let Some(surface) = self.move_size.take()
                        && let Some(window) = self.windows.get(&surface)
                    {
                        let _ = self.events.send(WindowEvent::MoveSizeReleased { id: window.id });
                    }
                }
                let Some(pointer) = self.seat.get_pointer() else {
                    return;
                };
                let state = if pressed {
                    ButtonState::Pressed
                } else {
                    ButtonState::Released
                };
                pointer.button(
                    self,
                    &ButtonEvent {
                        serial,
                        time,
                        button,
                        state,
                    },
                );
                pointer.frame(self);
            }
            InputEvent::Wheel { vertical, value } => {
                let Some(pointer) = self.seat.get_pointer() else {
                    return;
                };
                // RDP counts rotation away from the user as positive and Wayland counts scrolling
                // down as positive. A notch is 120, and scrolls about 15 logical pixels.
                let axis = if vertical { Axis::Vertical } else { Axis::Horizontal };
                let steps = if vertical { -i32::from(value) } else { i32::from(value) };
                let frame = AxisFrame::new(time)
                    .source(AxisSource::Wheel)
                    .v120(axis, steps)
                    .value(axis, f64::from(steps) * 15.0 / 120.0);
                pointer.axis(self, frame);
                pointer.frame(self);
            }
            InputEvent::DismissPopups => {
                self.dismiss_popups();
                self.set_activated(None);
                if let Some(window) = self.active_x11.take() {
                    let _ = window.set_activated(false);
                }
            }
            InputEvent::RemoteClipboard { content } => {
                // The compositor now owns the selection and serves it from the RDP client, to
                // Wayland and X11 apps.
                self.selection_mime = None;
                self.selection_image_mime = None;
                self.x11_selection = false;
                let text: &[&str] = if content.text { &TEXT_MIME_TYPES } else { &[] };
                let image: &[&str] = if content.image { &IMAGE_MIME_TYPES } else { &[] };
                let mime_types: Vec<String> = text.iter().chain(image).map(|mime| (*mime).to_owned()).collect();
                if mime_types.is_empty() {
                    clear_data_device_selection(&self.display_handle, &self.seat);
                    self.offer_to_x11(None);
                } else {
                    set_data_device_selection(
                        &self.display_handle,
                        &self.seat,
                        mime_types.clone(),
                        SelectionOwner::Rdp,
                    );
                    self.offer_to_x11(Some(mime_types));
                }
            }
            InputEvent::ReadSelection { fd, image } => {
                // Dropping `fd` without a selection makes the reader see an empty clipboard.
                let mime = if image {
                    self.selection_image_mime.clone()
                } else {
                    self.selection_mime.clone()
                };
                let Some(mime) = mime else {
                    return;
                };
                if self.x11_selection {
                    if let Some(xwm) = self.xwm.as_mut()
                        && let Err(error) = xwm.send_selection(SelectionTarget::Clipboard, mime, fd)
                    {
                        debug!(?error, "Could not read the X11 clipboard");
                    }
                } else if let Err(error) = request_data_device_client_selection(&self.seat, mime, fd) {
                    debug!(?error, "Could not read the Linux clipboard");
                }
            }
            InputEvent::Activate { id } => {
                if let Some(surface) = self.surface_of(id) {
                    if self
                        .grab_root
                        .as_ref()
                        .is_some_and(|root| *root != self.root_of(&surface))
                    {
                        self.dismiss_popups();
                    }
                    self.focus(&surface, serial);
                }
            }
            InputEvent::Close { id } => {
                if let Some(surface) = self.surface_of(id) {
                    self.close(&surface);
                }
            }
            InputEvent::Minimize { id } => {
                if let Some(surface) = self.surface_of(id) {
                    self.set_show(&surface, WindowShow::Minimized);
                }
            }
            InputEvent::Maximize { id } => {
                if let Some(surface) = self.surface_of(id) {
                    self.set_show(&surface, WindowShow::Maximized);
                }
            }
            InputEvent::Restore { id } => {
                if let Some(surface) = self.surface_of(id) {
                    self.set_show(&surface, WindowShow::Normal);
                }
            }
            InputEvent::Place {
                id,
                x,
                y,
                width,
                height,
            } => {
                if let Some(surface) = self.surface_of(id) {
                    let scale = self.events.scale();
                    let (x, y) = (crate::scale::down(x, scale), crate::scale::down(y, scale));
                    let (width, height) = (
                        crate::scale::down_size(width, scale),
                        crate::scale::down_size(height, scale),
                    );
                    self.place(&surface, x, y, width, height);
                }
            }
            InputEvent::Monitors { monitors } => {
                let previous = self.x11_offset();
                self.client_monitors = monitors;
                self.apply_desktop();
                self.shift_x11_windows(previous);
                // With RemoteApp, layer surfaces go on the primary monitor.
                self.arrange_layers();
            }
            InputEvent::Desktop { width, height } => {
                self.client_desktop = (width, height);
                self.apply_desktop();
                if self.desktop_mode {
                    // Maximized windows follow the work area.
                    self.client_work_area = (0, 0, width, height);
                    self.apply_work_area();
                }
            }
            InputEvent::DesktopMode { enabled } => {
                info!(enabled, "Desktop mode");
                self.desktop_mode = enabled;
                self.local_drag = None;
                if enabled {
                    // No taskbar takes part of the desktop: maximized windows fill it, and minimized
                    // ones come back, since nothing could show them again.
                    let (width, height) = self.client_desktop;
                    self.client_work_area = (0, 0, width, height);
                    self.apply_work_area();
                    let minimized: Vec<WlSurface> = self
                        .windows
                        .iter()
                        .filter(|(_, window)| window.show == WindowShow::Minimized)
                        .map(|(surface, _)| surface.clone())
                        .collect();
                    for surface in minimized {
                        self.set_show(&surface, WindowShow::Normal);
                    }
                }
            }
            InputEvent::Scale { scale } => self.set_scale(scale),
            InputEvent::KeyboardLayout { layout, keyboard } => {
                if let Some(kind) = keyboard {
                    self.keyboard_kind = kind;
                }
                self.set_keyboard_layout(layout);
            }
            InputEvent::LockKeys { caps, num } => self.set_lock_keys(caps, num),
            InputEvent::WorkArea { x, y, width, height } => {
                self.client_work_area = (x, y, width, height);
                self.apply_work_area();
            }
        }
    }

    /// The window the compositor frames whose edge is at `location`, unless a window above covers
    /// it, and which way pressing there resizes it: the outer `RESIZE_BORDER` pixels of its title
    /// bar and content, as the client's windows have no frame of their own.
    fn resize_edge_under(&self, location: Point<f64, Logical>) -> Option<(WlSurface, MoveSizeType)> {
        for surface in self.stack.iter().rev() {
            let Some(window) = self.windows.get(surface) else {
                continue;
            };
            if window.show == WindowShow::Minimized {
                continue;
            }
            let left = f64::from(window.x);
            let right = left + f64::from(window.width);
            let top = f64::from(window.y - window.title_height());
            let bottom = f64::from(window.y) + f64::from(window.height);
            if location.x < left || location.x >= right || location.y < top || location.y >= bottom {
                continue;
            }
            let resizable = match &window.role {
                Role::X11 { surface, popup: false } => {
                    !matches!((surface.min_size(), surface.max_size()), (Some(min), Some(max)) if min == max)
                }
                _ => false,
            };
            if !window.decorated || window.show != WindowShow::Normal || !resizable {
                return None;
            }
            let near_left = location.x < left + RESIZE_BORDER;
            let near_right = location.x >= right - RESIZE_BORDER;
            let near_top = location.y < top + RESIZE_BORDER;
            let near_bottom = location.y >= bottom - RESIZE_BORDER;
            let kind = match (near_left, near_right, near_top, near_bottom) {
                (true, _, true, _) => MoveSizeType::TopLeft,
                (_, true, true, _) => MoveSizeType::TopRight,
                (true, _, _, true) => MoveSizeType::BottomLeft,
                (_, true, _, true) => MoveSizeType::BottomRight,
                (true, ..) => MoveSizeType::Left,
                (_, true, ..) => MoveSizeType::Right,
                (_, _, true, _) => MoveSizeType::Top,
                (_, _, _, true) => MoveSizeType::Bottom,
                _ => return None,
            };
            return Some((surface.clone(), kind));
        }
        None
    }

    /// The decorated window whose title bar is at `location`, and what that point of it does,
    /// unless a window above covers it.
    fn title_bar_under(&self, location: Point<f64, Logical>) -> Option<(WlSurface, TitleHit)> {
        for surface in self.stack.iter().rev() {
            let Some(window) = self.windows.get(surface) else {
                continue;
            };
            if window.show == WindowShow::Minimized {
                continue;
            }
            let (left, top) = (f64::from(window.x), f64::from(window.y));
            let right = left + f64::from(window.width);
            if location.x < left || location.x >= right {
                continue;
            }
            let bar_top = top - f64::from(window.title_height());
            if location.y >= top && location.y < top + f64::from(window.height) {
                // The window's own content.
                return None;
            }
            if location.y >= bar_top && location.y < top {
                #[expect(clippy::cast_possible_truncation, reason = "a point on the desktop")]
                let x = (location.x - left) as i32;
                return Some((surface.clone(), crate::decoration::hit(x, window.width)));
            }
        }
        None
    }

    /// A left button press on a title bar: buttons act at once; the caption moves the window, or
    /// maximizes or restores it on a double click.
    fn on_title_bar(&mut self, surface: &WlSurface, hit: TitleHit, serial: Serial) {
        self.focus(surface, serial);
        let maximized = self
            .windows
            .get(surface)
            .is_some_and(|window| window.show == WindowShow::Maximized);
        let toggle = if maximized {
            WindowShow::Normal
        } else {
            WindowShow::Maximized
        };
        match hit {
            TitleHit::Close => {
                self.swallow_release = true;
                self.close(surface);
            }
            TitleHit::Maximize => {
                self.swallow_release = true;
                self.set_show(surface, toggle);
            }
            TitleHit::Minimize => {
                self.swallow_release = true;
                self.set_show(surface, WindowShow::Minimized);
            }
            TitleHit::Caption => {
                let double = self
                    .last_caption_press
                    .take()
                    .is_some_and(|(last, at)| last == *surface && at.elapsed() < DOUBLE_CLICK_TIME);
                if double {
                    self.swallow_release = true;
                    self.set_show(surface, toggle);
                } else {
                    self.last_caption_press = Some((surface.clone(), Instant::now()));
                    self.start_move_size(surface, MoveSizeType::Move);
                }
            }
        }
    }

    /// Asks a window to close, as its close button would.
    fn close(&mut self, surface: &WlSurface) {
        match self.windows.get(surface).map(|window| &window.role) {
            Some(Role::Toplevel(toplevel)) => toplevel.send_close(),
            Some(Role::Popup { popup, .. }) => popup.send_popup_done(),
            Some(Role::X11 { surface, .. }) => {
                let _ = surface.close();
            }
            Some(Role::Layer(layer)) => layer.send_close(),
            None => {}
        }
    }

    /// Changes the output scale: the client's desktop holds fewer or more logical pixels, and
    /// windows keep their logical place and size, so they show larger or smaller.
    fn set_scale(&mut self, scale: crate::scale::ClientScale) {
        let previous = self.events.scale();
        if scale == self.events.scale.get() {
            return;
        }
        info!(output = scale.output, client = scale.client, "Output scale");
        self.events.scale.set(scale);
        let _ = self.events.send(WindowEvent::Scale { scale: scale.client });
        // Content already read is in the previous scale's client pixels.
        let ratio = scale.client / previous;
        let rescale = |(width, height, pixels): &mut (u32, u32, Vec<u8>)| {
            let (to_width, to_height) = (
                crate::scale::up_size(*width, ratio).max(1),
                crate::scale::up_size(*height, ratio).max(1),
            );
            *pixels = crate::scale::resample(pixels, *width, *height, to_width, to_height);
            (*width, *height) = (to_width, to_height);
        };
        self.subsurface_pixels.values_mut().for_each(rescale);
        self.surface_pixels.values_mut().for_each(rescale);
        for window in self.windows.values_mut() {
            if let Some(pixels) = &mut window.pixels {
                rescale(pixels);
            }
        }
        self.apply_work_area();
        self.apply_desktop();
        for window in self.windows.values() {
            let _ = self.events.send(WindowEvent::Moved {
                id: window.id,
                x: window.x,
                y: window.y,
            });
        }
        self.send_cursor();
    }

    /// The client's work area in logical pixels, and the work area from it.
    fn apply_work_area(&mut self) {
        let scale = self.events.scale();
        let (x, y, width, height) = self.client_work_area;
        let (x, y) = (crate::scale::down(x, scale), crate::scale::down(y, scale));
        let (width, height) = (
            to_i32(crate::scale::down_size(width, scale)),
            to_i32(crate::scale::down_size(height, scale)),
        );
        self.client_area = Rectangle::new((x, y).into(), (width, height).into());
        debug!(client_area = ?self.client_area, "Client work area");
        self.arrange_layers();
    }

    /// Fits maximized windows to the work area again, after a desktop was resized or a panel
    /// came or went. They keep the size they go back to when restored.
    fn refit_maximized(&mut self) {
        let maximized: Vec<WlSurface> = self
            .windows
            .iter()
            .filter(|(_, window)| window.show == WindowShow::Maximized)
            .map(|(surface, _)| surface.clone())
            .collect();
        for surface in maximized {
            let Some(window) = self.windows.get_mut(&surface) else {
                continue;
            };
            let restore = window.restore.take();
            window.show = WindowShow::Normal;
            self.set_show(&surface, WindowShow::Maximized);
            if let Some(window) = self.windows.get_mut(&surface) {
                window.restore = restore;
            }
        }
    }

    /// Makes the output the client's desktop, at the output scale, which fullscreen windows
    /// follow. It spans every client monitor, as Xwayland makes its screen from it: an X11 app
    /// outside the screen has its menus pushed onto it, onto another monitor.
    fn apply_desktop(&mut self) {
        let (width, height) = crate::ClientMonitor::desktop_extent(&self.client_monitors)
            .map_or(self.client_desktop, |(width, height)| {
                (width.max(self.client_desktop.0), height.max(self.client_desktop.1))
            });
        let scale = self.events.scale();
        let offset = self.x11_offset();
        let size: Size<i32, Logical> = (
            to_i32(crate::scale::down_size(width, scale)),
            to_i32(crate::scale::down_size(height, scale)),
        )
            .into();
        let output = to_i32(self.events.scale.get().output);
        let output_scale = Scale::Integer(output);
        if size.w <= 0
            || size.h <= 0
            || (self.desktop.size == size && self.output.current_scale().integer_scale() == output)
        {
            return;
        }
        info!(width, height, scale, "Client desktop size");
        self.desktop = Rectangle::new((0, 0).into(), size);
        let mode = Mode {
            size: (to_i32(width), to_i32(height)).into(),
            refresh: refresh_millihertz(),
        };
        self.output
            .change_current_state(Some(mode), None, Some(output_scale), None);
        self.output.set_preferred(mode);

        let fullscreen: Vec<WlSurface> = self
            .windows
            .iter()
            .filter(|(_, window)| window.show == WindowShow::Fullscreen)
            .map(|(surface, _)| surface.clone())
            .collect();
        for surface in fullscreen {
            let (_, desktop) = self.window_areas(&surface);
            let size = desktop.size;
            let Some(window) = self.windows.get_mut(&surface) else {
                continue;
            };
            window.show_area = Some(desktop);
            match &window.role {
                Role::Toplevel(toplevel) => {
                    toplevel.with_pending_state(|state| state.size = Some(size));
                    toplevel.send_pending_configure();
                }
                Role::X11 { surface: x11, .. } => {
                    let x11 = x11.clone();
                    window.x = desktop.loc.x;
                    window.y = desktop.loc.y;
                    let _ = x11.configure(Rectangle::new(desktop.loc + offset, desktop.size));
                }
                Role::Popup { .. } | Role::Layer(_) => {}
            }
        }
        self.arrange_layers();
    }

    /// Loads the keymap of the client's keyboard layout.
    fn set_keyboard_layout(&mut self, layout: u32) {
        let (kind, subtype) = self.keyboard_kind;
        let (xkb_layout, variant) = crate::keymap::xkb_layout(layout, kind, subtype);
        let Some(keyboard) = self.seat.get_keyboard() else {
            return;
        };
        let config = XkbConfig {
            model: "pc105",
            layout: xkb_layout,
            variant,
            ..XkbConfig::default()
        };
        // Characters bound to its empty keys are bound again when typed.
        self.unicode.reset();
        match keyboard.set_xkb_config(self, config) {
            Ok(()) => info!(
                layout = format_args!("{layout:08X}"),
                xkb_layout, variant, "Keyboard layout"
            ),
            Err(error) => warn!(
                ?error,
                layout = format_args!("{layout:08X}"),
                xkb_layout,
                variant,
                "Could not load the keyboard layout"
            ),
        }
    }

    /// Presses the key that types `c`: on the layout, with Shift if it needs it, or a key the
    /// layout leaves empty, bound to `c` in a new keymap.
    fn press_character(&mut self, c: char, serial: Serial, time: InputTime) {
        let c = enter_for_line_feed(c);
        let Some(keyboard) = self.seat.get_keyboard() else {
            return;
        };
        let modifiers = keyboard.modifier_state().serialized;
        let mut keys = std::mem::take(&mut self.unicode);
        let (key, keymap) = keyboard.with_xkb_state(self, |context| {
            let xkb = context.xkb().lock().expect("xkb lock");
            // SAFETY: the keymap is used, and no reference to it kept, while the lock is held.
            let keymap = unsafe { xkb.keymap() };
            match unicode::key_on_layout(keymap, modifiers.layout_effective, modifiers.locked, c) {
                Some(key) => (Some(key), None),
                None => match keys.bind(c, keymap) {
                    Some((keycode, keymap)) => (Some((keycode, false)), keymap),
                    None => (None, None),
                },
            }
        });
        self.unicode = keys;
        let Some((keycode, shift)) = key else {
            debug!(?c, "No key can type this character");
            return;
        };
        if let Some(keymap) = keymap {
            debug!(?c, keycode = keycode.raw(), "Binding a character to an empty key");
            if let Err(error) = keyboard.set_keymap_from_string(self, keymap) {
                warn!(?error, ?c, "Could not bind a character to a key");
                return;
            }
        }
        // xkb key codes are Linux key codes plus 8.
        let evdev = keycode.raw() - 8;
        self.unicode.held.push((c, evdev, shift));
        // Shift goes down first and up last.
        if shift {
            self.send_key(KEY_LEFTSHIFT, true, serial, time);
        }
        self.send_key(evdev, true, SERIAL_COUNTER.next_serial(), time);
    }

    fn release_character(&mut self, c: char, serial: Serial, time: InputTime) {
        let c = enter_for_line_feed(c);
        let Some(index) = self.unicode.held.iter().position(|(held, _, _)| *held == c) else {
            return;
        };
        let (_, evdev, shift) = self.unicode.held.remove(index);
        self.send_key(evdev, false, serial, time);
        if shift {
            self.send_key(KEY_LEFTSHIFT, false, SERIAL_COUNTER.next_serial(), time);
        }
    }

    /// Locks Caps Lock and Num Lock as they are on the client.
    fn set_lock_keys(&mut self, caps: bool, num: bool) {
        let Some(keyboard) = self.seat.get_keyboard() else {
            return;
        };
        let mut modifiers = keyboard.modifier_state();
        if (modifiers.caps_lock, modifiers.num_lock) == (caps, num) {
            return;
        }
        debug!(caps, num, "Client lock keys");
        modifiers.caps_lock = caps;
        modifiers.num_lock = num;
        if keyboard.set_modifier_state(modifiers) != 0 {
            keyboard.advertise_modifier_state(self);
        }
    }

    fn surface_of(&self, id: u32) -> Option<WlSurface> {
        self.windows
            .iter()
            .find(|(_, window)| window.id == id)
            .map(|(surface, _)| surface.clone())
    }

    /// The toplevel a window belongs to: itself, or the toplevel at the end of a pop-up's parents.
    fn root_of(&self, surface: &WlSurface) -> WlSurface {
        let mut current = surface.clone();
        while let Some(Window {
            role: Role::Popup { parent, .. },
            ..
        }) = self.windows.get(&current)
        {
            current = parent.clone();
        }
        current
    }

    fn in_grab(&self, surface: &WlSurface) -> bool {
        matches!(
            self.windows.get(surface),
            Some(Window {
                role: Role::Popup { .. },
                ..
            })
        ) && self.grab_root.as_ref() == Some(&self.root_of(surface))
    }

    /// Asks every pop-up of the grabbing toplevel to close, topmost first.
    fn dismiss_popups(&mut self) {
        let Some(root) = self.grab_root.take() else {
            return;
        };
        for surface in self.stack.iter().rev() {
            if let Some(Window {
                role: Role::Popup { popup, .. },
                ..
            }) = self.windows.get(surface)
                && self.root_of(surface) == root
            {
                popup.send_popup_done();
            }
        }
    }

    /// The topmost window under `location` and its origin on the desktop.
    /// The surface under `location` that takes input there: a window's surface or one of its
    /// subsurfaces, unless its input region leaves the point (such as a shadow) to what is below.
    fn surface_under(&self, location: Point<f64, Logical>) -> Option<(WlSurface, Point<f64, Logical>)> {
        self.stack.iter().rev().find_map(|surface| {
            let window = self.windows.get(surface)?;
            if window.show == WindowShow::Minimized {
                return None;
            }
            self.surface_in_tree(
                surface,
                (window.x, window.y).into(),
                (window.width, window.height),
                location,
            )
        })
    }

    /// Raises the toplevel of `surface` with its pop-ups, and gives `surface` the keyboard.
    fn focus(&mut self, surface: &WlSurface, serial: Serial) {
        // X11 pop-ups take neither the keyboard nor a place in the stack below others: their
        // app grabs input itself, and they stay on top until they close.
        let x11 = self.x11_of(surface);
        if x11.as_ref().is_some_and(|(_, popup)| *popup) {
            return;
        }
        let root = self.root_of(surface);
        // A layer surface keeps its place in its layer, and leaves the active window be.
        if let Some(layer) = self.layer_of(&root) {
            self.focus_layer(&layer, surface, serial);
            return;
        }
        let stack = std::mem::take(&mut self.stack);
        let (family, others): (Vec<_>, Vec<_>) = stack
            .into_iter()
            .partition(|other| *other == root || self.root_of(other) == root);
        self.stack = others;
        // The toplevel goes first so that its pop-ups stay above it.
        self.stack.push(root.clone());
        self.stack.extend(family.into_iter().filter(|other| *other != root));
        let (x11_popups, rest): (Vec<_>, Vec<_>) = std::mem::take(&mut self.stack)
            .into_iter()
            .partition(|other| self.x11_of(other).is_some_and(|(_, popup)| popup));
        self.stack = rest;
        self.stack.extend(x11_popups);

        let activated = match self.windows.get(&root).map(|window| &window.role) {
            Some(Role::Toplevel(_)) => Some(root.clone()),
            _ => None,
        };
        self.set_activated(activated);
        let target = match x11 {
            Some((window, _)) => {
                self.activate_x11(&window);
                FocusTarget::X11(window)
            }
            None => FocusTarget::Wayland(surface.clone()),
        };
        if let Some(keyboard) = self.seat.get_keyboard() {
            keyboard.set_focus(self, Some(target), serial);
        }
    }

    /// Sends a key by its Linux key code.
    fn send_key(&mut self, evdev: u32, pressed: bool, serial: Serial, time: InputTime) {
        let Some(keyboard) = self.seat.get_keyboard() else {
            return;
        };
        let state = if pressed { KeyState::Pressed } else { KeyState::Released };
        if evdev == KEY_F4 && !pressed && std::mem::take(&mut self.swallow_f4_release) {
            return;
        }
        // xkb key codes are Linux key codes plus 8.
        let close = keyboard.input::<(), _>(self, Keycode::new(evdev + 8), state, serial, time, |_, modifiers, _| {
            // Alt+F4 closes the window with the keyboard, like WSLg's Weston does for apps that leave
            // it to the window manager.
            if pressed && evdev == KEY_F4 && modifiers.alt && !(modifiers.ctrl || modifiers.shift || modifiers.logo) {
                FilterResult::Intercept(())
            } else {
                FilterResult::Forward
            }
        });
        if close.is_some() {
            self.swallow_f4_release = true;
            if let Some(surface) = keyboard.current_focus().and_then(|focus| focus.surface()) {
                let root = self.root_of(&surface);
                debug!("Alt+F4 closes the focused window");
                self.close(&root);
            }
        }
    }

    /// Tells xdg toplevels whether they are the active window, which apps draw differently.
    fn set_activated(&mut self, surface: Option<WlSurface>) {
        if self.activated == surface {
            return;
        }
        for (target, active) in [(self.activated.take(), false), (surface.clone(), true)] {
            let Some(toplevel) = target
                .as_ref()
                .and_then(|s| self.windows.get(s))
                .and_then(Window::toplevel)
            else {
                continue;
            };
            toplevel.with_pending_state(|state| {
                if active {
                    state.states.set(xdg_toplevel::State::Activated);
                } else {
                    state.states.unset(xdg_toplevel::State::Activated);
                }
            });
            // Before its first configure, the state goes out with it.
            if initial_configure_sent(toplevel.wl_surface()) {
                toplevel.send_pending_configure();
            }
        }
        self.activated = surface;
    }

    /// Puts a dialog in the middle of the window it belongs to.
    /// Moves a toplevel so that its window geometry lies in the work area, or, if it is larger,
    /// so that its top-left corner (its title bar) does.
    fn fit_in_work_area(&mut self, surface: &WlSurface) {
        let work_area = self.work_area;
        let Some(window) = self.windows.get(surface) else {
            return;
        };
        if !matches!(window.role, Role::Toplevel(_)) || window.show != WindowShow::Normal {
            return;
        }
        let geometry = window_geometry(surface)
            .unwrap_or_else(|| Rectangle::new((0, 0).into(), (to_i32(window.width), to_i32(window.height)).into()));
        let fit = |position: i32, size: i32, start: i32, length: i32| {
            // Past the far edge first, so that the near edge wins when it does not fit.
            position.min(start + length - size).max(start)
        };
        let left = fit(
            window.x + geometry.loc.x,
            geometry.size.w,
            work_area.loc.x,
            work_area.size.w,
        );
        let top = fit(
            window.y + geometry.loc.y,
            geometry.size.h,
            work_area.loc.y,
            work_area.size.h,
        );
        let (x, y) = (left - geometry.loc.x, top - geometry.loc.y);
        if (x, y) == (window.x, window.y) {
            return;
        }
        let id = window.id;
        debug!(id, x, y, "Window moved into the work area");
        if let Some(window) = self.windows.get_mut(surface) {
            window.x = x;
            window.y = y;
        }
        let _ = self.events.send(WindowEvent::Moved { id, x, y });
    }

    fn center_over(&mut self, surface: &WlSurface, parent: &WlSurface) {
        let full =
            |window: &Window| Rectangle::new((0, 0).into(), (to_i32(window.width), to_i32(window.height)).into());
        let (Some(parent_window), Some(window)) = (self.windows.get(parent), self.windows.get(surface)) else {
            return;
        };
        let outer = window_geometry(parent).unwrap_or_else(|| full(parent_window));
        let inner = window_geometry(surface).unwrap_or_else(|| full(window));
        let x = parent_window.x + outer.loc.x + (outer.size.w - inner.size.w) / 2 - inner.loc.x;
        let y = parent_window.y + outer.loc.y + (outer.size.h - inner.size.h) / 2 - inner.loc.y;
        let id = window.id;
        if let Some(window) = self.windows.get_mut(surface) {
            window.x = x;
            window.y = y;
        }
        let _ = self.events.send(WindowEvent::Moved { id, x, y });
    }

    /// Sends the pointer's current image, if the app's cursor surface has one.
    /// Shows the compositor's pointer shape over a title bar or a resizing edge, or the app's
    /// again elsewhere.
    fn set_frame_cursor(&mut self, frame: Option<FrameCursor>) {
        if frame == self.frame_cursor {
            return;
        }
        self.frame_cursor = frame;
        let shape = match frame {
            Some(FrameCursor::Resize(kind)) => match self.resize_cursor(kind) {
                Some(cursor) => {
                    let row = cursor.width as usize * 4;
                    let mut bottom_up = Vec::with_capacity(cursor.pixels.len());
                    for line in cursor.pixels.chunks_exact(row.max(1)).rev() {
                        bottom_up.extend_from_slice(line);
                    }
                    CursorShape::Image {
                        width: cursor.width,
                        height: cursor.height,
                        hot_x: cursor.hot_x,
                        hot_y: cursor.hot_y,
                        pixels: bottom_up,
                    }
                }
                None => CursorShape::Default,
            },
            Some(FrameCursor::Arrow) => CursorShape::Default,
            None if self.cursor_surface.is_some() => {
                self.send_cursor();
                return;
            }
            None if self.app_cursor_hidden => CursorShape::Hidden,
            None => CursorShape::Default,
        };
        let _ = self.events.send(WindowEvent::Cursor(shape));
    }

    /// The theme's cursor for resizing a window `kind`, at the output scale.
    fn resize_cursor(&mut self, kind: MoveSizeType) -> Option<crate::xcursor::Cursor> {
        // The X11 core cursor names, then the CSS ones, then the old Qt ones.
        let names: &'static [&'static str] = match kind {
            MoveSizeType::Left => &["left_side", "w-resize", "size_hor"],
            MoveSizeType::Right => &["right_side", "e-resize", "size_hor"],
            MoveSizeType::Top => &["top_side", "n-resize", "size_ver"],
            MoveSizeType::Bottom => &["bottom_side", "s-resize", "size_ver"],
            MoveSizeType::TopLeft => &["top_left_corner", "nw-resize", "size_fdiag"],
            MoveSizeType::BottomRight => &["bottom_right_corner", "se-resize", "size_fdiag"],
            MoveSizeType::TopRight => &["top_right_corner", "ne-resize", "size_bdiag"],
            MoveSizeType::BottomLeft => &["bottom_left_corner", "sw-resize", "size_bdiag"],
            _ => return None,
        };
        let scale = self.events.scale();
        #[expect(clippy::cast_possible_truncation, clippy::cast_sign_loss, reason = "between 1 and 5")]
        let percent = (scale * 100.0).round() as u32;
        self.resize_cursors
            .entry((names[0], percent))
            .or_insert_with(|| {
                let size = u32::try_from(crate::settings::int_setting("XCURSOR_SIZE", 24).clamp(8, 128)).unwrap_or(24);
                let cursor = crate::xcursor::load(names, crate::scale::up_size(size, scale));
                debug!(name = names[0], found = cursor.is_some(), "Resize cursor");
                cursor
            })
            .clone()
    }

    /// Sends the pointer's image: the app's cursor, over the icon of a drag in progress.
    fn send_cursor(&mut self) {
        let scale = self.events.scale();
        let up = |point: Point<i32, Logical>| -> Point<i32, Logical> {
            (crate::scale::up(point.x, scale), crate::scale::up(point.y, scale)).into()
        };
        // Each image with where its top-left corner is from the pointer, in client pixels.
        let cursor = self.cursor_surface.as_ref().and_then(|surface| {
            let image = self.surface_pixels.get(surface)?;
            let hotspot = with_states(surface, |states| {
                states
                    .data_map
                    .get::<CursorImageSurfaceData>()
                    .and_then(|data| data.lock().ok().map(|data| data.hotspot))
            })
            .unwrap_or_default();
            Some((image, up((-hotspot.x, -hotspot.y).into())))
        });
        let icon = self
            .dnd_icon
            .as_ref()
            .and_then(|surface| Some((self.surface_pixels.get(surface)?, up(self.dnd_icon_offset))));
        let layers: Vec<_> = icon.into_iter().chain(cursor).collect();
        if layers.is_empty() {
            return;
        }
        let left = layers.iter().map(|(_, at)| at.x).min().unwrap_or(0);
        let top = layers.iter().map(|(_, at)| at.y).min().unwrap_or(0);
        let right = layers
            .iter()
            .map(|((w, _, _), at)| at.x + to_i32(*w))
            .max()
            .unwrap_or(0);
        let bottom = layers
            .iter()
            .map(|((_, h, _), at)| at.y + to_i32(*h))
            .max()
            .unwrap_or(0);
        let (width, height) = (
            u32::try_from(right - left).unwrap_or(0),
            u32::try_from(bottom - top).unwrap_or(0),
        );
        if width == 0 || height == 0 || width > MAX_CURSOR_SIZE || height > MAX_CURSOR_SIZE {
            return;
        }
        let mut canvas = vec![0; width as usize * height as usize * 4];
        for ((layer_width, layer_height, pixels), at) in &layers {
            let location = (at.x - left, at.y - top).into();
            blend_over(
                &mut canvas,
                width,
                height,
                pixels,
                *layer_width,
                *layer_height,
                location,
            );
        }
        let mut bottom_up = Vec::with_capacity(canvas.len());
        for line in canvas.chunks_exact(width as usize * 4).rev() {
            bottom_up.extend_from_slice(line);
        }
        let _ = self.events.send(WindowEvent::Cursor(CursorShape::Image {
            width,
            height,
            hot_x: left.unsigned_abs(),
            hot_y: top.unsigned_abs(),
            pixels: bottom_up,
        }));
    }

    /// The drag ended: the pointer shows the app's cursor alone again.
    pub(super) fn end_drag_icon(&mut self) {
        if self.dnd_icon.take().is_none() {
            return;
        }
        if self.cursor_surface.is_some() {
            self.send_cursor();
        } else {
            let _ = self.events.send(WindowEvent::Cursor(CursorShape::Default));
        }
    }

    /// Moves a window where the client put it, and resizes it if the client changed its size.
    fn place(&mut self, surface: &WlSurface, x: i32, y: i32, width: u32, height: u32) {
        let offset = self.x11_offset();
        let Some(window) = self.windows.get_mut(surface) else {
            return;
        };
        window.x = x;
        window.y = y;
        let id = window.id;
        if let Role::X11 { surface: x11, .. } = &window.role {
            // An X11 window has no shadows, and its app needs to know where it is.
            Self::configure_x11(x11, offset, x, y, width, height);
        } else if (width, height) != (window.width, window.height)
            && let Some(toplevel) = window.toplevel()
        {
            // The client sizes the whole surface; the toplevel's size excludes its shadows.
            let (margin_width, margin_height) = shadow_margins(surface, window.width, window.height);
            let to_i32 = |value: u32| i32::try_from(value).unwrap_or(i32::MAX);
            let size = Size::from((
                (to_i32(width) - margin_width).max(1),
                (to_i32(height) - margin_height).max(1),
            ));
            debug!(id, ?size, "Client resized a window");
            toplevel.with_pending_state(|state| state.size = Some(size));
            toplevel.send_pending_configure();
        }
        let _ = self.events.send(WindowEvent::Moved { id, x, y });
        self.reposition_popups(surface);
    }

    /// Recomputes where the pop-ups of `parent` and their own pop-ups go.
    fn reposition_popups(&mut self, parent: &WlSurface) {
        let children: Vec<WlSurface> = self
            .windows
            .iter()
            .filter(|(_, window)| matches!(&window.role, Role::Popup { parent: p, .. } if p == parent))
            .map(|(surface, _)| surface.clone())
            .collect();
        for child in children {
            self.update_popup_position(&child);
            self.reposition_popups(&child);
        }
    }

    /// Moves a pop-up to where its positioner and its parent put it, and reports a change.
    fn update_popup_position(&mut self, surface: &WlSurface) {
        let Some(Window {
            role: Role::Popup { popup, parent },
            ..
        }) = self.windows.get(surface)
        else {
            return;
        };
        let Some(parent_window) = self.windows.get(parent) else {
            return;
        };
        // The positioner places the pop-up's window geometry relative to the parent's.
        let parent_origin = window_geometry(parent).map(|geometry| geometry.loc).unwrap_or_default();
        let own_origin = window_geometry(surface)
            .map(|geometry| geometry.loc)
            .unwrap_or_default();
        let geometry = popup.with_pending_state(|state| state.geometry);
        let x = parent_window.x + parent_origin.x + geometry.loc.x - own_origin.x;
        let y = parent_window.y + parent_origin.y + geometry.loc.y - own_origin.y;
        let Some(window) = self.windows.get_mut(surface) else {
            return;
        };
        if (window.x, window.y) != (x, y) {
            window.x = x;
            window.y = y;
            let _ = self.events.send(WindowEvent::Moved { id: window.id, x, y });
        }
    }

    /// The work area and the monitor a window is on, in logical pixels: those of the client monitor
    /// nearest the window's center (the primary monitor's work area is the client's; another
    /// monitor is all work area), or the client's work area and desktop when it has one monitor.
    fn window_areas(&self, surface: &WlSurface) -> (Rectangle<i32, Logical>, Rectangle<i32, Logical>) {
        let Some(window) = self.windows.get(surface) else {
            return (self.work_area, self.desktop);
        };
        self.areas_at(Rectangle::new(
            (window.x, window.y).into(),
            (to_i32(window.width), to_i32(window.height)).into(),
        ))
    }

    /// The work area and the monitor of the client monitor nearest the center of `rect`, in
    /// logical pixels, as for [`Self::window_areas`].
    pub(super) fn areas_at(&self, rect: Rectangle<i32, Logical>) -> (Rectangle<i32, Logical>, Rectangle<i32, Logical>) {
        let fallback = (self.work_area, self.desktop);
        let scale = self.events.scale();
        let center_x = crate::scale::up(rect.loc.x + rect.size.w / 2, scale);
        let center_y = crate::scale::up(rect.loc.y + rect.size.h / 2, scale);
        let Some(monitor) = crate::ClientMonitor::nearest(&self.client_monitors, center_x, center_y) else {
            return fallback;
        };
        if monitor.primary {
            return (self.work_area, self.desktop_rect_of(monitor));
        }
        let area = self.desktop_rect_of(monitor);
        (area, area)
    }

    /// A client monitor in logical pixels.
    fn desktop_rect_of(&self, monitor: &crate::ClientMonitor) -> Rectangle<i32, Logical> {
        let scale = self.events.scale();
        let size = |from: i32, to: i32| to_i32(crate::scale::down_size(u32::try_from(to - from).unwrap_or(0), scale));
        Rectangle::new(
            (
                crate::scale::down(monitor.left, scale),
                crate::scale::down(monitor.top, scale),
            )
                .into(),
            (size(monitor.left, monitor.right), size(monitor.top, monitor.bottom)).into(),
        )
    }

    /// A maximized window dragged by its title bar is restored under the pointer, as on Windows,
    /// and moves with it once its app has drawn it at its normal size.
    fn drag_out_of_maximized(&mut self, surface: &WlSurface) {
        let pointer = self.pointer_location.to_i32_round::<i32>();
        let offset = self.x11_offset();
        let Some(window) = self.windows.get(surface) else {
            return;
        };
        // The pointer keeps its place across the title bar, as a fraction of the width.
        let fraction = f64::from(pointer.x - window.x) / f64::from(window.width.max(1));
        let from_top = pointer.y - window.y;
        let restored = window.restore.map(|(_, _, size)| size);
        self.set_show(surface, WindowShow::Normal);
        let Some(window) = self.windows.get_mut(surface) else {
            return;
        };
        let size = restored.unwrap_or_else(|| (to_i32(window.width), to_i32(window.height)).into());
        #[expect(clippy::cast_possible_truncation, reason = "within the window")]
        let x = pointer.x - (fraction * f64::from(size.w)) as i32;
        let y = pointer.y - from_top;
        window.x = x;
        window.y = y;
        window.pending_move = true;
        // The window is now placed from where the pointer is, which the move continues from.
        self.left_press_location = self.pointer_location;
        let id = window.id;
        if let Role::X11 { surface: x11, .. } = &window.role {
            let x11 = x11.clone();
            let size = (u32::try_from(size.w).unwrap_or(1), u32::try_from(size.h).unwrap_or(1));
            Self::configure_x11(&x11, offset, x, y, size.0, size.1);
        }
        debug!(id, x, y, "Dragged out of being maximized");
        let _ = self.events.send(WindowEvent::Moved { id, x, y });
    }

    /// Positions a pop-up inside the work area, sliding or flipping it as its positioner allows.
    fn constrain_popup(&self, parent: &WlSurface, positioner: PositionerState) -> Rectangle<i32, Logical> {
        let Some(parent_window) = self.windows.get(parent) else {
            return positioner.get_geometry();
        };
        let parent_origin = window_geometry(parent).map(|geometry| geometry.loc).unwrap_or_default();
        // The target area, relative to the parent's window geometry like the positioner: the work
        // area of the monitor the window is on, or for a panel's menus, the output it is on.
        let root = self.root_of(parent);
        let mut target = if self.layer_of(&root).is_some() {
            self.layer_output()
        } else {
            self.window_areas(&root).0
        };
        target.loc.x -= parent_window.x + parent_origin.x;
        target.loc.y -= parent_window.y + parent_origin.y;
        positioner.get_unconstrained_geometry(target)
    }

    /// Minimizes, maximizes or restores a toplevel.
    fn set_show(&mut self, surface: &WlSurface, show: WindowShow) {
        if self.desktop_mode && show == WindowShow::Minimized {
            // A desktop has no taskbar to bring a minimized window back from.
            debug!("Not minimizing on a desktop");
            return;
        }
        if let Some((window, false)) = self.x11_of(surface) {
            self.set_show_x11(surface, &window, show);
            return;
        }
        let (work_area, desktop) = self.window_areas(surface);
        let Some(window) = self.windows.get_mut(surface) else {
            return;
        };
        let Some(toplevel) = window.toplevel().cloned() else {
            return;
        };
        if window.show == show {
            return;
        }
        let id = window.id;
        let previous = window.show;
        window.show = show;
        match show {
            WindowShow::Minimized => {}
            WindowShow::Maximized => {
                let geometry = window_geometry(surface).unwrap_or_else(|| {
                    Rectangle::new((0, 0).into(), (to_i32(window.width), to_i32(window.height)).into())
                });
                window.restore = Some((window.x, window.y, geometry.size));
                window.show_area = Some(work_area);
                window.x = work_area.loc.x - geometry.loc.x;
                window.y = work_area.loc.y - geometry.loc.y;
                toplevel.with_pending_state(|state| {
                    state.states.set(xdg_toplevel::State::Maximized);
                    state.size = Some(work_area.size);
                });
                toplevel.send_pending_configure();
                let _ = self.events.send(WindowEvent::Moved {
                    id,
                    x: window.x,
                    y: window.y,
                });
            }
            WindowShow::Fullscreen => {
                let geometry = window_geometry(surface).unwrap_or_else(|| {
                    Rectangle::new((0, 0).into(), (to_i32(window.width), to_i32(window.height)).into())
                });
                if previous != WindowShow::Maximized {
                    window.restore = Some((window.x, window.y, geometry.size));
                }
                window.show_area = Some(desktop);
                window.x = desktop.loc.x - geometry.loc.x;
                window.y = desktop.loc.y - geometry.loc.y;
                toplevel.with_pending_state(|state| {
                    state.states.set(xdg_toplevel::State::Fullscreen);
                    state.size = Some(desktop.size);
                });
                toplevel.send_pending_configure();
                let _ = self.events.send(WindowEvent::Moved {
                    id,
                    x: window.x,
                    y: window.y,
                });
            }
            WindowShow::Normal => {
                // Coming back from minimized leaves the size alone, unless the window was maximized
                // or fullscreen before, which `restore` remembers.
                let pending = toplevel.with_pending_state(|state| {
                    (
                        state.states.contains(xdg_toplevel::State::Maximized),
                        state.states.contains(xdg_toplevel::State::Fullscreen),
                    )
                });
                if previous == WindowShow::Minimized && pending.1 {
                    window.show = WindowShow::Fullscreen;
                } else if previous == WindowShow::Minimized && pending.0 {
                    window.show = WindowShow::Maximized;
                } else if let Some((x, y, size)) = window.restore.take() {
                    window.x = x;
                    window.y = y;
                    toplevel.with_pending_state(|state| {
                        state.states.unset(xdg_toplevel::State::Maximized);
                        state.states.unset(xdg_toplevel::State::Fullscreen);
                        state.size = Some(size);
                    });
                    toplevel.send_pending_configure();
                    let _ = self.events.send(WindowEvent::Moved { id, x, y });
                }
            }
        }
        let show = window.show;
        debug!(id, ?show, "Window show state");
        let _ = self.events.send(WindowEvent::Shown { id, show });
        self.reposition_popups(surface);
    }

    fn start_move_size(&mut self, surface: &WlSurface, kind: MoveSizeType) {
        if kind == MoveSizeType::Move
            && self
                .windows
                .get(surface)
                .is_some_and(|window| window.show == WindowShow::Maximized)
        {
            self.drag_out_of_maximized(surface);
            return;
        }
        let Some(window) = self.windows.get(surface) else {
            return;
        };
        let pointer = self.pointer_location.to_i32_round::<i32>();
        let (x, y) = if kind == MoveSizeType::Move {
            (pointer.x - window.x, pointer.y - window.y)
        } else {
            (pointer.x, pointer.y)
        };
        // The client sizes the whole surface, shadows included.
        let (margin_width, margin_height) = shadow_margins(surface, window.width, window.height);
        let (min, max) = match &window.role {
            Role::X11 { surface: x11, .. } => (x11.min_size().unwrap_or_default(), x11.max_size().unwrap_or_default()),
            _ => with_states(surface, |states| {
                let mut cached = states.cached_state.get::<SurfaceCachedState>();
                let current = cached.current();
                (current.min_size, current.max_size)
            }),
        };
        let grow = |size: Size<i32, Logical>| {
            let axis = |value: i32, margin: i32| {
                if value > 0 {
                    u32::try_from(value + margin).unwrap_or(0)
                } else {
                    0
                }
            };
            (axis(size.w, margin_width), axis(size.h, margin_height))
        };
        if self.desktop_mode {
            // On a desktop there is no client window manager: the compositor follows the pointer.
            if !matches!(kind, MoveSizeType::KeyMove | MoveSizeType::KeySize) {
                debug!(id = window.id, ?kind, "Local move or resize");
                // The window keeps under the pointer the point that was pressed.
                let start = if self.left_button_down {
                    self.left_press_location
                } else {
                    self.pointer_location
                };
                self.local_drag = Some(LocalDrag {
                    surface: surface.clone(),
                    kind,
                    start,
                    x: window.x,
                    y: window.y,
                    width: to_i32(window.width),
                    height: to_i32(window.height),
                    min_size: grow(min),
                    max_size: grow(max),
                });
            }
            return;
        }
        debug!(id = window.id, ?kind, x, y, "Interactive move or resize");
        let _ = self.events.send(WindowEvent::MoveSizeStart {
            id: window.id,
            kind,
            x,
            y,
            min_size: grow(min),
            max_size: grow(max),
        });
        self.move_size = Some(surface.clone());
    }

    fn toplevel_app_id(surface: &WlSurface) -> String {
        with_states(surface, |states| {
            states
                .data_map
                .get::<XdgToplevelSurfaceData>()
                .and_then(|data| data.lock().ok().and_then(|data| data.app_id.clone()))
                .unwrap_or_default()
        })
    }

    fn toplevel_title(surface: &WlSurface) -> String {
        with_states(surface, |states| {
            states
                .data_map
                .get::<XdgToplevelSurfaceData>()
                .and_then(|data| data.lock().ok().and_then(|data| data.title.clone()))
                .unwrap_or_default()
        })
    }

    /// Places a new pop-up of `parent`, a window here, and tracks it.
    fn add_popup(&mut self, surface: PopupSurface, parent: WlSurface, positioner: PositionerState) {
        let geometry = self.constrain_popup(&parent, positioner);
        surface.with_pending_state(|state| {
            state.geometry = geometry;
            state.positioner = positioner;
        });
        let _ = surface.send_configure();

        let wl_surface = surface.wl_surface().clone();
        self.new_window(
            &wl_surface,
            Role::Popup { popup: surface, parent },
            String::new(),
            0,
            0,
            None,
        );
        self.update_popup_position(&wl_surface);
        // Pop-ups open above their parent, not necessarily with the keyboard.
        self.stack.push(wl_surface);
    }

    /// Tracks a new window. An X11 pop-up names the window it belongs to in `x11_parent`.
    fn new_window(&mut self, surface: &WlSurface, role: Role, title: String, x: i32, y: i32, x11_parent: Option<u32>) {
        let id = self.next_window_id;
        self.next_window_id += 1;
        let (parent, popup) = match &role {
            Role::Toplevel(_) => (None, false),
            Role::Popup { parent, .. } => (self.windows.get(parent).map(|window| window.id), true),
            Role::X11 { popup, .. } => (x11_parent, *popup),
            // Without a frame or a taskbar button.
            Role::Layer(_) => (None, true),
        };
        let decorated = matches!(&role, Role::X11 { surface, popup: false } if xwayland::wants_title_bar(surface));
        debug!(id, %title, x, y, ?parent, popup, surface = ?surface.id(), "New window");
        // Apps draw for the scale of the outputs their surfaces are on.
        self.output.enter(surface);
        let _ = self.events.send(WindowEvent::Created {
            id,
            title: title.clone(),
            x,
            y,
            parent,
            popup,
            decorated,
        });
        self.windows.insert(
            surface.clone(),
            Window {
                id,
                role,
                title,
                x,
                y,
                width: 0,
                height: 0,
                show: WindowShow::Normal,
                restore: None,
                transient_for: None,
                placed: false,
                app_id: String::new(),
                pixels: None,
                composited: false,
                decorated,
                show_area: None,
                pending_move: false,
            },
        );
    }

    fn remove_window(&mut self, surface: &WlSurface) {
        self.stack.retain(|other| other != surface);
        if self.move_size.as_ref() == Some(surface) {
            self.move_size = None;
        }
        let Some(window) = self.windows.remove(surface) else {
            return;
        };
        debug!(id = window.id, "Window destroyed");
        let _ = self.events.send(WindowEvent::Destroyed { id: window.id });
        self.refocus_after(surface, &window);

        if let Role::Popup { parent, .. } = &window.role {
            // Give the keyboard back to the parent, and end the grab with the last pop-up.
            let keyboard = self.seat.get_keyboard();
            if let Some(keyboard) = &keyboard
                && keyboard.current_focus().and_then(|focus| focus.surface()).as_ref() == Some(surface)
                && self.windows.contains_key(parent)
            {
                let parent = parent.clone();
                self.focus(&parent, SERIAL_COUNTER.next_serial());
            }
            if let Some(root) = self.grab_root.clone()
                && !self
                    .windows
                    .iter()
                    .any(|(other, window)| matches!(window.role, Role::Popup { .. }) && self.root_of(other) == root)
            {
                self.grab_root = None;
            }
        }
    }

    /// After the window with the keyboard closes or hides, gives the keyboard to the window it
    /// belonged to, or else to the topmost window left, as WSLg's Weston does. The client may
    /// activate another window afterwards.
    fn refocus_after(&mut self, surface: &WlSurface, window: &Window) {
        if matches!(window.role, Role::Popup { .. } | Role::X11 { popup: true, .. }) {
            return;
        }
        let had_keyboard = self
            .seat
            .get_keyboard()
            .and_then(|keyboard| keyboard.current_focus())
            .and_then(|focus| focus.surface())
            .is_none_or(|focus| focus == *surface || !focus.is_alive());
        if !had_keyboard && self.activated.as_ref() != Some(surface) {
            return;
        }
        if self.activated.as_ref() == Some(surface) {
            self.activated = None;
        }
        let next = window
            .transient_for
            .clone()
            .filter(|parent| {
                self.windows
                    .get(parent)
                    .is_some_and(|parent| parent.show != WindowShow::Minimized)
            })
            .or_else(|| {
                self.stack
                    .iter()
                    .rev()
                    .find(|other| {
                        *other != surface
                            && self.windows.get(*other).is_some_and(|other| {
                                other.show != WindowShow::Minimized
                                    && other.placed
                                    && matches!(other.role, Role::Toplevel(_) | Role::X11 { popup: false, .. })
                            })
                    })
                    .cloned()
            });
        if let Some(next) = next {
            self.focus(&next, SERIAL_COUNTER.next_serial());
        }
    }

    /// Takes what a commit brought: the newly attached buffer, if any, its damage, and the frame
    /// callbacks to fire.
    /// Queues frame callbacks for the next frame. Firing them at once would let an animating
    /// client draw as fast as it can, and each frame go to the client.
    fn queue_frame_callbacks(&mut self, callbacks: Vec<WlCallback>) {
        if callbacks.is_empty() {
            return;
        }
        self.frame_callbacks.extend(callbacks);
        if std::mem::replace(&mut self.frame_timer, true) {
            return;
        }
        let delay = frame_interval().saturating_sub(self.last_frame.elapsed());
        let inserted = self
            .loop_handle
            .insert_source(Timer::from_duration(delay), |_, _, state| {
                state.fire_frame_callbacks();
                TimeoutAction::Drop
            });
        if inserted.is_err() {
            warn!("Could not schedule frame callbacks");
            self.fire_frame_callbacks();
        }
    }

    fn fire_frame_callbacks(&mut self) {
        self.frame_timer = false;
        self.last_frame = Instant::now();
        let elapsed = u32::try_from(self.start_time.elapsed().as_millis()).unwrap_or(u32::MAX);
        for callback in std::mem::take(&mut self.frame_callbacks) {
            if callback.is_alive() {
                callback.done(elapsed);
            }
        }
    }

    /// Keeps the content of a subsurface's new buffer, or forgets it when the subsurface is
    /// hidden; returns whether its content changed.
    fn take_subsurface_buffer(&mut self, surface: &WlSurface, root: &WlSurface, buffer: BufferChange) -> bool {
        match buffer {
            BufferChange::Unchanged => false,
            BufferChange::Removed => {
                debug!(surface = ?surface.id(), "Subsurface hidden");
                self.subsurface_roots.remove(surface);
                self.subsurface_pixels.remove(surface).is_some()
            }
            BufferChange::New(buffer) => {
                if let Some(content) = read_surface_buffer(&buffer, surface, self.events.scale()) {
                    if !self.subsurface_pixels.contains_key(surface) {
                        debug!(surface = ?surface.id(), width = content.0, height = content.1, "Subsurface shown");
                    }
                    self.subsurface_pixels.retain(|other, _| other.is_alive());
                    self.subsurface_roots.retain(|other, _| other.is_alive());
                    self.subsurface_pixels.insert(surface.clone(), content);
                    self.subsurface_roots.insert(surface.clone(), root.clone());
                }
                buffer.release();
                true
            }
        }
    }

    /// Takes the state the subsurfaces under `root` applied with its commit: their new buffers,
    /// kept, and their frame callbacks, done.
    fn take_subsurface_commits(&mut self, root: &WlSurface) -> SubsurfaceCommits {
        let mut children = Vec::new();
        with_surface_tree_upward(
            root,
            (),
            |_, _, ()| TraversalAction::DoChildren(()),
            |surface, _, ()| {
                if surface != root {
                    children.push(surface.clone());
                }
            },
            |_, _, ()| true,
        );
        for child in &children {
            let (buffer, _damage, callbacks) = Self::take_commit(child);
            self.queue_frame_callbacks(callbacks);
            self.take_subsurface_buffer(child, root, buffer);
        }
        SubsurfaceCommits {
            exist: !children.is_empty(),
            has_content: children.iter().any(|child| self.subsurface_pixels.contains_key(child)),
        }
    }

    /// Sends a window's content again, with its subsurfaces, after one of them changed alone.
    fn present_composite(&mut self, root: &WlSurface) {
        let Some(window) = self.windows.get(root) else {
            return;
        };
        let Some((width, height, pixels)) = window.pixels.clone() else {
            // The window has not shown its own content yet.
            return;
        };
        let id = window.id;
        let (pixels, extents) = self.compose_tree(root, width, height, pixels);
        let composited = self.subsurface_roots.values().any(|other| other == root);
        if let Some(window) = self.windows.get_mut(root) {
            window.composited = composited;
        }
        let (width, height) = (
            width + extents.left + extents.right,
            height + extents.top + extents.bottom,
        );
        let frame = content_frame(root, extents, width, height, self.events.scale());
        let _ = self.events.send(WindowEvent::Content {
            id,
            width,
            height,
            pixels,
            damage: Vec::new(),
            extents,
            frame,
        });
    }

    /// Draws the subsurfaces under `root`, bottom to top, over its `width` by `height` B, G, R, A
    /// pixels, on a canvas that grows to hold those outside it; returns the canvas and how far it
    /// reaches beyond the root surface.
    fn compose_tree(&self, root: &WlSurface, width: u32, height: u32, pixels: Vec<u8>) -> (Vec<u8>, Extents) {
        // Content is in client pixels, and so are the subsurfaces' positions here.
        let scale = self.events.scale();
        let layers: Vec<_> = self
            .subsurface_layers(root)
            .into_iter()
            .map(|(surface, location)| {
                let location = Point::<i32, Logical>::from((
                    crate::scale::up(location.x, scale),
                    crate::scale::up(location.y, scale),
                ));
                (surface, location)
            })
            .collect();
        let (mut left, mut top, mut right, mut bottom) = (0, 0, to_i32(width), to_i32(height));
        for (surface, location) in &layers {
            if let Some((child_width, child_height, _)) = self.subsurface_pixels.get(surface) {
                left = left.min(location.x);
                top = top.min(location.y);
                right = right.max(location.x + to_i32(*child_width));
                bottom = bottom.max(location.y + to_i32(*child_height));
            }
        }
        let extents = Extents {
            left: left.unsigned_abs(),
            top: top.unsigned_abs(),
            right: u32::try_from(right - to_i32(width)).unwrap_or(0),
            bottom: u32::try_from(bottom - to_i32(height)).unwrap_or(0),
        };
        let (canvas_width, canvas_height) = (
            width + extents.left + extents.right,
            height + extents.top + extents.bottom,
        );
        let origin = Point::<i32, Logical>::from((left, top));
        let mut canvas = if extents == Extents::default() {
            pixels
        } else {
            let mut canvas = vec![0; usize::try_from(canvas_width * canvas_height * 4).unwrap_or(0)];
            blend_over(
                &mut canvas,
                canvas_width,
                canvas_height,
                &pixels,
                width,
                height,
                (-origin.x, -origin.y).into(),
            );
            canvas
        };
        for (surface, location) in layers {
            if let Some((child_width, child_height, child)) = self.subsurface_pixels.get(&surface) {
                blend_over(
                    &mut canvas,
                    canvas_width,
                    canvas_height,
                    child,
                    *child_width,
                    *child_height,
                    location - origin,
                );
            }
        }
        (canvas, extents)
    }

    /// The subsurfaces under `root`, bottom to top, with their position relative to it.
    fn subsurface_layers(&self, root: &WlSurface) -> Vec<(WlSurface, Point<i32, Logical>)> {
        let mut layers = Vec::new();
        with_surface_tree_upward(
            root,
            Point::<i32, Logical>::from((0, 0)),
            |surface, states, location| {
                let mut location = *location;
                if surface != root {
                    location += states.cached_state.get::<SubsurfaceCachedState>().current().location;
                }
                TraversalAction::DoChildren(location)
            },
            |surface, states, location| {
                let mut location = *location;
                if surface != root {
                    location += states.cached_state.get::<SubsurfaceCachedState>().current().location;
                    layers.push((surface.clone(), location));
                }
            },
            |_, _, _| true,
        );
        layers
    }

    /// The topmost surface of `root`'s tree, shown at `origin`, whose input region holds `point`,
    /// with that surface's position.
    fn surface_in_tree(
        &self,
        root: &WlSurface,
        origin: Point<i32, Logical>,
        size: (u32, u32),
        point: Point<f64, Logical>,
    ) -> Option<(WlSurface, Point<f64, Logical>)> {
        let mut layers = vec![(root.clone(), origin, size)];
        for (surface, location) in self.subsurface_layers(root) {
            if let Some((width, height, _)) = self.subsurface_pixels.get(&surface) {
                let scale = self.events.scale();
                let size = (
                    crate::scale::down_size(*width, scale),
                    crate::scale::down_size(*height, scale),
                );
                layers.push((surface, origin + location, size));
            }
        }
        layers
            .into_iter()
            .rev()
            .find_map(|(surface, location, (width, height))| {
                let local = point - location.to_f64();
                let inside =
                    local.x >= 0.0 && local.y >= 0.0 && local.x < f64::from(width) && local.y < f64::from(height);
                let accepts = inside
                    && with_states(&surface, |states| {
                        states
                            .cached_state
                            .get::<SurfaceAttributes>()
                            .current()
                            .input_region
                            .as_ref()
                            .is_none_or(|region| region.contains(local.to_i32_floor()))
                    });
                accepts.then(|| (surface, location.to_f64()))
            })
    }

    fn take_commit(surface: &WlSurface) -> (BufferChange, Vec<Damage>, Vec<WlCallback>) {
        with_states(surface, |states| {
            let mut attributes = states.cached_state.get::<SurfaceAttributes>();
            let current = attributes.current();
            let buffer = match current.buffer.take() {
                Some(BufferAssignment::NewBuffer(buffer)) => BufferChange::New(buffer),
                Some(BufferAssignment::Removed) => BufferChange::Removed,
                None => BufferChange::Unchanged,
            };
            let damage = std::mem::take(&mut current.damage);
            (buffer, damage, std::mem::take(&mut current.frame_callbacks))
        })
    }
}

/// What a commit did to a surface's buffer.
enum BufferChange {
    Unchanged,
    New(wl_buffer::WlBuffer),
    /// A null buffer: the surface is hidden.
    Removed,
}

impl BufferChange {
    fn into_buffer(self) -> Option<wl_buffer::WlBuffer> {
        match self {
            Self::New(buffer) => Some(buffer),
            Self::Unchanged | Self::Removed => None,
        }
    }
}

/// What the subsurfaces of a window applied with its commit.
struct SubsurfaceCommits {
    /// Whether the window has subsurfaces, which its content is drawn with.
    exist: bool,
    /// Whether any subsurface has content to show.
    has_content: bool,
}

/// The root of the surface tree `surface` belongs to, if it is a subsurface.
fn subsurface_root(surface: &WlSurface) -> Option<WlSurface> {
    let mut root = get_parent(surface)?;
    while let Some(parent) = get_parent(&root) {
        root = parent;
    }
    Some(root)
}

/// Draws premultiplied B, G, R, A `source` pixels over `target` with its top-left corner at
/// `location`, within the target's bounds.
fn blend_over(
    target: &mut [u8],
    target_width: u32,
    target_height: u32,
    source: &[u8],
    source_width: u32,
    source_height: u32,
    location: Point<i32, Logical>,
) {
    let (target_width, target_height) = (i64::from(target_width), i64::from(target_height));
    let (source_width, source_height) = (i64::from(source_width), i64::from(source_height));
    let (x, y) = (i64::from(location.x), i64::from(location.y));
    let left = x.max(0);
    let top = y.max(0);
    let right = (x + source_width).min(target_width);
    let bottom = (y + source_height).min(target_height);
    if left >= right || top >= bottom {
        return;
    }
    let index = |value: i64| usize::try_from(value).unwrap_or(0);
    for row in top..bottom {
        let source_start = index(((row - y) * source_width + (left - x)) * 4);
        let target_start = index((row * target_width + left) * 4);
        let span = index((right - left) * 4);
        let (Some(source), Some(target)) = (
            source.get(source_start..source_start + span),
            target.get_mut(target_start..target_start + span),
        ) else {
            return;
        };
        for (target, source) in target.as_chunks_mut::<4>().0.iter_mut().zip(source.as_chunks::<4>().0) {
            let alpha = u32::from(source[3]);
            if alpha == 0xFF {
                *target = *source;
            } else if alpha != 0 {
                for channel in 0..4 {
                    let below = u32::from(target[channel]) * (0xFF - alpha) / 0xFF;
                    target[channel] = u8::try_from((u32::from(source[channel]) + below).min(0xFF)).unwrap_or(0xFF);
                }
            }
        }
    }
}

/// Whether an xdg toplevel got its first configure.
fn initial_configure_sent(surface: &WlSurface) -> bool {
    with_states(surface, |states| {
        states
            .data_map
            .get::<XdgToplevelSurfaceData>()
            .is_some_and(|data| data.lock().is_ok_and(|data| data.initial_configure_sent))
    })
}

/// A line feed typed as Unicode is the Enter key, which types a carriage return.
fn enter_for_line_feed(c: char) -> char {
    if c == '\n' { '\r' } else { c }
}

const KEY_LEFTSHIFT: u32 = 42;
/// How far in from the edge of a window the compositor frames pressing resizes it.
const RESIZE_BORDER: f64 = 4.0;
/// The largest pointer image, in client pixels, as RDP large pointers allow.
const MAX_CURSOR_SIZE: u32 = 384;
/// The left mouse button's Linux input event code.
const BTN_LEFT: u32 = 0x110;
/// How soon a second press on a caption makes a double click.
const DOUBLE_CLICK_TIME: std::time::Duration = std::time::Duration::from_millis(400);
const KEY_F4: u32 = 62;
/// The keyboard type of a standard 101/102-key keyboard in Client Core Data.
const KEYBOARD_TYPE_IBM_ENHANCED: u32 = 4;

fn to_i32(value: u32) -> i32 {
    i32::try_from(value).unwrap_or(i32::MAX)
}

/// The window geometry a client set: the part of its surface that is the window, without shadows.
fn window_geometry(surface: &WlSurface) -> Option<Rectangle<i32, Logical>> {
    with_states(surface, |states| {
        states.cached_state.get::<SurfaceCachedState>().current().geometry
    })
}

/// The window geometry of `surface` within its content, `width` by `height` client pixels that
/// reach `extents` beyond the surface: the window without the shadows its app draws around it.
/// `None` when the window has no shadows.
fn content_frame(surface: &WlSurface, extents: Extents, width: u32, height: u32, scale: f64) -> Option<Rect> {
    let geometry = window_geometry(surface)?;
    let size = |value: i32| crate::scale::up_size(u32::try_from(value).unwrap_or(0), scale);
    let left = i64::from(extents.left) + i64::from(crate::scale::up(geometry.loc.x, scale));
    let top = i64::from(extents.top) + i64::from(crate::scale::up(geometry.loc.y, scale));
    let right = (left + i64::from(size(geometry.size.w))).min(i64::from(width));
    let bottom = (top + i64::from(size(geometry.size.h))).min(i64::from(height));
    let (left, top) = (left.max(0), top.max(0));
    if left >= right || top >= bottom || (left, top, right, bottom) == (0, 0, i64::from(width), i64::from(height)) {
        return None;
    }
    let value = |value: i64| u32::try_from(value).unwrap_or(0);
    Some(Rect {
        x: value(left),
        y: value(top),
        width: value(right - left),
        height: value(bottom - top),
    })
}

/// How much wider and taller a surface of `width` by `height` is than its window geometry.
fn shadow_margins(surface: &WlSurface, width: u32, height: u32) -> (i32, i32) {
    window_geometry(surface).map_or((0, 0), |geometry| {
        (
            (to_i32(width) - geometry.size.w).max(0),
            (to_i32(height) - geometry.size.h).max(0),
        )
    })
}

/// The rectangles of `width` by `height` content, in client pixels, that `damage` covers, or none
/// when all of it should be sent. Surface damage is in logical pixels, `scale` client pixels each;
/// buffer damage in buffer pixels, `scale / buffer_scale` client pixels each.
fn damage_rects(damage: &[Damage], width: u32, height: u32, buffer_scale: u32, scale: f64) -> Vec<Rect> {
    if damage.is_empty() {
        return Vec::new();
    }
    let (buffer_width, buffer_height) = (to_i32(width), to_i32(height));
    let mut rects = Vec::with_capacity(damage.len());
    for damage in damage {
        let (x, y, w, h, factor) = match damage {
            Damage::Surface(rect) => (rect.loc.x, rect.loc.y, rect.size.w, rect.size.h, scale),
            Damage::Buffer(rect) => (
                rect.loc.x,
                rect.loc.y,
                rect.size.w,
                rect.size.h,
                scale / f64::from(buffer_scale.max(1)),
            ),
        };
        // Rounded outwards, so the rectangle covers every client pixel that changed, and by one
        // more pixel when resampled by a fraction, which blends neighbors.
        let margin = if factor.fract() == 0.0 || (1.0 / factor).fract() == 0.0 {
            0.0
        } else {
            1.0
        };
        #[expect(clippy::cast_possible_truncation, reason = "clamped to the buffer below")]
        let floor = |value: i32| ((f64::from(value) * factor).floor() - margin) as i32;
        #[expect(clippy::cast_possible_truncation, reason = "clamped to the buffer below")]
        let ceil = |value: i32| ((f64::from(value) * factor).ceil() + margin) as i32;
        let left = floor(x).clamp(0, buffer_width);
        let top = floor(y).clamp(0, buffer_height);
        let right = ceil(x.saturating_add(w)).clamp(0, buffer_width);
        let bottom = ceil(y.saturating_add(h)).clamp(0, buffer_height);
        if left >= right || top >= bottom {
            continue;
        }
        if (left, top, right, bottom) == (0, 0, buffer_width, buffer_height) {
            return Vec::new();
        }
        let to_u32 = |value: i32| u32::try_from(value).unwrap_or(0);
        rects.push(Rect {
            x: to_u32(left),
            y: to_u32(top),
            width: to_u32(right - left),
            height: to_u32(bottom - top),
        });
    }
    if rects.is_empty() {
        // Damage that missed the buffer: send something rather than nothing.
        return Vec::new();
    }
    // Many small rectangles, as toolkits report them, go as the one that holds them.
    if rects.len() > MAX_DAMAGE_RECTS {
        return Rect::bounds(&rects).into_iter().collect();
    }
    rects
}

/// Copies an `ARGB8888` or `XRGB8888` shared memory buffer into tightly packed rows.
fn read_shm_buffer(buffer: &wl_buffer::WlBuffer) -> Option<(u32, u32, Vec<u8>)> {
    with_buffer_contents(buffer, |pointer, length, data| {
        if !matches!(data.format, wl_shm::Format::Argb8888 | wl_shm::Format::Xrgb8888) {
            warn!(format = ?data.format, "Ignoring a buffer in an unsupported format");
            return None;
        }
        let width = usize::try_from(data.width).ok()?;
        let height = usize::try_from(data.height).ok()?;
        let stride = usize::try_from(data.stride).ok()?;
        let offset = usize::try_from(data.offset).ok()?;
        let row_bytes = width.checked_mul(4)?;
        let end = offset.checked_add(stride.checked_mul(height)?)?;
        if row_bytes > stride || end > length {
            warn!("Ignoring a buffer larger than its pool");
            return None;
        }
        // SAFETY: Smithay maps the pool for the duration of this closure, and `offset..end`
        // lies within its `length` bytes, checked above.
        let pool = unsafe { std::slice::from_raw_parts(pointer, length) };
        let mut pixels = Vec::with_capacity(row_bytes * height);
        for row in 0..height {
            let start = offset + row * stride;
            pixels.extend_from_slice(&pool[start..start + row_bytes]);
        }
        if data.format == wl_shm::Format::Xrgb8888 {
            for alpha in pixels.iter_mut().skip(3).step_by(4) {
                *alpha = 0xFF;
            }
        }
        Some((u32::try_from(width).ok()?, u32::try_from(height).ok()?, pixels))
    })
    .ok()
    .flatten()
}

/// The scale a surface's buffers are drawn at: buffer pixels per logical pixel.
fn buffer_scale(surface: &WlSurface) -> u32 {
    let scale = with_states(surface, |states| {
        states.cached_state.get::<SurfaceAttributes>().current().buffer_scale
    });
    u32::try_from(scale.clamp(1, 8)).unwrap_or(1)
}

/// Reads a surface's buffer in client pixels, `scale` per logical pixel: a buffer drawn for
/// another scale is resized.
fn read_surface_buffer(buffer: &wl_buffer::WlBuffer, surface: &WlSurface, scale: f64) -> Option<(u32, u32, Vec<u8>)> {
    let (width, height, pixels) = read_shm_buffer(buffer)?;
    let factor = scale / f64::from(buffer_scale(surface));
    if factor == 1.0 {
        return Some((width, height, pixels));
    }
    let to_width = crate::scale::up_size(width, factor).max(1);
    let to_height = crate::scale::up_size(height, factor).max(1);
    Some((
        to_width,
        to_height,
        crate::scale::resample(&pixels, width, height, to_width, to_height),
    ))
}

impl CompositorHandler for State {
    fn compositor_state(&mut self) -> &mut CompositorState {
        &mut self.compositor_state
    }

    fn client_compositor_state<'a>(&self, client: &'a Client) -> &'a CompositorClientState {
        // Xwayland is a client of its own kind, inserted by Smithay.
        if let Some(xwayland) = client.get_data::<XWaylandClientData>() {
            return &xwayland.compositor_state;
        }
        &client
            .get_data::<ClientState>()
            .expect("every other client is inserted with ClientState")
            .compositor_state
    }

    fn destroyed(&mut self, surface: &WlSurface) {
        self.surface_pixels.remove(surface);
        // A destroyed subsurface leaves its window, which shows without it.
        if self.subsurface_pixels.remove(surface).is_some()
            && let Some(root) = self.subsurface_roots.remove(surface)
        {
            self.present_composite(&root);
        }
    }

    fn commit(&mut self, surface: &WlSurface) {
        let (buffer, damage, callbacks) = Self::take_commit(surface);
        self.queue_frame_callbacks(callbacks);
        // An X11 window may become known only when this commit associates its surface.
        if !self.windows.contains_key(surface) {
            self.associate_x11(surface);
        }

        // A subsurface shows in the window of its root surface. This commit applied its state if
        // it is desynchronized; a synchronized one's waits for its parent's commit.
        if let Some(root) = subsurface_root(surface)
            && self.windows.contains_key(&root)
        {
            // Its frame callbacks were done above.
            if self.take_subsurface_buffer(surface, &root, buffer) {
                self.present_composite(&root);
            }
            return;
        }
        let unmapped = matches!(buffer, BufferChange::Removed);
        let buffer = buffer.into_buffer();
        // A layer surface is configured in reply to its first commit, which says where it goes.
        let layer = self.layer_of(surface);
        if let Some(layer) = &layer
            && !unmapped
            && !layer::configured(surface)
        {
            self.arrange_layers();
            layer.send_configure();
        }

        let Some(window) = self.windows.get_mut(surface) else {
            // The drag icon moves by the offsets it commits.
            if self.dnd_icon.as_ref() == Some(surface) {
                let delta = with_states(surface, |states| {
                    states.cached_state.get::<SurfaceAttributes>().current().buffer_delta
                });
                if let Some(delta) = delta {
                    self.dnd_icon_offset += delta;
                }
                if buffer.is_none() && delta.is_some() {
                    self.send_cursor();
                }
            }
            // Other surfaces may be cursors or drag icons: keep their latest small image.
            if let Some(buffer) = buffer {
                let image = read_surface_buffer(&buffer, surface, self.events.scale());
                // Or an X11 window's surface that Xwayland has yet to tie to its window.
                let unassociated = !self.x11_unassociated.is_empty();
                if let Some(image) = image.filter(|(w, h, _)| unassociated || (*w <= 256 && *h <= 256)) {
                    self.surface_pixels.retain(|other, _| other.is_alive());
                    self.surface_pixels.insert(surface.clone(), image);
                    let app_cursor = self.cursor_surface.as_ref() == Some(surface) && self.frame_cursor.is_none();
                    if app_cursor || self.dnd_icon.as_ref() == Some(surface) {
                        self.send_cursor();
                    }
                }
                buffer.release();
            }
            return;
        };
        let id = window.id;

        let is_popup = match &window.role {
            Role::Toplevel(toplevel) => {
                if !initial_configure_sent(surface) {
                    toplevel.send_configure();
                }
                let title = Self::toplevel_title(surface);
                if title != window.title {
                    window.title.clone_from(&title);
                    let _ = self.events.send(WindowEvent::Title { id, title });
                }
                let app_id = Self::toplevel_app_id(surface);
                if app_id != window.app_id {
                    window.app_id.clone_from(&app_id);
                    let _ = self.events.send(WindowEvent::AppId { id, app_id });
                }
                false
            }
            Role::Popup { .. } => true,
            // X11 windows report title and position through the window manager.
            Role::X11 { .. } => false,
            // Layer surfaces are placed by what they commit.
            Role::Layer(_) => false,
        };

        let scale = self.events.scale();
        let content = buffer
            .as_ref()
            .and_then(|buffer| read_surface_buffer(buffer, surface, scale));
        if let Some(buffer) = buffer {
            buffer.release();
        }
        // Synchronized subsurfaces apply their state with this commit.
        let children = self.take_subsurface_commits(surface);
        let Some(window) = self.windows.get_mut(surface) else {
            return;
        };
        if unmapped {
            // The app hid the window; it maps it again with a new buffer.
            window.pixels = None;
            window.placed = false;
            let id = window.id;
            debug!(id, "Window unmapped");
            let _ = self.events.send(WindowEvent::Unmapped { id });
            if let Some(window) = self.windows.remove(surface) {
                self.refocus_after(surface, &window);
                self.windows.insert(surface.clone(), window);
            }
            if layer.is_some() {
                // A hidden panel gives its zone back.
                self.arrange_layers();
            }
            return;
        }
        let content = if children.has_content {
            // The window shows its subsurfaces over its own content, whole.
            if let Some(content) = content {
                window.pixels = Some(content);
            }
            let composite = window
                .pixels
                .as_ref()
                .map(|(width, height, pixels)| (*width, *height, pixels.clone()));
            window.composited = true;
            composite.map(|(width, height, pixels)| {
                let (pixels, extents) = self.compose_tree(surface, width, height, pixels);
                (width, height, pixels, true, extents)
            })
        } else {
            // Without subsurface content the window's own content is shown as is, again if the
            // last frame showed subsurfaces that are now hidden. It is kept while subsurfaces
            // exist, which may show content without the window committing.
            let resend = std::mem::take(&mut window.composited) && content.is_none();
            let content = match content {
                Some(content) => {
                    if children.exist {
                        window.pixels = Some(content.clone());
                    }
                    Some((content.0, content.1, content.2, false, Extents::default()))
                }
                None if resend => window
                    .pixels
                    .as_ref()
                    .map(|(width, height, pixels)| (*width, *height, pixels.clone(), true, Extents::default())),
                None => None,
            };
            if !children.exist {
                window.pixels = None;
            }
            content
        };
        let Some(window) = self.windows.get_mut(surface) else {
            return;
        };
        let mut shown = false;
        if let Some((width, height, pixels, whole, extents)) = content {
            // The window's own size is in logical pixels.
            let size = (
                crate::scale::down_size(width, scale),
                crate::scale::down_size(height, scale),
            );
            let damage = if size == (window.width, window.height) && !whole {
                damage_rects(&damage, width, height, buffer_scale(surface), scale)
            } else {
                Vec::new()
            };
            (window.width, window.height) = size;
            let first = !std::mem::replace(&mut window.placed, true);
            shown = first;
            let parent = window.transient_for.clone();
            // A dialog opens over its parent once its size is known, and any window inside the
            // work area as far as it fits.
            if first {
                if let Some(parent) = parent {
                    self.center_over(surface, &parent);
                }
                self.fit_in_work_area(surface);
            }
            let (width, height) = (
                width + extents.left + extents.right,
                height + extents.top + extents.bottom,
            );
            let frame = content_frame(surface, extents, width, height, scale);
            let _ = self.events.send(WindowEvent::Content {
                id,
                width,
                height,
                pixels,
                damage,
                extents,
                frame,
            });
        }

        // A maximized or fullscreen window keeps its window geometry at the corner of the work
        // area or desktop as its shadows come and go; a pop-up follows its own geometry.
        let corner = match self.windows.get(surface).map(|window| (window.show, window.show_area)) {
            Some((WindowShow::Maximized, area)) => Some(area.unwrap_or(self.work_area).loc),
            Some((WindowShow::Fullscreen, area)) => Some(area.unwrap_or(self.desktop).loc),
            _ => None,
        };
        if let Some(corner) = corner
            && let Some(geometry) = window_geometry(surface)
        {
            let (x, y) = (corner.x - geometry.loc.x, corner.y - geometry.loc.y);
            if let Some(window) = self.windows.get_mut(surface)
                && (window.x, window.y) != (x, y)
            {
                window.x = x;
                window.y = y;
                let _ = self.events.send(WindowEvent::Moved { id, x, y });
                self.reposition_popups(surface);
            }
        }
        if is_popup {
            self.update_popup_position(surface);
        }
        if let Some(layer) = &layer {
            // What it asks for may have changed, and once shown, it reserves its zone.
            self.arrange_layers();
            if shown && Self::layer_grabs_keyboard(layer) {
                self.focus_layer(layer, surface, SERIAL_COUNTER.next_serial());
            }
        }
        // A window dragged out of being maximized moves once drawn at its normal size, if the
        // button is still down.
        if let Some(window) = self.windows.get_mut(surface)
            && std::mem::take(&mut window.pending_move)
            && self.left_button_down
        {
            self.start_move_size(surface, MoveSizeType::Move);
        }
    }
}

impl BufferHandler for State {
    fn buffer_destroyed(&mut self, _buffer: &wl_buffer::WlBuffer) {}
}

impl ShmHandler for State {
    fn shm_state(&self) -> &ShmState {
        &self.shm_state
    }
}

impl XdgShellHandler for State {
    fn xdg_shell_state(&mut self) -> &mut XdgShellState {
        &mut self.xdg_shell_state
    }

    fn new_toplevel(&mut self, surface: ToplevelSurface) {
        let wl_surface = surface.wl_surface().clone();
        let title = Self::toplevel_title(&wl_surface);
        // Cascade new windows from near the top left of the desktop.
        let toplevels = self
            .windows
            .values()
            .filter(|window| window.toplevel().is_some())
            .count();
        let cascade = i32::try_from(toplevels % 10).unwrap_or(0) * 30;
        let (x, y) = (
            self.work_area.loc.x + 100 + cascade,
            self.work_area.loc.y + 80 + cascade,
        );
        self.new_window(&wl_surface, Role::Toplevel(surface), title, x, y, None);
        self.focus(&wl_surface, SERIAL_COUNTER.next_serial());
    }

    fn toplevel_destroyed(&mut self, surface: ToplevelSurface) {
        self.remove_window(surface.wl_surface());
    }

    fn new_popup(&mut self, surface: PopupSurface, positioner: PositionerState) {
        match surface.get_parent_surface() {
            Some(parent) if self.windows.contains_key(&parent) => self.add_popup(surface, parent, positioner),
            // A layer surface's pop-up gets its parent afterwards.
            None => debug!("A pop-up waits for its parent"),
            Some(_) => {
                // A pop-up of something that is not a window here cannot be placed.
                debug!("Ignoring a pop-up without a known parent");
                let _ = surface.send_configure();
            }
        }
    }

    fn grab(&mut self, surface: PopupSurface, _seat: wl_seat::WlSeat, serial: Serial) {
        let wl_surface = surface.wl_surface().clone();
        if !self.windows.contains_key(&wl_surface) {
            return;
        }
        self.grab_root = Some(self.root_of(&wl_surface));
        if let Some(keyboard) = self.seat.get_keyboard() {
            keyboard.set_focus(self, Some(FocusTarget::Wayland(wl_surface)), serial);
        }
    }

    fn reposition_request(&mut self, surface: PopupSurface, positioner: PositionerState, token: u32) {
        let wl_surface = surface.wl_surface().clone();
        let geometry = match self.windows.get(&wl_surface) {
            Some(Window {
                role: Role::Popup { parent, .. },
                ..
            }) => self.constrain_popup(parent, positioner),
            _ => positioner.get_geometry(),
        };
        surface.with_pending_state(|state| {
            state.geometry = geometry;
            state.positioner = positioner;
        });
        surface.send_repositioned(token);
        let _ = surface.send_configure();
        self.update_popup_position(&wl_surface);
    }

    fn popup_destroyed(&mut self, surface: PopupSurface) {
        self.remove_window(surface.wl_surface());
    }

    fn move_request(&mut self, surface: ToplevelSurface, _seat: wl_seat::WlSeat, _serial: Serial) {
        self.start_move_size(surface.wl_surface(), MoveSizeType::Move);
    }

    fn resize_request(
        &mut self,
        surface: ToplevelSurface,
        _seat: wl_seat::WlSeat,
        _serial: Serial,
        edges: xdg_toplevel::ResizeEdge,
    ) {
        let kind = match edges {
            xdg_toplevel::ResizeEdge::Left => MoveSizeType::Left,
            xdg_toplevel::ResizeEdge::Right => MoveSizeType::Right,
            xdg_toplevel::ResizeEdge::Top => MoveSizeType::Top,
            xdg_toplevel::ResizeEdge::TopLeft => MoveSizeType::TopLeft,
            xdg_toplevel::ResizeEdge::TopRight => MoveSizeType::TopRight,
            xdg_toplevel::ResizeEdge::Bottom => MoveSizeType::Bottom,
            xdg_toplevel::ResizeEdge::BottomLeft => MoveSizeType::BottomLeft,
            xdg_toplevel::ResizeEdge::BottomRight => MoveSizeType::BottomRight,
            _ => return,
        };
        self.start_move_size(surface.wl_surface(), kind);
    }

    fn maximize_request(&mut self, surface: ToplevelSurface) {
        self.set_show(surface.wl_surface(), WindowShow::Maximized);
    }

    fn unmaximize_request(&mut self, surface: ToplevelSurface) {
        self.set_show(surface.wl_surface(), WindowShow::Normal);
    }

    fn fullscreen_request(&mut self, surface: ToplevelSurface, _output: Option<wl_output::WlOutput>) {
        // The desktop is the only output.
        self.set_show(surface.wl_surface(), WindowShow::Fullscreen);
    }

    fn unfullscreen_request(&mut self, surface: ToplevelSurface) {
        self.set_show(surface.wl_surface(), WindowShow::Normal);
    }

    fn parent_changed(&mut self, surface: ToplevelSurface) {
        let wl_surface = surface.wl_surface().clone();
        let parent = surface.parent().filter(|parent| self.windows.contains_key(parent));
        let owner = parent
            .as_ref()
            .and_then(|parent| self.windows.get(parent))
            .map(|window| window.id);
        if let Some(window) = self.windows.get_mut(&wl_surface) {
            window.transient_for = parent;
            let _ = self.events.send(WindowEvent::Owner { id: window.id, owner });
        }
    }

    fn minimize_request(&mut self, surface: ToplevelSurface) {
        self.set_show(surface.wl_surface(), WindowShow::Minimized);
    }
}

impl SeatHandler for State {
    type KeyboardFocus = FocusTarget;
    type PointerFocus = WlSurface;
    type TouchFocus = WlSurface;

    fn seat_state(&mut self) -> &mut SeatState<State> {
        &mut self.seat_state
    }

    fn cursor_image(&mut self, _seat: &Seat<Self>, image: CursorImageStatus) {
        self.app_cursor_hidden = matches!(image, CursorImageStatus::Hidden);
        // Over a title bar or an edge, the compositor's shape stays until the pointer leaves it.
        if self.frame_cursor.is_some() && self.dnd_icon.is_none() {
            self.cursor_surface = match image {
                CursorImageStatus::Surface(surface) => Some(surface),
                CursorImageStatus::Hidden | CursorImageStatus::Named(_) => None,
            };
            return;
        }
        match image {
            CursorImageStatus::Surface(surface) => {
                self.cursor_surface = Some(surface);
                self.send_cursor();
            }
            // A drag's icon stays with the pointer whatever the app shows.
            CursorImageStatus::Hidden | CursorImageStatus::Named(_) if self.dnd_icon.is_some() => {
                self.cursor_surface = None;
                self.send_cursor();
            }
            CursorImageStatus::Hidden => {
                self.cursor_surface = None;
                let _ = self.events.send(WindowEvent::Cursor(CursorShape::Hidden));
            }
            CursorImageStatus::Named(_) => {
                self.cursor_surface = None;
                let _ = self.events.send(WindowEvent::Cursor(CursorShape::Default));
            }
        }
    }

    fn focus_changed(&mut self, seat: &Seat<Self>, focused: Option<&FocusTarget>) {
        // Only the client with the keyboard may read or set the clipboard.
        let client = focused
            .and_then(FocusTarget::surface)
            .and_then(|surface| self.display_handle.get_client(surface.id()).ok());
        set_data_device_focus(&self.display_handle, seat, client);
        // Only the app with the keyboard reports where it takes text.
        self.text_inputs.set_focus(focused.and_then(FocusTarget::surface));
        self.send_text_input();
    }
}

/// Who the compositor holds the selection for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SelectionOwner {
    /// The RDP client copied: pastes read from it.
    Rdp,
    /// An X11 app copied: pastes read from Xwayland.
    X11,
}

impl State {
    /// Tells the RDP side where the app with the keyboard takes text, when that changed.
    ///
    /// Only a window's own surface reports it: the text cursor of a subsurface would need the
    /// subsurface's place in its window.
    fn send_text_input(&mut self) {
        let area = self.text_inputs.cursor().and_then(|(surface, cursor)| {
            let window = self.windows.get(surface)?;
            Some(crate::TextInputArea {
                id: window.id,
                x: cursor.loc.x,
                y: cursor.loc.y,
                width: u32::try_from(cursor.size.w).unwrap_or(0),
                height: u32::try_from(cursor.size.h).unwrap_or(0),
            })
        });
        if area != self.sent_text_input {
            self.sent_text_input = area;
            let _ = self.events.send(WindowEvent::TextInput(area));
        }
    }

    /// A Linux app's new selection, `mime_types`, now offered to the RDP client.
    fn linux_selection(&mut self, mime_types: &[String]) {
        self.selection_mime = preferred_mime_type(&TEXT_MIME_TYPES, mime_types);
        self.selection_image_mime = preferred_mime_type(&IMAGE_MIME_TYPES, mime_types);
        debug!(text = ?self.selection_mime, image = ?self.selection_image_mime, x11 = self.x11_selection, "A Linux app set the clipboard");
        let _ = self.events.send(WindowEvent::ClipboardOffer {
            content: ClipboardContent {
                text: self.selection_mime.is_some(),
                image: self.selection_image_mime.is_some(),
            },
        });
    }

    /// Offers the clipboard to X11 apps, or tells them it is empty.
    fn offer_to_x11(&mut self, mime_types: Option<Vec<String>>) {
        if let Some(xwm) = self.xwm.as_mut()
            && let Err(error) = xwm.new_selection(SelectionTarget::Clipboard, mime_types)
        {
            debug!(?error, "Could not offer the clipboard to X11 apps");
        }
    }

    /// Writes what the RDP client copied into `fd`, as `mime_type`.
    fn paste_from_rdp(&mut self, mime_type: &str, fd: OwnedFd) {
        let kind = match mime_type {
            "image/png" => ClipboardKind::Png,
            "image/bmp" => ClipboardKind::Bmp,
            _ => ClipboardKind::Text,
        };
        let _ = self.events.send(WindowEvent::ClipboardPaste { fd, kind });
    }
}

impl SelectionHandler for State {
    type SelectionUserData = SelectionOwner;

    fn new_selection(&mut self, ty: SelectionTarget, source: Option<SelectionSource>, _seat: Seat<Self>) {
        if ty != SelectionTarget::Clipboard {
            return;
        }
        // A Wayland app's selection, for the RDP client and X11 apps.
        self.x11_selection = false;
        let mime_types = source.map(|source| source.mime_types());
        self.linux_selection(mime_types.as_deref().unwrap_or_default());
        self.offer_to_x11(mime_types);
    }

    fn send_selection(
        &mut self,
        ty: SelectionTarget,
        mime_type: String,
        fd: OwnedFd,
        _seat: Seat<Self>,
        owner: &SelectionOwner,
    ) {
        if ty != SelectionTarget::Clipboard {
            return;
        }
        match owner {
            SelectionOwner::Rdp => self.paste_from_rdp(&mime_type, fd),
            SelectionOwner::X11 => {
                if let Some(xwm) = self.xwm.as_mut()
                    && let Err(error) = xwm.send_selection(SelectionTarget::Clipboard, mime_type, fd)
                {
                    debug!(?error, "Could not read the X11 clipboard");
                }
            }
        }
    }
}

impl DataDeviceHandler for State {
    fn data_device_state(&mut self) -> &mut DataDeviceState {
        &mut self.data_device_state
    }
}

/// Drag and drop between Linux apps, and within one, with the pointer. The drag icon shows as part
/// of the pointer, which the client draws where the pointer is.
impl WaylandDndGrabHandler for State {
    fn dnd_requested<S: Source>(
        &mut self,
        source: S,
        icon: Option<WlSurface>,
        seat: Seat<Self>,
        serial: Serial,
        type_: GrabType,
    ) {
        let pointer = seat.get_pointer();
        let start_data = pointer.as_ref().and_then(|pointer| pointer.grab_start_data());
        match (type_, pointer, start_data) {
            (GrabType::Pointer, Some(pointer), Some(start_data)) => {
                debug!(icon = icon.is_some(), "Drag and drop started");
                self.dnd_icon = icon;
                self.dnd_icon_offset = (0, 0).into();
                self.send_cursor();
                let grab = DnDGrab::new_pointer(&self.display_handle, start_data, source, seat);
                pointer.set_grab(self, grab, serial, Focus::Keep);
            }
            _ => source.cancel(),
        }
    }
}

/// The type of `preferred`, best first, to read from a selection offering `mime_types`.
fn preferred_mime_type(preferred: &[&str], mime_types: &[String]) -> Option<String> {
    preferred
        .iter()
        .find(|preferred| mime_types.iter().any(|offered| offered == *preferred))
        .map(|mime| (*mime).to_owned())
}

impl OutputHandler for State {}

impl PointerConstraintsHandler for State {}

smithay::delegate_dispatch2!(State);

/// The Linux key code of a scan code set 1 key.
///
/// Keys without the extended prefix have the same number in both sets; extended keys follow the
/// table of the Linux AT keyboard driver (`drivers/input/keyboard/atkbd.c`).
fn evdev_key_code(code: u8, extended: bool) -> Option<u32> {
    if !extended {
        return (code != 0 && code < 0x80).then_some(u32::from(code));
    }
    let key = match code {
        0x1C => 96,  // KEY_KPENTER
        0x1D => 97,  // KEY_RIGHTCTRL
        0x35 => 98,  // KEY_KPSLASH
        0x37 => 99,  // KEY_SYSRQ
        0x38 => 100, // KEY_RIGHTALT
        0x47 => 102, // KEY_HOME
        0x48 => 103, // KEY_UP
        0x49 => 104, // KEY_PAGEUP
        0x4B => 105, // KEY_LEFT
        0x4D => 106, // KEY_RIGHT
        0x4F => 107, // KEY_END
        0x50 => 108, // KEY_DOWN
        0x51 => 109, // KEY_PAGEDOWN
        0x52 => 110, // KEY_INSERT
        0x53 => 111, // KEY_DELETE
        0x5B => 125, // KEY_LEFTMETA
        0x5C => 126, // KEY_RIGHTMETA
        0x5D => 127, // KEY_COMPOSE
        _ => return None,
    };
    Some(key)
}

#[cfg(test)]
mod tests {
    use smithay::utils::{Buffer, Logical, Rectangle};

    use super::*;

    // oracle: a move adds the pointer's travel to the position and keeps the size.
    #[test]
    fn a_desktop_move_follows_the_pointer() {
        let rect = drag_rect(MoveSizeType::Move, (100, 50, 400, 300), (-30, 20), (0, 0), (0, 0));
        assert_eq!(rect, (70, 70, 400, 300));
    }

    // oracle: dragging the bottom-right corner grows both sizes by the pointer's travel; the
    // top-left corner stays.
    #[test]
    fn a_desktop_resize_from_the_bottom_right_grows_the_window() {
        let rect = drag_rect(MoveSizeType::BottomRight, (100, 50, 400, 300), (40, 25), (0, 0), (0, 0));
        assert_eq!(rect, (100, 50, 440, 325));
    }

    // oracle: dragging the left or top edge keeps the right and bottom edges where they were
    // (100 + 400 = 500, 50 + 300 = 350).
    #[test]
    fn a_desktop_resize_from_the_top_left_keeps_the_opposite_edges() {
        let rect = drag_rect(MoveSizeType::TopLeft, (100, 50, 400, 300), (30, -10), (0, 0), (0, 0));
        assert_eq!(rect, (130, 40, 370, 310));
    }

    // oracle: the window's minimum and maximum sizes bound the resize; the kept edge stays put
    // (right edge 500 - minimum 350 = 150).
    #[test]
    fn a_desktop_resize_stays_within_the_window_size_limits() {
        let shrunk = drag_rect(MoveSizeType::Left, (100, 50, 400, 300), (200, 0), (350, 0), (0, 0));
        assert_eq!(shrunk, (150, 50, 350, 300));
        let grown = drag_rect(MoveSizeType::Bottom, (100, 50, 400, 300), (0, 500), (0, 0), (0, 600));
        assert_eq!(grown, (100, 50, 400, 600));
    }

    #[test]
    fn subsurfaces_blend_over_their_window_within_its_bounds() {
        // A 4x2 opaque white window.
        let mut window = [0xFF; 4 * 2 * 4];
        // A 2x2 subsurface at (3, 1): opaque red on the left, half-transparent black on the right,
        // premultiplied; only its top-left pixel is inside the window.
        let child = [[0, 0, 0xFF, 0xFF], [0, 0, 0, 0x80], [0, 0, 0xFF, 0xFF], [0, 0, 0, 0x80]].concat();
        blend_over(&mut window, 4, 2, &child, 2, 2, (3, 1).into());
        assert_eq!(&window[(4 + 3) * 4..(4 + 4) * 4], &[0, 0, 0xFF, 0xFF]);
        assert!(window[..(4 + 3) * 4].iter().all(|&byte| byte == 0xFF));

        // Half-transparent black over white leaves mid gray.
        let mut window = [0xFF; 4];
        blend_over(&mut window, 1, 1, &[0, 0, 0, 0x80], 1, 1, (0, 0).into());
        assert_eq!(window, [0x7F, 0x7F, 0x7F, 0xFF]);

        // Wholly outside: nothing changes.
        let mut window = [0xFF; 4];
        blend_over(&mut window, 1, 1, &[0, 0, 0, 0xFF], 1, 1, (-1, 0).into());
        assert_eq!(window, [0xFF; 4]);
    }

    #[test]
    fn whole_buffer_damage_sends_everything() {
        let damage = [Damage::Surface(Rectangle::<i32, Logical>::new(
            (0, 0).into(),
            (100, 50).into(),
        ))];
        assert!(damage_rects(&damage, 100, 50, 1, 1.0).is_empty());
        assert!(damage_rects(&[], 100, 50, 1, 1.0).is_empty());
    }

    #[test]
    fn damage_is_clipped_to_the_buffer() {
        let damage = [
            Damage::Buffer(Rectangle::<i32, Buffer>::new((90, 40).into(), (20, 20).into())),
            Damage::Surface(Rectangle::<i32, Logical>::new((-5, 0).into(), (10, 10).into())),
        ];
        assert_eq!(
            damage_rects(&damage, 100, 50, 1, 1.0),
            vec![
                Rect {
                    x: 90,
                    y: 40,
                    width: 10,
                    height: 10
                },
                Rect {
                    x: 0,
                    y: 0,
                    width: 5,
                    height: 10
                },
            ]
        );
    }

    #[test]
    fn damage_follows_the_scales() {
        // Output scale 2: a logical pixel is 2 client pixels, a buffer pixel of a scale 1 buffer
        // 2, and of a scale 2 buffer 1.
        let damage = [
            Damage::Surface(Rectangle::<i32, Logical>::new((1, 1).into(), (2, 2).into())),
            Damage::Buffer(Rectangle::<i32, Buffer>::new((3, 3).into(), (1, 1).into())),
        ];
        let rect = |x, y, width, height| Rect { x, y, width, height };
        assert_eq!(
            damage_rects(&damage, 100, 50, 1, 2.0),
            vec![rect(2, 2, 4, 4), rect(6, 6, 2, 2)]
        );
        assert_eq!(
            damage_rects(&damage, 100, 50, 2, 2.0),
            vec![rect(2, 2, 4, 4), rect(3, 3, 1, 1)]
        );
        // A buffer drawn at 2 on an output at 1 covers whole client pixels.
        let damage = [Damage::Buffer(Rectangle::<i32, Buffer>::new(
            (3, 3).into(),
            (1, 1).into(),
        ))];
        assert_eq!(damage_rects(&damage, 100, 50, 2, 1.0), vec![rect(1, 1, 1, 1)]);
    }

    #[test]
    fn damage_outside_the_buffer_sends_everything() {
        let damage = [Damage::Surface(Rectangle::<i32, Logical>::new(
            (200, 200).into(),
            (10, 10).into(),
        ))];
        assert!(damage_rects(&damage, 100, 50, 1, 1.0).is_empty());
    }
}
