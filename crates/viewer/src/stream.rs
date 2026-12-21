//! Everything that talks to the phone. Runs on plain threads; the window
//! hears about it through `Event`s and reads decoded frames from `Latest`.

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use async_channel::Sender;
use leap_client::{Session, Target};
use leap_proto::{DeviceInfo, Msg, MirrorOptions, Request, Video};
use leap_proto::mux::ChannelSender;
use openh264::decoder::Decoder;
use openh264::formats::YUVSource;

use crate::yuv;

pub enum Event {
    Connected {
        info: DeviceInfo,
        session: Arc<Session>,
        /// Sends `Input` on the mirror channel; None when view-only.
        input: Option<ChannelSender>,
    },
    /// The clipboard channel is up; send host changes here.
    ClipboardReady(ChannelSender),
    Config {
        width: u32,
        height: u32,
        encoder: String,
    },
    /// A new frame is in `Latest`.
    Frame,
    ScreenOff,
    /// The phone's clipboard changed.
    Clipboard(String),
    /// Something worth telling the user that isn't fatal.
    Notice(String),
    Failed(String),
    Closed,
}

/// A decoded frame: BGRA, 4 bytes a pixel, no padding.
pub struct Picture {
    pub width: u32,
    pub height: u32,
    pub bgra: Vec<u8>,
}

/// The newest decoded frame, waiting for the window to take it. Older ones
/// it never got to are simply replaced: there's no point painting the past.
pub type Latest = Arc<Mutex<Option<Picture>>>;

pub struct Options {
    pub target: Target,
    pub mirror: MirrorOptions,
    pub audio: bool,
}

/// Connects and streams until the connection ends. Reports everything,
/// failure included, as events.
pub fn start(options: Arc<Options>, events: Sender<Event>, latest: Latest) {
    thread::spawn(move || {
        let result = run(&options, &events, &latest);
        let _ = events.send_blocking(match result {
            Ok(()) => Event::Closed,
            Err(error) => Event::Failed(format!("{error:#}")),
        });
    });
}

/// Set when the stream ends, so the sound and clipboard threads let go of
/// the session too (and a reconnect doesn't play everything twice).
pub struct Stop(Arc<AtomicBool>);

impl Stop {
    pub fn stopped(&self) -> bool {
        self.0.load(Ordering::Relaxed)
    }
}

struct StopOnDrop(Arc<AtomicBool>);

impl Drop for StopOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

pub const POLL: Duration = Duration::from_millis(250);

