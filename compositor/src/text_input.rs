//! The text input channels ([MS-RDPETXT]): where the app with the keyboard takes text, so that the
//! client's input method opens its composition and candidate windows at the app's text cursor.
//!
//! RemoteApp has no caret position of its own. The compositor is a minimal text input server: the
//! window with the text cursor is a `TextInputClient` (its window ID) with one edit control, which
//! gains focus with the cursor's bounds and reports each move of the cursor as a geometry change.
//! Text keeps reaching apps as keys, so the server never edits text for the client.
//!
//! [MS-RDPETXT]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpetxt/

use std::sync::{Mutex, MutexGuard, PoisonError};

use ironrdp_rdpetxt::pdu::{
    AcknowledgeRemoteOperationPdu, ClientPdu, EditControlFocusPdu, EditControlInfo, EditControlRange,
    GeometryChangedPdu, RegisterRemoteEditControlPdu, ServerPdu, TextInputRect, TextString,
    UnregisterRemoteEditControlPdu,
};
use ironrdp_rdpetxt::server::{OpenChannel, TextInputServer, TextInputServerHandler};
use ironrdp_server::{ServerEvent, TextInputServerHandle};
use tokio::sync::mpsc::UnboundedSender;
use tracing::{trace, warn};

/// The one edit control of each window.
const EDIT_CONTROL_ID: u32 = 1;

/// Takes what the client sends: acknowledgements, which need no answer, and mode updates, which
/// complete at once since geometry changes go out whatever the client asks for.
pub(crate) struct Handler {
    /// Tells the session that replies are queued and wait for a flush.
    replies: UnboundedSender<()>,
}

impl Handler {
    pub(crate) fn new(replies: UnboundedSender<()>) -> Self {
        Self { replies }
    }
}

impl TextInputServerHandler for Handler {
    fn client_pdu(&mut self, pdu: ClientPdu) -> Vec<ServerPdu> {
        trace!(?pdu, "Text input PDU from the client");
        let replies = acknowledge(pdu);
        if !replies.is_empty() {
            // The server holds its lock while it queues these replies, so the session's flush,
            // which takes the same lock, finds them queued.
            let _ = self.replies.send(());
        }
        replies
    }
}

/// The replies to a client PDU: the operation of a mode update is reported back when the update
/// completes (MS-RDPETXT 2.2.2.19).
fn acknowledge(pdu: ClientPdu) -> Vec<ServerPdu> {
    match pdu {
        ClientPdu::UpdateMode(update) => {
            vec![ServerPdu::AcknowledgeRemoteOperation(AcknowledgeRemoteOperationPdu {
                text_input_client_id: update.text_input_client_id,
                edit_control_id: update.edit_control_id,
                operation_id: update.operation_id,
                error_code: 0,
            })]
        }
        _ => Vec::new(),
    }
}

/// Where the client's input method is told text goes: the window, its app's name, and the text
/// cursor in the coordinates window orders place windows with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Target {
    pub(crate) window_id: u32,
    pub(crate) app_name: String,
    pub(crate) bounds: TextInputRect,
}

/// The text input state of the session.
pub(crate) struct TextInput {
    handle: TextInputServerHandle,
    /// The opening of the channel whose client `focus` describes.
    opening: Option<OpenChannel>,
    focus: Focus,
}

impl TextInput {
    pub(crate) fn new(handle: TextInputServerHandle) -> Self {
        Self {
            handle,
            opening: None,
            focus: Focus::default(),
        }
    }

    /// Queues what tells the client that text now goes to `target`, or nowhere, and returns true
    /// when something waits for [`Self::flush`].
    pub(crate) fn update(&mut self, target: Option<&Target>) -> bool {
        let opening = lock(self.handle.server()).open_channel();
        let Some(opening) = opening else {
            self.opening = None;
            self.focus = Focus::default();
            return false;
        };
        if !self.opening.as_ref().is_some_and(OpenChannel::is_current) {
            // A new opening, as with each connection: its client knows of no edit control yet.
            self.focus = Focus::default();
            self.opening = Some(opening);
        }
        let pdus = self.focus.pdus(target);
        if pdus.is_empty() {
            return false;
        }
        for pdu in pdus {
            if self.handle.send(pdu).is_err() {
                warn!("Too many text input PDUs are queued; dropping one");
            }
        }
        true
    }

