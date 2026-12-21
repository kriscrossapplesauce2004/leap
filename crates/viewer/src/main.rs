//! leap-viewer: the phone's screen in a window, with touch, keys, sound and
//! a shared clipboard. `leap mirror` starts it with the right connection
//! arguments; it can also be run directly.

mod audio;
mod keymap;
mod stream;
#[cfg(target_os = "linux")]
mod wl;
mod yuv;

use std::cell::Cell;
use std::ffi::OsString;
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use clap::Parser;
use gpui::{
    App, Bounds, ClipboardItem, Context, Corners, DispatchPhase, Entity, FocusHandle,
    KeyDownEvent, KeyUpEvent, Modifiers, ModifiersChangedEvent, MouseButton, MouseDownEvent,
    MouseMoveEvent, MouseUpEvent, Pixels, Point, RenderImage, ScrollDelta, ScrollEvent,
    SharedString, Task, TitlebarOptions, Window, WindowBounds, WindowOptions, canvas, div,
    point, prelude::*, px, rgb, size,
};
use leap_client::{Session, SshTarget, Target};
use leap_proto::mux::ChannelSender;
use leap_proto::{DeviceInfo, Input, MirrorOptions, Msg, keys};

use stream::{Event, Latest, Options};

const TOOLBAR: f32 = 40.0;
/// Room for the toolbar's buttons and a little status.
const MIN_WIDTH: f32 = 470.0;

#[derive(Parser)]
#[command(name = "leap-viewer", version, about = "Mirror and control a Denial phone")]
struct Args {
    /// The phone: host, user@host or an ssh_config alias.
    #[arg(short = 'H', long, env = "LEAP_HOST", default_value = leap_client::DEFAULT_HOST)]
    host: String,
    #[arg(short, long)]
    port: Option<u16>,
    /// The ssh program.
    #[arg(long, default_value = "ssh")]
    ssh: OsString,
    /// Extra ssh -o options.
    #[arg(short = 'o', long = "ssh-option")]
    ssh_options: Vec<String>,
    /// Run this command and talk to it instead of ssh (testing).
    #[arg(long, env = "LEAP_LOCAL", hide = true)]
    local: Option<String>,
    /// Shorter side of the video in pixels (0: native). Default 1080, or
    /// 720 when drawing without the GPU.
    #[arg(long)]
    size: Option<u32>,
    #[arg(long, default_value_t = 60)]
    fps: u32,
    /// Hardware encoder bitrate in Mbit/s.
    #[arg(long, default_value_t = 8)]
    mbps: u32,
    /// View only: no touch or keys.
    #[arg(long)]
    no_control: bool,
    /// No sound.
    #[arg(long)]
    no_audio: bool,
    /// Use the phone's software encoder even if it has a hardware one.
    #[arg(long)]
    software: bool,
}

