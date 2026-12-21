//! A plain Wayland window for the mirror: frames are scaled on the CPU and
//! handed over in shared memory (wl_shm), which every compositor takes.
//!
//! GPUI needs a GPU driver that can present to Wayland. ChromeOS's own
//! shell has Chrome's Wayland server and a Mali driver that can't (no
//! EGL_EXT_platform_wayland, no VK_KHR_wayland_surface), so the viewer
//! lands here when GPUI can't open a window, or when LEAP_VIEWER_SHM=1.
//!
//! The video is one picture and the controls are a row of buttons, so this
//! draws them itself: a small bitmap font, no toolkit. Keys go over as raw
//! evdev codes (the phone's layout applies), and a touchscreen's fingers go
//! over as real multitouch.

use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow};
use leap_client::Session;
use leap_proto::mux::ChannelSender;
use leap_proto::{Input, Msg, keys};
use smithay_client_toolkit::compositor::{CompositorHandler, CompositorState};
use smithay_client_toolkit::output::{OutputHandler, OutputState};
use smithay_client_toolkit::reexports::calloop::channel as loop_channel;
use smithay_client_toolkit::reexports::calloop::timer::{TimeoutAction, Timer};
use smithay_client_toolkit::reexports::calloop::EventLoop;
use smithay_client_toolkit::reexports::calloop_wayland_source::WaylandSource;
use smithay_client_toolkit::reexports::client::globals::registry_queue_init;
use smithay_client_toolkit::reexports::client::protocol::{
    wl_keyboard, wl_output, wl_pointer, wl_seat, wl_shm, wl_surface, wl_touch,
};
use smithay_client_toolkit::reexports::client::{Connection, Proxy, QueueHandle};
use smithay_client_toolkit::reexports::csd_frame::WindowState;
use smithay_client_toolkit::registry::{ProvidesRegistryState, RegistryState};
use smithay_client_toolkit::seat::keyboard::{KeyEvent, KeyboardHandler, Keysym, Modifiers, RawModifiers};
use smithay_client_toolkit::seat::pointer::{PointerEvent, PointerEventKind, PointerHandler};
use smithay_client_toolkit::seat::touch::TouchHandler;
use smithay_client_toolkit::seat::{Capability, SeatHandler, SeatState};
use smithay_client_toolkit::shell::WaylandSurface;
use smithay_client_toolkit::shell::xdg::XdgShell;
use smithay_client_toolkit::shell::xdg::window::{
    DecorationMode, Window, WindowConfigure, WindowDecorations, WindowHandler,
};
use smithay_client_toolkit::shm::slot::{Buffer, SlotPool};
use smithay_client_toolkit::shm::{Shm, ShmHandler};
use smithay_client_toolkit::{
    delegate_compositor, delegate_keyboard, delegate_output, delegate_pointer, delegate_registry,
    delegate_seat, delegate_shm, delegate_touch, delegate_xdg_shell, delegate_xdg_window,
    registry_handlers,
};

use crate::stream::{self, Event, Latest, Options, Picture};

/// Logical pixels.
const TOOLBAR: u32 = 40;
/// One font pixel, in logical pixels.
const FONT: u32 = 2;
const BTN_LEFT: u32 = 0x110;
const BTN_RIGHT: u32 = 0x111;
const BTN_MIDDLE: u32 = 0x112;
const KEY_LEFTCTRL: u32 = 29;
const KEY_RIGHTCTRL: u32 = 97;
/// Touchscreen fingers' ids start here; the mouse's finger is 0 (and 1 for
/// a ctrl-pinch). leapd maps any id onto its slots.
const FINGERS: u32 = 100;

const BACKGROUND: u32 = 0x0e0e11;
const BAR: u32 = 0x1b1b1f;
const BAR_EDGE: u32 = 0x2c2c33;
const BUTTON: u32 = 0x2c2c33;
const BUTTON_HELD: u32 = 0x45454f;
const TEXT: u32 = 0xe6e6eb;
const TEXT_DIM: u32 = 0x6a6a74;

#[derive(Clone, Copy, PartialEq)]
enum Action {
    Key(u16),
    Shot,
    Retry,
    Close,
}

#[derive(Clone, Copy, PartialEq)]
enum MouseTouch {
    None,
    One,
    Pinch,
}

pub fn run(options: Options, host: String) -> Result<()> {
    // Keys go over as raw codes, so compose sequences are never used; and
    // ChromeOS's libxkbcommon is older than its own Compose file, which
    // fills the terminal with errors. A table with nothing in it instead
    // (xkbcommon maps the file, so not /dev/null). No other threads exist
    // yet.
    if std::env::var_os("XCOMPOSEFILE").is_none() {
        let empty = std::env::temp_dir().join("leap-viewer-compose");
        if std::fs::write(&empty, "# leap-viewer: keys go over as raw codes\n").is_ok() {
            unsafe { std::env::set_var("XCOMPOSEFILE", &empty) };
        }
    }
    let connection = Connection::connect_to_env()
        .context("no Wayland display (WAYLAND_DISPLAY, XDG_RUNTIME_DIR)")?;
    let (globals, queue) = registry_queue_init(&connection).context("Wayland registry")?;
    let qh = queue.handle();
    let mut event_loop: EventLoop<App> = EventLoop::try_new().context("event loop")?;
    let handle = event_loop.handle();
    WaylandSource::new(connection.clone(), queue)
        .insert(handle.clone())
        .map_err(|error| anyhow!("Wayland event source: {error}"))?;

    let compositor = CompositorState::bind(&globals, &qh).context("no wl_compositor")?;
    let xdg = XdgShell::bind(&globals, &qh).context("no xdg_wm_base: the compositor can't make windows")?;
    let shm = Shm::bind(&globals, &qh).context("no wl_shm")?;

    let surface = compositor.create_surface(&qh);
    let window = xdg.create_window(surface, WindowDecorations::RequestServer, &qh);
    window.set_title("leap");
    window.set_app_id("leap-viewer");
    window.set_min_size(Some((240, 240)));
    window.commit();

    let pool = SlotPool::new(420 * 900 * 4, &shm).context("shared memory pool")?;
    let cursor_pool = SlotPool::new(32 * 32 * 4 * 4, &shm).context("shared memory pool")?;
    let cursor = compositor.create_surface(&qh);

    // The stream thread reports through an async channel (GPUI's side
    // wants that); this loop wakes on a calloop one.
    let (events, receiver) = async_channel::unbounded::<Event>();
    let (wake, woken) = loop_channel::channel::<Event>();
    thread::spawn(move || {
        while let Ok(event) = receiver.recv_blocking() {
            if wake.send(event).is_err() {
                break;
            }
        }
    });
    handle
        .insert_source(woken, |event, _, app: &mut App| {
            if let loop_channel::Event::Msg(event) = event {
                app.event(event);
            }
        })
        .map_err(|error| anyhow!("event source: {error}"))?;
    handle
        .insert_source(Timer::from_duration(Duration::from_millis(400)), |_, _, app: &mut App| {
            app.tick();
            TimeoutAction::ToDuration(Duration::from_millis(400))
        })
        .map_err(|error| anyhow!("timer: {error}"))?;

    let mut app = App {
        registry: RegistryState::new(&globals),
        seats: SeatState::new(&globals, &qh),
        outputs: OutputState::new(&globals, &qh),
        shm,
        pool,
        buffer: None,
        cursor_pool,
        cursor,
        cursor_buffer: None,
        window,
        qh: qh.clone(),
        exit: false,
        configured: false,
        width: 420,
        height: 860 + TOOLBAR,
        sized_by_compositor: false,
        sized_by_user: false,
        decorated: true,
        scale: 1,
        dirty: true,
        waiting: false,
        options: Arc::new(options),
        host,
        events,
        latest: Arc::new(Mutex::new(None)),
        name: String::new(),
        session: None,
        input: None,
        live: false,
        status: None,
        notice: None,
        video: None,
        encoder: String::new(),
        screen_off: false,
        picture: None,
        frames: 0,
        fps: 0,
        fps_since: Instant::now(),
        title: String::new(),
        seat: None,
        keyboard: None,
        pointer: None,
        touch: None,
        pointer_at: (0., 0.),
        mouse: MouseTouch::None,
        held_keys: Vec::new(),
        held_button: None,
        fingers: Vec::new(),
        finger_buttons: Vec::new(),
        video_rect: (0., 0., 0., 0.),
    };
    app.connect();
    while !app.exit {
        if let Err(error) = event_loop.dispatch(None, &mut app) {
            // A broken pipe alone says nothing: the compositor said why
            // it hung up, if it did.
            if let Some(protocol) = connection.protocol_error() {
                return Err(anyhow!(
                    "the compositor closed the window: {} (on {}@{}, code {}). \
                     WAYLAND_DEBUG=1 shows the requests that led to it.",
                    protocol.message,
                    protocol.object_interface,
                    protocol.object_id,
                    protocol.code
                ));
            }
            return Err(anyhow!(error).context("Wayland connection"));
        }
    }
    Ok(())
}