fn run(options: &Options, events: &Sender<Event>, latest: &Latest) -> Result<()> {
    let session = Arc::new(Session::connect(&options.target)?);
    let stop = Arc::new(AtomicBool::new(false));
    let _stop = StopOnDrop(stop.clone());
    let mut mirror = options.mirror.clone();
    if mirror.control && !session.info.input {
        // Watching beats nothing; say why touch is dead.
        mirror.control = false;
        let _ = events.send_blocking(Event::Notice(
            "View only: leapd can't write /dev/uinput. Run `leap setup`.".into(),
        ));
    }
    let (channel, ..) = session.open(Request::Mirror(mirror.clone()))?;
    let (input, video) = channel.split();
    let _ = events.send_blocking(Event::Connected {
        info: session.info.clone(),
        session: session.clone(),
        input: mirror.control.then_some(input),
    });

    if options.audio {
        let session = session.clone();
        let events = events.clone();
        let stop = Stop(stop.clone());
        thread::spawn(move || {
            if let Err(error) = crate::audio::run(&session, &stop) {
                let _ = events.send_blocking(Event::Notice(format!("no sound: {error:#}")));
            }
        });
    }
    {
        let session = session.clone();
        let events = events.clone();
        let stop = Stop(stop.clone());
        thread::spawn(move || {
            if let Err(error) = clipboard(&session, &events, &stop) {
                let _ = events.send_blocking(Event::Notice(format!("no clipboard sync: {error:#}")));
            }
        });
    }

    let mut decoder = Decoder::new()?;
    let mut queue: VecDeque<Msg> = VecDeque::new();
    let mut pixels: Vec<u8> = Vec::new();
    let mut failures = 0;
    loop {
        if queue.is_empty() {
            match video.recv() {
                Some(msg) => queue.push_back(msg),
                None => return Ok(()),
            }
        }
        while let Ok(Some(msg)) = video.try_recv() {
            queue.push_back(msg);
        }
        let msg = queue.pop_front().expect("queue is not empty");
        match msg {
            Msg::Video(Video::Config {
                width,
                height,
                encoder,
                ..
            }) => {
                // A new stream (rotation, restart): start clean.
                decoder = Decoder::new()?;
                let _ = events.send_blocking(Event::Config {
                    width,
                    height,
                    encoder,
                });
            }
            Msg::Video(Video::Frame { data, key, .. }) => {
                // After errors, start from the key frame with a clean decoder
                // rather than one that may still hold the broken state.
                if failures > 0 && key {
                    decoder = Decoder::new()?;
                }
                // Every frame has to go through the decoder (later ones
                // depend on it), but only the newest is worth converting.
                let behind = queue
                    .iter()
                    .any(|msg| matches!(msg, Msg::Video(Video::Frame { .. })));
                match decoder.decode(&data) {
                    Ok(Some(yuv)) if !behind => {
                        failures = 0;
                        let (width, height) = yuv.dimensions();
                        let (y_stride, uv_stride, _) = yuv.strides();
                        pixels.resize(width * height * 4, 0);
                        yuv::to_bgra(
                            &yuv::Planes {
                                width,
                                height,
                                y: yuv.y(),
                                u: yuv.u(),
                                v: yuv.v(),
                                y_stride,
                                uv_stride,
                            },
                            &mut pixels,
                        );
                        let picture = Picture {
                            width: width as u32,
                            height: height as u32,
                            bgra: std::mem::take(&mut pixels),
                        };
                        let fresh = latest.lock().unwrap().replace(picture).is_none();
                        if fresh {
                            let _ = events.send_blocking(Event::Frame);
                        }
                    }
                    Ok(_) => failures = 0,
                    Err(error) => {
                        failures += 1;
                        if failures == 30 {
                            let _ = events
                                .send_blocking(Event::Notice(format!("video decoding fails: {error}")));
                        }
                    }
                }
            }
            Msg::Video(Video::ScreenOff) => {
                let _ = events.send_blocking(Event::ScreenOff);
            }
            Msg::Error(error) => bail!("{error}"),
            Msg::Close | Msg::Eof | Msg::Exit(_) => return Ok(()),
            _ => {}
        }
    }
}

fn clipboard(session: &Session, events: &Sender<Event>, stop: &Stop) -> Result<()> {
    let (channel, ..) = session.open(Request::Clipboard)?;
    let (sender, receiver) = channel.split();
    let _ = events.send_blocking(Event::ClipboardReady(sender));
    // leapd starts with the phone's current clipboard. The desktop's wins at
    // connect time (the window pushes it), so that one is not applied.
    let mut first = true;
    while !stop.stopped() {
        let Ok(msg) = receiver.recv_timeout(POLL) else {
            break;
        };
        let Some(msg) = msg else { continue };
        match msg {
            Msg::Clipboard(_) if first => first = false,
            Msg::Clipboard(text) => {
                let _ = events.send_blocking(Event::Clipboard(text));
            }
            Msg::Error(error) => bail!("{error}"),
            Msg::Close | Msg::Exit(_) => break,
            _ => {}
        }
    }
    Ok(())
}

/// Takes a full-resolution PNG screenshot and saves it, returning the path.
pub fn screenshot(session: &Session) -> Result<PathBuf> {
    let (channel, ..) = session.open(Request::Screenshot { scale: 1.0 })?;
    let mut png = Vec::new();
    loop {
        match channel.recv() {
            Some(Msg::Data(data)) => png.extend(data),
            Some(Msg::Eof) => break,
            Some(Msg::Error(error)) => bail!("{error}"),
            Some(Msg::Close) | None => bail!("the screenshot was interrupted"),
            Some(_) => {}
        }
    }
    let dir = pictures_dir();
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |time| time.as_secs());
    let name = format!(
        "{}-{stamp}.png",
        if session.info.hostname.is_empty() {
            "phone"
        } else {
            &session.info.hostname
        }
    );
    let path = dir.join(name);
    std::fs::write(&path, &png).with_context(|| format!("could not write {}", path.display()))?;
    Ok(path)
}

fn pictures_dir() -> PathBuf {
    let home = std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" });
    if let Some(home) = home {
        let pictures = PathBuf::from(home).join("Pictures");
        if pictures.is_dir() {
            return pictures;
        }
    }
    std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
}
