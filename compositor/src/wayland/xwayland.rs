//! X11 apps through Xwayland: Smithay runs the X server rootless and its window manager here, and
//! each mapped X11 window becomes a window like a Wayland toplevel once Xwayland associates it with
//! its `wl_surface`. Override-redirect windows (X11 menus and tooltips) become pop-ups.

use std::borrow::Cow;
use std::os::fd::OwnedFd;
use std::process::Stdio;

use ironrdp_rail::pdu::MoveSizeType;
use smithay::input::Seat;
use smithay::input::dnd::DndGrabHandler;
use smithay::input::keyboard::{KeyboardTarget, KeysymHandle, ModifiersState};
use smithay::reexports::calloop::LoopHandle;
use smithay::reexports::wayland_server::Resource as _;
use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;
use smithay::utils::{IsAlive, Logical, Point, Rectangle, SERIAL_COUNTER, Serial, Size};
use smithay::wayland::seat::WaylandFocus;
use smithay::wayland::selection::SelectionTarget;
use smithay::wayland::selection::data_device::{
    clear_data_device_selection, current_data_device_selection_userdata, request_data_device_client_selection,
    set_data_device_selection,
};
use smithay::wayland::xwayland_shell::{XWaylandShellHandler, XWaylandShellState};
use smithay::xwayland::xwm::{Reorder, ResizeEdge, WmWindowProperty, XwmId};
use smithay::xwayland::{X11Surface, X11Wm, XWayland, XWaylandEvent, XwmHandler};
use tracing::{debug, info, warn};

use super::{Role, State, Window, to_i32};
use crate::{WindowEvent, WindowShow};

/// Whether an X11 window leaves its title bar to the window manager: it does not draw its own
/// (Motif hints without decorations) and is a kind of window that has one.
pub(super) fn wants_title_bar(window: &X11Surface) -> bool {
    use smithay::xwayland::xwm::WmWindowType;
    // Smithay's `is_decorated` means the window decorates itself.
    !window.is_override_redirect()
        && !window.is_decorated()
        && !matches!(
            window.window_type(),
            Some(
                WmWindowType::Combo
                    | WmWindowType::Desktop
                    | WmWindowType::Dnd
                    | WmWindowType::Dock
                    | WmWindowType::DropdownMenu
                    | WmWindowType::Menu
                    | WmWindowType::Notification
                    | WmWindowType::PopupMenu
                    | WmWindowType::Splash
                    | WmWindowType::Tooltip
            )
        )
}

/// What holds the keyboard: a Wayland surface, or an X11 window, which also needs X input focus.
#[derive(Debug, Clone, PartialEq)]
#[expect(
    clippy::large_enum_variant,
    reason = "there is one focus target, so its size does not matter"
)]
pub(super) enum FocusTarget {
    Wayland(WlSurface),
    X11(X11Surface),
}

impl FocusTarget {
    /// The surface that holds the keyboard; an X11 window has none until Xwayland associates it.
    pub(super) fn surface(&self) -> Option<WlSurface> {
        match self {
            Self::Wayland(surface) => Some(surface.clone()),
            Self::X11(surface) => surface.wl_surface(),
        }
    }
}

impl WaylandFocus for FocusTarget {
    fn wl_surface(&self) -> Option<Cow<'_, WlSurface>> {
        self.surface().map(Cow::Owned)
    }
}

impl IsAlive for FocusTarget {
    fn alive(&self) -> bool {
        match self {
            Self::Wayland(surface) => surface.alive(),
            Self::X11(surface) => surface.alive(),
        }
    }
}

impl KeyboardTarget<State> for FocusTarget {
    fn enter(&self, seat: &Seat<State>, data: &mut State, keys: Vec<KeysymHandle<'_>>, serial: Serial) {
        match self {
            Self::Wayland(surface) => KeyboardTarget::enter(surface, seat, data, keys, serial),
            Self::X11(surface) => KeyboardTarget::enter(surface, seat, data, keys, serial),
        }
    }

