//! The shared-memory path: `zwlr-screencopy-unstable-v1` into wl_shm
//! buffers, converted on the CPU and encoded by OpenH264.
//!
//! Screencopy buffers keep the output's native pixel axes, so the converter
//! turns them upright using wl_output's transform. `copy_with_damage` makes
//! the compositor answer only when the screen changed, so a still screen
//! costs nothing.

use std::os::fd::{AsFd, FromRawFd, OwnedFd};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use leap_proto::MirrorOptions;
use wayland_client::globals::{GlobalListContents, registry_queue_init};
use wayland_client::protocol::{wl_buffer, wl_output, wl_registry, wl_shm, wl_shm_pool};
use wayland_client::{Connection, Dispatch, Proxy, QueueHandle, WEnum};
use wayland_protocols_wlr::screencopy::v1::client::{
    zwlr_screencopy_frame_v1 as frame_v1, zwlr_screencopy_manager_v1,
};

use super::software::{Converter, PixelOrder, SoftwareEncoder};
use super::{Outcome, Stream, Transform, connect, monotonic_ns, scaled_size};
use crate::log;

#[derive(Default)]
struct OutputInfo {
    name: String,
    transform: u32,
}

#[derive(Default, Clone, Copy, PartialEq, Eq)]
struct BufferSpec {
    format: u32,
    width: u32,
    height: u32,
    stride: u32,
}

#[derive(Default)]
struct State {
    outputs: Vec<OutputInfo>,
    spec: Option<BufferSpec>,
    spec_done: bool,
    y_invert: bool,
    ready: Option<u64>,
    failed: bool,
}

struct ShmBuffer {
    spec: BufferSpec,
    buffer: wl_buffer::WlBuffer,
    pool: wl_shm_pool::WlShmPool,
    map: *mut libc::c_void,
    len: usize,
}

impl ShmBuffer {
    fn new(shm: &wl_shm::WlShm, spec: BufferSpec, qh: &QueueHandle<State>) -> Result<Self> {
        let len = spec.stride as usize * spec.height as usize;
        // SAFETY: a new anonymous file of `len` bytes, mapped shared.
        let (fd, map) = unsafe {
            let fd = libc::memfd_create(c"leap-capture".as_ptr(), libc::MFD_CLOEXEC);
            if fd < 0 {
                bail!("memfd_create: {}", std::io::Error::last_os_error());
            }
            let fd = OwnedFd::from_raw_fd(fd);
            if libc::ftruncate(std::os::fd::AsRawFd::as_raw_fd(&fd), len as libc::off_t) != 0 {
                bail!("ftruncate: {}", std::io::Error::last_os_error());
            }
            let map = libc::mmap(
                std::ptr::null_mut(),
                len,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                std::os::fd::AsRawFd::as_raw_fd(&fd),
                0,
            );
            if map == libc::MAP_FAILED {
                bail!("mmap: {}", std::io::Error::last_os_error());
            }
            (fd, map)
        };
        let pool = shm.create_pool(fd.as_fd(), len as i32, qh, ());
        let format = match spec.format {
            0 => wl_shm::Format::Argb8888,
            1 => wl_shm::Format::Xrgb8888,
            other => bail!("unsupported screencopy format {other:#x}"),
        };
        let buffer = pool.create_buffer(
            0,
            spec.width as i32,
            spec.height as i32,
            spec.stride as i32,
            format,
            qh,
            (),
        );
        Ok(Self {
            spec,
            buffer,
            pool,
            map,
            len,
        })
    }

    fn pixels(&self) -> &[u8] {
        // SAFETY: the mapping is `len` bytes and lives as long as self.
        unsafe { std::slice::from_raw_parts(self.map.cast::<u8>(), self.len) }
    }
}

impl Drop for ShmBuffer {
    fn drop(&mut self) {
        self.buffer.destroy();
        self.pool.destroy();
        // SAFETY: unmapping our own mapping.
        unsafe { libc::munmap(self.map, self.len) };
    }
}

/// The output to mirror: the built-in panel if there is one.
fn pick_output(outputs: &[OutputInfo]) -> usize {
    if let Ok(wanted) = std::env::var("LEAP_OUTPUT")
        && let Some(index) = outputs.iter().position(|output| output.name == wanted)
    {
        return index;
    }
    outputs
        .iter()
        .position(|output| {
            ["DSI-", "eDP-", "LVDS-"]
                .iter()
                .any(|prefix| output.name.starts_with(prefix))
        })
        .unwrap_or(0)
}