impl Args {
    /// `cpu`: frames get scaled on the CPU, so a smaller video by default.
    fn options(&self, cpu: bool) -> Options {
        let target = match &self.local {
            Some(local) => Target::Local(local.split_whitespace().map(OsString::from).collect()),
            None => {
                let mut ssh = SshTarget::new(&self.host);
                ssh.port = self.port;
                ssh.ssh = self.ssh.clone();
                for option in &self.ssh_options {
                    ssh.ssh_args.push("-o".into());
                    ssh.ssh_args.push(option.into());
                }
                Target::Ssh(ssh)
            }
        };
        Options {
            target,
            mirror: MirrorOptions {
                size: self.size.unwrap_or(if cpu { 720 } else { 1080 }),
                fps: self.fps.clamp(1, 240),
                bitrate: self.mbps.clamp(1, 200) * 1_000_000,
                control: !self.no_control,
                software: self.software,
            },
            audio: !self.no_audio,
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Touch {
    None,
    One,
    /// Ctrl+drag: a second finger mirrored through the centre, to pinch and
    /// rotate.
    Pinch,
}

struct Viewer {
    options: Arc<Options>,
    host: String,
    events: async_channel::Sender<Event>,
    latest: Latest,
    focus: FocusHandle,

    info: Option<DeviceInfo>,
    session: Option<Arc<Session>>,
    input: Option<ChannelSender>,
    clipboard: Option<ChannelSender>,
    /// The last text either side put on the clipboard, so neither echoes.
    clip_last: Option<String>,
    /// Phone text not yet on the desktop's clipboard (Wayland refuses
    /// unfocused windows), and what the desktop had when it arrived.
    clip_want: Option<(String, Option<String>)>,

    image: Option<Arc<RenderImage>>,
    video: Option<(u32, u32)>,
    encoder: String,
    screen_off: bool,
    /// Connecting, failed, closed: shown over the video area.
    status: Option<SharedString>,
    notice: Option<(SharedString, Instant)>,
    live: bool,

    /// Where the video was last painted, in window coordinates.
    rect: Rc<Cell<Bounds<Pixels>>>,
    touch: Touch,
    /// Keys held on the phone: (GPUI key, evdev code, Shift added for it).
    held: Vec<(String, u16, bool)>,
    /// Modifiers held on the phone.
    modifiers: Modifiers,
    /// Toolbar keys being held.
    buttons: Vec<u16>,

    frames: u32,
    fps: u32,
    fps_since: Instant,
    /// The aspect the window was last fitted to.
    fitted: Option<bool>,

    _tasks: Vec<Task<()>>,
}

impl Viewer {
    fn new(options: Options, host: String, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let options = Arc::new(options);
        let (events, receiver) = async_channel::unbounded();
        let latest: Latest = Arc::new(Mutex::new(None));
        let focus = cx.focus_handle();
        window.focus(&focus, cx);

        let pump = cx.spawn_in(window, async move |this, cx| {
            while let Ok(event) = receiver.recv().await {
                if this
                    .update_in(cx, |viewer, window, cx| viewer.event(event, window, cx))
                    .is_err()
                {
                    break;
                }
            }
        });
        let poll = cx.spawn_in(window, async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(400))
                    .await;
                if this
                    .update_in(cx, |viewer, window, cx| viewer.tick(window, cx))
                    .is_err()
                {
                    break;
                }
            }
        });
        cx.observe_window_activation(window, |viewer, window, _| {
            if !window.is_window_active() {
                viewer.release_everything();
            }
        })
        .detach();

        let mut viewer = Self {
            options,
            host,
            events,
            latest,
            focus,
            info: None,
            session: None,
            input: None,
            clipboard: None,
            clip_last: None,
            clip_want: None,
            image: None,
            video: None,
            encoder: String::new(),
            screen_off: false,
            status: None,
            notice: None,
            live: false,
            rect: Rc::new(Cell::new(Bounds::default())),
            touch: Touch::None,
            held: Vec::new(),
            modifiers: Modifiers::default(),
            buttons: Vec::new(),
            frames: 0,
            fps: 0,
            fps_since: Instant::now(),
            fitted: None,
            _tasks: vec![pump, poll],
        };
        viewer.connect();
        viewer
    }

    fn connect(&mut self) {
        self.status = Some(format!("Connecting to {}…", self.host).into());
        self.live = true;
        stream::start(self.options.clone(), self.events.clone(), self.latest.clone());
    }