    fn leave(&self, seat: &Seat<State>, data: &mut State, serial: Serial) {
        match self {
            Self::Wayland(surface) => KeyboardTarget::leave(surface, seat, data, serial),
            Self::X11(surface) => KeyboardTarget::leave(surface, seat, data, serial),
        }
    }

    fn key(
        &self,
        seat: &Seat<State>,
        data: &mut State,
        key: KeysymHandle<'_>,
        state: smithay::backend::input::KeyState,
        serial: Serial,
        time: smithay::backend::input::InputTime,
    ) {
        match self {
            Self::Wayland(surface) => KeyboardTarget::key(surface, seat, data, key, state, serial, time),
            Self::X11(surface) => KeyboardTarget::key(surface, seat, data, key, state, serial, time),
        }
    }

    fn modifiers(&self, seat: &Seat<State>, data: &mut State, modifiers: ModifiersState, serial: Serial) {
        match self {
            Self::Wayland(surface) => KeyboardTarget::modifiers(surface, seat, data, modifiers, serial),
            Self::X11(surface) => KeyboardTarget::modifiers(surface, seat, data, modifiers, serial),
        }
    }
}

/// Starts Xwayland on X display `display`; the window manager attaches once it is ready.
pub(super) fn start(state: &State, handle: &LoopHandle<'static, State>, display: u32) -> anyhow::Result<()> {
    // `-shm`: the compositor reads shared memory buffers only. `-ac`: apps of the user distros run
    // as other users than the system distro's, so access control is off, as with WSLg's Weston.
    let (xwayland, client) = XWayland::spawn(
        &state.display_handle,
        display,
        std::iter::empty::<(String, String)>(),
        ["-shm", "-ac"],
        true,
        Stdio::null(),
        Stdio::inherit(),
        |_| (),
    )
    .map_err(|error| anyhow::anyhow!("start Xwayland: {error}"))?;
    let loop_handle = handle.clone();
    handle
        .insert_source(xwayland, move |event, _, state| match event {
            XWaylandEvent::Ready {
                x11_socket,
                display_number,
            } => match X11Wm::start_wm(loop_handle.clone(), &state.display_handle, x11_socket, client.clone()) {
                Ok(wm) => {
                    info!(display = display_number, "Xwayland is ready");
                    state.xwm = Some(wm);
                }
                Err(error) => warn!(%error, "Could not start the X11 window manager"),
            },
            XWaylandEvent::Error => warn!("Xwayland failed to start"),
        })
        .map_err(|error| anyhow::anyhow!("watch Xwayland: {error}"))?;
    Ok(())
}

impl State {
    /// The X11 window of `surface`, and whether it is an override-redirect pop-up.
    pub(super) fn x11_of(&self, surface: &WlSurface) -> Option<(X11Surface, bool)> {
        match self.windows.get(surface) {
            Some(Window {
                role: Role::X11 { surface, popup },
                ..
            }) => Some((surface.clone(), *popup)),
            _ => None,
        }
    }

    /// Makes `window` the active X11 window and raises it among X11 windows.
    pub(super) fn activate_x11(&mut self, window: &X11Surface) {
        if let Some(previous) = self.active_x11.take()
            && previous != *window
        {
            let _ = previous.set_activated(false);
        }
        let _ = window.set_activated(true);
        if let Some(xwm) = self.xwm.as_mut() {
            let _ = xwm.raise_window(window);
        }
        self.active_x11 = Some(window.clone());
    }

    /// What to add to a position on the compositor's desktop to get its X11 position: X11 places
    /// windows from the top-left corner of Xwayland's screen, which is the client desktop's, while
    /// the compositor places them from the primary monitor's. A monitor left of or above the
    /// primary gives its windows negative positions, which X11 has no screen for: Xwayland keeps
    /// the pointer on its screen, so such windows would get no pointer input. Weston, too, places
    /// X11 windows from the desktop's corner.
    pub(super) fn x11_offset(&self) -> Point<i32, Logical> {
        let (left, top) = crate::ClientMonitor::desktop_origin(&self.client_monitors);
        let scale = self.events.scale();
        (-crate::scale::down(left, scale), -crate::scale::down(top, scale)).into()
    }