struct App {
    registry: RegistryState,
    seats: SeatState,
    outputs: OutputState,
    shm: Shm,
    pool: SlotPool,
    buffer: Option<Buffer>,
    cursor_pool: SlotPool,
    cursor: wl_surface::WlSurface,
    cursor_buffer: Option<(i32, Buffer)>,
    window: Window,
    qh: QueueHandle<App>,
    exit: bool,
    configured: bool,

    /// Logical size of the window.
    width: u32,
    height: u32,
    /// The compositor sets the size: maximized, fullscreen or tiled.
    sized_by_compositor: bool,
    /// The user resized the window by hand: their size stays.
    sized_by_user: bool,
    /// The compositor draws a frame (else there's a close button here).
    decorated: bool,
    scale: i32,
    /// Something changed since the last paint.
    dirty: bool,
    /// A painted frame is still waiting for the compositor's frame callback.
    waiting: bool,

    options: Arc<Options>,
    host: String,
    events: async_channel::Sender<Event>,
    latest: Latest,
    name: String,
    session: Option<Arc<Session>>,
    input: Option<ChannelSender>,
    live: bool,
    status: Option<String>,
    notice: Option<(String, Instant)>,
    video: Option<(u32, u32)>,
    encoder: String,
    screen_off: bool,
    picture: Option<Picture>,
    frames: u32,
    fps: u32,
    fps_since: Instant,
    title: String,

    seat: Option<wl_seat::WlSeat>,
    keyboard: Option<wl_keyboard::WlKeyboard>,
    pointer: Option<wl_pointer::WlPointer>,
    touch: Option<wl_touch::WlTouch>,
    pointer_at: (f64, f64),
    mouse: MouseTouch,
    /// Evdev codes held down on the phone.
    held_keys: Vec<u16>,
    /// The toolbar button the mouse holds.
    held_button: Option<Action>,
    /// Touchscreen fingers on the video: Wayland id.
    fingers: Vec<i32>,
    /// Touchscreen fingers on toolbar buttons: Wayland id and button.
    finger_buttons: Vec<(i32, Action)>,
    /// Where the video was last painted: x, y, width, height (logical).
    video_rect: (f64, f64, f64, f64),
}

impl App {
    fn connect(&mut self) {
        self.status = Some(format!("Connecting to {}...", self.host));
        self.live = true;
        stream::start(self.options.clone(), self.events.clone(), self.latest.clone());
        self.update_title();
        self.redraw();
    }

    fn event(&mut self, event: Event) {
        match event {
            Event::Connected { info, session, input } => {
                self.name = if info.model.is_empty() { info.hostname.clone() } else { info.model.clone() };
                self.status = Some("Waiting for the screen...".into());
                self.session = Some(session);
                self.input = input;
            }
            // No clipboard sync in this window yet.
            Event::ClipboardReady(_) | Event::Clipboard(_) => {}
            Event::Config { width, height, encoder } => {
                self.video = Some((width, height));
                self.encoder = encoder;
                self.fit(width, height);
            }
            Event::Frame => {
                if let Some(picture) = self.latest.lock().unwrap().take() {
                    self.picture = Some(picture);
                    self.screen_off = false;
                    self.status = None;
                    self.frames += 1;
                }
            }
            Event::ScreenOff => self.screen_off = true,
            Event::Notice(text) => {
                eprintln!("leap-viewer: {text}");
                self.notice = Some((text, Instant::now()));
            }
            Event::Failed(error) => {
                eprintln!("leap-viewer: {error}");
                self.disconnected();
                self.status = Some(error);
            }
            Event::Closed => {
                self.disconnected();
                self.status = Some("The phone ended the stream.".into());
            }
        }
        self.update_title();
        self.redraw();
    }

    fn disconnected(&mut self) {
        self.release_everything();
        self.live = false;
        self.session = None;
        self.input = None;
        self.screen_off = false;
    }

    fn tick(&mut self) {
        let elapsed = self.fps_since.elapsed();
        if elapsed >= Duration::from_secs(1) {
            self.fps = (self.frames as f32 / elapsed.as_secs_f32()).round() as u32;
            self.frames = 0;
            self.fps_since = Instant::now();
        }
        if self.notice.as_ref().is_some_and(|(_, since)| since.elapsed() > Duration::from_secs(6)) {
            self.notice = None;
            self.redraw();
        }
        self.update_title();
    }

    /// The title carries the status line: name, size, fps, encoder.
    fn update_title(&mut self) {
        let mut title = if self.name.is_empty() { "leap".to_string() } else { format!("{} - leap", self.name) };
        if let Some((width, height)) = self.video.filter(|_| self.live) {
            title.push_str(&format!(" · {width}x{height} · {} fps", self.fps));
            if !self.encoder.is_empty() {
                title.push_str(&format!(" · {}", self.encoder));
            }
        }
        if title != self.title {
            self.window.set_title(title.clone());
            self.title = title;
        }
    }