    fn event(&mut self, event: Event, window: &mut Window, cx: &mut Context<Self>) {
        match event {
            Event::Connected {
                info,
                session,
                input,
            } => {
                let name = if info.model.is_empty() {
                    info.hostname.clone()
                } else {
                    info.model.clone()
                };
                window.set_window_title(&format!("{name} — leap"));
                self.status = Some("Waiting for the screen…".into());
                self.info = Some(info);
                self.session = Some(session);
                self.input = input;
            }
            Event::ClipboardReady(sender) => {
                // The desktop's clipboard goes over first, so pasting on the
                // phone works straight away.
                if let Some(text) = cx.read_from_clipboard().and_then(|item| item.text()) {
                    if !text.is_empty() {
                        sender.send(Msg::Clipboard(text.clone()));
                    }
                    self.clip_last = Some(text);
                }
                self.clipboard = Some(sender);
            }
            Event::Config {
                width,
                height,
                encoder,
            } => {
                self.video = Some((width, height));
                self.encoder = encoder;
                self.fit_window(width, height, window);
            }
            Event::Frame => {
                let picture = self.latest.lock().unwrap().take();
                let image = picture.and_then(|picture| {
                    image::RgbaImage::from_raw(picture.width, picture.height, picture.bgra)
                        .map(|image| Arc::new(RenderImage::new([image::Frame::new(image)])))
                });
                if let Some(image) = image {
                    self.screen_off = false;
                    self.status = None;
                    self.frames += 1;
                    if let Some(old) = self.image.replace(image) {
                        cx.drop_image(old, Some(window));
                    }
                }
            }
            Event::ScreenOff => self.screen_off = true,
            Event::Clipboard(text) => {
                if self.clip_last.as_deref() != Some(text.as_str()) {
                    let before = cx.read_from_clipboard().and_then(|item| item.text());
                    cx.write_to_clipboard(ClipboardItem::new_string(text.clone()));
                    // Confirmed (or retried) by tick().
                    self.clip_want = Some((text, before));
                }
            }
            Event::Notice(text) => self.note(text),
            Event::Failed(error) => {
                self.disconnected();
                self.status = Some(error.into());
            }
            Event::Closed => {
                self.disconnected();
                self.status = Some("The phone ended the stream.".into());
            }
        }
        cx.notify();
    }

    fn disconnected(&mut self) {
        self.release_everything();
        self.live = false;
        self.session = None;
        self.input = None;
        self.clipboard = None;
        self.screen_off = false;
    }

    fn note(&mut self, text: impl Into<SharedString>) {
        let text = text.into();
        eprintln!("leap-viewer: {text}");
        self.notice = Some((text, Instant::now()));
    }

    /// Every 400ms: clipboard, the fps counter, notices timing out.
    fn tick(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.sync_clipboard(window, cx);
        let elapsed = self.fps_since.elapsed();
        if elapsed >= Duration::from_secs(1) {
            self.fps = (self.frames as f32 / elapsed.as_secs_f32()).round() as u32;
            self.frames = 0;
            self.fps_since = Instant::now();
            cx.notify();
        }
        if let Some((_, since)) = &self.notice
            && since.elapsed() > Duration::from_secs(6) {
                self.notice = None;
                cx.notify();
            }
    }

    fn sync_clipboard(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(sender) = &self.clipboard else {
            return;
        };
        let host = cx.read_from_clipboard().and_then(|item| item.text());
        if let Some((want, before)) = &self.clip_want {
            if host.as_ref() == Some(want) {
                self.clip_last = Some(want.clone());
                self.clip_want = None;
                return;
            }
            if host == *before {
                // Not taken yet: Wayland wants the window focused. Retry,
                // and don't mistake the old text for a new desktop copy.
                if window.is_window_active() {
                    cx.write_to_clipboard(ClipboardItem::new_string(want.clone()));
                }
                return;
            }
            // The desktop copied something else meanwhile; it wins.
            self.clip_want = None;
        }
        if let Some(text) = host
            && !text.is_empty() && self.clip_last.as_deref() != Some(text.as_str()) {
                sender.send(Msg::Clipboard(text.clone()));
                self.clip_last = Some(text);
            }
    }

    /// Sizes the window to the video's shape, keeping its long side.
    fn fit_window(&mut self, width: u32, height: u32, window: &mut Window) {
        let portrait = height >= width;
        if self.fitted == Some(portrait) {
            return;
        }
        self.fitted = Some(portrait);
        let current = self.rect.get().size;
        let long = if current.width > px(0.) {
            current.width.max(current.height)
        } else {
            px(860.)
        };
        let aspect = width as f32 / height as f32;
        let area = if portrait {
            size(long * aspect, long)
        } else {
            size(long, long / aspect)
        };
        window.resize(size(area.width.max(px(MIN_WIDTH)), area.height + px(TOOLBAR)));
    }

    fn send(&self, input: Input) {
        if let Some(sender) = &self.input {
            sender.send(Msg::Input(input));
        }
    }

