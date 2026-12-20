//! Clipboard sync through `zwlr-data-control-unstable-v1` (Denial and
//! wlroots compositors offer it).
//!
//! A Wayland selection lives only as long as the client offering it, so
//! setting the clipboard starts a detached `leapd hold-clipboard` that owns
//! the selection until someone copies something else, as wl-copy does.
//! Watching runs in the channel's own thread: the current text first, then
//! every change.

use std::io::{Read, Write};
use std::os::fd::{AsFd, FromRawFd, OwnedFd};
use std::os::unix::process::CommandExt;
use std::process::{Command, Stdio};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use leap_proto::mux::Channel;
use leap_proto::{ExitStatus, Msg};
use wayland_client::globals::{GlobalListContents, registry_queue_init};
use wayland_client::protocol::{wl_registry, wl_seat};
use wayland_client::{Connection, Dispatch, QueueHandle, event_created_child};
use wayland_protocols_wlr::data_control::v1::client::{
    zwlr_data_control_device_v1 as device_v1, zwlr_data_control_manager_v1 as manager_v1,
    zwlr_data_control_offer_v1 as offer_v1, zwlr_data_control_source_v1 as source_v1,
};

use crate::mirror::connect;
use crate::session::{self, SessionDetails};

const TEXT_TYPES: [&str; 5] = [
    "text/plain;charset=utf-8",
    "text/plain",
    "UTF8_STRING",
    "TEXT",
    "STRING",
];
/// Clipboards bigger than this are not text anyone meant to sync.
const MAX_TEXT: usize = 4 << 20;

#[derive(Default)]
struct State {
    /// Offers being described, with their MIME types.
    offers: Vec<(offer_v1::ZwlrDataControlOfferV1, Vec<String>)>,
    /// The current selection changed to this offer (None: cleared).
    selection: Option<Option<offer_v1::ZwlrDataControlOfferV1>>,
    // Holding: the text, and whether our source was replaced.
    text: String,
    cancelled: bool,
}

struct Wayland {
    connection: Connection,
    queue: wayland_client::EventQueue<State>,
    state: State,
    manager: manager_v1::ZwlrDataControlManagerV1,
    device: device_v1::ZwlrDataControlDeviceV1,
}

fn open(session: &leap_proto::SessionInfo) -> Result<Wayland> {
    let connection = connect(session)?;
    let (globals, queue) = registry_queue_init::<State>(&connection)?;
    let qh = queue.handle();
    let seat: wl_seat::WlSeat = globals.bind(&qh, 1..=1, ())?;
    let manager: manager_v1::ZwlrDataControlManagerV1 = globals
        .bind(&qh, 1..=2, ())
        .context("the compositor offers no wlr-data-control")?;
    let device = manager.get_data_device(&seat, &qh, ());
    Ok(Wayland {
        connection,
        queue,
        state: State::default(),
        manager,
        device,
    })
}

impl Wayland {
    /// Dispatches what arrives within `timeout`.
    fn dispatch(&mut self, timeout: Duration) -> Result<()> {
        self.connection.flush()?;
        if let Some(guard) = self.queue.prepare_read() {
            let mut poll = libc::pollfd {
                fd: std::os::fd::AsRawFd::as_raw_fd(&guard.connection_fd()),
                events: libc::POLLIN,
                revents: 0,
            };
            // SAFETY: one valid pollfd.
            if unsafe { libc::poll(&mut poll, 1, timeout.as_millis() as i32) } > 0 {
                let _ = guard.read();
            }
        }
        self.queue.dispatch_pending(&mut self.state)?;
        Ok(())
    }

    /// The text of `offer`, if it has a text type.
    fn read(&mut self, offer: &offer_v1::ZwlrDataControlOfferV1) -> Result<Option<String>> {
        let types = self
            .state
            .offers
            .iter()
            .find(|(candidate, _)| candidate == offer)
            .map(|(_, types)| types.clone())
            .unwrap_or_default();
        let Some(mime) = TEXT_TYPES
            .iter()
            .find(|wanted| types.iter().any(|offered| offered == *wanted))
        else {
            return Ok(None);
        };
        let (reader, writer) = pipe()?;
        offer.receive(mime.to_string(), writer.as_fd());
        drop(writer);
        self.connection.flush()?;
        let mut file = std::fs::File::from(reader);
        let mut bytes = Vec::new();
        (&mut file).take(MAX_TEXT as u64 + 1).read_to_end(&mut bytes)?;
        if bytes.len() > MAX_TEXT {
            return Ok(None);
        }
        Ok(Some(String::from_utf8_lossy(&bytes).into_owned()))
    }

    /// Waits for the next selection event and returns its text (None: not
    /// text, or cleared).
    fn next_selection(&mut self, timeout: Duration) -> Result<Option<Option<String>>> {
        self.dispatch(timeout)?;
        let Some(selection) = self.state.selection.take() else {
            return Ok(None);
        };
        let text = match &selection {
            Some(offer) => self.read(offer)?,
            None => None,
        };
        // Offers other than the current selection are done with.
        self.state.offers.retain(|(offer, _)| {
            let keep = selection.as_ref() == Some(offer);
            if !keep {
                offer.destroy();
            }
            keep
        });
        Ok(Some(text))
    }
}

fn pipe() -> Result<(OwnedFd, OwnedFd)> {
    let mut fds = [0; 2];
    // SAFETY: pipe2 writes two new descriptors.
    if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) } != 0 {
        bail!("pipe: {}", std::io::Error::last_os_error());
    }
    // SAFETY: both are fresh descriptors this function owns.
    Ok(unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) })
}

