//! Screen mirroring: capture, encode, stream; touches and keys come back.
//!
//! Two capture paths feed one stream:
//!
//! - `gpu`: `ext-image-copy-capture-v1` into DMA-BUFs, scaled on the GPU,
//!   drawn as NV12 straight into the SoC's H.264 encoder (Iris on Qualcomm),
//!   or read back for the software encoder. Adapted from phonewave's
//!   screen-record; nothing full-size crosses the CPU.
//! - `shm`: `zwlr-screencopy-unstable-v1` into shared memory, converted and
//!   scaled on the CPU, encoded by OpenH264. Slower, but needs no GPU access,
//!   so it is the fallback.
//!
//! Frames are captured only while the link keeps up: when the stream's
//! backlog grows, capture waits instead of queueing, so latency stays at a
//! frame or two and the encoder never sees a frame it would have to drop.

mod gpu;
mod shm;
mod software;
pub mod transform;
mod v4l2;

use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;

use anyhow::{Context, Result};
use leap_proto::mux::{Channel, ChannelSender};
use leap_proto::{Input, MirrorOptions, Msg, Video};
use wayland_client::Connection;

use crate::session::{self, SessionDetails};
use crate::{log, uinput};
pub use transform::Transform;

pub fn hardware_encoder() -> Option<PathBuf> {
    v4l2::find_h264_encoder()
}

/// What the input side needs to know about the picture being streamed.
#[derive(Debug, Clone, Copy, Default)]
pub struct Geometry {
    /// The captured output's transform, from wl_output.
    pub transform: Transform,
}

/// Where encoded frames go.
pub struct Stream {
    sender: ChannelSender,
    stop: Arc<AtomicBool>,
    start_ns: Option<u64>,
    pub geometry: Arc<Mutex<Geometry>>,
    headers: Headers,
}

/// Keeps a stream decodable whatever the encoder does with its headers.
///
/// OpenH264 gives up on a slice it has no SPS/PPS for, and on a P-frame whose
/// reference it never saw ("Native:18"). Some drivers send the sequence
/// headers once per session, or in their own buffer, or ignore the request
/// to repeat them. So: remember the newest SPS and PPS, put them in front of
/// every IDR that lacks them, and hold back P-frames until a stream has had
/// its first IDR, asking the encoder for one if it is slow to come.
#[derive(Default)]
struct Headers {
    sps: Vec<u8>,
    pps: Vec<u8>,
    /// Whether this stream has sent an IDR the viewer can start from.
    started: bool,
    /// Frames held back since the stream began.
    held: u32,
    /// Whether the capture loop should make the next frame a key frame.
    wants_key: bool,
}

/// What `Headers::fix` did to an access unit.
#[derive(Debug, PartialEq)]
enum Fixed {
    Send(Vec<u8>),
    /// A P-frame before any IDR: nothing could decode it.
    Hold,
}

impl Headers {
    fn restart(&mut self) {
        self.started = false;
        self.held = 0;
        self.wants_key = false;
    }

    fn fix(&mut self, data: Vec<u8>) -> Fixed {
        let mut has_sps = false;
        let mut has_pps = false;
        let mut idr_at = None;
        let mut slices = false;
        for (start, nal) in nal_units(&data) {
            match nal.first().map(|byte| byte & 0x1f) {
                Some(7) => {
                    has_sps = true;
                    self.sps = nal.to_vec();
                }
                Some(8) => {
                    has_pps = true;
                    self.pps = nal.to_vec();
                }
                Some(5) => {
                    idr_at.get_or_insert(start);
                    slices = true;
                }
                Some(1..=4) => slices = true,
                _ => {}
            }
        }
        if let Some(at) = idr_at {
            self.started = true;
            self.wants_key = false;
            if (has_sps && has_pps) || self.sps.is_empty() || self.pps.is_empty() {
                return Fixed::Send(data);
            }
            let mut out = Vec::with_capacity(data.len() + self.sps.len() + self.pps.len() + 8);
            out.extend_from_slice(&data[..at]);
            for header in [&self.sps, &self.pps] {
                out.extend_from_slice(&[0, 0, 0, 1]);
                out.extend_from_slice(header);
            }
            out.extend_from_slice(&data[at..]);
            return Fixed::Send(out);
        }
        if slices && !self.started {
            self.held += 1;
            // Ask once, early, and again now and then in case it was missed.
            if self.held % 30 == 1 {
                self.wants_key = true;
            }
            return Fixed::Hold;
        }
        Fixed::Send(data)
    }
}

/// The NAL units of an Annex-B stream: where each one's start code begins,
/// and its bytes after the start code.
fn nal_units(data: &[u8]) -> Vec<(usize, &[u8])> {
    let mut starts = Vec::new();
    let mut i = 0;
    while i + 2 < data.len() {
        if data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1 {
            let code = if i > 0 && data[i - 1] == 0 { i - 1 } else { i };
            starts.push((code, i + 3));
            i += 3;
        } else {
            i += 1;
        }
    }
    let mut units = Vec::with_capacity(starts.len());
    for (n, &(code, body)) in starts.iter().enumerate() {
        let end = starts.get(n + 1).map_or(data.len(), |&(next, _)| next);
        units.push((code, &data[body..end.max(body)]));
    }
    units
}