    /// Lifts every finger and key: when focus goes, nothing stays stuck down.
    fn release_everything(&mut self) {
        if self.touch != Touch::None {
            self.send(Input::TouchCancel);
            self.touch = Touch::None;
        }
        for (_, code, shift) in std::mem::take(&mut self.held) {
            self.send(Input::Key {
                code,
                pressed: false,
            });
            if shift {
                self.key(keymap::KEY_LEFTSHIFT, false);
            }
        }
        for code in std::mem::take(&mut self.buttons) {
            self.key(code, false);
        }
        self.sync_modifiers(Modifiers::default());
    }

    fn key(&self, code: u16, pressed: bool) {
        self.send(Input::Key { code, pressed });
    }

    /// Where `position` falls on the screen, 0..1 each way.
    fn normalized(&self, position: Point<Pixels>) -> (f32, f32) {
        let rect = self.rect.get();
        let x = (position.x - rect.origin.x) / rect.size.width.max(px(1.));
        let y = (position.y - rect.origin.y) / rect.size.height.max(px(1.));
        (x.clamp(0., 1.), y.clamp(0., 1.))
    }

    fn mouse_down(&mut self, event: &MouseDownEvent, window: &mut Window, cx: &mut App) {
        if !self.rect.get().contains(&event.position) || self.image.is_none() {
            return;
        }
        window.focus(&self.focus, cx);
        match event.button {
            MouseButton::Left if self.touch == Touch::None => {
                let (x, y) = self.normalized(event.position);
                self.send(Input::TouchDown { id: 0, x, y });
                if event.modifiers.control {
                    self.send(Input::TouchDown {
                        id: 1,
                        x: 1. - x,
                        y: 1. - y,
                    });
                    self.touch = Touch::Pinch;
                } else {
                    self.touch = Touch::One;
                }
            }
            MouseButton::Right => {
                self.key(keys::KEY_BACK, true);
                self.key(keys::KEY_BACK, false);
            }
            MouseButton::Middle => {
                self.key(keys::KEY_LEFTMETA, true);
                self.key(keys::KEY_LEFTMETA, false);
            }
            _ => {}
        }
    }

    fn mouse_move(&mut self, event: &MouseMoveEvent) {
        if self.touch == Touch::None {
            return;
        }
        let (x, y) = self.normalized(event.position);
        self.send(Input::TouchMove { id: 0, x, y });
        if self.touch == Touch::Pinch {
            self.send(Input::TouchMove {
                id: 1,
                x: 1. - x,
                y: 1. - y,
            });
        }
    }

    fn mouse_up(&mut self, event: &MouseUpEvent) {
        if event.button != MouseButton::Left || self.touch == Touch::None {
            return;
        }
        let (x, y) = self.normalized(event.position);
        self.send(Input::TouchMove { id: 0, x, y });
        self.send(Input::TouchUp { id: 0 });
        if self.touch == Touch::Pinch {
            self.send(Input::TouchUp { id: 1 });
        }
        self.touch = Touch::None;
    }

    fn scroll(&mut self, event: &ScrollEvent) {
        if !self.rect.get().contains(&event.position) || self.image.is_none() {
            return;
        }
        // GPUI's deltas move the content, three lines per notch (Linux's
        // constant, Windows' default): wheel down is -3. The phone wants
        // notches, positive down. Trackpad pixels: about 60 to a notch.
        let (dx, dy) = match event.delta {
            ScrollDelta::Lines(lines) => (-lines.x / 3., -lines.y / 3.),
            ScrollDelta::Pixels(pixels) => (-f32::from(pixels.x) / 60., -f32::from(pixels.y) / 60.),
        };
        if dx == 0. && dy == 0. {
            return;
        }
        let (x, y) = self.normalized(event.position);
        self.send(Input::Scroll { x, y, dx, dy });
    }