/// Starts a detached holder that owns the selection with `text`.
fn set(session: &leap_proto::SessionInfo, text: &str) -> Result<()> {
    let mut holder = Command::new(std::env::current_exe()?);
    holder
        .arg("hold-clipboard")
        .env("LEAP_WAYLAND_DISPLAY", session.socket())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    session::enter(&mut holder, session);
    // SAFETY: setsid is async-signal-safe; the holder outlives this session.
    unsafe {
        holder.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }
    let mut child = holder.spawn().context("cannot start the clipboard holder")?;
    child
        .stdin
        .take()
        .expect("stdin")
        .write_all(text.as_bytes())?;
    // The holder says "ok" once it owns the selection.
    let mut answer = [0u8; 2];
    child
        .stdout
        .take()
        .expect("stdout")
        .read_exact(&mut answer)
        .context("the clipboard holder failed")?;
    // Reap it whenever it ends, without waiting here.
    std::thread::spawn(move || child.wait());
    Ok(())
}

/// `leapd hold-clipboard`: owns the selection with stdin's text until
/// another client takes it.
pub fn hold() -> Result<()> {
    let mut text = String::new();
    std::io::stdin().read_to_string(&mut text)?;
    let session = session::find().context("no graphical session is running")?;
    let mut wayland = open(&session)?;
    let qh = wayland.queue.handle();
    wayland.state.text = text;
    let source = wayland.manager.create_data_source(&qh, ());
    for mime in TEXT_TYPES {
        source.offer(mime.into());
    }
    wayland.device.set_selection(Some(&source));
    wayland.queue.roundtrip(&mut wayland.state)?;
    let mut stdout = std::io::stdout();
    stdout.write_all(b"ok")?;
    stdout.flush()?;
    // Fully detach from the requester.
    // SAFETY: closing this process's own stdio.
    unsafe {
        libc::close(0);
        libc::close(1);
    }
    while !wayland.state.cancelled {
        wayland.queue.blocking_dispatch(&mut wayland.state)?;
    }
    Ok(())
}

pub fn run(channel: Channel) -> Result<()> {
    let session = session::find().context("no graphical session is running")?;
    let mut wayland = open(&session)?;
    channel.send(Msg::Accepted {
        size: None,
        mode: None,
    });
    // The first selection event describes the clipboard as it is now.
    let mut last: Option<String> = None;
    let mut first = true;
    for _ in 0..10 {
        if let Some(text) = wayland.next_selection(Duration::from_millis(100))? {
            let text = text.unwrap_or_default();
            channel.send(Msg::Clipboard(text.clone()));
            last = Some(text);
            first = false;
            break;
        }
    }
    if first {
        channel.send(Msg::Clipboard(String::new()));
        last = Some(String::new());
    }
    loop {
        match channel.try_recv() {
            Ok(Some(Msg::Clipboard(text))) => {
                if last.as_deref() != Some(text.as_str()) {
                    set(&session, &text)?;
                    last = Some(text);
                }
                continue;
            }
            Ok(Some(Msg::Eof)) => {
                channel.send(Msg::Exit(ExitStatus::Code(0)));
            }
            Ok(Some(Msg::Close)) | Err(()) => return Ok(()),
            Ok(_) => {}
        }
        if let Some(text) = wayland.next_selection(Duration::from_millis(100))? {
            let Some(text) = text else { continue };
            // Our own holder's selection echoes back: skip what we just set.
            if last.as_deref() != Some(text.as_str()) {
                channel.send(Msg::Clipboard(text.clone()));
                last = Some(text);
            }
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

impl Dispatch<device_v1::ZwlrDataControlDeviceV1, ()> for State {
    fn event(
        state: &mut Self,
        _: &device_v1::ZwlrDataControlDeviceV1,
        event: device_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            device_v1::Event::DataOffer { id } => state.offers.push((id, Vec::new())),
            device_v1::Event::Selection { id } => state.selection = Some(id),
            _ => {}
        }
    }

    event_created_child!(State, device_v1::ZwlrDataControlDeviceV1, [
        device_v1::EVT_DATA_OFFER_OPCODE => (offer_v1::ZwlrDataControlOfferV1, ()),
    ]);
}

impl Dispatch<offer_v1::ZwlrDataControlOfferV1, ()> for State {
    fn event(
        state: &mut Self,
        offer: &offer_v1::ZwlrDataControlOfferV1,
        event: offer_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let offer_v1::Event::Offer { mime_type } = event
            && let Some((_, types)) = state.offers.iter_mut().find(|(o, _)| o == offer)
        {
            types.push(mime_type);
        }
    }
}

impl Dispatch<source_v1::ZwlrDataControlSourceV1, ()> for State {
    fn event(
        state: &mut Self,
        _: &source_v1::ZwlrDataControlSourceV1,
        event: source_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            source_v1::Event::Send { fd, .. } => {
                let mut file = std::fs::File::from(fd);
                let _ = file.write_all(state.text.as_bytes());
            }
            source_v1::Event::Cancelled => state.cancelled = true,
            _ => {}
        }
    }
}

impl Dispatch<wl_seat::WlSeat, ()> for State {
    fn event(
        _: &mut Self,
        _: &wl_seat::WlSeat,
        _: wl_seat::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<manager_v1::ZwlrDataControlManagerV1, ()> for State {
    fn event(
        _: &mut Self,
        _: &manager_v1::ZwlrDataControlManagerV1,
        _: manager_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}
