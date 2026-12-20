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
}

/// Bytes that may wait in the link before capture pauses: a few frames.
const BACKLOG_LIMIT: usize = 1 << 20;

impl Stream {
    pub fn config(&mut self, width: u32, height: u32, encoder: &str) -> bool {
        log(&format!("streaming {width}x{height} via {encoder}"));
        self.start_ns = None;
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
        let start = *self.start_ns.get_or_insert(time_ns);
        let key = is_key(&data);
        self.sender.send(Msg::Video(Video::Frame {
            pts_us: time_ns.saturating_sub(start) / 1000,
            key,
            data,
        }))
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
             (install leapd's package for its udev rule, or mirror with --no-control)",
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
