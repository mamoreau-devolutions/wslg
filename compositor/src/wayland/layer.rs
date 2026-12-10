//! Shell surfaces of the wlr layer-shell protocol: panels, docks, launchers, wallpapers and
//! notifications. Each becomes a frameless window at the place its anchors and margins give it on
//! the output, and stays in its layer: wallpapers and desktop icons below windows, panels above
//! them. On a desktop, what panels reserve as their exclusive zone is not part of the work area, so
//! windows maximize beside them.

use std::cmp::Reverse;

use smithay::reexports::wayland_server::protocol::wl_output::WlOutput;
use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;
use smithay::utils::{Logical, Point, Rectangle, Size};
use smithay::wayland::compositor::with_states;
use smithay::wayland::shell::wlr_layer::{
    Anchor, ExclusiveZone, KeyboardInteractivity, Layer, LayerSurface, LayerSurfaceData, Margins, WlrLayerShellHandler,
    WlrLayerShellState,
};
use smithay::wayland::shell::xdg::PopupSurface;
use tracing::debug;

use super::{Role, State, Window};
use crate::{WindowEvent, WindowShow};

/// What a layer surface asked for that places it, from its committed state.
#[derive(Debug, Clone, Copy)]
struct LayerRequest {
    anchor: Anchor,
    /// Zero along an axis leaves the size to the compositor.
    size: Size<i32, Logical>,
    margin: Margins,
    exclusive_zone: ExclusiveZone,
    exclusive_edge: Option<Anchor>,
}

/// Where a layer surface goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct LayerPlacement {
    /// The size to configure it with; zero along an axis leaves that size to the app.
    configure: Size<i32, Logical>,
    /// Where its top-left corner goes.
    location: Point<i32, Logical>,
    /// What is left of the output for other surfaces once its exclusive zone is taken out.
    usable: Rectangle<i32, Logical>,
}

/// The edge a surface anchored this way reserves its exclusive zone along: the one edge it is
/// anchored to, alone or with both edges beside it, or the edge it names when anchored to a
/// corner. Anchored otherwise, it reserves nothing.
fn exclusive_edge(anchor: Anchor, named: Option<Anchor>) -> Option<Anchor> {
    let edges = [Anchor::TOP, Anchor::BOTTOM, Anchor::LEFT, Anchor::RIGHT];
    if let Some(edge) = named.filter(|edge| edges.contains(edge) && anchor.contains(*edge)) {
        return Some(edge);
    }
    edges.into_iter().find(|&edge| {
        let beside = if edge.intersects(Anchor::TOP | Anchor::BOTTOM) {
            Anchor::LEFT | Anchor::RIGHT
        } else {
            Anchor::TOP | Anchor::BOTTOM
        };
        anchor == edge || anchor == edge | beside
    })
}

/// Places a layer surface on `output`: within `usable`, what the exclusive zones of other surfaces
/// leave, unless it asks to ignore them. `current` is the size of its latest content, which places
/// it along an axis whose size it chooses itself.
fn place_layer(
    request: &LayerRequest,
    output: Rectangle<i32, Logical>,
    usable: Rectangle<i32, Logical>,
    current: Size<i32, Logical>,
) -> LayerPlacement {
    let bounds = if matches!(request.exclusive_zone, ExclusiveZone::DontCare) {
        output
    } else {
        usable
    };
    let (anchor, margin) = (request.anchor, request.margin);
    // Along an axis, a surface anchored to both ends without a size of its own stretches between
    // them; otherwise it goes against the end it is anchored to, or in the middle.
    let axis = |start: i32, length: i32, near: bool, far: bool, margins: (i32, i32), requested: i32, current: i32| {
        if requested == 0 && near && far {
            let size = (length - margins.0 - margins.1).max(1);
            return (size, start + margins.0);
        }
        let size = if requested > 0 { requested } else { current };
        let position = match (near, far) {
            (true, false) => start + margins.0,
            (false, true) => start + length - size - margins.1,
            _ => start + (length - size) / 2,
        };
        (requested.max(0), position)
    };
    let (width, x) = axis(
        bounds.loc.x,
        bounds.size.w,
        anchor.contains(Anchor::LEFT),
        anchor.contains(Anchor::RIGHT),
        (margin.left, margin.right),
        request.size.w,
        current.w,
    );
    let (height, y) = axis(
        bounds.loc.y,
        bounds.size.h,
        anchor.contains(Anchor::TOP),
        anchor.contains(Anchor::BOTTOM),
        (margin.top, margin.bottom),
        request.size.h,
        current.h,
    );

    // The exclusive zone counts from the edge, past the margin there, as Sway takes it.
    let mut usable = usable;
    if let ExclusiveZone::Exclusive(zone) = request.exclusive_zone
        && let Some(edge) = exclusive_edge(anchor, request.exclusive_edge)
    {
        let zone = i32::try_from(zone).unwrap_or(i32::MAX);
        let take = |margin: i32, length: i32| zone.saturating_add(margin).clamp(0, length);
        if edge == Anchor::TOP {
            let taken = take(margin.top, usable.size.h);
            usable.loc.y += taken;
            usable.size.h -= taken;
        } else if edge == Anchor::BOTTOM {
            usable.size.h -= take(margin.bottom, usable.size.h);
        } else if edge == Anchor::LEFT {
            let taken = take(margin.left, usable.size.w);
            usable.loc.x += taken;
            usable.size.w -= taken;
        } else {
            usable.size.w -= take(margin.right, usable.size.w);
        }
    }
    LayerPlacement {
        configure: (width, height).into(),
        location: (x, y).into(),
        usable,
    }
}