    /// Sizes the window to the video's shape, keeping its long side.
    fn fit(&mut self, width: u32, height: u32) {
        if self.sized_by_compositor || self.sized_by_user || width == 0 || height == 0 {
            return;
        }
        let area = self.height.saturating_sub(TOOLBAR).max(self.width).max(240) as f32;
        let aspect = width as f32 / height as f32;
        let (w, h) = if height >= width { (area * aspect, area) } else { (area, area / aspect) };
        self.width = (w.round() as u32).max(self.toolbar_width());
        self.height = h.round() as u32 + TOOLBAR;
        self.redraw();
    }

    fn redraw(&mut self) {
        self.dirty = true;
        if self.configured && !self.waiting {
            self.draw();
        }
    }

    // --- Toolbar -------------------------------------------------------

    fn buttons(&self) -> Vec<(&'static str, Action, bool)> {
        let control = self.input.is_some();
        let mut buttons = vec![
            ("PWR", Action::Key(keys::KEY_POWER), control),
            ("V-", Action::Key(keys::KEY_VOLUMEDOWN), control),
            ("V+", Action::Key(keys::KEY_VOLUMEUP), control),
            ("BACK", Action::Key(keys::KEY_BACK), control),
            ("APPS", Action::Key(keys::KEY_LEFTMETA), control),
            ("SHOT", Action::Shot, self.session.is_some()),
        ];
        if !self.live {
            buttons.push(("RETRY", Action::Retry, true));
        }
        buttons
    }

    /// Each button's logical x and width, then the close button's if any.
    fn layout(&self) -> (Vec<(u32, u32)>, Option<(u32, u32)>) {
        let mut x = 6;
        let mut spots = Vec::new();
        for (label, ..) in self.buttons() {
            let width = text_width(label) + 14;
            spots.push((x, width));
            x += width + 4;
        }
        let close = (!self.decorated).then(|| {
            let width = text_width("X") + 14;
            (self.width.saturating_sub(width + 6), width)
        });
        (spots, close)
    }

    fn toolbar_width(&self) -> u32 {
        let (spots, _) = self.layout();
        let end = spots.last().map_or(0, |(x, width)| x + width);
        end + if self.decorated { 6 } else { 40 }
    }

    fn button_at(&self, x: f64, y: f64) -> Option<(Action, bool)> {
        if !(6.0..34.0).contains(&y) {
            return None;
        }
        let (spots, close) = self.layout();
        if let Some((cx, cw)) = close
            && x >= cx as f64 && x < (cx + cw) as f64
        {
            return Some((Action::Close, true));
        }
        let buttons = self.buttons();
        spots.iter().zip(buttons).find_map(|((bx, bw), (_, action, enabled))| {
            (x >= *bx as f64 && x < (bx + bw) as f64).then_some((action, enabled))
        })
    }

    fn press(&mut self, action: Action) {
        if let Action::Key(code) = action {
            self.key(code, true);
        }
        self.redraw();
    }

    /// `over`: still on the button, so a click counts.
    fn release(&mut self, action: Action, over: bool) {
        match action {
            Action::Key(code) => self.key(code, false),
            Action::Shot if over => self.screenshot(),
            Action::Retry if over => self.connect(),
            Action::Close if over => self.exit = true,
            _ => {}
        }
        self.redraw();
    }

    fn screenshot(&mut self) {
        let Some(session) = self.session.clone() else {
            return;
        };
        self.notice = Some(("Taking a screenshot...".into(), Instant::now()));
        let events = self.events.clone();
        thread::spawn(move || {
            let notice = match stream::screenshot(&session) {
                Ok(path) => format!("Saved {}", path.display()),
                Err(error) => format!("Screenshot failed: {error:#}"),
            };
            let _ = events.send_blocking(Event::Notice(notice));
        });
    }

    // --- Input ---------------------------------------------------------

    fn send(&self, input: Input) {
        if let Some(sender) = &self.input {
            sender.send(Msg::Input(input));
        }
    }

    fn key(&self, code: u16, pressed: bool) {
        self.send(Input::Key { code, pressed });
    }

    /// Where a logical point falls on the phone's screen, 0..1 each way;
    /// None outside the video.
    fn on_video(&self, (x, y): (f64, f64)) -> Option<(f32, f32)> {
        let (vx, vy, vw, vh) = self.video_rect;
        if self.picture.is_none() || vw <= 0. || vh <= 0. {
            return None;
        }
        let nx = (x - vx) / vw;
        let ny = (y - vy) / vh;
        ((0.0..=1.0).contains(&nx) && (0.0..=1.0).contains(&ny)).then_some((nx as f32, ny as f32))
    }

    fn clamped(&self, (x, y): (f64, f64)) -> (f32, f32) {
        let (vx, vy, vw, vh) = self.video_rect;
        (
            ((x - vx) / vw.max(1.)).clamp(0., 1.) as f32,
            ((y - vy) / vh.max(1.)).clamp(0., 1.) as f32,
        )
    }

    fn ctrl(&self) -> bool {
        self.held_keys.iter().any(|&code| code as u32 == KEY_LEFTCTRL || code as u32 == KEY_RIGHTCTRL)
    }

    /// Lifts every finger and key: when focus goes, nothing stays stuck down.
    fn release_everything(&mut self) {
        if self.mouse != MouseTouch::None || !self.fingers.is_empty() {
            self.send(Input::TouchCancel);
        }
        self.mouse = MouseTouch::None;
        self.fingers.clear();
        for code in std::mem::take(&mut self.held_keys) {
            self.key(code, false);
        }
        if let Some(Action::Key(code)) = self.held_button.take() {
            self.key(code, false);
        }
        for (_, action) in std::mem::take(&mut self.finger_buttons) {
            if let Action::Key(code) = action {
                self.key(code, false);
            }
        }
    }

    fn set_cursor(&mut self, pointer: &wl_pointer::WlPointer, serial: u32) {
        // Chrome's server has no cursor themes to offer; draw an arrow.
        let scale = if self.cursor.version() >= 3 { self.scale.max(1) } else { 1 };
        let size = 16 * scale;
        if self.cursor_buffer.as_ref().is_none_or(|(at, _)| *at != scale) {
            let Ok((buffer, canvas)) =
                self.cursor_pool.create_buffer(size, size, size * 4, wl_shm::Format::Argb8888)
            else {
                return;
            };
            draw_arrow(canvas, size as usize, scale as usize);
            self.cursor_buffer = Some((scale, buffer));
        }
        let Some((_, buffer)) = &self.cursor_buffer else {
            return;
        };
        if self.cursor.version() >= 3 {
            self.cursor.set_buffer_scale(scale);
        }
        if buffer.attach_to(&self.cursor).is_err() {
            return;
        }
        damage_all(&self.cursor, size, size, scale);
        self.cursor.commit();
        pointer.set_cursor(serial, Some(&self.cursor), 0, 0);
    }

    // --- Painting ------------------------------------------------------

