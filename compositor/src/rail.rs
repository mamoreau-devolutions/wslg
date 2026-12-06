//! Server side of the RAIL static channel ([MS-RDPERP] 3.3).
//!
//! The server opens with a Handshake Ex, the client answers with its handshake, status and system
//! parameters, and from then on the server may send window orders. Client launch requests are
//! acknowledged here and reported to the session.
//!
//! [MS-RDPERP]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdperp

use ironrdp_core::{Decode as _, ReadCursor};
use ironrdp_pdu::PduResult;
use ironrdp_pdu::gcc::ChannelName;
use ironrdp_rail::pdu::{
    ClientSystemParameter, ExecuteResult, ExecuteResultPdu, HandshakeExPdu, LanguageProfileType, RailPdu, Rectangle,
    ServerSystemParameter, ServerSystemParametersPdu, SystemCommand, ZOrderSyncPdu,
};
use ironrdp_svc::{SvcMessage, SvcProcessor, SvcServerProcessor, impl_as_any};
use tokio::sync::mpsc::UnboundedSender;
use tracing::{debug, info, warn};

/// Window ID of the marker window that WSLg's compositor reports at the top of the z-order.
pub(crate) const MARKER_WINDOW_ID: u32 = 0xFFFF_FFFE;

/// What the RAIL channel reports to the session.
#[derive(Debug)]
pub(crate) enum RailEvent {
    /// The client finished the handshake; window orders may now be sent.
    Ready,
    /// The client's RemoteApp features ([MS-RDPERP] 2.2.2.2.2).
    ClientStatus { flags: u32 },
    /// The client asks to launch a program.
    Execute { program: String, arguments: String },
    /// The client activated or deactivated a window.
    Activate { window_id: u32, active: bool },
    /// The client asks which app a window belongs to, to group it on its taskbar.
    GetAppId { window_id: u32 },
    /// The client asks for a window command, such as from a window's system menu or taskbar button.
    SystemCommand { window_id: u32, command: SystemCommand },
    /// The client moved or resized a window locally, or snapped it, to `rectangle`.
    WindowMove { window_id: u32, rectangle: Rectangle },
    /// The client's desktop changed size.
    DisplayChange { width: u16, height: u16 },
    /// The user switched to this keyboard layout (a Windows keyboard layout ID) on the client.
    KeyboardLayout { layout: u32 },
    /// The client's work area, in desktop coordinates with exclusive right and bottom edges.
    WorkArea {
        left: u16,
        top: u16,
        right: u16,
        bottom: u16,
    },
}

#[derive(Debug)]
pub(crate) struct RailServer {
    events: UnboundedSender<RailEvent>,
}

impl RailServer {
    pub(crate) fn new(events: UnboundedSender<RailEvent>) -> Self {
        Self { events }
    }
}

impl_as_any!(RailServer);

impl SvcProcessor for RailServer {
    fn channel_name(&self) -> ChannelName {
        ChannelName::from_static(b"rail\0\0\0\0")
    }

    fn start(&mut self) -> PduResult<Vec<SvcMessage>> {
        // Enhanced RemoteApp (HIDEF) with extended system parameters, as WSLg's compositor offers.
        Ok(vec![SvcMessage::from(RailPdu::HandshakeEx(HandshakeExPdu {
            build_number: 0,
            flags: HandshakeExPdu::HIDEF | HandshakeExPdu::EXTENDED_SPI,
        }))])
    }