/// Where windows of each kind stack, from the bottom up. Windows of the same rank keep their order.
mod rank {
    pub(super) const BACKGROUND: u8 = 0;
    pub(super) const BOTTOM: u8 = 1;
    pub(super) const WINDOWS: u8 = 2;
    pub(super) const TOP: u8 = 3;
    /// Fullscreen windows cover panels, and X11 menus stay above the windows they belong to.
    pub(super) const FULLSCREEN: u8 = 4;
    pub(super) const OVERLAY: u8 = 5;
}

fn layer_rank(layer: Layer) -> u8 {
    match layer {
        Layer::Background => rank::BACKGROUND,
        Layer::Bottom => rank::BOTTOM,
        Layer::Top => rank::TOP,
        Layer::Overlay => rank::OVERLAY,
    }
}

/// Whether a layer surface got its first configure.
pub(super) fn configured(surface: &WlSurface) -> bool {
    with_states(surface, |states| {
        states
            .data_map
            .get::<LayerSurfaceData>()
            .is_some_and(|data| data.lock().is_ok_and(|data| data.initial_configure_sent))
    })
}

impl State {
    /// The layer surface `surface` is, if it is one.
    pub(super) fn layer_of(&self, surface: &WlSurface) -> Option<LayerSurface> {
        match self.windows.get(surface) {
            Some(Window {
                role: Role::Layer(layer),
                ..
            }) => Some(layer.clone()),
            _ => None,
        }
    }

    /// The area layer surfaces are placed on: the desktop, or with RemoteApp the client's primary
    /// monitor.
    pub(super) fn layer_output(&self) -> Rectangle<i32, Logical> {
        if self.desktop_mode {
            return self.desktop;
        }
        self.client_monitors
            .iter()
            .find(|monitor| monitor.primary)
            .map_or(self.desktop, |monitor| self.desktop_rect_of(monitor))
    }

    /// Places every layer surface and, on a desktop, makes what their exclusive zones leave the work
    /// area. Surfaces that reserve a zone are placed first, from the top layer down, each beside
    /// those placed before it; the others go in what is left. Only shown surfaces reserve their
    /// zone.
    pub(super) fn arrange_layers(&mut self) {
        let output = self.layer_output();
        let mut layers: Vec<(&Window, LayerSurface)> = self
            .windows
            .values()
            .filter_map(|window| match &window.role {
                Role::Layer(layer) => Some((window, layer.clone())),
                _ => None,
            })
            .collect();
        layers.sort_by_cached_key(|(window, layer)| {
            let (exclusive, layer_rank) = layer.with_cached_state(|state| {
                (
                    matches!(state.exclusive_zone, ExclusiveZone::Exclusive(_)),
                    layer_rank(state.layer),
                )
            });
            (!exclusive, Reverse(layer_rank), window.id)
        });
        let layers: Vec<(u32, LayerSurface, bool, Size<i32, Logical>)> = layers
            .into_iter()
            .map(|(window, layer)| {
                let current = (super::to_i32(window.width), super::to_i32(window.height)).into();
                (window.id, layer, window.placed, current)
            })
            .collect();

        let mut usable = output;
        for (id, layer, shown, current) in layers {
            let surface = layer.wl_surface().clone();
            let request = layer.with_cached_state(|state| LayerRequest {
                anchor: state.anchor,
                size: state.size,
                margin: state.margin,
                exclusive_zone: state.exclusive_zone,
                exclusive_edge: state.exclusive_edge,
            });
            let placement = place_layer(&request, output, usable, current);
            if shown {
                usable = placement.usable;
            }
            layer.with_pending_state(|state| state.size = Some(placement.configure));
            // Its first configure answers its first commit.
            if configured(&surface) {
                layer.send_pending_configure();
            }
            let (x, y) = (placement.location.x, placement.location.y);
            if let Some(window) = self.windows.get_mut(&surface)
                && (window.x, window.y) != (x, y)
            {
                window.x = x;
                window.y = y;
                debug!(id, x, y, "Layer surface placed");
                let _ = self.events.send(WindowEvent::Moved { id, x, y });
                self.reposition_popups(&surface);
            }
        }

        // With RemoteApp the client's own desktop has panels, and its work area leaves them out.
        let work_area = if self.desktop_mode { usable } else { self.client_area };
        if work_area != self.work_area {
            self.work_area = work_area;
            debug!(work_area = ?self.work_area, "Work area");
            if self.desktop_mode {
                self.refit_maximized();
            }
        }
    }