    /// Moves and sizes an X11 window, which X11 clients need to know to place their own menus.
    /// `x` and `y` are on the compositor's desktop; `offset` is [`Self::x11_offset`].
    pub(super) fn configure_x11(
        window: &X11Surface,
        offset: Point<i32, Logical>,
        x: i32,
        y: i32,
        width: u32,
        height: u32,
    ) {
        let rect = Rectangle::new(
            Point::from((x, y)) + offset,
            (to_i32(width).max(1), to_i32(height).max(1)).into(),
        );
        if let Err(error) = window.configure(rect) {
            debug!(%error, "Could not configure an X11 window");
        }
    }

    /// Where an X11 window of `size` at `loc` on the compositor's desktop goes to be on a monitor:
    /// inside the work area of the monitor nearest it, with its title bar, `title` pixels above
    /// its content, if it has one. The near edges win when it does not fit.
    pub(super) fn fit_on_monitor(
        &self,
        loc: Point<i32, Logical>,
        size: Size<i32, Logical>,
        title: i32,
    ) -> Point<i32, Logical> {
        let frame = Rectangle::new((loc.x, loc.y - title).into(), (size.w, size.h + title).into());
        let (area, _) = self.areas_at(frame);
        let fit = |position: i32, length: i32, start: i32, room: i32| position.min(start + room - length).max(start);
        (
            fit(frame.loc.x, frame.size.w, area.loc.x, area.size.w),
            fit(frame.loc.y, frame.size.h, area.loc.y, area.size.h) + title,
        )
            .into()
    }

    /// Configures every X11 window again after the X11 offset changed from `previous`, as when the
    /// client's monitors changed, so that each stays where it shows.
    pub(super) fn shift_x11_windows(&mut self, previous: Point<i32, Logical>) {
        let offset = self.x11_offset();
        if offset == previous {
            return;
        }
        for window in self.windows.values() {
            if let Role::X11 { surface, .. } = &window.role {
                let size = surface.geometry().size;
                let _ = surface.configure(Rectangle::new(Point::from((window.x, window.y)) + offset, size));
            }
        }
    }

    /// Minimizes, maximizes or restores an X11 window.
    pub(super) fn set_show_x11(&mut self, surface: &WlSurface, window: &X11Surface, show: WindowShow) {
        let (work_area, desktop) = self.window_areas(surface);
        let offset = self.x11_offset();
        let to_x11 = |rect: Rectangle<i32, Logical>| Rectangle::new(rect.loc + offset, rect.size);
        let Some(entry) = self.windows.get_mut(surface) else {
            return;
        };
        if entry.show == show {
            return;
        }
        let id = entry.id;
        let previous = entry.show;
        entry.show = show;
        match show {
            WindowShow::Minimized => {}
            WindowShow::Maximized => {
                entry.restore = Some((entry.x, entry.y, (to_i32(entry.width), to_i32(entry.height)).into()));
                // The content goes under the title bar, if the window has one.
                let title = entry.title_height();
                let area = Rectangle::new(
                    (work_area.loc.x, work_area.loc.y + title).into(),
                    (work_area.size.w, work_area.size.h - title).into(),
                );
                entry.show_area = Some(work_area);
                entry.x = area.loc.x;
                entry.y = area.loc.y;
                let _ = window.set_maximized(true);
                let _ = window.configure(to_x11(area));
                let _ = self.events.send(WindowEvent::Moved {
                    id,
                    x: entry.x,
                    y: entry.y,
                });
            }
            WindowShow::Fullscreen => {
                if previous != WindowShow::Maximized {
                    entry.restore = Some((entry.x, entry.y, (to_i32(entry.width), to_i32(entry.height)).into()));
                }
                entry.show_area = Some(desktop);
                entry.x = desktop.loc.x;
                entry.y = desktop.loc.y;
                let _ = window.set_fullscreen(true);
                let _ = window.configure(to_x11(desktop));
                let _ = self.events.send(WindowEvent::Moved {
                    id,
                    x: entry.x,
                    y: entry.y,
                });
            }
            WindowShow::Normal => {
                if previous == WindowShow::Minimized && window.is_fullscreen() {
                    entry.show = WindowShow::Fullscreen;
                } else if previous == WindowShow::Minimized && window.is_maximized() {
                    entry.show = WindowShow::Maximized;
                } else if let Some((x, y, size)) = entry.restore.take() {
                    entry.x = x;
                    entry.y = y;
                    let _ = window.set_fullscreen(false);
                    let _ = window.set_maximized(false);
                    let _ = window.configure(to_x11(Rectangle::new((x, y).into(), size)));
                    let _ = self.events.send(WindowEvent::Moved { id, x, y });
                }
            }
        }
        let show = entry.show;
        debug!(id, ?show, "X11 window show state");
        let _ = self.events.send(WindowEvent::Shown { id, show });
    }