    fn draw(&mut self) {
        self.dirty = false;
        // Buffer scales came with wl_compositor version 3.
        let scale = if self.window.wl_surface().version() >= 3 { self.scale.max(1) as u32 } else { 1 };
        let width = self.width.max(1) * scale;
        let height = self.height.max(1) * scale;
        let stride = width as i32 * 4;

        let reuse = self
            .buffer
            .as_ref()
            .is_some_and(|buffer| buffer.height() == height as i32 && buffer.stride() == stride);
        if !reuse {
            self.buffer = None;
        }
        let buffer = match self.buffer.take() {
            Some(buffer) if self.pool.canvas(&buffer).is_some() => buffer,
            _ => match self.pool.create_buffer(width as i32, height as i32, stride, wl_shm::Format::Xrgb8888) {
                Ok((buffer, _)) => buffer,
                Err(error) => {
                    eprintln!("leap-viewer: no buffer to paint: {error}");
                    return;
                }
            },
        };

        let buttons = self.buttons();
        let (spots, close) = self.layout();
        let held: Vec<Action> = self
            .held_button
            .iter()
            .copied()
            .chain(self.finger_buttons.iter().map(|(_, action)| *action))
            .collect();
        let status = self.status.clone();
        let notice = self.notice.as_ref().map(|(text, _)| text.clone());
        let screen_off = self.screen_off;

        // The video's place: the area under the toolbar, letterboxed.
        let area = (0.0, TOOLBAR as f64, self.width as f64, self.height.saturating_sub(TOOLBAR) as f64);
        let shape = self
            .picture
            .as_ref()
            .map(|picture| (picture.width, picture.height))
            .or(self.video);
        self.video_rect = match shape {
            Some((w, h)) if w > 0 && h > 0 => letterbox(area, w as f64 / h as f64),
            _ => area,
        };
        let rect = self.video_rect;

        let Some(canvas) = self.pool.canvas(&buffer) else {
            return;
        };
        let mut paint = Paint { pixels: canvas, width: width as usize, height: height as usize, scale: scale as usize };
        paint.fill(0, 0, width as usize, height as usize, BACKGROUND);

        // Toolbar.
        let s = scale as usize;
        paint.fill(0, 0, width as usize, TOOLBAR as usize * s, BAR);
        paint.fill(0, (TOOLBAR as usize - 1) * s, width as usize, s, BAR_EDGE);
        for ((x, w), (label, action, enabled)) in spots.iter().zip(&buttons) {
            let colour = if held.contains(action) { BUTTON_HELD } else { BUTTON };
            paint.button(*x, *w, label, colour, if *enabled { TEXT } else { TEXT_DIM });
        }
        if let Some((x, w)) = close {
            paint.button(x, w, "X", BUTTON, TEXT);
        }

        // Video, or what's going on instead.
        let (vx, vy, vw, vh) = rect;
        let target = (
            (vx * s as f64).round() as usize,
            (vy * s as f64).round() as usize,
            (vw * s as f64).round() as usize,
            (vh * s as f64).round() as usize,
        );
        match &self.picture {
            Some(picture) => {
                paint.picture(picture, target);
                if screen_off {
                    paint.label_centred(target, "SCREEN OFF");
                }
            }
            None => {
                if let Some(status) = &status {
                    paint.label_centred(target, status);
                }
            }
        }
        if let Some(notice) = notice {
            let line_height = 7 * FONT as usize * s + 12 * s;
            let y = height as usize - line_height;
            paint.fill(0, y, width as usize, line_height, BAR);
            paint.text_wrapped(6 * s, y + 6 * s, width as usize - 12 * s, &notice, TEXT, 1);
        }
        if status.is_some() && self.picture.is_some() {
            // Disconnected over an old frame: say so at the bottom.
            let line_height = 7 * FONT as usize * s + 12 * s;
            let y = height as usize - line_height;
            paint.fill(0, y, width as usize, line_height, BAR);
            paint.text_wrapped(6 * s, y + 6 * s, width as usize - 12 * s, status.as_deref().unwrap_or(""), TEXT, 1);
        }

        let surface = self.window.wl_surface().clone();
        if surface.version() >= 3 {
            surface.set_buffer_scale(scale as i32);
        }
        damage_all(&surface, width as i32, height as i32, scale as i32);
        surface.frame(&self.qh, surface.clone());
        if buffer.attach_to(&surface).is_err() {
            return;
        }
        self.window.commit();
        self.waiting = true;
        self.buffer = Some(buffer);
    }
}

/// Damages a whole surface: in buffer pixels where the compositor knows
/// how (wl_compositor version 4), else in surface units. The Rust Wayland
/// backend sends a request the object's version doesn't have without a
/// word, and the compositor then hangs up: every versioned request here is
/// checked first. (Chrome's own server is old.)
fn damage_all(surface: &wl_surface::WlSurface, width: i32, height: i32, scale: i32) {
    if surface.version() >= 4 {
        surface.damage_buffer(0, 0, width, height);
    } else {
        let scale = scale.max(1);
        surface.damage(0, 0, width / scale, height / scale);
    }
}

fn letterbox((x, y, w, h): (f64, f64, f64, f64), aspect: f64) -> (f64, f64, f64, f64) {
    if w <= 0. || h <= 0. {
        return (x, y, w, h);
    }
    if w / h > aspect {
        let fitted = h * aspect;
        (x + (w - fitted) / 2., y, fitted, h)
    } else {
        let fitted = w / aspect;
        (x, y + (h - fitted) / 2., w, fitted)
    }
}

/// Logical width of `text` in the bitmap font.
fn text_width(text: &str) -> u32 {
    let count = text.chars().count() as u32;
    if count == 0 { 0 } else { (count * 6 - 1) * FONT }
}

struct Paint<'a> {
    pixels: &'a mut [u8],
    width: usize,
    height: usize,
    scale: usize,
}

