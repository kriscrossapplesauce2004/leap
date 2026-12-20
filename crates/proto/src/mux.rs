//! Channel multiplexing over one byte stream, shared by both ends.
//!
//! A reader thread routes each incoming frame to the queue registered for its
//! channel, or to the unrouted queue the owner polls (control messages and
//! `Open`s of new channels). A writer thread drains one outgoing queue and
//! counts the bytes still queued, so a producer such as video can skip work
//! while the link is backed up instead of building latency.

use std::collections::HashMap;
use std::io::{BufWriter, Read, Write};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use crate::{Frame, Msg, read_frame, write_frame};

struct Shared {
    routes: Mutex<HashMap<u32, Sender<Msg>>>,
    /// Receivers routed by the reader when it saw a channel's `Open`, so
    /// messages right behind the `Open` are never unrouted.
    opened: Mutex<HashMap<u32, Receiver<Msg>>>,
    backlog: AtomicUsize,
    closed: AtomicBool,
    next_channel: AtomicU32,
}

/// One end of a multiplexed stream. Cheap to clone.
#[derive(Clone)]
pub struct Mux {
    out: Sender<(Frame, usize)>,
    shared: Arc<Shared>,
}

/// Messages for channels nobody routed: (channel, message).
pub type Unrouted = Receiver<(u32, Msg)>;

fn weight(msg: &Msg) -> usize {
    match msg {
        Msg::Data(data) | Msg::Stderr(data) => data.len(),
        Msg::Video(crate::Video::Frame { data, .. }) => data.len(),
        _ => 16,
    }
}

impl Mux {
    /// Starts the reader and writer threads. `first_channel` is where
    /// [`Mux::open_channel`] numbering starts; the client uses 1.
    pub fn start(
        reader: impl Read + Send + 'static,
        writer: impl Write + Send + 'static,
        first_channel: u32,
    ) -> (Mux, Unrouted) {
        let shared = Arc::new(Shared {
            routes: Mutex::new(HashMap::new()),
            opened: Mutex::new(HashMap::new()),
            backlog: AtomicUsize::new(0),
            closed: AtomicBool::new(false),
            next_channel: AtomicU32::new(first_channel),
        });
        let (out, queue) = mpsc::channel::<(Frame, usize)>();
        let (unrouted_tx, unrouted) = mpsc::channel();

        let writer_shared = shared.clone();
        thread::Builder::new()
            .name("leap-mux-write".into())
            .spawn(move || {
                let mut writer = BufWriter::with_capacity(256 << 10, writer);
                let result = (|| -> std::io::Result<()> {
                    while let Ok((frame, size)) = queue.recv() {
                        write_frame(&mut writer, &frame)?;
                        writer_shared.backlog.fetch_sub(size, Ordering::Relaxed);
                        // Coalesce whatever is already queued, then flush.
                        while let Ok((frame, size)) = queue.try_recv() {
                            write_frame(&mut writer, &frame)?;
                            writer_shared.backlog.fetch_sub(size, Ordering::Relaxed);
                        }
                        writer.flush()?;
                    }
                    Ok(())
                })();
                if result.is_err() {
                    writer_shared.closed.store(true, Ordering::Relaxed);
                }
            })
            .expect("spawn mux writer");

        let reader_shared = shared.clone();
        thread::Builder::new()
            .name("leap-mux-read".into())
            .spawn(move || {
                let mut reader = std::io::BufReader::with_capacity(256 << 10, reader);
                while let Ok(Some(frame)) = read_frame(&mut reader) {
                    if matches!(frame.msg, Msg::Open(_)) && frame.channel != 0 {
                        let (tx, rx) = mpsc::channel();
                        reader_shared.routes.lock().unwrap().insert(frame.channel, tx);
                        reader_shared.opened.lock().unwrap().insert(frame.channel, rx);
                        if unrouted_tx.send((frame.channel, frame.msg)).is_err() {
                            break;
                        }
                        continue;
                    }
                    let route = reader_shared
                        .routes
                        .lock()
                        .unwrap()
                        .get(&frame.channel)
                        .cloned();
                    match route {
                        Some(route) => {
                            if let Err(mpsc::SendError(msg)) = route.send(frame.msg) {
                                reader_shared.routes.lock().unwrap().remove(&frame.channel);
                                let _ = unrouted_tx.send((frame.channel, msg));
                            }
                        }
                        None => {
                            if unrouted_tx.send((frame.channel, frame.msg)).is_err() {
                                break;
                            }
                        }
                    }
                }
                reader_shared.closed.store(true, Ordering::Relaxed);
                // Dropping the routes ends every channel's receiver.
                reader_shared.routes.lock().unwrap().clear();
            })
            .expect("spawn mux reader");

        (Mux { out, shared }, unrouted)
    }