    fn sync_modifiers(&mut self, wanted: Modifiers) {
        let pairs = [
            (self.modifiers.control, wanted.control, keymap::KEY_LEFTCTRL),
            (self.modifiers.alt, wanted.alt, keymap::KEY_LEFTALT),
            (self.modifiers.shift, wanted.shift, keymap::KEY_LEFTSHIFT),
            (self.modifiers.platform, wanted.platform, keymap::KEY_LEFTMETA),
        ];
        for (was, now, code) in pairs {
            if was != now {
                self.key(code, now);
            }
        }
        self.modifiers = Modifiers {
            control: wanted.control,
            alt: wanted.alt,
            shift: wanted.shift,
            platform: wanted.platform,
            function: false,
        };
    }

    fn key_down(&mut self, event: &KeyDownEvent, _: &mut Window, cx: &mut Context<Self>) {
        if self.input.is_none() {
            return;
        }
        cx.stop_propagation();
        let key = event.keystroke.key.as_str();
        if event.is_held {
            // The phone repeats keys itself.
            return;
        }
        let Some((code, needs_shift)) = keymap::lookup(key) else {
            return;
        };
        // GPUI may already have folded Shift into the key ("!" not
        // shift-1); hold the modifiers the user holds, plus Shift if the
        // US key needs it.
        self.sync_modifiers(Modifiers {
            shift: self.modifiers.shift,
            ..event.keystroke.modifiers
        });
        let add_shift = needs_shift && !self.modifiers.shift;
        if add_shift {
            self.key(keymap::KEY_LEFTSHIFT, true);
        }
        self.key(code, true);
        self.held.push((key.to_string(), code, add_shift));
    }

    fn key_up(&mut self, event: &KeyUpEvent, _: &mut Window, cx: &mut Context<Self>) {
        if self.input.is_none() {
            return;
        }
        cx.stop_propagation();
        let key = event.keystroke.key.as_str();
        let found = self.held.iter().position(|(held, ..)| held == key);
        let (code, shift) = match found {
            Some(index) => {
                let (_, code, shift) = self.held.remove(index);
                (code, shift)
            }
            // Shift changed while it was down ("1" went down, "!" came up):
            // release by code.
            None => match keymap::lookup(key) {
                Some((code, _)) => match self.held.iter().position(|(_, held, _)| *held == code) {
                    Some(index) => {
                        let (_, code, shift) = self.held.remove(index);
                        (code, shift)
                    }
                    None => return,
                },
                None => return,
            },
        };
        self.key(code, false);
        if shift {
            self.key(keymap::KEY_LEFTSHIFT, false);
        }
    }

    fn modifiers_changed(
        &mut self,
        event: &ModifiersChangedEvent,
        _: &mut Window,
        _: &mut Context<Self>,
    ) {
        if self.input.is_some() {
            self.sync_modifiers(event.modifiers);
        }
    }

    fn press_button(&mut self, code: u16) {
        if !self.buttons.contains(&code) {
            self.buttons.push(code);
            self.key(code, true);
        }
    }

    fn release_button(&mut self, code: u16) {
        if let Some(index) = self.buttons.iter().position(|held| *held == code) {
            self.buttons.remove(index);
            self.key(code, false);
        }
    }

    fn screenshot(&mut self, cx: &mut Context<Self>) {
        let Some(session) = self.session.clone() else {
            return;
        };
        self.note("Taking a screenshot…");
        let events = self.events.clone();
        std::thread::spawn(move || {
            let notice = match stream::screenshot(&session) {
                Ok(path) => format!("Saved {}", path.display()),
                Err(error) => format!("Screenshot failed: {error:#}"),
            };
            let _ = events.send_blocking(Event::Notice(notice));
        });
        cx.notify();
    }