pub fn stream(
    session: &leap_proto::SessionInfo,
    options: &MirrorOptions,
    stream: &mut Stream,
) -> Result<Outcome> {
    let connection: Connection = connect(session)?;
    let (globals, mut queue) = registry_queue_init::<State>(&connection)?;
    let qh = queue.handle();
    let shm: wl_shm::WlShm = globals.bind(&qh, 1..=1, ())?;
    let manager: zwlr_screencopy_manager_v1::ZwlrScreencopyManagerV1 = globals
        .bind(&qh, 1..=3, ())
        .context("the compositor offers no wlr-screencopy")?;
    let version = manager.version();
    let mut state = State::default();
    let outputs: Vec<wl_output::WlOutput> = globals.contents().with_list(|list| {
        list.iter()
            .filter(|global| global.interface == "wl_output")
            .enumerate()
            .map(|(index, global)| {
                state.outputs.push(OutputInfo::default());
                globals.registry().bind::<wl_output::WlOutput, _, _>(
                    global.name,
                    global.version.min(4),
                    &qh,
                    index,
                )
            })
            .collect()
    });
    if outputs.is_empty() {
        bail!("the compositor has no outputs");
    }
    queue.roundtrip(&mut state)?;
    let index = pick_output(&state.outputs);
    let output = &outputs[index];
    log(&format!(
        "screencopy v{version} of {}",
        state.outputs[index].name
    ));

    let fps = options.fps.clamp(1, 240);
    let period = Duration::from_secs(1) / fps;
    let bitrate = options.bitrate.clamp(500_000, 50_000_000);
    let mut buffer: Option<ShmBuffer> = None;
    let mut encoder: Option<(SoftwareEncoder, Converter, u32, bool)> = None;
    let mut failures = 0u32;
    let mut dark = false;
    let mut next_ns = monotonic_ns();

    loop {
        if stream.stopped() {
            return Ok(Outcome::Ended);
        }
        // Pace to the frame rate, and wait while the link is backed up.
        let now = monotonic_ns();
        if now < next_ns {
            std::thread::sleep(Duration::from_nanos(next_ns - now));
        }
        if stream.congested() {
            std::thread::sleep(Duration::from_millis(2));
            continue;
        }
        next_ns = monotonic_ns() + period.as_nanos() as u64;

        state.spec = None;
        state.spec_done = false;
        state.ready = None;
        state.failed = false;
        let frame = manager.capture_output(0, output, &qh, ());
        while state.spec.is_none() || (version >= 3 && !state.spec_done) {
            if state.failed {
                break;
            }
            queue.blocking_dispatch(&mut state)?;
        }
        if state.failed {
            frame.destroy();
            failures += 1;
            if failures >= 3 && !std::mem::replace(&mut dark, true) {
                stream.screen_off();
            }
            std::thread::sleep(Duration::from_millis(250));
            continue;
        }
        let spec = state.spec.expect("buffer spec");
        if buffer.as_ref().is_none_or(|buffer| buffer.spec != spec) {
            buffer = Some(ShmBuffer::new(&shm, spec, &qh)?);
        }
        let current = buffer.as_ref().expect("buffer");
        // With damage, the compositor holds the frame until something on
        // screen changes (or answers at once the first time).
        if version >= 2 && encoder.is_some() {
            frame.copy_with_damage(&current.buffer);
        } else {
            frame.copy(&current.buffer);
        }
        while state.ready.is_none() && !state.failed {
            // Wake now and then so a viewer leaving a still screen is noticed.
            connection.flush()?;
            if let Some(guard) = queue.prepare_read() {
                let fd = guard.connection_fd();
                let mut poll = libc::pollfd {
                    fd: std::os::fd::AsRawFd::as_raw_fd(&fd),
                    events: libc::POLLIN,
                    revents: 0,
                };
                // SAFETY: one valid pollfd.
                if unsafe { libc::poll(&mut poll, 1, 200) } > 0 {
                    let _ = guard.read();
                } else {
                    drop(guard);
                }
            }
            queue.dispatch_pending(&mut state)?;
            if stream.stopped() {
                frame.destroy();
                return Ok(Outcome::Ended);
            }
        }
        frame.destroy();
        if state.failed {
            failures += 1;
            continue;
        }
        failures = 0;
        if std::mem::take(&mut dark) {
            log("screen on again");
        }

        let transform = state.outputs[index].transform;
        let rebuild = encoder
            .as_ref()
            .is_none_or(|(_, _, t, y)| *t != transform || *y != state.y_invert);
        if rebuild {
            let transform_value = Transform::from_wayland(transform);
            let (lw, lh) = if transform_value.swaps_axes() {
                (spec.height, spec.width)
            } else {
                (spec.width, spec.height)
            };
            let size = if options.size == 0 { 0 } else { options.size.min(1080) };
            let (width, height) = scaled_size(lw, lh, size);
            let converter = Converter::new(
                spec.width,
                spec.height,
                spec.stride,
                transform_value,
                state.y_invert,
                PixelOrder::Bgrx,
                width,
                height,
            );
            let software = SoftwareEncoder::new(width, height, fps, bitrate)?;
            stream.set_transform(transform_value);
            if !stream.config(width, height, "openh264 (shm)") {
                return Ok(Outcome::Ended);
            }
            encoder = Some((software, converter, transform, state.y_invert));
        }
        let (software, converter, ..) = encoder.as_mut().expect("encoder");
        let yuv = converter.convert(current.pixels());
        if stream.wants_key() {
            software.force_key_frame();
        }
        let data = software.encode(yuv)?;
        let time = state.ready.unwrap_or_else(monotonic_ns);
        if !stream.frame(time, data) {
            return Ok(Outcome::Ended);
        }
    }
}

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for State {
    fn event(
        _: &mut Self,
        _: &wl_registry::WlRegistry,
        _: wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<wl_output::WlOutput, usize> for State {
    fn event(
        state: &mut Self,
        _: &wl_output::WlOutput,
        event: wl_output::Event,
        index: &usize,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let Some(output) = state.outputs.get_mut(*index) else {
            return;
        };
        match event {
            wl_output::Event::Geometry {
                transform: WEnum::Value(transform),
                ..
            } => output.transform = transform.into(),
            wl_output::Event::Name { name } => output.name = name,
            _ => {}
        }
    }
}

impl Dispatch<frame_v1::ZwlrScreencopyFrameV1, ()> for State {
    fn event(
        state: &mut Self,
        _: &frame_v1::ZwlrScreencopyFrameV1,
        event: frame_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            frame_v1::Event::Buffer {
                format,
                width,
                height,
                stride,
            } => {
                let format: u32 = match format {
                    WEnum::Value(format) => format.into(),
                    WEnum::Unknown(value) => value,
                };
                // Only the 32-bit formats the converter reads.
                if format <= 1 && state.spec.is_none() {
                    state.spec = Some(BufferSpec {
                        format,
                        width,
                        height,
                        stride,
                    });
                }
            }
            frame_v1::Event::BufferDone => state.spec_done = true,
            frame_v1::Event::Flags { flags } => {
                state.y_invert = matches!(flags, WEnum::Value(flags) if flags.contains(frame_v1::Flags::YInvert));
            }
            frame_v1::Event::Ready {
                tv_sec_hi,
                tv_sec_lo,
                tv_nsec,
            } => {
                let seconds = (u64::from(tv_sec_hi) << 32) | u64::from(tv_sec_lo);
                state.ready = Some(seconds * 1_000_000_000 + u64::from(tv_nsec));
            }
            frame_v1::Event::Failed => state.failed = true,
            _ => {}
        }
    }
}

macro_rules! ignore_events {
    ($($interface:ty),* $(,)?) => {$(
        impl Dispatch<$interface, ()> for State {
            fn event(
                _: &mut Self,
                _: &$interface,
                _: <$interface as wayland_client::Proxy>::Event,
                _: &(),
                _: &Connection,
                _: &QueueHandle<Self>,
            ) {
            }
        }
    )*};
}

ignore_events!(
    wl_shm::WlShm,
    wl_shm_pool::WlShmPool,
    wl_buffer::WlBuffer,
    zwlr_screencopy_manager_v1::ZwlrScreencopyManagerV1,
);