    fn process(&mut self, payload: &[u8]) -> PduResult<Vec<SvcMessage>> {
        let pdu = match RailPdu::decode(&mut ReadCursor::new(payload)) {
            Ok(pdu) => pdu,
            Err(error) => {
                // A client may use flags or orders newer than the decoder knows; skip the PDU
                // rather than end the session.
                let order_type = payload.get(..2).map(|bytes| u16::from_le_bytes([bytes[0], bytes[1]]));
                warn!(?order_type, %error, payload = ?payload, "Skipping a RAIL PDU that does not decode");
                return Ok(Vec::new());
            }
        };
        debug!(pdu = ?pdu, "RAIL PDU from the client");
        match &pdu {
            RailPdu::Handshake(_) | RailPdu::HandshakeEx(_) => {
                info!(pdu = ?pdu, "RAIL client handshake");
                let _ = self.events.send(RailEvent::Ready);
                Ok(vec![
                    SvcMessage::from(RailPdu::ServerSystemParameters(ServerSystemParametersPdu {
                        parameter: ServerSystemParameter::ScreenSaverActive,
                        enabled: false,
                    })),
                    SvcMessage::from(RailPdu::ZOrderSync(ZOrderSyncPdu {
                        window_id_marker: MARKER_WINDOW_ID,
                    })),
                ])
            }
            RailPdu::Execute(execute) => {
                let execute = execute.clone();
                // WSLg's client asks for a program that does not exist (`dummy-entry`) when it
                // connects, and shows an error unless the launch succeeds. Weston replies success
                // once it has forked, whether or not the program then runs, so the reply is always
                // success; a program the system distro lacks is only not started.
                if find_program(&execute.executable) {
                    info!(program = %execute.executable, arguments = %execute.arguments, "RAIL launch request");
                    let _ = self.events.send(RailEvent::Execute {
                        program: execute.executable.clone(),
                        arguments: execute.arguments.clone(),
                    });
                } else {
                    debug!(program = %execute.executable, "RAIL launch request for a program the system distro lacks");
                }
                Ok(vec![SvcMessage::from(RailPdu::ExecuteResult(ExecuteResultPdu {
                    flags: execute.flags,
                    result: ExecuteResult::Ok,
                    raw_result: 0,
                    executable: execute.executable,
                }))])
            }
            RailPdu::Activate(activate) => {
                let _ = self.events.send(RailEvent::Activate {
                    window_id: activate.window_id,
                    active: activate.enabled,
                });
                Ok(Vec::new())
            }
            RailPdu::ClientStatus(status) => {
                let _ = self.events.send(RailEvent::ClientStatus { flags: status.flags });
                Ok(Vec::new())
            }
            RailPdu::GetApplicationIdRequest(request) => {
                let _ = self.events.send(RailEvent::GetAppId {
                    window_id: request.window_id,
                });
                Ok(Vec::new())
            }
            RailPdu::SystemCommand(command) => {
                let _ = self.events.send(RailEvent::SystemCommand {
                    window_id: command.window_id,
                    command: command.command,
                });
                Ok(Vec::new())
            }
            RailPdu::WindowMove(pdu) => {
                let _ = self.events.send(RailEvent::WindowMove {
                    window_id: pdu.window_id,
                    rectangle: pdu.rectangle,
                });
                Ok(Vec::new())
            }
            RailPdu::SnapArrange(pdu) => {
                // Snapping places the window as moving it there would, unless turned off.
                if !crate::settings::bool_setting("WESTON_RDP_WINDOW_SNAP_ARRANGE", true) {
                    return Ok(Vec::new());
                }
                let _ = self.events.send(RailEvent::WindowMove {
                    window_id: pdu.window_id,
                    rectangle: pdu.rectangle,
                });
                Ok(Vec::new())
            }
            RailPdu::ClientSystemParameters(pdu) => {
                match &pdu.parameter {
                    ClientSystemParameter::WorkArea(area) => {
                        let _ = self.events.send(RailEvent::WorkArea {
                            left: area.left,
                            top: area.top,
                            right: area.right,
                            bottom: area.bottom,
                        });
                    }
                    ClientSystemParameter::DisplayChange(area) => {
                        let _ = self.events.send(RailEvent::DisplayChange {
                            width: area.right.saturating_sub(area.left),
                            height: area.bottom.saturating_sub(area.top),
                        });
                    }
                    _ => {}
                }
                Ok(Vec::new())
            }
            RailPdu::LanguageImeInfo(pdu) => {
                let layout = match pdu.profile_type {
                    LanguageProfileType::KeyboardLayout => pdu.keyboard_layout,
                    // An input method types through the keyboard layout of its language: the
                    // Japanese and Korean ones need their keyboards, Chinese ones type on a US one.
                    LanguageProfileType::InputProcessor => match pdu.language_id {
                        0x0411 | 0x0412 => u32::from(pdu.language_id),
                        _ => 0x0409,
                    },
                };
                let _ = self.events.send(RailEvent::KeyboardLayout { layout });
                Ok(Vec::new())
            }
            _ => {
                debug!(pdu = ?pdu, "Unhandled RAIL PDU");
                Ok(Vec::new())
            }
        }
    }
}

impl SvcServerProcessor for RailServer {}

/// Whether `program` names an executable file: a path, or a name found on `PATH`, as the shell that
/// launches it would look it up.
fn find_program(program: &str) -> bool {
    use std::os::unix::fs::PermissionsExt as _;

    let executable = |path: &std::path::Path| {
        path.metadata()
            .is_ok_and(|metadata| metadata.is_file() && metadata.permissions().mode() & 0o111 != 0)
    };
    let program = program.trim();
    if program.is_empty() {
        return false;
    }
    if program.contains('/') {
        return executable(std::path::Path::new(program));
    }
    std::env::var_os("PATH")
        .is_some_and(|path| std::env::split_paths(&path).any(|folder| executable(&folder.join(program))))
}

#[cfg(test)]
mod tests {
    use super::find_program;

    #[test]
    fn finds_programs_by_path_and_name() {
        assert!(find_program("/bin/sh"));
        assert!(find_program("sh"));
        assert!(!find_program("dummy-entry"));
        assert!(!find_program("/bin"));
        assert!(!find_program(""));
    }
}
