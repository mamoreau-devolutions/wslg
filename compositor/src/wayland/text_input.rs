//! Where apps take text: `zwp_text_input_v3`, so that the RDP client's input method opens its
//! composition and candidate windows at the focused app's text cursor.
//!
//! The compositor acts as no input method: apps keep receiving keys, and text the client composes
//! still reaches them as keys ([`super::unicode`]). Apps only report their text cursor through
//! this protocol, while it is enabled on the surface with keyboard focus.

use smithay::reexports::wayland_protocols::wp::text_input::zv3::server::zwp_text_input_manager_v3::{
    self, ZwpTextInputManagerV3,
};
use smithay::reexports::wayland_protocols::wp::text_input::zv3::server::zwp_text_input_v3::{self, ZwpTextInputV3};
use smithay::reexports::wayland_server::backend::ClientId;
use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;
use smithay::reexports::wayland_server::{Client, DataInit, DisplayHandle, New, Resource};
use smithay::utils::{Logical, Rectangle};
use smithay::wayland::{Dispatch2, GlobalDispatch2};

use super::State;

/// The version of `zwp_text_input_manager_v3` offered.
pub(super) const MANAGER_VERSION: u32 = 1;

/// Most text inputs tracked at once; apps make one per seat, so more is a misbehaving client.
const MAX_TEXT_INPUTS: usize = 256;

/// User data of the `zwp_text_input_manager_v3` global and its instances.
pub(super) struct TextInputManagerGlobal;

/// User data of a `zwp_text_input_v3`.
pub(super) struct TextInputData;

/// State requested by a text input and applied on its next commit.
#[derive(Default)]
struct Pending {
    enable: Option<bool>,
    cursor: Option<Option<Rectangle<i32, Logical>>>,
}

struct Instance {
    resource: ZwpTextInputV3,
    pending: Pending,
    enabled: bool,
    /// The text cursor, relative to the focused surface.
    cursor: Option<Rectangle<i32, Logical>>,
}

/// Every text input apps made, and the surface they report for.
#[derive(Default)]
pub(super) struct TextInputs {
    instances: Vec<Instance>,
    focus: Option<WlSurface>,
}

impl TextInputs {
    /// Follows the keyboard focus: text inputs of the client that had it leave its surface, and
    /// those of the client that gets it enter the new one.
    pub(super) fn set_focus(&mut self, focus: Option<WlSurface>) {
        if self.focus == focus {
            return;
        }
        if let Some(old) = self.focus.take() {
            for instance in self.instances_of(&old) {
                instance.resource.leave(&old);
                // Leaving disables the text input until its app enables it again.
                instance.enabled = false;
                instance.cursor = None;
                instance.pending = Pending::default();
            }
        }
        if let Some(new) = &focus {
            for instance in self.instances_of(new) {
                instance.resource.enter(new);
            }
        }
        self.focus = focus;
    }

    /// The focused surface and its text cursor, relative to it, while an app of that surface has
    /// its text input enabled and has reported where the cursor is.
    pub(super) fn cursor(&self) -> Option<(&WlSurface, Rectangle<i32, Logical>)> {
        let focus = self.focus.as_ref()?;
        self.instances
            .iter()
            .filter(|instance| instance.enabled && same_client(&instance.resource, focus))
            .find_map(|instance| instance.cursor)
            .map(|cursor| (focus, cursor))
    }