    /// Sends what is queued for the client, in the background.
    pub(crate) fn flush(&self, events: &UnboundedSender<ServerEvent>) {
        let handle = self.handle.clone();
        let events = events.clone();
        tokio::spawn(async move {
            if let Err(error) = handle.flush(&events).await {
                warn!(%error, "Could not send text input PDUs");
            }
        });
    }
}

/// What the client was told of the edit controls.
#[derive(Default)]
struct Focus {
    /// The window whose edit control has focus on the client, and the bounds it last got.
    sent: Option<(u32, TextInputRect)>,
    next_operation_id: u32,
}

impl Focus {
    /// The PDUs that move the client's focus from the edit control it has to `target`'s.
    fn pdus(&mut self, target: Option<&Target>) -> Vec<ServerPdu> {
        let mut pdus = Vec::new();
        match (self.sent, target) {
            (Some((window_id, bounds)), Some(target)) if window_id == target.window_id => {
                if bounds != target.bounds {
                    pdus.push(geometry(target));
                }
            }
            (sent, target) => {
                if let Some((window_id, bounds)) = sent {
                    pdus.push(focus(window_id, bounds, false));
                    pdus.push(ServerPdu::UnregisterRemoteEditControl(UnregisterRemoteEditControlPdu {
                        text_input_client_id: window_id,
                        edit_control_id: EDIT_CONTROL_ID,
                    }));
                }
                if let Some(target) = target {
                    self.next_operation_id = self.next_operation_id.wrapping_add(1).max(1);
                    pdus.push(ServerPdu::RegisterRemoteEditControl(RegisterRemoteEditControlPdu {
                        app_name: TextString::new(&target.app_name),
                        edit_client_operation_id: self.next_operation_id,
                        edit_control_id: EDIT_CONTROL_ID,
                        text_input_client_id: target.window_id,
                    }));
                    pdus.push(focus(target.window_id, target.bounds, true));
                    pdus.push(geometry(target));
                }
            }
        }
        self.sent = target.map(|target| (target.window_id, target.bounds));
        pdus
    }
}

/// The edit control of `window_id` gained or lost focus.
fn focus(window_id: u32, bounds: TextInputRect, gaining_focus: bool) -> ServerPdu {
    ServerPdu::EditControlFocus(EditControlFocusPdu {
        text_input_client_id: window_id,
        control_bounds: if gaining_focus {
            bounds
        } else {
            TextInputRect::default()
        },
        edit_info: EditControlInfo {
            buffer_length: u32::MAX,
            id: EDIT_CONTROL_ID,
            ..EditControlInfo::default()
        },
        gaining_focus,
        losing_focus_control_id: 0,
        losing_focus_text_input_host_id: 0,
        override_: false,
    })
}

/// The text cursor of `target` moved; the selection itself is not known, so its range is empty.
fn geometry(target: &Target) -> ServerPdu {
    ServerPdu::GeometryChanged(GeometryChangedPdu {
        text_input_client_id: target.window_id,
        edit_control_id: EDIT_CONTROL_ID,
        control_bounds: target.bounds,
        range: EditControlRange::default(),
        range_bounds: target.bounds,
    })
}

/// The bounds of a `width` by `height` area at `x`, `y`; negative coordinates, left of or above
/// the primary monitor, go on the wire as their two's complement.
pub(crate) fn bounds(x: i32, y: i32, width: u32, height: u32) -> TextInputRect {
    let far = |from: i32, extent: u32| from.saturating_add(i32::try_from(extent).unwrap_or(i32::MAX));
    TextInputRect {
        left: x.cast_unsigned(),
        top: y.cast_unsigned(),
        right: far(x, width).cast_unsigned(),
        bottom: far(y, height).cast_unsigned(),
    }
}

