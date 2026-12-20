//! Plays the phone's sound: s16le PCM from leapd into the default output
//! device through a small jitter buffer, resampled to whatever rate the
//! device runs at.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result, anyhow, bail};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{FromSample, SampleFormat, SizedSample, StreamConfig};
use leap_client::Session;
use leap_proto::{Msg, Request};

/// Playback starts (and restarts after running dry) with this much queued.
const START_MS: usize = 60;
/// More than this queued means we've fallen behind: skip ahead.
const MAX_MS: usize = 200;
/// ... to this.
const TRIM_MS: usize = 80;

struct Buffer {
    frames: VecDeque<[f32; 2]>,
    playing: bool,
    /// Position between frames[0] and frames[1], for resampling.
    phase: f64,
}

pub fn run(session: &Session, stop: &crate::stream::Stop) -> Result<()> {
    let (channel, ..) = session.open(Request::Audio)?;
    let (rate, channels) = match channel.recv() {
        Some(Msg::AudioFormat { rate, channels }) => (rate, channels.max(1) as usize),
        Some(Msg::Error(error)) => bail!("{error}"),
        other => bail!("unexpected audio answer: {other:?}"),
    };

    let host = cpal::default_host();
    let device = host
        .default_output_device()
        .context("no audio output device")?;
    let supported = device.default_output_config()?;
    let config: StreamConfig = supported.config();
    let buffer = Arc::new(Mutex::new(Buffer {
        frames: VecDeque::new(),
        playing: false,
        phase: 0.0,
    }));
    let step = rate as f64 / config.sample_rate.0 as f64;
    let start = rate as usize * START_MS / 1000;
    let stream = match supported.sample_format() {
        SampleFormat::F32 => build::<f32>(&device, &config, buffer.clone(), step, start)?,
        SampleFormat::I16 => build::<i16>(&device, &config, buffer.clone(), step, start)?,
        SampleFormat::U16 => build::<u16>(&device, &config, buffer.clone(), step, start)?,
        SampleFormat::I32 => build::<i32>(&device, &config, buffer.clone(), step, start)?,
        SampleFormat::F64 => build::<f64>(&device, &config, buffer.clone(), step, start)?,
        other => bail!("unsupported output sample format {other}"),
    };
    stream.play()?;

    let max = rate as usize * MAX_MS / 1000;
    let trim = rate as usize * TRIM_MS / 1000;
    let mut carry: Vec<u8> = Vec::new();
    while !stop.stopped() {
        let Ok(msg) = channel.recv_timeout(crate::stream::POLL) else {
            break;
        };
        let Some(msg) = msg else { continue };
        match Some(msg) {
            Some(Msg::Data(bytes)) => {
                carry.extend_from_slice(&bytes);
                let frame_bytes = channels * 2;
                let whole = carry.len() / frame_bytes * frame_bytes;
                let mut buffer = buffer.lock().unwrap();
                for frame in carry[..whole].chunks_exact(frame_bytes) {
                    let sample = |index: usize| {
                        i16::from_le_bytes([frame[index * 2], frame[index * 2 + 1]]) as f32
                            / 32768.0
                    };
                    let left = sample(0);
                    let right = if channels > 1 { sample(1) } else { left };
                    buffer.frames.push_back([left, right]);
                }
                if buffer.frames.len() > max {
                    let excess = buffer.frames.len() - trim;
                    buffer.frames.drain(..excess);
                }
                drop(buffer);
                carry.drain(..whole);
            }
            Some(Msg::Error(error)) => return Err(anyhow!(error)),
            Some(Msg::Eof | Msg::Close | Msg::Exit(_)) | None => return Ok(()),
            Some(_) => {}
        }
    }
    channel.send(Msg::Close);
    Ok(())
}

fn build<T>(
    device: &cpal::Device,
    config: &StreamConfig,
    buffer: Arc<Mutex<Buffer>>,
    step: f64,
    start: usize,
) -> Result<cpal::Stream>
where
    T: SizedSample + FromSample<f32>,
{
    let channels = config.channels as usize;
    let stream = device.build_output_stream::<T, _, _>(
        config,
        move |out: &mut [T], _| {
            let mut buffer = buffer.lock().unwrap();
            for frame in out.chunks_exact_mut(channels) {
                let [left, right] = next(&mut buffer, step, start);
                for (index, sample) in frame.iter_mut().enumerate() {
                    let value = match (channels, index) {
                        (1, _) => (left + right) * 0.5,
                        (_, 0) => left,
                        (_, 1) => right,
                        _ => 0.0,
                    };
                    *sample = T::from_sample(value);
                }
            }
        },
        |error| eprintln!("leap-viewer: audio: {error}"),
        None,
    )?;
    Ok(stream)
}

/// One output frame: linear interpolation at `phase`, then advance.
fn next(buffer: &mut Buffer, step: f64, start: usize) -> [f32; 2] {
    if !buffer.playing {
        if buffer.frames.len() < start {
            return [0.0; 2];
        }
        buffer.playing = true;
    }
    if buffer.frames.len() < 2 {
        // Ran dry: wait for a cushion again rather than crackle.
        buffer.playing = false;
        return [0.0; 2];
    }
    let a = buffer.frames[0];
    let b = buffer.frames[1];
    let t = buffer.phase as f32;
    let out = [a[0] + (b[0] - a[0]) * t, a[1] + (b[1] - a[1]) * t];
    buffer.phase += step;
    while buffer.phase >= 1.0 && buffer.frames.len() >= 2 {
        buffer.frames.pop_front();
        buffer.phase -= 1.0;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn waits_then_resamples() {
        let mut buffer = Buffer {
            frames: (0..10).map(|i| [i as f32, -(i as f32)]).collect(),
            playing: false,
            phase: 0.0,
        };
        assert_eq!(next(&mut buffer, 0.5, 20), [0.0, 0.0]);
        assert!(!buffer.playing);
        assert_eq!(next(&mut buffer, 0.5, 4), [0.0, 0.0]);
        assert_eq!(next(&mut buffer, 0.5, 4), [0.5, -0.5]);
        assert_eq!(next(&mut buffer, 0.5, 4), [1.0, -1.0]);
        // Downsampling by 2 skips every other frame.
        let mut fast = Buffer {
            frames: (0..10).map(|i| [i as f32, 0.0]).collect(),
            playing: true,
            phase: 0.0,
        };
        let got: Vec<f32> = (0..4).map(|_| next(&mut fast, 2.0, 0)[0]).collect();
        assert_eq!(got, [0.0, 2.0, 4.0, 6.0]);
    }
}