    /// Tracks a mapped X11 window, now if Xwayland has associated its surface, else when it does.
    fn map_x11(&mut self, window: X11Surface) {
        match window.wl_surface() {
            Some(surface) => self.add_x11_window(&surface, window),
            None => {
                if !self.x11_unassociated.contains(&window) {
                    self.x11_unassociated.push(window);
                }
            }
        }
    }

    /// Adds a mapped X11 window whose surface Xwayland associated, if it is waiting for that.
    pub(super) fn associate_x11(&mut self, surface: &WlSurface) {
        let Some(index) = self
            .x11_unassociated
            .iter()
            .position(|window| window.wl_surface().as_ref() == Some(surface))
        else {
            return;
        };
        let window = self.x11_unassociated.remove(index);
        self.add_x11_window(surface, window);
    }

    fn add_x11_window(&mut self, surface: &WlSurface, window: X11Surface) {
        if self.windows.contains_key(surface) {
            return;
        }
        let popup = window.is_override_redirect();
        // `last_configure` holds where the window is: where this window manager configured it, or
        // for an override-redirect window, where it created itself. (`geometry` has no position.)
        let mut geometry = window.last_configure();
        geometry.loc -= self.x11_offset();
        let title = window.title();
        let parent = if popup {
            self.active_x11
                .as_ref()
                .and_then(X11Surface::wl_surface)
                .and_then(|active| self.windows.get(&active))
                .map(|active| active.id)
        } else {
            // A dialog belongs to the window it is transient for.
            window.is_transient_for().and_then(|owner| {
                self.windows
                    .values()
                    .find(|entry| matches!(&entry.role, Role::X11 { surface, .. } if surface.window_id() == owner))
                    .map(|entry| entry.id)
            })
        };
        self.new_window(
            surface,
            Role::X11 {
                surface: window.clone(),
                popup,
            },
            title,
            geometry.loc.x,
            geometry.loc.y,
            parent,
        );
        // An X11 window's class names its app, as a Wayland app ID does.
        let class = window.class();
        if !popup
            && !class.is_empty()
            && let Some(entry) = self.windows.get_mut(surface)
        {
            entry.app_id.clone_from(&class);
            let _ = self.events.send(WindowEvent::AppId {
                id: entry.id,
                app_id: class,
            });
        }
        if popup {
            self.stack.push(surface.clone());
        } else {
            self.focus(surface, SERIAL_COUNTER.next_serial());
        }
        // Its first content may have come before Xwayland told which window the surface is: an
        // app that draws once, such as xev, would otherwise never show.
        if let Some((width, height, pixels)) = self.surface_pixels.remove(surface) {
            let scale = self.events.scale();
            if let Some(entry) = self.windows.get_mut(surface) {
                entry.width = crate::scale::down_size(width, scale);
                entry.height = crate::scale::down_size(height, scale);
                entry.pixels = Some((width, height, pixels));
            }
            self.present_composite(surface);
        }
    }

