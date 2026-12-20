//! The leap wire protocol.
//!
//! leap talks to `leapd serve` over one byte stream, normally the stdio of an
//! SSH session, so authentication and encryption are SSH's. On that stream:
//!
//! 1. leapd writes [`BANNER`] followed by a newline. Anything the remote shell
//!    printed before it (rc-file noise) is skipped by the client.
//! 2. From then on both sides exchange [`Frame`]s: a little-endian `u32`
//!    length, then that many bytes of postcard-encoded [`Frame`].
//!
//! Frames are multiplexed over channels. Channel 0 is control: the client's
//! [`Msg::Hello`] and the daemon's [`Msg::Welcome`]. The client opens every
//! other channel with [`Msg::Open`] on the new channel's own number, and
//! either side ends it with [`Msg::Close`].

pub mod mux;

use std::io::{self, Read, Write};

use serde::{Deserialize, Serialize};

/// Written by leapd before the first frame.
pub const BANNER: &str = "LEAP/1";
pub const VERSION: u32 = 1;
/// Largest frame either side accepts.
pub const MAX_FRAME: usize = 16 << 20;
/// Size of the data chunks file transfers and streams use.
pub const CHUNK: usize = 64 << 10;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Frame {
    pub channel: u32,
    pub msg: Msg,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum Msg {
    // Control channel.
    Hello { version: u32, client: String },
    Welcome { version: u32, info: DeviceInfo },

    // Channel lifetime.
    Open(Request),
    /// The request was accepted; for `Pull`, the file's size and mode.
    Accepted { size: Option<u64>, mode: Option<u32> },
    Error(String),
    Close,

    // Byte streams: process stdio, file contents, PNG, PCM.
    Data(#[serde(with = "serde_bytes")] Vec<u8>),
    Stderr(#[serde(with = "serde_bytes")] Vec<u8>),
    Eof,
    Exit(ExitStatus),
    Resize { cols: u16, rows: u16 },

    // Mirroring.
    Video(Video),
    Input(Input),

    // Audio.
    AudioFormat { rate: u32, channels: u16 },

    // Clipboard, either direction.
    Clipboard(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ExitStatus {
    Code(i32),
    Signal(i32),
}

impl ExitStatus {
    /// The code a local process should exit with to report this status.
    pub fn as_code(self) -> i32 {
        match self {
            ExitStatus::Code(code) => code,
            ExitStatus::Signal(signal) => 128 + signal,
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DeviceInfo {
    pub leapd: String,
    pub hostname: String,
    /// The device tree's model, e.g. "OnePlus 12R".
    pub model: String,
    /// The device tree's first compatible, e.g. "oneplus,aston".
    pub compatible: String,
    pub kernel: String,
    pub user: String,
    pub uid: u32,
    /// The graphical session leapd found, if any.
    pub session: Option<SessionInfo>,
    /// The hardware H.264 encoder, if one was found.
    pub encoder: Option<String>,
    /// Whether /dev/uinput is writable, i.e. mirroring can take input.
    pub input: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionInfo {
    pub user: String,
    pub uid: u32,
    pub runtime_dir: String,
    pub wayland_display: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Pty {
    pub cols: u16,
    pub rows: u16,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum RebootTarget {
    System,
    /// Phonewave's rescue: SSH and fastboot over USB at 10.77.71.2.
    Rescue,
    Bootloader,
    PowerOff,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum Request {
    /// Runs `argv`, or the user's login shell when it is empty. With `pty`
    /// the process gets a terminal and `Stderr` is never sent.
    Exec {
        argv: Vec<String>,
        pty: Option<Pty>,
        env: Vec<(String, String)>,
        /// Run inside the graphical session's environment (as its user when
        /// leapd is root).
        in_session: bool,
    },
    /// Writes a file: the client sends `Data` then `Eof`, leapd answers
    /// `Accepted` first and `Exit(Code(0))` once the file is complete.
    Push {
        path: String,
        /// The source's file name, used when `path` is a directory.
        name: String,
        mode: u32,
        size: u64,
    },
    /// Reads a file: `Accepted { size, mode }`, `Data`..., `Eof`.
    Pull { path: String },
    /// A PNG of the screen: `Data`..., `Eof`.
    Screenshot { scale: f32 },
    Reboot(RebootTarget),
    /// Streams the screen. See [`Video`] and [`Input`].
    Mirror(MirrorOptions),
    /// Streams what the phone plays: `AudioFormat`, then `Data` with
    /// interleaved little-endian i16 samples.
    Audio,
    /// Clipboard sync: each side sends `Clipboard` when its own changes.
    Clipboard,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MirrorOptions {
    /// The shorter side of the video, in pixels. 0 keeps the screen's size.
    pub size: u32,
    pub fps: u32,
    /// Hardware encoder bitrate, bits per second.
    pub bitrate: u32,
    /// Create input devices so the client can send `Input`.
    pub control: bool,
    /// Use the software encoder even when a hardware one exists.
    pub software: bool,
}

impl Default for MirrorOptions {
    fn default() -> Self {
        Self {
            size: 1080,
            fps: 60,
            bitrate: 8_000_000,
            control: true,
            software: false,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum Video {
    /// Starts a stream: every following `Frame` until the next `Config`
    /// belongs to it. Sent again when the screen rotates or resizes.
    Config {
        width: u32,
        height: u32,
        /// "h264": Annex-B, constrained baseline, no B-frames.
        codec: String,
        encoder: String,
    },
    /// One access unit in Annex-B form.
    Frame {
        /// Presentation time, microseconds since the stream started.
        pts_us: u64,
        key: bool,
        #[serde(with = "serde_bytes")]
        data: Vec<u8>,
    },
    /// The screen is off: frames stop until it is back.
    ScreenOff,
}

/// Input from the client. Positions are normalized to the video image as
/// shown (0..1 on each axis, upright), whatever the panel's rotation.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub enum Input {
    TouchDown { id: u32, x: f32, y: f32 },
    TouchMove { id: u32, x: f32, y: f32 },
    TouchUp { id: u32 },
    /// Every contact ends, e.g. when the viewer loses focus.
    TouchCancel,
    /// A Linux evdev key code (KEY_*), pressed or released.
    Key { code: u16, pressed: bool },
    /// Scroll at a point, in wheel detents (positive is down/right).
    Scroll { x: f32, y: f32, dx: f32, dy: f32 },
}

/// Linux evdev codes the viewer's buttons use.
pub mod keys {
    pub const KEY_POWER: u16 = 116;
    pub const KEY_VOLUMEDOWN: u16 = 114;
    pub const KEY_VOLUMEUP: u16 = 115;
    pub const KEY_LEFTMETA: u16 = 125;
    pub const KEY_BACK: u16 = 158;
}

/// Writes one frame. Callers buffer and flush.
pub fn write_frame(out: &mut impl Write, frame: &Frame) -> io::Result<()> {
    let bytes = postcard::to_stdvec(frame).map_err(io::Error::other)?;
    if bytes.len() > MAX_FRAME {
        return Err(io::Error::other("frame too large"));
    }
    out.write_all(&(bytes.len() as u32).to_le_bytes())?;
    out.write_all(&bytes)
}

/// Reads one frame; `Ok(None)` at a clean end of stream.
pub fn read_frame(input: &mut impl Read) -> io::Result<Option<Frame>> {
    let mut length = [0u8; 4];
    match input.read_exact(&mut length) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(error) => return Err(error),
    }
    let length = u32::from_le_bytes(length) as usize;
    if length > MAX_FRAME {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("frame of {length} bytes"),
        ));
    }
    let mut bytes = vec![0u8; length];
    input.read_exact(&mut bytes)?;
    postcard::from_bytes(&bytes)
        .map(Some)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
}

/// Skips everything before the banner line. The remote shell's rc files may
/// print to stdout before leapd starts; that output is returned so the caller
/// can show it if the banner never comes.
pub fn read_banner(input: &mut impl Read) -> io::Result<Vec<u8>> {
    let mut seen = Vec::new();
    let mut byte = [0u8; 1];
    let wanted = format!("{BANNER}\n");
    loop {
        if input.read(&mut byte)? == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                format!(
                    "leapd did not start; the remote side printed: {:?}",
                    String::from_utf8_lossy(&seen)
                ),
            ));
        }
        seen.push(byte[0]);
        if seen.ends_with(wanted.as_bytes()) {
            seen.truncate(seen.len() - wanted.len());
            return Ok(seen);
        }
        if seen.len() > 1 << 20 {
            return Err(io::Error::other("no leapd banner in the first MiB"));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frames_round_trip() {
        let frames = [
            Frame {
                channel: 0,
                msg: Msg::Hello {
                    version: VERSION,
                    client: "test".into(),
                },
            },
            Frame {
                channel: 7,
                msg: Msg::Video(Video::Frame {
                    pts_us: 16_666,
                    key: true,
                    data: vec![0, 0, 0, 1, 0x67, 1, 2, 3],
                }),
            },
            Frame {
                channel: 3,
                msg: Msg::Input(Input::TouchDown {
                    id: 2,
                    x: 0.25,
                    y: 0.75,
                }),
            },
        ];
        let mut wire = b"motd noise\nLEAP/1\n".to_vec();
        for frame in &frames {
            write_frame(&mut wire, frame).unwrap();
        }
        let mut reader = wire.as_slice();
        assert_eq!(read_banner(&mut reader).unwrap(), b"motd noise\n");
        for frame in &frames {
            let read = read_frame(&mut reader).unwrap().unwrap();
            assert_eq!(read.channel, frame.channel);
            assert_eq!(format!("{:?}", read.msg), format!("{:?}", frame.msg));
        }
        assert!(read_frame(&mut reader).unwrap().is_none());
    }

    #[test]
    fn oversized_frames_are_refused() {
        let mut wire = (MAX_FRAME as u32 + 1).to_le_bytes().to_vec();
        wire.extend([0; 8]);
        assert!(read_frame(&mut wire.as_slice()).is_err());
    }
}