impl Paint<'_> {
    fn fill(&mut self, x: usize, y: usize, w: usize, h: usize, colour: u32) {
        let x1 = (x + w).min(self.width);
        let y1 = (y + h).min(self.height);
        if x >= x1 || y >= y1 {
            return;
        }
        let bytes = colour.to_le_bytes();
        for row in y..y1 {
            let line = &mut self.pixels[(row * self.width + x) * 4..(row * self.width + x1) * 4];
            for pixel in line.chunks_exact_mut(4) {
                pixel.copy_from_slice(&bytes);
            }
        }
    }

    /// A toolbar button at logical x, width w.
    fn button(&mut self, x: u32, w: u32, label: &str, colour: u32, text: u32) {
        let s = self.scale;
        self.fill(x as usize * s, 6 * s, w as usize * s, 28 * s, colour);
        let tx = (x + (w - text_width(label)) / 2) as usize * s;
        let ty = (20 - 7 * FONT / 2) as usize * s;
        self.text(tx, ty, label, text, FONT as usize * s);
    }

    /// Text at physical (x, y), each font pixel `size` physical pixels.
    fn text(&mut self, x: usize, y: usize, text: &str, colour: u32, size: usize) {
        for (index, ch) in text.chars().enumerate() {
            let rows = glyph(ch);
            let left = x + index * 6 * size;
            for (row, bits) in rows.iter().enumerate() {
                for column in 0..5 {
                    if bits & (0x10 >> column) != 0 {
                        self.fill(left + column * size, y + row * size, size, size, colour);
                    }
                }
            }
        }
    }

    /// Wraps at `width` physical pixels; returns the lines drawn.
    fn text_wrapped(&mut self, x: usize, y: usize, width: usize, text: &str, colour: u32, max_lines: usize) -> usize {
        let size = FONT as usize * self.scale;
        let per_line = (width / (6 * size)).max(1);
        let lines = wrap(&plain(text), per_line);
        let shown = lines.len().min(max_lines);
        for (index, line) in lines.iter().take(shown).enumerate() {
            self.text(x, y + index * 10 * size, line, colour, size);
        }
        shown
    }

    /// Text centred in a physical rectangle, wrapped.
    fn label_centred(&mut self, (x, y, w, h): (usize, usize, usize, usize), text: &str) {
        let size = FONT as usize * self.scale;
        let per_line = ((w.saturating_sub(24 * self.scale)) / (6 * size)).max(1);
        let lines = wrap(&plain(text), per_line);
        let lines = &lines[..lines.len().min(8)];
        let block = lines.len() * 10 * size;
        let top = y + h.saturating_sub(block) / 2;
        for (index, line) in lines.iter().enumerate() {
            let line_width = (line.chars().count() * 6).saturating_sub(1) * size;
            let left = x + w.saturating_sub(line_width) / 2;
            self.text(left, top + index * 10 * size, line, TEXT, size);
        }
    }

    /// Scales `picture` into the physical rectangle: halving first while
    /// it's over twice too big, then bilinear, rows across threads.
    fn picture(&mut self, picture: &Picture, (x, y, w, h): (usize, usize, usize, usize)) {
        let w = w.min(self.width.saturating_sub(x));
        let h = h.min(self.height.saturating_sub(y));
        if w == 0 || h == 0 || picture.width == 0 || picture.height == 0 {
            return;
        }
        let mut source = std::borrow::Cow::Borrowed(&picture.bgra[..]);
        let (mut sw, mut sh) = (picture.width as usize, picture.height as usize);
        while sw >= w * 2 && sh >= h * 2 && sw >= 2 && sh >= 2 {
            let (half, hw, hh) = halve(&source, sw, sh);
            source = std::borrow::Cow::Owned(half);
            sw = hw;
            sh = hh;
        }
        let stride = self.width * 4;
        let start = y * stride;
        let region = &mut self.pixels[start..start + h * stride];
        scale_into(&source, sw, sh, region, stride, x, w, h);
    }
}

/// Text the font can show: uppercase, and a few look-alikes.
fn plain(text: &str) -> String {
    text.replace('…', "...")
        .replace(['—', '–'], "-")
        .replace('×', "x")
        .replace('·', "-")
        .to_uppercase()
}

fn wrap(text: &str, per_line: usize) -> Vec<String> {
    let mut lines = Vec::new();
    for paragraph in text.lines() {
        let mut line = String::new();
        for word in paragraph.split_whitespace() {
            let mut word = word.to_string();
            while word.chars().count() > per_line {
                if !line.is_empty() {
                    lines.push(std::mem::take(&mut line));
                }
                let cut: String = word.chars().take(per_line).collect();
                word = word.chars().skip(per_line).collect();
                lines.push(cut);
            }
            let needed = line.chars().count() + usize::from(!line.is_empty()) + word.chars().count();
            if needed > per_line && !line.is_empty() {
                lines.push(std::mem::take(&mut line));
            }
            if !line.is_empty() {
                line.push(' ');
            }
            line.push_str(&word);
        }
        if !line.is_empty() {
            lines.push(line);
        }
    }
    lines
}

/// Halves a BGRA image each way, averaging 2x2 blocks.
fn halve(source: &[u8], width: usize, height: usize) -> (Vec<u8>, usize, usize) {
    let (hw, hh) = (width / 2, height / 2);
    let mut out = vec![0u8; hw * hh * 4];
    for row in 0..hh {
        let a = &source[(row * 2) * width * 4..];
        let b = &source[(row * 2 + 1) * width * 4..];
        let line = &mut out[row * hw * 4..(row + 1) * hw * 4];
        for column in 0..hw {
            for channel in 0..4 {
                let i = column * 8 + channel;
                let sum = a[i] as u16 + a[i + 4] as u16 + b[i] as u16 + b[i + 4] as u16;
                line[column * 4 + channel] = ((sum + 2) / 4) as u8;
            }
        }
    }
    (out, hw, hh)
}

/// Bilinear scale of a BGRA image into `h` rows of `region` (each `stride`
/// bytes), columns `x..x + w`.
#[allow(clippy::too_many_arguments)]
fn scale_into(source: &[u8], sw: usize, sh: usize, region: &mut [u8], stride: usize, x: usize, w: usize, h: usize) {
    // Source position of each target column, 16.16, and its weight.
    let columns: Vec<(usize, u32)> = (0..w)
        .map(|column| {
            let at = ((column as f64 + 0.5) * sw as f64 / w as f64 - 0.5).clamp(0., (sw - 1) as f64);
            let left = (at.floor() as usize).min(sw.saturating_sub(2));
            let weight = ((at - left as f64) * 256.0).round().clamp(0., 256.) as u32;
            (left, weight)
        })
        .collect();
    let threads = thread::available_parallelism().map_or(1, |count| count.get()).min(4);
    let per = h.div_ceil(threads).max(1);
    thread::scope(|scope| {
        for (part, rows) in region.chunks_mut(per * stride).enumerate() {
            let columns = &columns;
            scope.spawn(move || {
                for (index, line) in rows.chunks_exact_mut(stride).enumerate() {
                    let row = part * per + index;
                    let at = ((row as f64 + 0.5) * sh as f64 / h as f64 - 0.5).clamp(0., (sh - 1) as f64);
                    let top = (at.floor() as usize).min(sh.saturating_sub(2));
                    let fy = ((at - top as f64) * 256.0).round().clamp(0., 256.) as u32;
                    let next = (top + 1).min(sh - 1);
                    let a = &source[top * sw * 4..(top + 1) * sw * 4];
                    let b = &source[next * sw * 4..(next + 1) * sw * 4];
                    let out = &mut line[x * 4..(x + w) * 4];
                    for (pixel, &(left, fx)) in out.chunks_exact_mut(4).zip(columns) {
                        let right = (left + 1).min(sw - 1);
                        for channel in 0..3 {
                            let p00 = a[left * 4 + channel] as u32;
                            let p01 = a[right * 4 + channel] as u32;
                            let p10 = b[left * 4 + channel] as u32;
                            let p11 = b[right * 4 + channel] as u32;
                            let top_mix = p00 * (256 - fx) + p01 * fx;
                            let bottom_mix = p10 * (256 - fx) + p11 * fx;
                            pixel[channel] = ((top_mix * (256 - fy) + bottom_mix * fy + 32768) >> 16) as u8;
                        }
                        pixel[3] = 255;
                    }
                }
            });
        }
    });
}