fn lock(server: &Mutex<TextInputServer>) -> MutexGuard<'_, TextInputServer> {
    server.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn target(window_id: u32, x: i32) -> Target {
        Target {
            window_id,
            app_name: "gedit".to_owned(),
            bounds: bounds(x, 20, 2, 18),
        }
    }

    fn kinds(pdus: &[ServerPdu]) -> Vec<&'static str> {
        pdus.iter()
            .map(|pdu| match pdu {
                ServerPdu::RegisterRemoteEditControl(_) => "register",
                ServerPdu::UnregisterRemoteEditControl(_) => "unregister",
                ServerPdu::EditControlFocus(focus) if focus.gaining_focus => "gain",
                ServerPdu::EditControlFocus(_) => "lose",
                ServerPdu::GeometryChanged(_) => "geometry",
                _ => "other",
            })
            .collect()
    }

    // MS-RDPETXT 2.2.2.26, 2.2.2.32, 2.2.2.39: a control is registered before it gains focus,
    // and the geometry change carries the cursor bounds the input method follows.
    #[test]
    fn first_cursor_registers_focuses_and_places_the_control() {
        let mut focus = Focus::default();

        let pdus = focus.pdus(Some(&target(7, 100)));

        assert_eq!(kinds(&pdus), ["register", "gain", "geometry"]);
        let ServerPdu::GeometryChanged(geometry) = &pdus[2] else {
            unreachable!()
        };
        assert_eq!(
            (geometry.text_input_client_id, geometry.range_bounds),
            (7, bounds(100, 20, 2, 18))
        );
    }

    #[test]
    fn cursor_moving_in_the_same_window_sends_only_its_geometry() {
        let mut focus = Focus::default();
        focus.pdus(Some(&target(7, 100)));

        assert_eq!(kinds(&focus.pdus(Some(&target(7, 110)))), ["geometry"]);
        assert!(focus.pdus(Some(&target(7, 110))).is_empty());
    }

    #[test]
    fn focus_moving_to_another_window_leaves_the_first_one() {
        let mut focus = Focus::default();
        focus.pdus(Some(&target(7, 100)));

        let pdus = focus.pdus(Some(&target(9, 100)));

        assert_eq!(kinds(&pdus), ["lose", "unregister", "register", "gain", "geometry"]);
        let ServerPdu::EditControlFocus(lost) = &pdus[0] else {
            unreachable!()
        };
        assert_eq!(lost.text_input_client_id, 7);
        assert_eq!(kinds(&focus.pdus(None)), ["lose", "unregister"]);
        assert!(focus.pdus(None).is_empty());
    }

    #[test]
    fn negative_coordinates_keep_their_extent() {
        let rect = bounds(-300, -40, 2, 18);

        assert_eq!(
            (
                rect.left.cast_signed(),
                rect.top.cast_signed(),
                rect.right.cast_signed(),
                rect.bottom.cast_signed()
            ),
            (-300, -40, -298, -22)
        );
    }

    // Nothing is queued while the client has not opened the channel, so once it opens, the client
    // learns of the control focused then and not of every control focused before.
    #[test]
    fn nothing_is_queued_while_the_channel_is_closed() {
        let (replies, _waiting) = tokio::sync::mpsc::unbounded_channel();
        let mut text_input = TextInput::new(TextInputServerHandle::new(Box::new(Handler::new(replies))));

        assert!(!text_input.update(Some(&target(7, 100))));
        assert!(text_input.focus.sent.is_none());
    }

    // MS-RDPETXT 2.2.2.19: the operation of a mode update is reported back when it completes,
    // and the session learns that a reply waits.
    #[test]
    fn mode_update_is_acknowledged_with_its_operation() {
        let (replies, mut waiting) = tokio::sync::mpsc::unbounded_channel();
        let mut handler = Handler::new(replies);

        let replies = handler.client_pdu(ClientPdu::UpdateMode(ironrdp_rdpetxt::pdu::UpdateModePdu {
            text_input_host_id: 0,
            text_input_client_id: 7,
            edit_control_id: EDIT_CONTROL_ID,
            features: 0x0000_000C,
            enabled: true,
            custom_range: EditControlRange::default(),
            prediction_mode_triggers: TextString::new(""),
            operation_id: 42,
        }));

        let [ServerPdu::AcknowledgeRemoteOperation(ack)] = replies.as_slice() else {
            panic!("expected one acknowledgement");
        };
        assert_eq!(
            (
                ack.text_input_client_id,
                ack.edit_control_id,
                ack.operation_id,
                ack.error_code
            ),
            (7, EDIT_CONTROL_ID, 42, 0)
        );
        assert!(waiting.try_recv().is_ok());
    }
}