    fn forget_x11(&mut self, window: &X11Surface) {
        self.x11_unassociated.retain(|other| other != window);
        if self.active_x11.as_ref() == Some(window) {
            self.active_x11 = None;
        }
        let surface = self
            .windows
            .iter()
            .find(|(_, entry)| matches!(&entry.role, Role::X11 { surface, .. } if surface == window))
            .map(|(surface, _)| surface.clone());
        if let Some(surface) = surface {
            self.remove_window(&surface);
        }
    }

    fn x11_surface_of(&self, window: &X11Surface) -> Option<WlSurface> {
        self.windows
            .iter()
            .find(|(_, entry)| matches!(&entry.role, Role::X11 { surface, .. } if surface == window))
            .map(|(surface, _)| surface.clone())
    }
}

impl XWaylandShellHandler for State {
    fn xwayland_shell_state(&mut self) -> &mut XWaylandShellState {
        &mut self.xwayland_shell_state
    }

    fn surface_associated(&mut self, _xwm: XwmId, wl_surface: WlSurface, _window: X11Surface) {
        debug!(surface = ?wl_surface.id(), "Xwayland associated a surface");
        self.associate_x11(&wl_surface);
    }
}

impl DndGrabHandler for State {
    fn dropped(
        &mut self,
        _target: Option<smithay::input::dnd::DndTarget<'_, Self>>,
        _validated: bool,
        _seat: smithay::input::Seat<Self>,
        _location: Point<f64, Logical>,
    ) {
        self.end_drag_icon();
    }

    fn cancelled(&mut self, _seat: smithay::input::Seat<Self>, _location: Point<f64, Logical>) {
        self.end_drag_icon();
    }
}

impl XwmHandler for State {
    fn xwm_state(&mut self, _xwm: XwmId) -> &mut X11Wm {
        self.xwm
            .as_mut()
            .expect("X11 events come only from a started window manager")
    }

    fn new_window(&mut self, _xwm: XwmId, _window: X11Surface) {}

    fn new_override_redirect_window(&mut self, _xwm: XwmId, _window: X11Surface) {}

    fn allow_selection_access(&mut self, _xwm: XwmId, selection: SelectionTarget) -> bool {
        // X11 apps share the clipboard with Wayland apps and the RDP client.
        selection == SelectionTarget::Clipboard
    }

    /// An X11 app pastes the clipboard, which is a Wayland app's or the RDP client's.
    fn send_selection(&mut self, _xwm: XwmId, selection: SelectionTarget, mime_type: String, fd: OwnedFd) {
        if selection != SelectionTarget::Clipboard {
            return;
        }
        let owner = current_data_device_selection_userdata(&self.seat).map(|owner| *owner);
        match owner {
            Some(super::SelectionOwner::Rdp) => self.paste_from_rdp(&mime_type, fd),
            // Xwayland serves its own apps.
            Some(super::SelectionOwner::X11) => {}
            None => {
                if let Err(error) = request_data_device_client_selection(&self.seat, mime_type, fd) {
                    debug!(?error, "Could not read the Wayland clipboard for X11");
                }
            }
        }
    }

    /// An X11 app copied: Wayland apps and the RDP client get it through the compositor.
    fn new_selection(&mut self, _xwm: XwmId, selection: SelectionTarget, mime_types: Vec<String>) {
        if selection != SelectionTarget::Clipboard {
            return;
        }
        self.x11_selection = true;
        set_data_device_selection(
            &self.display_handle,
            &self.seat,
            mime_types.clone(),
            super::SelectionOwner::X11,
        );
        self.linux_selection(&mime_types);
    }