    /// Where `surface` stacks: layer surfaces in their layer, below or above windows; fullscreen
    /// windows over panels; pop-ups with what they belong to, and those of layer surfaces above
    /// windows.
    fn stack_rank(&self, surface: &WlSurface) -> u8 {
        let root = self.root_of(surface);
        let Some(window) = self.windows.get(&root) else {
            return rank::WINDOWS;
        };
        match &window.role {
            Role::Layer(layer) => {
                let layer_rank = layer.with_cached_state(|state| layer_rank(state.layer));
                if root == *surface {
                    layer_rank
                } else {
                    layer_rank.max(rank::TOP)
                }
            }
            Role::X11 { popup: true, .. } => rank::FULLSCREEN,
            _ if window.show == WindowShow::Fullscreen => rank::FULLSCREEN,
            _ => rank::WINDOWS,
        }
    }

    /// Puts every window in its place in the stack by rank, keeping the order within each.
    pub(super) fn restack(&mut self) {
        let mut stack = std::mem::take(&mut self.stack);
        stack.sort_by_cached_key(|surface| self.stack_rank(surface));
        self.stack = stack;
    }

    /// Gives the keyboard to a layer surface that was clicked or that shows, if it takes it: some
    /// always, some on request, and panels never.
    pub(super) fn focus_layer(&mut self, layer: &LayerSurface, surface: &WlSurface, serial: smithay::utils::Serial) {
        let interactivity = layer.with_cached_state(|state| state.keyboard_interactivity);
        if matches!(interactivity, KeyboardInteractivity::None) {
            return;
        }
        if let Some(keyboard) = self.seat.get_keyboard() {
            keyboard.set_focus(self, Some(super::FocusTarget::Wayland(surface.clone())), serial);
        }
    }

    /// Whether a layer surface takes the keyboard as soon as it shows: a lock screen or a launcher
    /// above windows that wants all of it.
    pub(super) fn layer_grabs_keyboard(layer: &LayerSurface) -> bool {
        layer.with_cached_state(|state| {
            matches!(state.keyboard_interactivity, KeyboardInteractivity::Exclusive)
                && matches!(state.layer, Layer::Top | Layer::Overlay)
        })
    }
}

impl WlrLayerShellHandler for State {
    fn shell_state(&mut self) -> &mut WlrLayerShellState {
        &mut self.layer_shell_state
    }

    fn new_layer_surface(&mut self, surface: LayerSurface, _output: Option<WlOutput>, layer: Layer, namespace: String) {
        // The desktop is the only output. The surface is placed when it commits what it wants.
        debug!(?layer, %namespace, "New layer surface");
        let wl_surface = surface.wl_surface().clone();
        self.new_window(&wl_surface, Role::Layer(surface), namespace, 0, 0, None);
        self.stack.push(wl_surface);
    }

    fn new_popup(&mut self, parent: LayerSurface, popup: PopupSurface) {
        let positioner = popup.with_pending_state(|state| state.positioner);
        self.add_popup(popup, parent.wl_surface().clone(), positioner);
    }

