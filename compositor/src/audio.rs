//! Audio between WSLg's PulseAudio and the RDP client.
//!
//! PulseAudio in the system distro loads `module-rdp-sink` and `module-rdp-source`, which connect to
//! Unix sockets the compositor listens on (`PULSE_AUDIO_RDP_SINK` and `PULSE_AUDIO_RDP_SOURCE`,
//! set by WSLGd), as with WSLg's Weston (`compositor/rdpaudio.c` and `rdpaudioin.c`).
//!
//! The sink sends commands, each a 72-byte header: a 32-bit command, then, 8-byte aligned, the
//! version or the byte count and timestamp of a transfer. A transfer's PCM (44.1 kHz, 16-bit,
//! stereo) follows its header and is played on the client through the audio output channel
//! ([MS-RDPEA]). The source reads raw PCM (44.1 kHz, 16-bit, mono) that the client records through
//! the audio input channel ([MS-RDPEAI]) once PulseAudio connects.
//!
//! [MS-RDPEA]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpea
//! [MS-RDPEAI]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpeai

use std::io::{ErrorKind, Read as _, Write as _};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use ironrdp_rdpeai::server::{RdpeaiServerBackend, RdpeaiServerMessage};
use ironrdp_rdpsnd::pdu::{AudioFormat, WaveFormat};
use ironrdp_rdpsnd::server::{NegotiatedFormat, RdpsndError, RdpsndServerHandler, RdpsndServerMessage};
use ironrdp_server::{RdpeaiServerFactory, RdpsndTransport, ServerEvent, ServerEventSender, SoundServerFactory};
use tokio::sync::mpsc::UnboundedSender;
use tracing::{debug, info, warn};

const CMD_VERSION: u32 = 0;
const CMD_TRANSFER: u32 = 1;
const CMD_GET_LATENCY: u32 = 2;
const CMD_RESET_LATENCY: u32 = 3;
const HEADER_SIZE: usize = 72;
const SINK_INTERFACE_VERSION: u32 = 1;
/// The most PCM one transfer may carry: ten seconds of output.
const MAX_TRANSFER_BYTES: usize = 44_100 * 4 * 10;
/// The most PCM in one wave: 100 ms.
const MAX_WAVE_BYTES: usize = 44_100 * 4 / 10;
/// Frames the client records per packet: 10 ms, as `module-rdp-source` reads.
const CAPTURE_FRAMES_PER_PACKET: u32 = 441;

fn pcm(channels: u16) -> AudioFormat {
    AudioFormat {
        format: WaveFormat::PCM,
        n_channels: channels,
        n_samples_per_sec: 44_100,
        n_avg_bytes_per_sec: 44_100 * 2 * u32::from(channels),
        n_block_align: 2 * channels,
        bits_per_sample: 16,
        data: None,
    }
}

#[derive(Debug, Default)]
struct Capture {
    /// PulseAudio's source connection, which recorded audio is written to.
    source: Option<UnixStream>,
    /// Where our capture format is in the formats the client accepted, once negotiated.
    format_index: Option<u32>,
    /// Whether the client was asked to record on this connection.
    opened: bool,
}

/// The audio bridge, shared by the socket threads and each connection's channel handlers.
#[derive(Debug, Clone)]
pub(crate) struct Audio {
    server: Arc<Mutex<Option<UnboundedSender<ServerEvent>>>>,
    capture: Arc<Mutex<Capture>>,
    start: Instant,
}

impl Audio {
    /// Listens on the sockets WSLGd names, if it names them.
    pub(crate) fn start() -> Option<Self> {
        let sink = std::env::var("PULSE_AUDIO_RDP_SINK")
            .ok()
            .filter(|path| !path.is_empty());
        let source = std::env::var("PULSE_AUDIO_RDP_SOURCE")
            .ok()
            .filter(|path| !path.is_empty());
        if sink.is_none() && source.is_none() {
            return None;
        }
        let audio = Self {
            server: Arc::default(),
            capture: Arc::default(),
            start: Instant::now(),
        };
        if let Some(path) = sink {
            let audio = audio.clone();
            spawn_listener("audio sink", &path, move |stream| audio.serve_sink(stream));
        }
        if let Some(path) = source {
            let audio = audio.clone();
            spawn_listener("audio source", &path, move |stream| audio.serve_source(stream));
        }
        Some(audio)
    }

    pub(crate) fn sound_factory(&self) -> Box<dyn SoundServerFactory> {
        Box::new(Playback(self.clone()))
    }

    pub(crate) fn rdpeai_factory(&self) -> Box<dyn RdpeaiServerFactory> {
        Box::new(Recording(self.clone()))
    }

    fn send(&self, event: ServerEvent) {
        if let Some(server) = self.server.lock().expect("audio server lock").as_ref() {
            let _ = server.send(event);
        }
    }