    fn cleared_selection(&mut self, _xwm: XwmId, selection: SelectionTarget) {
        if selection == SelectionTarget::Clipboard && std::mem::take(&mut self.x11_selection) {
            clear_data_device_selection(&self.display_handle, &self.seat);
            self.linux_selection(&[]);
        }
    }

    fn map_window_request(&mut self, _xwm: XwmId, window: X11Surface) {
        if let Err(error) = window.set_mapped(true) {
            warn!(%error, "Could not map an X11 window");
            return;
        }
        // A dialog opens centered over the window it belongs to; other windows cascade like
        // Wayland toplevels. Either keeps the size the app asked for, and stays in the work area
        // with its title bar, if it has one.
        let size = window.geometry().size;
        let title = if wants_title_bar(&window) {
            to_i32(crate::decoration::TITLE_HEIGHT)
        } else {
            0
        };
        let owner = window.is_transient_for().and_then(|owner| {
            self.windows
                .values()
                .find(|entry| matches!(&entry.role, Role::X11 { surface, .. } if surface.window_id() == owner))
        });
        // A position the user or the app asked for (`-geometry`, a remembered position) wins.
        // The window asked for its place before mapping (configure requests land in
        // `last_configure`); the hints say whether it means it.
        let offset = self.x11_offset();
        let requested = window
            .size_hints()
            .and_then(|hints| hints.position)
            .map(|_| window.last_configure().loc - offset);
        let (x, y) = match (requested, owner) {
            (Some(loc), _) => (loc.x, loc.y),
            (None, Some(owner)) => (
                owner.x + (to_i32(owner.width) - size.w) / 2,
                owner.y + (to_i32(owner.height) - size.h) / 2,
            ),
            (None, None) => {
                let toplevels = self
                    .windows
                    .values()
                    .filter(|entry| entry.toplevel().is_some() || matches!(entry.role, Role::X11 { popup: false, .. }))
                    .count();
                let cascade = i32::try_from(toplevels % 10).unwrap_or(0) * 30;
                (
                    self.work_area.loc.x + 100 + cascade,
                    self.work_area.loc.y + 80 + cascade,
                )
            }
        };
        let loc = self.fit_on_monitor((x, y).into(), size, title);
        let _ = window.configure(Rectangle::<i32, Logical>::new(loc + offset, size));
        debug!(title = %window.title(), ?loc, ?size, "X11 window mapped");
        self.map_x11(window);
    }

    fn mapped_override_redirect_window(&mut self, _xwm: XwmId, window: X11Surface) {
        self.map_x11(window);
    }

    fn unmapped_window(&mut self, _xwm: XwmId, window: X11Surface) {
        self.forget_x11(&window);
        if !window.is_override_redirect() {
            let _ = window.set_mapped(false);
        }
    }

    fn destroyed_window(&mut self, _xwm: XwmId, window: X11Surface) {
        self.forget_x11(&window);
    }

    fn configure_request(
        &mut self,
        _xwm: XwmId,
        window: X11Surface,
        x: Option<i32>,
        y: Option<i32>,
        w: Option<u32>,
        h: Option<u32>,
        _reorder: Option<Reorder>,
    ) {
        // A mapped window keeps its place; one not shown yet may also choose it, on a monitor: an
        // app may ask for a place it remembers from another monitor layout.
        let mapped = self.x11_surface_of(&window).is_some();
        let mut geometry = window.last_configure();
        if let Some(w) = w {
            geometry.size.w = to_i32(w);
        }
        if let Some(h) = h {
            geometry.size.h = to_i32(h);
        }
        if !mapped && (x.is_some() || y.is_some()) {
            let offset = self.x11_offset();
            let requested = Point::from((x.unwrap_or(geometry.loc.x), y.unwrap_or(geometry.loc.y))) - offset;
            let title = if wants_title_bar(&window) {
                to_i32(crate::decoration::TITLE_HEIGHT)
            } else {
                0
            };
            geometry.loc = self.fit_on_monitor(requested, geometry.size, title) + offset;
        }
        let _ = window.configure(geometry);
    }