    fn layer_destroyed(&mut self, surface: LayerSurface) {
        self.remove_window(surface.wl_surface());
        self.arrange_layers();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rect(x: i32, y: i32, width: i32, height: i32) -> Rectangle<i32, Logical> {
        Rectangle::new((x, y).into(), (width, height).into())
    }

    fn request(anchor: Anchor, size: (i32, i32), exclusive_zone: ExclusiveZone) -> LayerRequest {
        LayerRequest {
            anchor,
            size: size.into(),
            margin: Margins::default(),
            exclusive_zone,
            exclusive_edge: None,
        }
    }

    fn output() -> Rectangle<i32, Logical> {
        rect(0, 0, 1920, 1080)
    }

    // wlr-layer-shell-unstable-v1, zwlr_layer_surface_v1.set_size: "If you pass 0 for either
    // value, the compositor will assign it and inform you of the assignment in the configure
    // event. You must set your anchor to opposite edges in the dimensions you omit". A bar
    // anchored to the top and both sides takes the output's width, and with set_exclusive_zone
    // ("the size of the zone in the direction of the anchored edge") keeps windows below it.
    #[test]
    fn a_top_bar_spans_the_output_and_reserves_its_height() {
        let bar = request(
            Anchor::TOP | Anchor::LEFT | Anchor::RIGHT,
            (0, 30),
            ExclusiveZone::Exclusive(30),
        );
        let placement = place_layer(&bar, output(), output(), (0, 0).into());
        assert_eq!(placement.configure, (1920, 30).into());
        assert_eq!(placement.location, (0, 0).into());
        assert_eq!(placement.usable, rect(0, 30, 1920, 1050));
    }

    // set_exclusive_zone: "A positive value is only meaningful if the surface is anchored to one
    // edge or an edge and both perpendicular edges. If the surface is not anchored, anchored to
    // only two perpendicular edges (a corner), anchored to only two parallel edges or anchored to
    // all edges, a positive value will be treated the same as zero." set_exclusive_edge (version
    // 5) names the edge of a corner.
    #[test]
    fn only_a_surface_against_one_edge_reserves_a_zone() {
        assert_eq!(exclusive_edge(Anchor::BOTTOM, None), Some(Anchor::BOTTOM));
        assert_eq!(
            exclusive_edge(Anchor::LEFT | Anchor::TOP | Anchor::BOTTOM, None),
            Some(Anchor::LEFT)
        );
        assert_eq!(exclusive_edge(Anchor::TOP | Anchor::LEFT, None), None);
        assert_eq!(exclusive_edge(Anchor::LEFT | Anchor::RIGHT, None), None);
        assert_eq!(exclusive_edge(Anchor::all(), None), None);
        assert_eq!(exclusive_edge(Anchor::empty(), None), None);
        assert_eq!(
            exclusive_edge(Anchor::TOP | Anchor::LEFT, Some(Anchor::LEFT)),
            Some(Anchor::LEFT)
        );
        assert_eq!(exclusive_edge(Anchor::TOP, Some(Anchor::LEFT)), Some(Anchor::TOP));
    }

    // set_exclusive_zone: "the surface will be positioned relative to the edges of other surfaces'
    // exclusive zones unless the exclusive zone is -1, in which case it is positioned relative to
    // the output edges". A second bar goes below the first; a wallpaper ignores both.
    #[test]
    fn surfaces_go_beside_other_zones_unless_they_ignore_them() {
        let usable = rect(0, 30, 1920, 1050);
        let second = request(
            Anchor::TOP | Anchor::LEFT | Anchor::RIGHT,
            (0, 20),
            ExclusiveZone::Exclusive(20),
        );
        let placement = place_layer(&second, output(), usable, (0, 0).into());
        assert_eq!(placement.location, (0, 30).into());
        assert_eq!(placement.usable, rect(0, 50, 1920, 1030));

        let wallpaper = request(Anchor::all(), (0, 0), ExclusiveZone::DontCare);
        let placement = place_layer(&wallpaper, output(), usable, (0, 0).into());
        assert_eq!(placement.configure, (1920, 1080).into());
        assert_eq!(placement.location, (0, 0).into());
        assert_eq!(placement.usable, usable);
    }

    // set_anchor: "If two orthogonal edges are specified (e.g. 'top' and 'left'), then the anchor
    // point will be the intersection of the edges (e.g. the top left corner of the output);
    // otherwise the anchor point will be centered on that edge, or in the center if none is
    // specified." set_margin: "Requests that the surface be placed some distance away from the
    // anchor point on the output". A surface that sizes itself is placed by its content's size.
    #[test]
    fn anchors_and_margins_place_a_surface() {
        let mut corner = request(Anchor::BOTTOM | Anchor::RIGHT, (200, 100), ExclusiveZone::Neutral);
        corner.margin = Margins {
            top: 0,
            right: 10,
            bottom: 20,
            left: 0,
        };
        let placement = place_layer(&corner, output(), output(), (0, 0).into());
        assert_eq!(placement.configure, (200, 100).into());
        assert_eq!(placement.location, (1920 - 200 - 10, 1080 - 100 - 20).into());

        let centered = request(Anchor::empty(), (0, 0), ExclusiveZone::Neutral);
        let placement = place_layer(&centered, output(), output(), (400, 300).into());
        assert_eq!(placement.configure, (0, 0).into());
        assert_eq!(placement.location, (760, 390).into());
    }

    // set_exclusive_zone: the zone is measured from the anchored edge; Sway and Smithay count the
    // margin on that edge into it, so a floating bar keeps windows clear of the gap above it too.
    #[test]
    fn a_bottom_bar_reserves_its_margin_too() {
        let mut bar = request(
            Anchor::BOTTOM | Anchor::LEFT | Anchor::RIGHT,
            (0, 40),
            ExclusiveZone::Exclusive(40),
        );
        bar.margin.bottom = 8;
        let placement = place_layer(&bar, output(), output(), (0, 0).into());
        assert_eq!(placement.location, (0, 1080 - 40 - 8).into());
        assert_eq!(placement.usable, rect(0, 0, 1920, 1080 - 48));
    }
}