/// Bytes that may wait in the link before capture pauses: a few frames.
const BACKLOG_LIMIT: usize = 1 << 20;

impl Stream {
    pub fn config(&mut self, width: u32, height: u32, encoder: &str) -> bool {
        log(&format!("streaming {width}x{height} via {encoder}"));
        self.start_ns = None;
        self.headers.restart();
        self.sender.send(Msg::Video(Video::Config {
            width,
            height,
            codec: "h264".into(),
            encoder: encoder.into(),
        }))
    }

    /// One access unit, presented at `time_ns` (CLOCK_MONOTONIC).
    pub fn frame(&mut self, time_ns: u64, data: Vec<u8>) -> bool {
        if data.is_empty() {
            return true;
        }
        let data = match self.headers.fix(data) {
            Fixed::Send(data) => data,
            Fixed::Hold => {
                if self.headers.held == 1 {
                    log("the encoder started without a key frame; asking for one");
                }
                return !self.stopped();
            }
        };
        let start = *self.start_ns.get_or_insert(time_ns);
        let key = is_key(&data);
        self.sender.send(Msg::Video(Video::Frame {
            pts_us: time_ns.saturating_sub(start) / 1000,
            key,
            data,
        }))
    }

    /// Whether the next frame should be a key frame (the encoder is asked
    /// once per call that returns true).
    pub fn wants_key(&mut self) -> bool {
        std::mem::take(&mut self.headers.wants_key)
    }

    pub fn screen_off(&mut self) {
        self.sender.send(Msg::Video(Video::ScreenOff));
    }

    /// Whether capture should wait for the link.
    pub fn congested(&self) -> bool {
        self.sender.backlog() > BACKLOG_LIMIT
    }

    /// Whether the viewer is gone.
    pub fn stopped(&self) -> bool {
        self.stop.load(Ordering::Relaxed) || self.sender.is_closed()
    }

    pub fn set_transform(&self, transform: Transform) {
        self.geometry.lock().unwrap().transform = transform;
    }
}

/// Whether an Annex-B access unit holds an IDR slice or a sequence header.
pub fn is_key(data: &[u8]) -> bool {
    let mut i = 0;
    while i + 3 < data.len() {
        if data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1 {
            let kind = data[i + 3] & 0x1f;
            if kind == 5 || kind == 7 {
                return true;
            }
            i += 3;
        } else {
            i += 1;
        }
    }
    false
}

/// How a capture path ended.
pub enum Outcome {
    /// The viewer went away.
    Ended,
    /// The picture changed size or orientation: set up again.
    Restart,
}

pub fn connect(session: &leap_proto::SessionInfo) -> Result<Connection> {
    let socket = UnixStream::connect(session.socket())
        .with_context(|| format!("cannot connect to {}", session.socket().display()))?;
    Ok(Connection::from_socket(socket)?)
}

pub fn run(channel: Channel, options: MirrorOptions) -> Result<()> {
    let session = session::find().context("no graphical session is running")?;
    let (sender, receiver) = channel.split();
    let stop = Arc::new(AtomicBool::new(false));
    let geometry = Arc::new(Mutex::new(Geometry::default()));

    // Input devices first: a viewer that asked for control learns at once
    // when it cannot have it.
    let mut devices = if options.control {
        Some(uinput::Devices::create().context(
            "cannot create input devices: /dev/uinput is not writable \
             (run `leap setup`, or mirror with --no-control)",
        )?)
    } else {
        None
    };
    sender.send(Msg::Accepted {
        size: None,
        mode: None,
    });

    // The channel's incoming side: input events, and the viewer leaving.
    let input_stop = stop.clone();
    let input_geometry = geometry.clone();
    let input = thread::spawn(move || {
        while let Some(msg) = receiver.recv() {
            match msg {
                Msg::Input(event) => {
                    if let Some(devices) = devices.as_mut() {
                        let transform = input_geometry.lock().unwrap().transform;
                        if let Err(error) = devices.handle(event, transform) {
                            log(&format!("input: {error}"));
                        }
                    }
                }
                Msg::Close | Msg::Eof => break,
                _ => {}
            }
        }
        if let Some(devices) = devices.as_mut() {
            let _ = devices.handle(Input::TouchCancel, Transform::Normal);
        }
        input_stop.store(true, Ordering::Relaxed);
    });

    let mut stream = Stream {
        sender,
        stop: stop.clone(),
        start_ns: None,
        headers: Headers::default(),
        geometry,
    };
    let result = capture_loop(&session, &options, &mut stream);
    stop.store(true, Ordering::Relaxed);
    // The input thread ends with the channel.
    drop(input);
    result
}