    fn configure_notify(
        &mut self,
        _xwm: XwmId,
        window: X11Surface,
        geometry: Rectangle<i32, Logical>,
        _above: Option<u32>,
    ) {
        // Override-redirect windows place themselves.
        if !window.is_override_redirect() {
            return;
        }
        let Some(surface) = self.x11_surface_of(&window) else {
            return;
        };
        let loc = geometry.loc - self.x11_offset();
        if let Some(entry) = self.windows.get_mut(&surface)
            && (entry.x, entry.y) != (loc.x, loc.y)
        {
            entry.x = loc.x;
            entry.y = loc.y;
            let _ = self.events.send(WindowEvent::Moved {
                id: entry.id,
                x: entry.x,
                y: entry.y,
            });
        }
    }

    fn property_notify(&mut self, _xwm: XwmId, window: X11Surface, property: WmWindowProperty) {
        if property != WmWindowProperty::Title {
            return;
        }
        let Some(surface) = self.x11_surface_of(&window) else {
            return;
        };
        if let Some(entry) = self.windows.get_mut(&surface) {
            entry.title = window.title();
            let _ = self.events.send(WindowEvent::Title {
                id: entry.id,
                title: entry.title.clone(),
            });
        }
    }

    fn maximize_request(&mut self, _xwm: XwmId, window: X11Surface) {
        if let Some(surface) = self.x11_surface_of(&window) {
            self.set_show_x11(&surface, &window, WindowShow::Maximized);
        }
    }

    fn unmaximize_request(&mut self, _xwm: XwmId, window: X11Surface) {
        if let Some(surface) = self.x11_surface_of(&window) {
            self.set_show_x11(&surface, &window, WindowShow::Normal);
        }
    }

    fn fullscreen_request(&mut self, _xwm: XwmId, window: X11Surface) {
        if let Some(surface) = self.x11_surface_of(&window) {
            self.set_show_x11(&surface, &window, WindowShow::Fullscreen);
        }
    }

    fn unfullscreen_request(&mut self, _xwm: XwmId, window: X11Surface) {
        if let Some(surface) = self.x11_surface_of(&window) {
            self.set_show_x11(&surface, &window, WindowShow::Normal);
        }
    }

    fn minimize_request(&mut self, _xwm: XwmId, window: X11Surface) {
        if let Some(surface) = self.x11_surface_of(&window) {
            self.set_show_x11(&surface, &window, WindowShow::Minimized);
        }
    }

    fn resize_request(&mut self, _xwm: XwmId, window: X11Surface, _button: u32, edge: ResizeEdge) {
        let kind = match edge {
            ResizeEdge::Top => MoveSizeType::Top,
            ResizeEdge::Bottom => MoveSizeType::Bottom,
            ResizeEdge::Left => MoveSizeType::Left,
            ResizeEdge::Right => MoveSizeType::Right,
            ResizeEdge::TopLeft => MoveSizeType::TopLeft,
            ResizeEdge::TopRight => MoveSizeType::TopRight,
            ResizeEdge::BottomLeft => MoveSizeType::BottomLeft,
            ResizeEdge::BottomRight => MoveSizeType::BottomRight,
        };
        if let Some(surface) = self.x11_surface_of(&window) {
            self.start_move_size(&surface, kind);
        }
    }

    fn move_request(&mut self, _xwm: XwmId, window: X11Surface, _button: u32) {
        if let Some(surface) = self.x11_surface_of(&window) {
            self.start_move_size(&surface, MoveSizeType::Move);
        }
    }

    fn active_window_request(
        &mut self,
        _xwm: XwmId,
        window: X11Surface,
        _timestamp: u32,
        _currently_active_window: Option<X11Surface>,
    ) {
        if let Some(surface) = self.x11_surface_of(&window) {
            self.focus(&surface, SERIAL_COUNTER.next_serial());
        }
    }
}