    /// Plays what one `module-rdp-sink` connection sends, until it disconnects.
    fn serve_sink(&self, mut stream: UnixStream) {
        let mut header = [0u8; HEADER_SIZE];
        let mut pcm = Vec::new();
        loop {
            if stream.read_exact(&mut header).is_err() {
                return;
            }
            let word = |offset: usize| u32::from_ne_bytes(header[offset..offset + 4].try_into().expect("4 bytes"));
            match word(0) {
                CMD_VERSION => {
                    debug!(version = word(8), "PulseAudio sink connected");
                    if stream.write_all(&SINK_INTERFACE_VERSION.to_ne_bytes()).is_err() {
                        return;
                    }
                }
                CMD_TRANSFER => {
                    let Ok(bytes) = usize::try_from(word(8)) else {
                        return;
                    };
                    if bytes > MAX_TRANSFER_BYTES {
                        warn!(bytes, "PulseAudio sent an implausibly large transfer");
                        return;
                    }
                    pcm.resize(bytes, 0);
                    if stream.read_exact(&mut pcm).is_err() {
                        return;
                    }
                    let timestamp = u32::try_from(self.start.elapsed().as_millis()).unwrap_or(u32::MAX);
                    for chunk in pcm.chunks(MAX_WAVE_BYTES) {
                        self.send(ServerEvent::Rdpsnd(RdpsndServerMessage::Wave(
                            chunk.to_vec(),
                            timestamp,
                        )));
                    }
                }
                CMD_GET_LATENCY => {
                    // The client's playback latency is not tracked; PulseAudio then assumes none.
                    if stream.write_all(&0u32.to_ne_bytes()).is_err() {
                        return;
                    }
                }
                CMD_RESET_LATENCY => {}
                other => {
                    warn!(command = other, "Unknown PulseAudio sink command");
                    return;
                }
            }
        }
    }

    /// Keeps one `module-rdp-source` connection, which wants recorded audio, until it disconnects.
    fn serve_source(&self, stream: UnixStream) {
        let Ok(mut reader) = stream.try_clone() else {
            return;
        };
        // Recorded audio is dropped rather than block the server when PulseAudio falls behind.
        if stream.set_nonblocking(true).is_err() {
            return;
        }
        debug!("PulseAudio source connected");
        {
            let mut capture = self.capture.lock().expect("capture lock");
            capture.source = Some(stream);
        }
        self.open_capture();
        // PulseAudio only reads; end of stream means it disconnected.
        let mut byte = [0u8; 1];
        while matches!(reader.read(&mut byte), Ok(read) if read > 0) {}
        debug!("PulseAudio source disconnected");
        self.capture.lock().expect("capture lock").source = None;
    }

    /// Asks the client to record, once PulseAudio wants audio and the formats are negotiated.
    fn open_capture(&self) {
        let open = {
            let mut capture = self.capture.lock().expect("capture lock");
            match capture.format_index {
                Some(index) if capture.source.is_some() && !capture.opened => {
                    capture.opened = true;
                    Some(index)
                }
                _ => None,
            }
        };
        if let Some(initial_format) = open {
            info!("Asking the client to record");
            self.send(ServerEvent::Rdpeai(RdpeaiServerMessage::Open {
                frames_per_packet: CAPTURE_FRAMES_PER_PACKET,
                initial_format,
                capture_format: pcm(1),
            }));
        }
    }
}

/// Accepts connections on a Unix socket at `path`, serving one at a time on a thread.
fn spawn_listener(what: &'static str, path: &str, serve: impl Fn(UnixStream) + Send + 'static) {
    let _ = std::fs::remove_file(path);
    let listener = match UnixListener::bind(Path::new(path)) {
        Ok(listener) => listener,
        Err(error) => {
            warn!(%error, path, "Could not listen for the {what}");
            return;
        }
    };
    info!(path, "Listening for the {what}");
    let _ = std::thread::Builder::new().name(what.to_owned()).spawn(move || {
        for stream in listener.incoming() {
            match stream {
                Ok(stream) => serve(stream),
                Err(error) => warn!(%error, "Could not accept the {what}"),
            }
        }
    });
}

struct Playback(Audio);

impl ServerEventSender for Playback {
    fn set_sender(&mut self, sender: UnboundedSender<ServerEvent>) {
        *self.0.server.lock().expect("audio server lock") = Some(sender);
    }
}

impl SoundServerFactory for Playback {
    fn build_backend(&self) -> Box<dyn RdpsndServerHandler> {
        Box::new(PlaybackHandler { formats: vec![pcm(2)] })
    }