/// A 16x16 (times `scale`) arrow: white, outlined in black.
fn draw_arrow(canvas: &mut [u8], size: usize, scale: usize) {
    canvas.fill(0);
    for y in 0..size {
        for x in 0..size {
            let (fx, fy) = (x / scale, y / scale);
            // Inside the arrow: a triangle, x <= y * 0.6, down to row 13.
            let inside = |fx: usize, fy: usize| fy < 14 && fx * 5 <= fy * 3;
            let colour: u32 = if inside(fx, fy) {
                let edge = fx == 0
                    || fy == 13
                    || !inside(fx + 1, fy)
                    || (fy > 0 && !inside(fx, fy - 1));
                if edge { 0xff000000 } else { 0xffffffff }
            } else {
                continue;
            };
            canvas[(y * size + x) * 4..][..4].copy_from_slice(&colour.to_le_bytes());
        }
    }
}

/// 5x7 glyphs, a row a byte, bit 4 the leftmost column.
fn glyph(ch: char) -> [u8; 7] {
    match ch {
        'A' => [0x0e, 0x11, 0x11, 0x1f, 0x11, 0x11, 0x11],
        'B' => [0x1e, 0x11, 0x11, 0x1e, 0x11, 0x11, 0x1e],
        'C' => [0x0e, 0x11, 0x10, 0x10, 0x10, 0x11, 0x0e],
        'D' => [0x1c, 0x12, 0x11, 0x11, 0x11, 0x12, 0x1c],
        'E' => [0x1f, 0x10, 0x10, 0x1e, 0x10, 0x10, 0x1f],
        'F' => [0x1f, 0x10, 0x10, 0x1e, 0x10, 0x10, 0x10],
        'G' => [0x0e, 0x11, 0x10, 0x17, 0x11, 0x11, 0x0f],
        'H' => [0x11, 0x11, 0x11, 0x1f, 0x11, 0x11, 0x11],
        'I' => [0x0e, 0x04, 0x04, 0x04, 0x04, 0x04, 0x0e],
        'J' => [0x07, 0x02, 0x02, 0x02, 0x02, 0x12, 0x0c],
        'K' => [0x11, 0x12, 0x14, 0x18, 0x14, 0x12, 0x11],
        'L' => [0x10, 0x10, 0x10, 0x10, 0x10, 0x10, 0x1f],
        'M' => [0x11, 0x1b, 0x15, 0x15, 0x11, 0x11, 0x11],
        'N' => [0x11, 0x11, 0x19, 0x15, 0x13, 0x11, 0x11],
        'O' => [0x0e, 0x11, 0x11, 0x11, 0x11, 0x11, 0x0e],
        'P' => [0x1e, 0x11, 0x11, 0x1e, 0x10, 0x10, 0x10],
        'Q' => [0x0e, 0x11, 0x11, 0x11, 0x15, 0x12, 0x0d],
        'R' => [0x1e, 0x11, 0x11, 0x1e, 0x14, 0x12, 0x11],
        'S' => [0x0f, 0x10, 0x10, 0x0e, 0x01, 0x01, 0x1e],
        'T' => [0x1f, 0x04, 0x04, 0x04, 0x04, 0x04, 0x04],
        'U' => [0x11, 0x11, 0x11, 0x11, 0x11, 0x11, 0x0e],
        'V' => [0x11, 0x11, 0x11, 0x11, 0x11, 0x0a, 0x04],
        'W' => [0x11, 0x11, 0x11, 0x15, 0x15, 0x15, 0x0a],
        'X' => [0x11, 0x11, 0x0a, 0x04, 0x0a, 0x11, 0x11],
        'Y' => [0x11, 0x11, 0x11, 0x0a, 0x04, 0x04, 0x04],
        'Z' => [0x1f, 0x01, 0x02, 0x04, 0x08, 0x10, 0x1f],
        '0' => [0x0e, 0x11, 0x13, 0x15, 0x19, 0x11, 0x0e],
        '1' => [0x04, 0x0c, 0x04, 0x04, 0x04, 0x04, 0x0e],
        '2' => [0x0e, 0x11, 0x01, 0x02, 0x04, 0x08, 0x1f],
        '3' => [0x1f, 0x02, 0x04, 0x02, 0x01, 0x11, 0x0e],
        '4' => [0x02, 0x06, 0x0a, 0x12, 0x1f, 0x02, 0x02],
        '5' => [0x1f, 0x10, 0x1e, 0x01, 0x01, 0x11, 0x0e],
        '6' => [0x06, 0x08, 0x10, 0x1e, 0x11, 0x11, 0x0e],
        '7' => [0x1f, 0x01, 0x02, 0x04, 0x08, 0x08, 0x08],
        '8' => [0x0e, 0x11, 0x11, 0x0e, 0x11, 0x11, 0x0e],
        '9' => [0x0e, 0x11, 0x11, 0x0f, 0x01, 0x02, 0x0c],
        '.' => [0, 0, 0, 0, 0, 0x0c, 0x0c],
        ',' => [0, 0, 0, 0, 0x0c, 0x04, 0x08],
        ':' => [0, 0x0c, 0x0c, 0, 0x0c, 0x0c, 0],
        ';' => [0, 0x0c, 0x0c, 0, 0x0c, 0x04, 0x08],
        '-' => [0, 0, 0, 0x1f, 0, 0, 0],
        '+' => [0, 0x04, 0x04, 0x1f, 0x04, 0x04, 0],
        '/' => [0x01, 0x01, 0x02, 0x04, 0x08, 0x10, 0x10],
        '\\' => [0x10, 0x10, 0x08, 0x04, 0x02, 0x01, 0x01],
        '@' => [0x0e, 0x11, 0x17, 0x15, 0x17, 0x10, 0x0e],
        '!' => [0x04, 0x04, 0x04, 0x04, 0x04, 0, 0x04],
        '?' => [0x0e, 0x11, 0x01, 0x02, 0x04, 0, 0x04],
        '(' => [0x02, 0x04, 0x08, 0x08, 0x08, 0x04, 0x02],
        ')' => [0x08, 0x04, 0x02, 0x02, 0x02, 0x04, 0x08],
        '[' => [0x0e, 0x08, 0x08, 0x08, 0x08, 0x08, 0x0e],
        ']' => [0x0e, 0x02, 0x02, 0x02, 0x02, 0x02, 0x0e],
        '<' => [0x02, 0x04, 0x08, 0x10, 0x08, 0x04, 0x02],
        '>' => [0x08, 0x04, 0x02, 0x01, 0x02, 0x04, 0x08],
        '\'' | '`' => [0x04, 0x04, 0x08, 0, 0, 0, 0],
        '"' => [0x0a, 0x0a, 0, 0, 0, 0, 0],
        '_' => [0, 0, 0, 0, 0, 0, 0x1f],
        '=' => [0, 0, 0x1f, 0, 0x1f, 0, 0],
        '%' => [0x18, 0x19, 0x02, 0x04, 0x08, 0x13, 0x03],
        '#' => [0x0a, 0x0a, 0x1f, 0x0a, 0x1f, 0x0a, 0x0a],
        '*' => [0, 0x04, 0x15, 0x0e, 0x15, 0x04, 0],
        '|' => [0x04, 0x04, 0x04, 0x04, 0x04, 0x04, 0x04],
        '$' => [0x04, 0x0f, 0x14, 0x0e, 0x05, 0x1e, 0x04],
        '&' => [0x0c, 0x12, 0x14, 0x08, 0x15, 0x12, 0x0d],
        '~' => [0, 0, 0x08, 0x15, 0x02, 0, 0],
        _ => [0; 7],
    }
}