    fn instances_of<'a>(&'a mut self, surface: &'a WlSurface) -> impl Iterator<Item = &'a mut Instance> + 'a {
        self.instances
            .iter_mut()
            .filter(move |instance| same_client(&instance.resource, surface))
    }

    fn add(&mut self, resource: ZwpTextInputV3) {
        if self.instances.len() == MAX_TEXT_INPUTS {
            tracing::warn!("Ignoring a text input beyond the supported count");
            return;
        }
        if let Some(focus) = self.focus.as_ref().filter(|focus| same_client(&resource, focus)) {
            resource.enter(focus);
        }
        self.instances.push(Instance {
            resource,
            pending: Pending::default(),
            enabled: false,
            cursor: None,
        });
    }

    fn remove(&mut self, resource: &ZwpTextInputV3) {
        self.instances.retain(|instance| instance.resource != *resource);
    }

    /// Applies a request; returns whether a commit changed what [`Self::cursor`] reports.
    fn request(&mut self, resource: &ZwpTextInputV3, request: zwp_text_input_v3::Request) -> bool {
        let Some(instance) = self
            .instances
            .iter_mut()
            .find(|instance| instance.resource == *resource)
        else {
            return false;
        };
        match request {
            zwp_text_input_v3::Request::Enable => {
                // Enabling resets the state set before ([zwp_text_input_v3] enable).
                instance.pending = Pending {
                    enable: Some(true),
                    cursor: Some(None),
                };
            }
            zwp_text_input_v3::Request::Disable => instance.pending.enable = Some(false),
            zwp_text_input_v3::Request::SetCursorRectangle { x, y, width, height } => {
                // A caret can be a line, but a rectangle without area or with a negative size
                // shows no cursor.
                instance.pending.cursor = Some(
                    (width >= 0 && height >= 0 && (width > 0 || height > 0))
                        .then(|| Rectangle::new((x, y).into(), (width, height).into())),
                );
            }
            zwp_text_input_v3::Request::Commit => {
                let before = (instance.enabled, instance.cursor);
                let pending = core::mem::take(&mut instance.pending);
                if let Some(enable) = pending.enable {
                    instance.enabled = enable;
                }
                if let Some(cursor) = pending.cursor {
                    instance.cursor = cursor;
                }
                if !instance.enabled {
                    instance.cursor = None;
                }
                return before != (instance.enabled, instance.cursor);
            }
            // Surrounding text, its change cause and the content type matter to input methods,
            // which the compositor does not host.
            _ => {}
        }
        false
    }
}

fn same_client(resource: &ZwpTextInputV3, surface: &WlSurface) -> bool {
    resource.id().same_client_as(&surface.id())
}

impl GlobalDispatch2<ZwpTextInputManagerV3, State> for TextInputManagerGlobal {
    fn bind(
        &self,
        _state: &mut State,
        _handle: &DisplayHandle,
        _client: &Client,
        resource: New<ZwpTextInputManagerV3>,
        data_init: &mut DataInit<'_, State>,
    ) {
        data_init.init(resource, Self);
    }
}

impl Dispatch2<ZwpTextInputManagerV3, State> for TextInputManagerGlobal {
    fn request(
        &self,
        state: &mut State,
        _client: &Client,
        _resource: &ZwpTextInputManagerV3,
        request: zwp_text_input_manager_v3::Request,
        _dhandle: &DisplayHandle,
        data_init: &mut DataInit<'_, State>,
    ) {
        match request {
            // The compositor has one seat.
            zwp_text_input_manager_v3::Request::GetTextInput { id, seat: _ } => {
                let resource = data_init.init(id, TextInputData);
                state.text_inputs.add(resource);
            }
            zwp_text_input_manager_v3::Request::Destroy => {}
            _ => {}
        }
    }
}

impl Dispatch2<ZwpTextInputV3, State> for TextInputData {
    fn request(
        &self,
        state: &mut State,
        _client: &Client,
        resource: &ZwpTextInputV3,
        request: zwp_text_input_v3::Request,
        _dhandle: &DisplayHandle,
        _data_init: &mut DataInit<'_, State>,
    ) {
        if state.text_inputs.request(resource, request) {
            state.send_text_input();
        }
    }

    fn destroyed(&self, state: &mut State, _client: ClientId, resource: &ZwpTextInputV3) {
        state.text_inputs.remove(resource);
        state.send_text_input();
    }
}