    fn toolbar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let control = self.input.is_some();
        let hold = |id: &'static str, label: &'static str, code: u16, cx: &mut Context<Self>| {
            button(id, label, control)
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |viewer, _, _, cx| {
                        viewer.press_button(code);
                        cx.stop_propagation();
                    }),
                )
                .on_mouse_up(
                    MouseButton::Left,
                    cx.listener(move |viewer, _, _, _| viewer.release_button(code)),
                )
                .on_mouse_up_out(
                    MouseButton::Left,
                    cx.listener(move |viewer, _, _, _| viewer.release_button(code)),
                )
        };
        let mut status = String::new();
        if let Some((width, height)) = self.video {
            status = format!("{width}×{height} · {} fps", self.fps);
            if !self.encoder.is_empty() {
                status.push_str(&format!(" · {}", self.encoder));
            }
        }
        let mut bar = div()
            .flex()
            .flex_row()
            .items_center()
            .gap_1()
            .px_2()
            .h(px(TOOLBAR))
            .flex_none()
            .bg(rgb(0x1b1b1f))
            .border_b_1()
            .border_color(rgb(0x2c2c33))
            .child(hold("power", "⏻", keys::KEY_POWER, cx))
            .child(hold("voldown", "Vol−", keys::KEY_VOLUMEDOWN, cx))
            .child(hold("volup", "Vol+", keys::KEY_VOLUMEUP, cx))
            .child(hold("back", "Back", keys::KEY_BACK, cx))
            .child(hold("apps", "Apps", keys::KEY_LEFTMETA, cx))
            .child(
                button("shot", "Shot", self.session.is_some())
                    .on_click(cx.listener(|viewer, _, _, cx| viewer.screenshot(cx))),
            );
        if !self.live {
            bar = bar.child(
                button("reconnect", "Reconnect", true).on_click(cx.listener(|viewer, _, _, cx| {
                    viewer.connect();
                    cx.notify();
                })),
            );
        }
        bar.child(div().flex_1().min_w_2())
            .child(
                div()
                    .min_w_0()
                    .truncate()
                    .text_xs()
                    .text_color(rgb(0x8a8a96))
                    .child(status),
            )
    }
}

fn button(id: &'static str, label: &'static str, enabled: bool) -> gpui::Stateful<gpui::Div> {
    let base = div()
        .id(id)
        .px_2()
        .py_1()
        .rounded_md()
        .text_sm()
        .child(label);
    if enabled {
        base.text_color(rgb(0xe8e8ee))
            .bg(rgb(0x2a2a31))
            .hover(|style| style.bg(rgb(0x3a3a44)))
            .active(|style| style.bg(rgb(0x4a4a58)))
            .cursor_pointer()
    } else {
        base.text_color(rgb(0x5a5a64)).bg(rgb(0x222228))
    }
}

/// The largest rectangle of `aspect` (w/h) centred in `bounds`.
fn letterbox(bounds: Bounds<Pixels>, aspect: f32) -> Bounds<Pixels> {
    let (width, height) = (bounds.size.width, bounds.size.height);
    let fitted = if width / height.max(px(1.)) > aspect {
        size(height * aspect, height)
    } else {
        size(width, width / aspect)
    };
    Bounds {
        origin: point(
            bounds.origin.x + (width - fitted.width) / 2.,
            bounds.origin.y + (height - fitted.height) / 2.,
        ),
        size: fitted,
    }
}

impl Render for Viewer {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let entity: Entity<Self> = cx.entity();
        let image = self.image.clone();
        let rect = self.rect.clone();
        let aspect = self
            .video
            .map(|(width, height)| width as f32 / height.max(1) as f32)
            .unwrap_or(0.45);

        let screen = canvas(
            move |bounds, _, _| {
                let fitted = letterbox(bounds, aspect);
                rect.set(fitted);
                fitted
            },
            move |_, fitted, window, _| {
                if let Some(image) = image {
                    let _ = window.paint_image(fitted, fitted, Corners::default(), image, 0, false);
                }
                let viewer = entity.clone();
                window.on_mouse_event(move |event: &MouseDownEvent, phase, window, cx| {
                    if phase == DispatchPhase::Bubble {
                        viewer.update(cx, |viewer, cx| viewer.mouse_down(event, window, cx));
                    }
                });
                let viewer = entity.clone();
                window.on_mouse_event(move |event: &MouseMoveEvent, phase, _, cx| {
                    if phase == DispatchPhase::Bubble {
                        viewer.update(cx, |viewer, _| viewer.mouse_move(event));
                    }
                });
                let viewer = entity.clone();
                window.on_mouse_event(move |event: &MouseUpEvent, phase, _, cx| {
                    if phase == DispatchPhase::Bubble {
                        viewer.update(cx, |viewer, _| viewer.mouse_up(event));
                    }
                });
                let viewer = entity;
                window.on_mouse_event(move |event: &ScrollEvent, phase, _, cx| {
                    if phase == DispatchPhase::Bubble {
                        viewer.update(cx, |viewer, _| viewer.scroll(event));
                    }
                });
            },
        )
        .size_full();