    /// Like WSLg's Weston, audio goes on the AUDIO_PLAYBACK_DVC dynamic channel, or on the RDPSND
    /// static channel when the client declines it or `.wslgconfig` asks for that.
    fn transport(&self) -> RdpsndTransport {
        if crate::settings::bool_setting("WESTON_RDP_DISABLE_AUDIO_PLAYBACK_DYNAMIC_VIRTUAL_CHANNEL", false) {
            RdpsndTransport::Static
        } else {
            RdpsndTransport::Dynamic
        }
    }
}

#[derive(Debug)]
struct PlaybackHandler {
    formats: Vec<AudioFormat>,
}

impl RdpsndServerHandler for PlaybackHandler {
    fn get_formats(&self) -> &[AudioFormat] {
        &self.formats
    }

    fn choose_format<'a>(&mut self, common: &'a [NegotiatedFormat]) -> Option<&'a NegotiatedFormat> {
        common.first()
    }

    fn start(&mut self, _format: &NegotiatedFormat) -> Result<(), Box<dyn RdpsndError>> {
        info!("Audio output ready");
        Ok(())
    }

    fn stop(&mut self) {}
}

struct Recording(Audio);

impl ServerEventSender for Recording {
    fn set_sender(&mut self, sender: UnboundedSender<ServerEvent>) {
        *self.0.server.lock().expect("audio server lock") = Some(sender);
    }
}

impl RdpeaiServerFactory for Recording {
    fn build_backend(&self) -> Box<dyn RdpeaiServerBackend> {
        // A new connection negotiates again.
        let mut capture = self.0.capture.lock().expect("capture lock");
        capture.format_index = None;
        capture.opened = false;
        drop(capture);
        Box::new(RecordingBackend {
            audio: self.0.clone(),
            formats: vec![pcm(1)],
        })
    }
}

struct RecordingBackend {
    audio: Audio,
    formats: Vec<AudioFormat>,
}

impl RdpeaiServerBackend for RecordingBackend {
    fn supported_formats(&self) -> &[AudioFormat] {
        &self.formats
    }

    fn on_formats_negotiated(&mut self, negotiated: &[AudioFormat]) {
        let index = negotiated.iter().position(|format| *format == self.formats[0]);
        debug!(?index, "Audio input formats negotiated");
        self.audio.capture.lock().expect("capture lock").format_index = index.and_then(|i| u32::try_from(i).ok());
        self.audio.open_capture();
    }

    fn on_open_reply(&mut self, result: i32) {
        info!(result, "The client answered the request to record");
    }

    fn on_audio_data(&mut self, _format: &AudioFormat, data: &[u8]) {
        let mut capture = self.audio.capture.lock().expect("capture lock");
        let Some(source) = capture.source.as_mut() else {
            return;
        };
        match source.write_all(data) {
            Ok(()) => {}
            Err(error) if error.kind() == ErrorKind::WouldBlock => {}
            Err(_) => capture.source = None,
        }
    }

    fn on_close(&mut self) {
        self.audio.capture.lock().expect("capture lock").opened = false;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // oracle: module-rdp-sink.c's rdp_audio_cmd_header and its exchange with the compositor.
    #[test]
    fn serves_the_sink_protocol() {
        let (mut pulse, compositor) = UnixStream::pair().unwrap();
        let audio = Audio {
            server: Arc::default(),
            capture: Arc::default(),
            start: Instant::now(),
        };
        let (sender, mut events) = tokio::sync::mpsc::unbounded_channel();
        *audio.server.lock().unwrap() = Some(sender);
        let thread = std::thread::spawn(move || audio.serve_sink(compositor));

        let header = |command: u32, word: u32| {
            let mut bytes = [0u8; HEADER_SIZE];
            bytes[..4].copy_from_slice(&command.to_ne_bytes());
            bytes[8..12].copy_from_slice(&word.to_ne_bytes());
            bytes
        };
        pulse.write_all(&header(CMD_VERSION, 1)).unwrap();
        let mut reply = [0u8; 4];
        pulse.read_exact(&mut reply).unwrap();
        assert_eq!(u32::from_ne_bytes(reply), SINK_INTERFACE_VERSION);

        pulse.write_all(&header(CMD_TRANSFER, 8)).unwrap();
        pulse.write_all(&[1, 2, 3, 4, 5, 6, 7, 8]).unwrap();
        pulse.write_all(&header(CMD_GET_LATENCY, 0)).unwrap();
        pulse.read_exact(&mut reply).unwrap();
        drop(pulse);
        thread.join().unwrap();

        match events.try_recv() {
            Ok(ServerEvent::Rdpsnd(RdpsndServerMessage::Wave(pcm, _))) => assert_eq!(pcm, [1, 2, 3, 4, 5, 6, 7, 8]),
            other => panic!("expected a wave, got {other:?}"),
        }
    }
}