// --- Wayland plumbing ---------------------------------------------------

impl CompositorHandler for App {
    fn scale_factor_changed(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_surface::WlSurface, factor: i32) {
        if factor != self.scale && factor > 0 {
            self.scale = factor;
            self.buffer = None;
            self.redraw();
        }
    }

    fn transform_changed(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_surface::WlSurface, _: wl_output::Transform) {}

    fn frame(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_surface::WlSurface, _: u32) {
        self.waiting = false;
        if self.dirty {
            self.draw();
        }
    }

    fn surface_enter(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_surface::WlSurface, _: &wl_output::WlOutput) {}

    fn surface_leave(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_surface::WlSurface, _: &wl_output::WlOutput) {}
}

impl OutputHandler for App {
    fn output_state(&mut self) -> &mut OutputState {
        &mut self.outputs
    }

    fn new_output(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}

    fn update_output(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}

    fn output_destroyed(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}
}

impl WindowHandler for App {
    fn request_close(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &Window) {
        self.exit = true;
    }

    fn configure(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &Window, configure: WindowConfigure, _: u32) {
        self.decorated = configure.decoration_mode == DecorationMode::Server;
        // Maximized, fullscreen or tiled: the compositor's size, always.
        // Being resized by hand: theirs, and it sticks. Otherwise a floating
        // window, whose configures may just echo its current size (Chrome's
        // do): leap keeps choosing, to fit the phone's shape.
        let given = match configure.new_size {
            (Some(width), Some(height)) => Some((width.get(), height.get())),
            _ => None,
        };
        let fixed = WindowState::MAXIMIZED | WindowState::FULLSCREEN | WindowState::TILED;
        self.sized_by_compositor = configure.state.intersects(fixed);
        if configure.state.contains(WindowState::RESIZING) {
            self.sized_by_user = true;
        }
        if let Some((width, height)) = given
            && (self.sized_by_compositor || self.sized_by_user)
        {
            self.width = width;
            self.height = height;
        } else if !self.sized_by_user
            && let Some((width, height)) = self.video
        {
            self.fit(width, height);
        }
        self.configured = true;
        // A configure wants an answer even while a frame is pending.
        self.waiting = false;
        self.dirty = true;
        self.draw();
    }
}

impl SeatHandler for App {
    fn seat_state(&mut self) -> &mut SeatState {
        &mut self.seats
    }

    fn new_seat(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_seat::WlSeat) {}

    fn new_capability(&mut self, _: &Connection, qh: &QueueHandle<Self>, seat: wl_seat::WlSeat, capability: Capability) {
        self.seat = Some(seat.clone());
        match capability {
            Capability::Keyboard if self.keyboard.is_none() => {
                self.keyboard = self.seats.get_keyboard(qh, &seat, None).ok();
            }
            Capability::Pointer if self.pointer.is_none() => {
                self.pointer = self.seats.get_pointer(qh, &seat).ok();
            }
            Capability::Touch if self.touch.is_none() => {
                self.touch = self.seats.get_touch(qh, &seat).ok();
            }
            _ => {}
        }
    }

    fn remove_capability(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_seat::WlSeat, capability: Capability) {
        match capability {
            Capability::Keyboard => {
                // release() came with wl_seat version 3; older ones just drop.
                if let Some(keyboard) = self.keyboard.take()
                    && keyboard.version() >= 3
                {
                    keyboard.release();
                }
            }
            Capability::Pointer => {
                // release() came with wl_seat version 3; older ones just drop.
                if let Some(pointer) = self.pointer.take()
                    && pointer.version() >= 3
                {
                    pointer.release();
                }
            }
            Capability::Touch => {
                // release() came with wl_seat version 3; older ones just drop.
                if let Some(touch) = self.touch.take()
                    && touch.version() >= 3
                {
                    touch.release();
                }
            }
            _ => {}
        }
        self.release_everything();
    }

    fn remove_seat(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_seat::WlSeat) {}
}

impl KeyboardHandler for App {
    #[allow(clippy::too_many_arguments)]
    fn enter(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_keyboard::WlKeyboard, _: &wl_surface::WlSurface, _: u32, _: &[u32], _: &[Keysym]) {}

    fn leave(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_keyboard::WlKeyboard, _: &wl_surface::WlSurface, _: u32) {
        self.release_everything();
        self.redraw();
    }

    fn press_key(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_keyboard::WlKeyboard, _: u32, event: KeyEvent) {
        // Wayland key codes are evdev codes: straight to the phone.
        let Ok(code) = u16::try_from(event.raw_code) else {
            return;
        };
        if !self.held_keys.contains(&code) {
            self.held_keys.push(code);
            self.key(code, true);
        }
    }

    fn repeat_key(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_keyboard::WlKeyboard, _: u32, _: KeyEvent) {
        // The phone repeats keys itself.
    }