        let overlay = if let Some(status) = &self.status {
            Some(status.clone())
        } else if self.screen_off {
            Some("The screen is off. Press ⏻ to wake it.".into())
        } else {
            None
        };

        let mut area = div()
            .relative()
            .flex_1()
            .min_h_0()
            .bg(rgb(0x000000))
            .child(screen);
        if let Some(text) = overlay {
            area = area.child(
                div()
                    .absolute()
                    .inset_0()
                    .flex()
                    .items_center()
                    .justify_center()
                    .p_4()
                    .bg(gpui::rgba(0x000000a0))
                    .child(
                        div()
                            .max_w(px(360.))
                            .text_center()
                            .text_sm()
                            .text_color(rgb(0xd0d0d8))
                            .child(text),
                    ),
            );
        }
        if let Some((text, _)) = &self.notice {
            area = area.child(
                div()
                    .absolute()
                    .bottom_3()
                    .left_3()
                    .right_3()
                    .p_2()
                    .rounded_md()
                    .bg(gpui::rgba(0x202026e8))
                    .text_xs()
                    .text_color(rgb(0xe0e0e8))
                    .child(text.clone()),
            );
        }

        div()
            .track_focus(&self.focus)
            .on_key_down(cx.listener(Self::key_down))
            .on_key_up(cx.listener(Self::key_up))
            .on_modifiers_changed(cx.listener(Self::modifiers_changed))
            .size_full()
            .flex()
            .flex_col()
            .bg(rgb(0x000000))
            .child(self.toolbar(cx))
            .child(area)
    }
}

fn main() {
    // RUST_LOG=info shows which GPU GPUI picks, and why it skips the others.
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("off")).init();
    let args = Args::parse();
    let host = match &args.local {
        Some(_) => "the local leapd".to_string(),
        None => args.host.clone(),
    };
    // LEAP_VIEWER_SHM=1: a plain Wayland window drawn on the CPU, for
    // compositors the GPU driver can't present to (ChromeOS's own shell).
    #[cfg(target_os = "linux")]
    if std::env::var_os("LEAP_VIEWER_SHM").is_some_and(|value| !value.is_empty() && value != "0") {
        if let Err(error) = wl::run(args.options(true), host) {
            eprintln!("leap-viewer: {error:#}");
            std::process::exit(1);
        }
        return;
    }
    let options = args.options(false);
    gpui_platform::application().run(move |cx: &mut App| {
        let bounds = Bounds::centered(None, size(px(420.), px(860. + TOOLBAR)), cx);
        let window = cx.open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                titlebar: Some(TitlebarOptions {
                    title: Some("leap".into()),
                    ..Default::default()
                }),
                app_id: Some("leap-viewer".into()),
                window_min_size: Some(size(px(240.), px(240.))),
                // Keep the full frame rate while another window has focus.
                inactive_frame_interval: None,
                ..Default::default()
            },
            move |window, cx| cx.new(|cx| Viewer::new(options, host, window, cx)),
        );
        cx.spawn(async move |cx| {
            if let Err(error) = window.await {
                eprintln!("leap-viewer: could not open a window: {error:#}");
                #[cfg(target_os = "linux")]
                if std::env::var_os("WAYLAND_DISPLAY").is_some() {
                    // Usually a GPU driver that can't present to Wayland:
                    // the plain window needs none.
                    eprintln!("leap-viewer: drawing without the GPU instead");
                    let status = std::env::current_exe().and_then(|exe| {
                        std::process::Command::new(exe)
                            .args(std::env::args_os().skip(1))
                            .env("LEAP_VIEWER_SHM", "1")
                            .status()
                    });
                    std::process::exit(status.ok().and_then(|status| status.code()).unwrap_or(1));
                }
                cx.update(|cx| cx.quit());
            }
        })
        .detach();
        cx.activate(true);
    });
}