    /// Queues a message; false once the stream is gone.
    pub fn send(&self, channel: u32, msg: Msg) -> bool {
        if self.is_closed() {
            return false;
        }
        let size = weight(&msg);
        self.shared.backlog.fetch_add(size, Ordering::Relaxed);
        self.out.send((Frame { channel, msg }, size)).is_ok()
    }

    /// Delivers this channel's messages to the returned receiver.
    pub fn route(&self, channel: u32) -> Receiver<Msg> {
        let (tx, rx) = mpsc::channel();
        self.shared.routes.lock().unwrap().insert(channel, tx);
        rx
    }

    pub fn unroute(&self, channel: u32) {
        self.shared.routes.lock().unwrap().remove(&channel);
    }

    /// Bytes queued but not yet written.
    pub fn backlog(&self) -> usize {
        self.shared.backlog.load(Ordering::Relaxed)
    }

    pub fn is_closed(&self) -> bool {
        self.shared.closed.load(Ordering::Relaxed)
    }

    /// A new channel with its own receiver; the caller sends its `Open`.
    pub fn open_channel(&self) -> Channel {
        let id = self.shared.next_channel.fetch_add(1, Ordering::Relaxed);
        Channel::new(id, self.route(id), self.clone())
    }

    /// A channel the peer opened (or channel 0).
    pub fn accept_channel(&self, id: u32) -> Channel {
        let opened = self.shared.opened.lock().unwrap().remove(&id);
        let rx = opened.unwrap_or_else(|| self.route(id));
        Channel::new(id, rx, self.clone())
    }
}

/// One channel: a sender and a receiver, which [`Channel::split`] separates
/// so each can live on its own thread.
pub struct Channel {
    pub id: u32,
    sender: ChannelSender,
    receiver: ChannelReceiver,
}

impl Channel {
    fn new(id: u32, rx: Receiver<Msg>, mux: Mux) -> Self {
        Self {
            id,
            sender: ChannelSender {
                id,
                mux: mux.clone(),
            },
            receiver: ChannelReceiver { id, rx, mux },
        }
    }

    pub fn send(&self, msg: Msg) -> bool {
        self.sender.send(msg)
    }

    /// The next message, or None once the stream or channel is gone.
    pub fn recv(&self) -> Option<Msg> {
        self.receiver.recv()
    }

    pub fn recv_timeout(&self, timeout: Duration) -> Result<Option<Msg>, ()> {
        self.receiver.recv_timeout(timeout)
    }

    pub fn try_recv(&self) -> Result<Option<Msg>, ()> {
        self.receiver.try_recv()
    }

    pub fn mux(&self) -> &Mux {
        &self.sender.mux
    }

    /// A handle that can send on this channel from another thread.
    pub fn sender(&self) -> ChannelSender {
        self.sender.clone()
    }

    pub fn split(self) -> (ChannelSender, ChannelReceiver) {
        (self.sender, self.receiver)
    }
}

pub struct ChannelReceiver {
    pub id: u32,
    rx: Receiver<Msg>,
    mux: Mux,
}

impl ChannelReceiver {
    pub fn recv(&self) -> Option<Msg> {
        self.rx.recv().ok()
    }

    /// The next message within `timeout`: Ok(None) on timeout, Err when gone.
    pub fn recv_timeout(&self, timeout: Duration) -> Result<Option<Msg>, ()> {
        match self.rx.recv_timeout(timeout) {
            Ok(msg) => Ok(Some(msg)),
            Err(RecvTimeoutError::Timeout) => Ok(None),
            Err(RecvTimeoutError::Disconnected) => Err(()),
        }
    }

    pub fn try_recv(&self) -> Result<Option<Msg>, ()> {
        match self.rx.try_recv() {
            Ok(msg) => Ok(Some(msg)),
            Err(mpsc::TryRecvError::Empty) => Ok(None),
            Err(mpsc::TryRecvError::Disconnected) => Err(()),
        }
    }
}

impl Drop for ChannelReceiver {
    fn drop(&mut self) {
        self.mux.unroute(self.id);
    }
}

#[derive(Clone)]
pub struct ChannelSender {
    pub id: u32,
    mux: Mux,
}

impl ChannelSender {
    pub fn send(&self, msg: Msg) -> bool {
        self.mux.send(self.id, msg)
    }

    pub fn backlog(&self) -> usize {
        self.mux.backlog()
    }

    pub fn is_closed(&self) -> bool {
        self.mux.is_closed()
    }
}