fn capture_loop(
    session: &leap_proto::SessionInfo,
    options: &MirrorOptions,
    stream: &mut Stream,
) -> Result<()> {
    let mut gpu_failed = std::env::var_os("LEAPD_NO_GPU").is_some();
    loop {
        if stream.stopped() {
            return Ok(());
        }
        let outcome = if gpu_failed {
            shm::stream(session, options, stream)?
        } else {
            match gpu::stream(session, options, stream) {
                Ok(outcome) => outcome,
                Err(error) => {
                    log(&format!("GPU capture unavailable ({error:#}); using shared memory"));
                    gpu_failed = true;
                    continue;
                }
            }
        };
        match outcome {
            Outcome::Ended => return Ok(()),
            Outcome::Restart => continue,
        }
    }
}

pub fn monotonic_ns() -> u64 {
    let mut now = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: `now` is a valid timespec for the kernel to fill.
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut now) };
    now.tv_sec as u64 * 1_000_000_000 + now.tv_nsec as u64
}

/// Picture size for a source of `width`x`height` whose shorter side becomes
/// `size` (0 or larger than the source: unchanged), both sides even.
pub fn scaled_size(width: u32, height: u32, size: u32) -> (u32, u32) {
    let shorter = width.min(height).max(1);
    let size = if size == 0 || size >= shorter {
        shorter
    } else {
        size
    };
    let scale = |side: u32| ((side as u64 * size as u64 / shorter as u64) as u32).max(2) & !1;
    (scale(width), scale(height))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes_keep_aspect_and_stay_even() {
        assert_eq!(scaled_size(1080, 2400, 720), (720, 1600));
        assert_eq!(scaled_size(2400, 1080, 720), (1600, 720));
        assert_eq!(scaled_size(1220, 2712, 0), (1220, 2712));
        assert_eq!(scaled_size(1221, 2713, 4000), (1220, 2712));
        assert_eq!(scaled_size(1080, 2400, 1081), (1080, 2400));
    }

    #[test]
    fn key_frames_are_found() {
        assert!(is_key(&[0, 0, 0, 1, 0x67, 0, 0, 0, 1, 0x65]));
        assert!(!is_key(&[0, 0, 0, 1, 0x41, 0x9a]));
    }
}

#[cfg(test)]
mod headers_tests {
    use super::*;

    const SPS: &[u8] = &[0, 0, 0, 1, 0x67, 0x42, 0xc0, 0x1f];
    const PPS: &[u8] = &[0, 0, 0, 1, 0x68, 0xce, 0x3c, 0x80];
    const IDR: &[u8] = &[0, 0, 0, 1, 0x65, 0x88, 0x84];
    const P: &[u8] = &[0, 0, 0, 1, 0x41, 0x9a, 0x02];

    fn join(parts: &[&[u8]]) -> Vec<u8> {
        parts.concat()
    }

    #[test]
    fn complete_key_frames_pass_untouched() {
        let mut headers = Headers::default();
        let frame = join(&[SPS, PPS, IDR]);
        assert_eq!(headers.fix(frame.clone()), Fixed::Send(frame));
        assert_eq!(headers.fix(P.to_vec()), Fixed::Send(P.to_vec()));
    }

    #[test]
    fn bare_idrs_get_the_last_headers() {
        let mut headers = Headers::default();
        // Headers in a buffer of their own, then the picture.
        let alone = join(&[SPS, PPS]);
        assert_eq!(headers.fix(alone.clone()), Fixed::Send(alone));
        assert_eq!(headers.fix(IDR.to_vec()), Fixed::Send(join(&[SPS, PPS, IDR])));
        // A later IDR without them gets them too.
        assert_eq!(headers.fix(P.to_vec()), Fixed::Send(P.to_vec()));
        assert_eq!(headers.fix(IDR.to_vec()), Fixed::Send(join(&[SPS, PPS, IDR])));
    }

    #[test]
    fn p_frames_wait_for_a_key_frame() {
        let mut headers = Headers::default();
        assert_eq!(headers.fix(P.to_vec()), Fixed::Hold);
        assert!(headers.wants_key);
        headers.wants_key = false;
        assert_eq!(headers.fix(P.to_vec()), Fixed::Hold);
        assert!(!headers.wants_key);
        let key = join(&[SPS, PPS, IDR]);
        assert_eq!(headers.fix(key.clone()), Fixed::Send(key));
        assert_eq!(headers.fix(P.to_vec()), Fixed::Send(P.to_vec()));
        // A new stream starts over.
        headers.restart();
        assert_eq!(headers.fix(P.to_vec()), Fixed::Hold);
    }

    #[test]
    fn three_byte_start_codes_count() {
        let units = nal_units(&[0, 0, 1, 0x67, 1, 2, 0, 0, 1, 0x68, 3]);
        assert_eq!(units, vec![(0, &[0x67, 1, 2][..]), (6, &[0x68, 3][..])]);
    }
}
