//! Audio forwarding: what the phone plays, captured from the default sink's
//! monitor by `pw-record` in the session, sent as 48 kHz stereo s16le.
//!
//! PipeWire's pw-record writes raw samples to stdout with `--raw`; builds
//! without it write an AU container (big-endian samples), which is parsed
//! and swapped here. `LEAP_AUDIO_COMMAND` replaces the capture command with
//! one that prints raw s16le 48 kHz stereo (for testing, or other servers).

use std::io::Read;
use std::os::unix::process::CommandExt;
use std::process::{Command, Stdio};

use anyhow::{Context, Result, bail};
use leap_proto::mux::Channel;
use leap_proto::Msg;

use crate::session;

const RATE: u32 = 48_000;
const CHANNELS: u16 = 2;
/// Audio queued beyond this is dropped instead of delaying everything.
const BACKLOG_LIMIT: usize = 192 << 10;

pub fn run(channel: Channel) -> Result<()> {
    let session = session::find().context("no graphical session is running")?;
    let mut command = match std::env::var("LEAP_AUDIO_COMMAND") {
        Ok(line) => {
            let mut command = Command::new("/bin/sh");
            command.arg("-c").arg(line);
            command
        }
        Err(_) => {
            let mut probe = Command::new("pw-record");
            probe.arg("--help");
            session::enter(&mut probe, &session);
            let help = probe
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .output()
                .context("pw-record is not installed (it comes with PipeWire)")?;
            let raw = String::from_utf8_lossy(&help.stdout).contains("--raw");
            let mut command = Command::new("pw-record");
            command
                .args(["-P", "{ stream.capture.sink=true node.name=leap-audio }"])
                .args(["--rate", &RATE.to_string()])
                .args(["--channels", &CHANNELS.to_string()])
                .args(["--format", "s16", "--latency", "20ms"]);
            if raw {
                command.arg("--raw");
            }
            command.arg("-");
            command
        }
    };
    session::enter(&mut command, &session);
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0)
        .spawn()
        .context("cannot start pw-record")?;
    let pid = child.id() as libc::pid_t;
    let mut stdout = child.stdout.take().expect("stdout");
    let (sender, receiver) = channel.split();
    sender.send(Msg::Accepted {
        size: None,
        mode: None,
    });
    sender.send(Msg::AudioFormat {
        rate: RATE,
        channels: CHANNELS,
    });

    // The viewer leaving ends the capture.
    std::thread::spawn(move || {
        while let Some(msg) = receiver.recv() {
            if matches!(msg, Msg::Close | Msg::Eof) {
                break;
            }
        }
        // SAFETY: signalling the process group this channel started.
        unsafe { libc::kill(-pid, libc::SIGTERM) };
    });

    let mut decoder = Decoder::default();
    // 10 ms of audio per read keeps latency low without a flood of frames.
    let mut buffer = vec![0u8; (RATE as usize / 100) * CHANNELS as usize * 2];
    loop {
        let read = match stdout.read(&mut buffer) {
            Ok(0) => break,
            Ok(read) => read,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        };
        let samples = decoder.feed(&buffer[..read])?;
        if samples.is_empty() {
            continue;
        }
        if sender.backlog() > BACKLOG_LIMIT {
            continue;
        }
        if !sender.send(Msg::Data(samples)) {
            break;
        }
    }
    // SAFETY: as above.
    unsafe { libc::kill(-pid, libc::SIGTERM) };
    let mut errors = String::new();
    if let Some(mut stderr) = child.stderr.take() {
        let _ = stderr.read_to_string(&mut errors);
    }
    let status = child.wait()?;
    if !status.success() && !sender.is_closed() && !errors.trim().is_empty() {
        bail!("audio capture failed: {}", errors.trim());
    }
    Ok(())
}

/// Turns pw-record's output, raw or AU, into s16le bytes.
#[derive(Default)]
pub struct Decoder {
    state: State,
    pending: Vec<u8>,
}

#[derive(Default, PartialEq, Debug)]
enum State {
    /// Not yet known: the first bytes decide.
    #[default]
    Sniffing,
    /// AU header: skip this many more bytes, then big-endian samples.
    AuHeader(usize),
    AuData,
    Raw,
}

impl Decoder {
    pub fn feed(&mut self, bytes: &[u8]) -> Result<Vec<u8>> {
        self.pending.extend_from_slice(bytes);
        loop {
            match self.state {
                State::Sniffing => {
                    if self.pending.len() < 24 {
                        return Ok(Vec::new());
                    }
                    if &self.pending[..4] == b".snd" {
                        let offset = u32::from_be_bytes(self.pending[4..8].try_into().unwrap());
                        let encoding = u32::from_be_bytes(self.pending[12..16].try_into().unwrap());
                        let rate = u32::from_be_bytes(self.pending[16..20].try_into().unwrap());
                        let channels = u32::from_be_bytes(self.pending[20..24].try_into().unwrap());
                        // 3: 16-bit linear PCM.
                        if encoding != 3 || rate != RATE || channels != u32::from(CHANNELS) {
                            bail!("pw-record wrote AU encoding {encoding}, {rate} Hz, {channels} channels");
                        }
                        self.state = State::AuHeader(offset as usize);
                    } else {
                        self.state = State::Raw;
                    }
                }
                State::AuHeader(skip) => {
                    let take = skip.min(self.pending.len());
                    self.pending.drain(..take);
                    if take < skip {
                        self.state = State::AuHeader(skip - take);
                        return Ok(Vec::new());
                    }
                    self.state = State::AuData;
                }
                State::AuData | State::Raw => {
                    // Whole samples only.
                    let whole = self.pending.len() & !1;
                    let mut out: Vec<u8> = self.pending.drain(..whole).collect();
                    if self.state == State::AuData {
                        for pair in out.as_chunks_mut::<2>().0 {
                            pair.swap(0, 1);
                        }
                    }
                    return Ok(out);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn raw_passes_through() {
        let mut decoder = Decoder::default();
        let data: Vec<u8> = (0..64).collect();
        assert!(decoder.feed(&data[..10]).unwrap().is_empty());
        let out = decoder.feed(&data[10..]).unwrap();
        assert_eq!(out, data);
    }

    #[test]
    fn au_is_unwrapped_and_swapped() {
        let mut au = b".snd".to_vec();
        for value in [24u32 + 4, u32::MAX, 3, 48_000, 2] {
            au.extend(value.to_be_bytes());
        }
        au.extend([0xde, 0xad, 0xbe, 0xef]); // annotation, skipped
        au.extend([0x12, 0x34, 0x56, 0x78]);
        let mut decoder = Decoder::default();
        let mut out = Vec::new();
        for byte in au {
            out.extend(decoder.feed(&[byte]).unwrap());
        }
        assert_eq!(out, [0x34, 0x12, 0x78, 0x56]);
    }
}