    fn release_key(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_keyboard::WlKeyboard, _: u32, event: KeyEvent) {
        let Ok(code) = u16::try_from(event.raw_code) else {
            return;
        };
        if let Some(index) = self.held_keys.iter().position(|&held| held == code) {
            self.held_keys.remove(index);
            self.key(code, false);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn update_modifiers(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_keyboard::WlKeyboard, _: u32, _: Modifiers, _: RawModifiers, _: u32) {}
}

impl PointerHandler for App {
    fn pointer_frame(&mut self, _: &Connection, _: &QueueHandle<Self>, pointer: &wl_pointer::WlPointer, events: &[PointerEvent]) {
        for event in events {
            if &event.surface != self.window.wl_surface() {
                continue;
            }
            self.pointer_at = event.position;
            match event.kind {
                PointerEventKind::Enter { serial } => self.set_cursor(pointer, serial),
                PointerEventKind::Leave { .. } => {}
                PointerEventKind::Motion { .. } => {
                    if self.mouse != MouseTouch::None {
                        let (x, y) = self.clamped(event.position);
                        self.send(Input::TouchMove { id: 0, x, y });
                        if self.mouse == MouseTouch::Pinch {
                            self.send(Input::TouchMove { id: 1, x: 1. - x, y: 1. - y });
                        }
                    }
                }
                PointerEventKind::Press { button, serial, .. } => {
                    let (x, y) = event.position;
                    if y < TOOLBAR as f64 {
                        if button != BTN_LEFT {
                            continue;
                        }
                        match self.button_at(x, y) {
                            Some((action, true)) => {
                                self.held_button = Some(action);
                                self.press(action);
                            }
                            Some((_, false)) => {}
                            // The empty bar moves the window.
                            None => {
                                if let Some(seat) = &self.seat {
                                    self.window.move_(seat, serial);
                                }
                            }
                        }
                        continue;
                    }
                    match button {
                        BTN_LEFT if self.mouse == MouseTouch::None => {
                            if let Some((x, y)) = self.on_video(event.position) {
                                self.send(Input::TouchDown { id: 0, x, y });
                                if self.ctrl() {
                                    self.send(Input::TouchDown { id: 1, x: 1. - x, y: 1. - y });
                                    self.mouse = MouseTouch::Pinch;
                                } else {
                                    self.mouse = MouseTouch::One;
                                }
                            }
                        }
                        BTN_RIGHT => {
                            self.key(keys::KEY_BACK, true);
                            self.key(keys::KEY_BACK, false);
                        }
                        BTN_MIDDLE => {
                            self.key(keys::KEY_LEFTMETA, true);
                            self.key(keys::KEY_LEFTMETA, false);
                        }
                        _ => {}
                    }
                }
                PointerEventKind::Release { button, .. } => {
                    if button != BTN_LEFT {
                        continue;
                    }
                    if let Some(action) = self.held_button.take() {
                        let over = self.button_at(event.position.0, event.position.1).map(|(a, _)| a) == Some(action);
                        self.release(action, over);
                    }
                    if self.mouse != MouseTouch::None {
                        let (x, y) = self.clamped(event.position);
                        self.send(Input::TouchMove { id: 0, x, y });
                        self.send(Input::TouchUp { id: 0 });
                        if self.mouse == MouseTouch::Pinch {
                            self.send(Input::TouchUp { id: 1 });
                        }
                        self.mouse = MouseTouch::None;
                    }
                }
                PointerEventKind::Axis { horizontal, vertical, .. } => {
                    let Some((x, y)) = self.on_video(event.position) else {
                        continue;
                    };
                    // Detents, positive down/right: wheels say so exactly;
                    // touchpads only in pixels, about 10 to a detent.
                    let notches = |axis: &smithay_client_toolkit::seat::pointer::AxisScroll| {
                        if axis.value120 != 0 {
                            axis.value120 as f32 / 120.
                        } else if axis.discrete != 0 {
                            axis.discrete as f32
                        } else {
                            axis.absolute as f32 / 10.
                        }
                    };
                    let (dx, dy) = (notches(&horizontal), notches(&vertical));
                    if dx != 0. || dy != 0. {
                        self.send(Input::Scroll { x, y, dx, dy });
                    }
                }
            }
        }
    }
}

impl TouchHandler for App {
    #[allow(clippy::too_many_arguments)]
    fn down(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_touch::WlTouch, _: u32, _: u32, surface: wl_surface::WlSurface, id: i32, position: (f64, f64)) {
        if &surface != self.window.wl_surface() {
            return;
        }
        if position.1 < TOOLBAR as f64 {
            if let Some((action, true)) = self.button_at(position.0, position.1) {
                self.finger_buttons.push((id, action));
                self.press(action);
            }
            return;
        }
        if let Some((x, y)) = self.on_video(position)
            && !self.fingers.contains(&id)
        {
            self.fingers.push(id);
            self.send(Input::TouchDown { id: FINGERS + id as u32, x, y });
        }
    }

    fn up(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_touch::WlTouch, _: u32, _: u32, id: i32) {
        if let Some(index) = self.finger_buttons.iter().position(|(finger, _)| *finger == id) {
            let (_, action) = self.finger_buttons.remove(index);
            self.release(action, true);
            return;
        }
        if let Some(index) = self.fingers.iter().position(|finger| *finger == id) {
            self.fingers.remove(index);
            self.send(Input::TouchUp { id: FINGERS + id as u32 });
        }
    }

    fn motion(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_touch::WlTouch, _: u32, id: i32, position: (f64, f64)) {
        if self.fingers.contains(&id) {
            let (x, y) = self.clamped(position);
            self.send(Input::TouchMove { id: FINGERS + id as u32, x, y });
        }
    }

    fn shape(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_touch::WlTouch, _: i32, _: f64, _: f64) {}

    fn orientation(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_touch::WlTouch, _: i32, _: f64) {}

    fn cancel(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_touch::WlTouch) {
        if !self.fingers.is_empty() {
            self.send(Input::TouchCancel);
            self.fingers.clear();
            self.mouse = MouseTouch::None;
        }
        for (_, action) in std::mem::take(&mut self.finger_buttons) {
            self.release(action, false);
        }
    }
}

impl ShmHandler for App {
    fn shm_state(&mut self) -> &mut Shm {
        &mut self.shm
    }
}

impl ProvidesRegistryState for App {
    fn registry(&mut self) -> &mut RegistryState {
        &mut self.registry
    }
    registry_handlers![OutputState, SeatState];
}

delegate_compositor!(App);
delegate_output!(App);
delegate_shm!(App);
delegate_seat!(App);
delegate_keyboard!(App);
delegate_pointer!(App);
delegate_touch!(App);
delegate_xdg_shell!(App);
delegate_xdg_window!(App);
delegate_registry!(App);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wraps_words() {
        assert_eq!(wrap("CONNECTING TO MELISSA@10.77.71.2...", 16), ["CONNECTING TO", "MELISSA@10.77.71", ".2..."]);
        assert_eq!(wrap("A B C", 3), ["A B", "C"]);
    }

    #[test]
    fn scales_a_picture() {
        // 4x2: left half white, right half black, to 2x1.
        let mut source = Vec::new();
        for _ in 0..2 {
            for column in 0..4 {
                let v = if column < 2 { 255 } else { 0 };
                source.extend_from_slice(&[v, v, v, 255]);
            }
        }
        let mut out = vec![0u8; 2 * 4];
        scale_into(&source, 4, 2, &mut out, 8, 0, 2, 1);
        assert!(out[0] > 200 && out[4] < 55, "{out:?}");
        let (half, w, h) = halve(&source, 4, 2);
        assert_eq!((w, h), (2, 1));
        assert_eq!(&half[..4], &[255, 255, 255, 255]);
        assert_eq!(&half[4..8], &[0, 0, 0, 255]);
    }

    #[test]
    fn letterboxes() {
        let (x, y, w, h) = letterbox((0., 40., 400., 800.), 0.5);
        assert_eq!((x, y, w, h), (0., 40., 400., 800.));
        let (x, _, w, _) = letterbox((0., 0., 800., 800.), 0.5);
        assert_eq!((x, w), (200., 400.));
    }
}
