//! leap: an adb-style tool for Denial Mobile phones.

mod config;
mod pair;
mod term;
mod tether;
#[cfg(target_os = "linux")]
mod usbnet;

use std::ffi::OsString;
use std::fs::{self, File};
use std::io::{IsTerminal, Read, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use clap::{Args, Parser, Subcommand, ValueEnum};
use leap_client::{DEFAULT_HOST, Session, SshTarget, Target};
use leap_proto::mux::Channel;
use leap_proto::{CHUNK, ExitStatus, Msg, Pty, RebootTarget, Request};

#[derive(Parser)]
#[command(
    name = "leap",
    version,
    about = "Shell, files, logs, screenshots and screen mirroring for Denial Mobile phones",
    after_help = "The phone is reached over SSH: plugged in over USB it is always 10.77.71.2.\n\
                  Your SSH keys, agent and ~/.ssh/config apply as usual. First time: `leap setup`."
)]
struct Cli {
    #[command(flatten)]
    connection: Connection,
    #[command(subcommand)]
    command: Command,
}

#[derive(Args, Clone)]
struct Connection {
    /// The phone: an address, user@address, or a ~/.ssh/config alias.
    /// Default: the phone `leap pair` remembered, on USB (10.77.71.2) when
    /// the cable is in, else at its Wi-Fi address.
    #[arg(short = 'H', long, global = true, env = "LEAP_HOST")]
    host: Option<String>,
    /// SSH port.
    #[arg(short, long, global = true, env = "LEAP_PORT")]
    port: Option<u16>,
    /// The ssh program.
    #[arg(long, global = true, env = "LEAP_SSH", default_value = "ssh")]
    ssh: OsString,
    /// Extra option for ssh, like -o in ssh (repeatable): -o IdentityFile=~/.ssh/phone
    #[arg(short = 'o', long = "ssh-option", global = true)]
    ssh_options: Vec<String>,
    /// Run this command instead of SSH and speak to its stdio (testing).
    #[arg(long, global = true, hide = true, env = "LEAP_LOCAL")]
    local: Option<String>,
}

impl Connection {
    /// The phone to talk to: as given, else as `leap pair` remembered it,
    /// with the remembered account name added to a bare address.
    fn host(&self) -> String {
        let saved = config::Saved::load();
        let host = match &self.host {
            Some(host) => host.clone(),
            None => match &saved.wifi {
                Some(wifi)
                    if !pair::open(
                        DEFAULT_HOST,
                        self.port.unwrap_or(22),
                        Duration::from_millis(400),
                    ) =>
                {
                    wifi.clone()
                }
                _ => DEFAULT_HOST.into(),
            },
        };
        match (pair::split(&host), &saved.user) {
            ((None, address), Some(user)) if pair::is_ip(address) => format!("{user}@{host}"),
            _ => host,
        }
    }

    fn target(&self) -> Target {
        if let Some(local) = &self.local {
            return Target::Local(local.split_whitespace().map(OsString::from).collect());
        }
        let mut ssh = SshTarget::new(self.host());
        ssh.port = self.port;
        ssh.ssh = self.ssh.clone();
        for option in &self.ssh_options {
            ssh.ssh_args.push("-o".into());
            ssh.ssh_args.push(option.into());
        }
        Target::Ssh(ssh)
    }

    fn connect(&self) -> Result<Session> {
        Session::connect(&self.target())
    }

    /// The same options, as arguments for leap-viewer.
    fn as_args(&self) -> Vec<OsString> {
        let mut args: Vec<OsString> = vec!["--host".into(), self.host().into()];
        if let Some(port) = self.port {
            args.extend(["--port".into(), port.to_string().into()]);
        }
        args.extend(["--ssh".into(), self.ssh.clone()]);
        for option in &self.ssh_options {
            args.extend(["-o".into(), option.into()]);
        }
        if let Some(local) = &self.local {
            args.extend(["--local".into(), local.into()]);
        }
        args
    }
}

#[derive(Subcommand)]
enum Command {
    /// What the phone is and what leapd can do there.
    Info,
    /// A login shell, or a command (run by /bin/sh -c).
    #[command(alias = "sh")]
    Shell {
        /// Always allocate a terminal.
        #[arg(short = 't', conflicts_with = "no_tty")]
        tty: bool,
        /// Never allocate a terminal.
        #[arg(short = 'T')]
        no_tty: bool,
        /// Run inside the graphical session, as its user (for wl-copy,
        /// notify-send, pw-play and friends).
        #[arg(short, long)]
        session: bool,
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        command: Vec<String>,
    },
    /// Copy files to the phone. A directory DEST receives them under their names.
    Push {
        #[arg(required = true, num_args = 1..)]
        sources: Vec<PathBuf>,
        dest: String,
    },
    /// Copy a file from the phone.
    Pull { source: String, dest: Option<PathBuf> },
    /// The journal (journalctl), this boot by default.
    #[command(alias = "logcat")]
    Logs {
        /// Keep following new entries.
        #[arg(short, long)]
        follow: bool,
        /// How many entries to show first.
        #[arg(short = 'n', long, default_value_t = 300)]
        lines: u32,
        /// Only these units (repeatable).
        #[arg(short, long)]
        unit: Vec<String>,
        /// Only kernel messages.
        #[arg(short, long)]
        kernel: bool,
        /// Only entries at this priority or worse: emerg..debug or 0..7.
        #[arg(long)]
        priority: Option<String>,
        /// More journalctl arguments.
        #[arg(last = true)]
        extra: Vec<String>,
    },
    /// Save a screenshot (PNG).
    #[command(alias = "screenshot")]
    Shot {
        /// Output file; "-" for stdout. Default: HOSTNAME-TIME.png
        output: Option<PathBuf>,
        /// Scale relative to the logical screen size.
        #[arg(long, default_value_t = 1.0)]
        scale: f32,
    },
    /// Restart the phone.
    Reboot {
        #[arg(value_enum, default_value_t = RebootKind::System)]
        target: RebootKind,
    },
    /// Install local pacman packages (.pkg.tar.zst) on the phone.
    Install {
        #[arg(required = true)]
        packages: Vec<PathBuf>,
    },
    /// Mirror and control the screen in a window (runs leap-viewer).
    Mirror {
        /// Shorter side of the video in pixels (0: native).
        #[arg(long, default_value_t = 1080)]
        size: u32,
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
    },
    /// Record the screen to a file (raw H.264; play it with mpv or ffplay, or
    /// remux it: ffmpeg -i rec.h264 -c copy rec.mp4).
    Record {
        output: PathBuf,
        /// Stop after this many seconds (default: Ctrl+C... or the cable).
        #[arg(long)]
        seconds: Option<f64>,
        #[arg(long, default_value_t = 1080)]
        size: u32,
        #[arg(long, default_value_t = 60)]
        fps: u32,
        #[arg(long, default_value_t = 8)]
        mbps: u32,
        #[arg(long)]
        software: bool,
    },
    /// Write the phone's audio to a file as raw s16le (debugging).
    #[command(hide = true)]
    AudioDump {
        output: PathBuf,
        #[arg(long, default_value_t = 2.0)]
        seconds: f64,
    },
    /// Read or set the phone's clipboard.
    Clip {
        #[command(subcommand)]
        action: ClipAction,
    },
    /// Copy a leapd binary to ~/.local/bin on the phone (for phones without
    /// the package).
    Bootstrap { leapd: PathBuf },
    /// Get this computer's SSH key onto the phone (it takes keys only) and
    /// remember the phone: its account name, and its Wi-Fi address if it's
    /// not on USB. Walks you through it when it can't reach the phone.
    Pair,
    /// Make the phone a Wi-Fi hotspot (sharing its mobile data) and print
    /// how to join it: the way in for computers without the USB network,
    /// like Windows. `off` puts the phone's Wi-Fi back.
    Hotspot {
        #[arg(value_enum, default_value = "status")]
        action: HotspotAction,
        /// Network name (default: leap-<random>).
        #[arg(long)]
        ssid: Option<String>,
        /// Password, 8 or more characters (default: random).
        #[arg(long)]
        password: Option<String>,
    },
    /// Put leapd on the phone and let it touch and type: pairs first (see
    /// `leap pair`), copies the leapd
    /// that came with leap to ~/.local/bin there, then (through sudo) gives
    /// the input group /dev/uinput. Run it again after updating leap.
    Setup {
        /// The leapd to copy (default: the leapd-aarch64 shipped with leap).
        #[arg(long)]
        leapd: Option<PathBuf>,
        /// Skip the sudo part (mirroring is then view-only, unless the
        /// leapd package or root takes care of /dev/uinput).
        #[arg(long)]
        no_root: bool,
    },
    /// Share a connection over the USB cable, remembered by the phone across
    /// plug-ins: `on` (the phone's Wi-Fi or data for this computer),
    /// `reverse` (this computer's connection for the phone), `off`, `status`.
    Tether {
        #[arg(value_enum, default_value = "status")]
        mode: tether::Mode,
    },
    /// This computer's half of `leap tether reverse` (root).
    #[command(hide = true)]
    TetherHost {
        #[arg(value_enum)]
        action: tether::HostAction,
        /// Change only the running system (the boot-time unit uses this).
        #[arg(long)]
        no_persist: bool,
    },
}

#[derive(Subcommand)]
enum ClipAction {
    /// Print the phone's clipboard.
    Get,
    /// Set the phone's clipboard to TEXT, or to stdin.
    Set { text: Option<String> },
}

#[derive(Clone, Copy, PartialEq, Eq, ValueEnum)]
enum HotspotAction {
    On,
    Off,
    Status,
}

#[derive(Clone, Copy, ValueEnum)]
enum RebootKind {
    System,
    /// Phonewave's rescue: SSH and fastboot over USB.
    Rescue,
    Bootloader,
    Poweroff,
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    match run(cli) {
        Ok(code) => ExitCode::from(code.clamp(0, 255) as u8),
        Err(error) => {
            term::restore();
            eprintln!("leap: {error:#}");
            ExitCode::from(1)
        }
    }
}

fn run(cli: Cli) -> Result<i32> {
    let mut connection = cli.connection;
    // Settle the phone's address once (it may probe the USB link).
    let explicit = connection.host.is_some();
    // ChromeOS's own shell drops the phone's USB link now and then: put it
    // back before choosing between USB and Wi-Fi, and keep it up meanwhile.
    #[cfg(target_os = "linux")]
    if connection.local.is_none()
        && usbnet::applies(connection.host.as_deref())
        && usbnet::look_after()
    {
        // A link just brought up takes a moment to carry anything.
        let port = connection.port.unwrap_or(22);
        for _ in 0..10 {
            if pair::open(DEFAULT_HOST, port, Duration::from_millis(300)) {
                break;
            }
        }
    }
    if connection.local.is_none() {
        connection.host = Some(connection.host());
    }
    match cli.command {
        Command::Info => info(&connection.connect()?),
        Command::Shell {
            tty,
            no_tty,
            session,
            command,
        } => {
            let interactive = command.is_empty();
            let pty = !no_tty && (tty || (interactive && std::io::stdin().is_terminal()));
            let argv = if interactive {
                Vec::new()
            } else {
                vec!["/bin/sh".into(), "-c".into(), command.join(" ")]
            };
            shell(&connection.connect()?, argv, pty, session)
        }
        Command::Push { sources, dest } => {
            let session = connection.connect()?;
            for source in &sources {
                push(&session, source, &dest)?;
            }
            Ok(0)
        }
        Command::Pull { source, dest } => pull(&connection.connect()?, &source, dest),
        Command::Logs {
            follow,
            lines,
            unit,
            kernel,
            priority,
            extra,
        } => {
            let mut argv: Vec<String> = ["journalctl", "--no-pager", "-b"]
                .map(String::from)
                .to_vec();
            argv.push(format!("--lines={lines}"));
            if follow {
                argv.push("--follow".into());
            }
            if kernel {
                argv.push("--dmesg".into());
            }
            if let Some(priority) = priority {
                argv.push(format!("--priority={priority}"));
            }
            for unit in unit {
                argv.push(format!("--unit={unit}"));
            }
            argv.extend(extra);
            let session = connection.connect()?;
            let env = if std::io::stdout().is_terminal() {
                vec![("SYSTEMD_COLORS".into(), "1".into())]
            } else {
                Vec::new()
            };
            exec(&session, argv, None, env, false)
        }
        Command::Shot { output, scale } => shot(&connection.connect()?, output, scale),
        Command::Reboot { target } => {
            let target = match target {
                RebootKind::System => RebootTarget::System,
                RebootKind::Rescue => RebootTarget::Rescue,
                RebootKind::Bootloader => RebootTarget::Bootloader,
                RebootKind::Poweroff => RebootTarget::PowerOff,
            };
            reboot(&connection.connect()?, target)
        }
        Command::Install { packages } => install(&connection.connect()?, &packages),
        Command::Mirror {
            size,
            fps,
            mbps,
            no_control,
            no_audio,
            software,
        } => {
            let mut args = connection.as_args();
            args.extend([
                "--size".into(),
                size.to_string().into(),
                "--fps".into(),
                fps.to_string().into(),
                "--mbps".into(),
                mbps.to_string().into(),
            ]);
            for (flag, set) in [
                ("--no-control", no_control),
                ("--no-audio", no_audio),
                ("--software", software),
            ] {
                if set {
                    args.push(flag.into());
                }
            }
            mirror(args)
        }
        Command::Record {
            output,
            seconds,
            size,
            fps,
            mbps,
            software,
        } => record(
            &connection.connect()?,
            &output,
            seconds,
            leap_proto::MirrorOptions {
                size,
                fps,
                bitrate: mbps * 1_000_000,
                control: false,
                software,
            },
        ),
        Command::AudioDump { output, seconds } => {
            let session = connection.connect()?;
            let (channel, ..) = session.open(Request::Audio)?;
            let mut file = File::create(&output)?;
            let start = Instant::now();
            while start.elapsed().as_secs_f64() < seconds {
                match channel.recv_timeout(Duration::from_millis(100)) {
                    Ok(Some(Msg::AudioFormat { rate, channels })) => {
                        eprintln!("leap: {rate} Hz, {channels} channels")
                    }
                    Ok(Some(Msg::Data(data))) => file.write_all(&data)?,
                    Ok(Some(Msg::Error(error))) => bail!("{error}"),
                    Ok(Some(Msg::Close)) | Err(()) => break,
                    _ => {}
                }
            }
            channel.send(Msg::Close);
            Ok(0)
        }
        Command::Clip { action } => clip(&connection.connect()?, action),
        Command::Bootstrap { leapd } => bootstrap(&connection, &leapd),
        Command::Pair => pair::pair(&connection, explicit).map(|_| 0),
        Command::Hotspot {
            action,
            ssid,
            password,
        } => hotspot(&connection.connect()?, action, ssid, password),
        Command::Setup { leapd, no_root } => {
            let paired = pair::pair(&connection, explicit)?;
            connection.host = Some(paired.host);
            setup(&connection, leapd, no_root)
        }
        Command::Tether { mode } => tether::run(&connection.connect()?, mode),
        Command::TetherHost { action, no_persist } => {
            tether::host_main(action, !no_persist).map(|()| 0)
        }
    }
}

fn info(session: &Session) -> Result<i32> {
    let info = &session.info;
    let yes_no = |value: bool| if value { "yes" } else { "no" };
    println!("device     {} ({})", info.model, info.compatible);
    println!("hostname   {}", info.hostname);
    println!("kernel     {}", info.kernel);
    println!("leapd      {} as {} (uid {})", info.leapd, info.user, info.uid);
    match &info.session {
        Some(session) => println!(
            "session    {} on {}/{}",
            session.user, session.runtime_dir, session.wayland_display
        ),
        None => println!("session    none running"),
    }
    println!(
        "encoder    {}",
        info.encoder
            .as_deref()
            .unwrap_or("software (no hardware H.264 encoder found)")
    );
    println!(
        "input      {}",
        if info.input {
            "uinput (mirroring can touch and type)"
        } else {
            "unavailable: /dev/uinput is not writable (run `leap setup`)"
        }
    );
    let _ = yes_no;
    Ok(0)
}

/// Runs a command and relays its stdio; returns its exit code.
pub(crate) fn exec(
    session: &Session,
    argv: Vec<String>,
    pty: Option<Pty>,
    env: Vec<(String, String)>,
    in_session: bool,
) -> Result<i32> {
    let (channel, ..) = session.open(Request::Exec {
        argv,
        pty,
        env,
        in_session,
    })?;
    relay(channel, pty.is_some())
}

fn shell(session: &Session, argv: Vec<String>, pty: bool, in_session: bool) -> Result<i32> {
    let mut env = Vec::new();
    let pty = if pty {
        if let Ok(term) = std::env::var("TERM") {
            env.push(("TERM".into(), term));
        } else {
            env.push(("TERM".into(), "xterm-256color".into()));
        }
        Some(term::size())
    } else {
        None
    };
    for key in ["LANG", "LC_ALL", "COLORTERM"] {
        if let Ok(value) = std::env::var(key) {
            env.push((key.into(), value));
        }
    }
    exec(session, argv, pty, env, in_session)
}

/// Copies stdin to the channel and the channel to stdout/stderr until the
/// remote process exits.
fn relay(channel: Channel, raw: bool) -> Result<i32> {
    let _raw = if raw { Some(term::RawMode::enter()?) } else { None };
    let sender = channel.sender();
    // stdin: a thread that reads until EOF. It cannot be interrupted, which
    // is fine: the process exits once the remote side does.
    std::thread::spawn({
        let sender = sender.clone();
        move || {
            let mut stdin = std::io::stdin().lock();
            let mut buffer = vec![0u8; 16 << 10];
            loop {
                match stdin.read(&mut buffer) {
                    Ok(0) | Err(_) => {
                        sender.send(Msg::Eof);
                        return;
                    }
                    Ok(read) => {
                        if !sender.send(Msg::Data(buffer[..read].to_vec())) {
                            return;
                        }
                    }
                }
            }
        }
    });
    let mut size = if raw {
        crossterm::terminal::size().ok()
    } else {
        None
    };
    let mut stdout = std::io::stdout();
    let mut stderr = std::io::stderr();
    loop {
        let msg = match channel.recv_timeout(Duration::from_millis(250)) {
            Ok(Some(msg)) => msg,
            Ok(None) => {
                // Terminal resizes, polled: SIGWINCH does not exist on Windows.
                if raw
                    && let Ok(now) = crossterm::terminal::size()
                    && now.0 > 0
                    && now.1 > 0
                    && Some(now) != size
                {
                    size = Some(now);
                    sender.send(Msg::Resize {
                        cols: now.0,
                        rows: now.1,
                    });
                }
                continue;
            }
            Err(()) => bail!("the connection to the phone was lost"),
        };
        match msg {
            Msg::Data(data) => {
                stdout.write_all(&data)?;
                stdout.flush()?;
            }
            Msg::Stderr(data) => {
                stderr.write_all(&data)?;
                stderr.flush()?;
            }
            Msg::Exit(status) => return Ok(status.as_code()),
            Msg::Error(error) => bail!("{error}"),
            Msg::Close => bail!("the phone closed the session"),
            _ => {}
        }
    }
}

fn file_mode(meta: &fs::Metadata) -> u32 {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o7777
    }
    #[cfg(not(unix))]
    {
        let _ = meta;
        0o644
    }
}

fn human(bytes: f64) -> String {
    match bytes {
        b if b >= 1e9 => format!("{:.1} GB", b / 1e9),
        b if b >= 1e6 => format!("{:.1} MB", b / 1e6),
        b if b >= 1e3 => format!("{:.1} kB", b / 1e3),
        b => format!("{b} B"),
    }
}

struct Progress {
    label: String,
    total: Option<u64>,
    done: u64,
    start: Instant,
    shown: Instant,
    visible: bool,
}

impl Progress {
    fn new(label: String, total: Option<u64>) -> Self {
        let now = Instant::now();
        Self {
            label,
            total,
            done: 0,
            start: now,
            shown: now,
            visible: std::io::stderr().is_terminal(),
        }
    }

    fn add(&mut self, bytes: usize) {
        self.done += bytes as u64;
        if self.visible && self.shown.elapsed() > Duration::from_millis(200) {
            self.shown = Instant::now();
            let percent = self
                .total
                .map(|total| format!("{:3}% ", self.done * 100 / total.max(1)))
                .unwrap_or_default();
            eprint!("\r{}: {percent}{}   ", self.label, human(self.done as f64));
        }
    }

    fn finish(&self) {
        let seconds = self.start.elapsed().as_secs_f64().max(1e-3);
        let line = format!(
            "{}: {} in {:.1}s ({}/s)",
            self.label,
            human(self.done as f64),
            seconds,
            human(self.done as f64 / seconds)
        );
        if self.visible {
            eprintln!("\r{line}   ");
        } else {
            eprintln!("{line}");
        }
    }
}

fn push(session: &Session, source: &Path, dest: &str) -> Result<()> {
    let mut file =
        File::open(source).with_context(|| format!("cannot read {}", source.display()))?;
    let meta = file.metadata()?;
    if meta.is_dir() {
        bail!("{} is a directory; push its files", source.display());
    }
    let name = source
        .file_name()
        .context("no file name")?
        .to_string_lossy()
        .into_owned();
    let (channel, ..) = session.open(Request::Push {
        path: dest.into(),
        name: name.clone(),
        mode: file_mode(&meta),
        size: meta.len(),
    })?;
    let mut progress = Progress::new(format!("{name} -> {dest}"), Some(meta.len()));
    let mut buffer = vec![0u8; CHUNK];
    loop {
        // Keep a few chunks in flight, no more, so progress means something.
        while channel.mux().backlog() > 8 * CHUNK {
            if channel.mux().is_closed() {
                bail!("the connection to the phone was lost");
            }
            if let Ok(Some(Msg::Error(error))) = channel.try_recv() {
                bail!("{error}");
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        let read = file.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        channel.send(Msg::Data(buffer[..read].to_vec()));
        progress.add(read);
    }
    channel.send(Msg::Eof);
    loop {
        match channel.recv() {
            Some(Msg::Exit(ExitStatus::Code(0))) => break,
            Some(Msg::Error(error)) => bail!("{error}"),
            Some(Msg::Close) | None => bail!("the transfer did not complete"),
            _ => {}
        }
    }
    progress.finish();
    Ok(())
}

fn pull(session: &Session, source: &str, dest: Option<PathBuf>) -> Result<i32> {
    let name = source
        .rsplit('/')
        .find(|part| !part.is_empty())
        .unwrap_or("pulled")
        .to_owned();
    let mut target = dest.unwrap_or_else(|| PathBuf::from(&name));
    if target.is_dir() {
        target = target.join(&name);
    }
    let (channel, size, mode) = session.open(Request::Pull {
        path: source.into(),
    })?;
    let partial = target.with_file_name(format!(
        ".{}.leap-partial",
        target.file_name().unwrap_or_default().to_string_lossy()
    ));
    let mut file =
        File::create(&partial).with_context(|| format!("cannot write {}", partial.display()))?;
    let mut progress = Progress::new(format!("{source} -> {}", target.display()), size);
    let result = (|| -> Result<()> {
        loop {
            match channel.recv() {
                Some(Msg::Data(data)) => {
                    file.write_all(&data)?;
                    progress.add(data.len());
                }
                Some(Msg::Eof) => break,
                Some(Msg::Error(error)) => bail!("{error}"),
                Some(Msg::Close) | None => bail!("the transfer was interrupted"),
                _ => {}
            }
        }
        file.flush()?;
        drop(file);
        #[cfg(unix)]
        if let Some(mode) = mode {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&partial, fs::Permissions::from_mode(mode))?;
        }
        #[cfg(not(unix))]
        let _ = mode;
        fs::rename(&partial, &target)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&partial);
    }
    result?;
    progress.finish();
    Ok(0)
}

fn shot(session: &Session, output: Option<PathBuf>, scale: f32) -> Result<i32> {
    let (channel, ..) = session.open(Request::Screenshot { scale })?;
    let mut png = Vec::new();
    loop {
        match channel.recv() {
            Some(Msg::Data(data)) => png.extend(data),
            Some(Msg::Eof) => break,
            Some(Msg::Error(error)) => bail!("{error}"),
            Some(Msg::Close) | None => bail!("the screenshot was interrupted"),
            _ => {}
        }
    }
    let path = match output {
        Some(path) if path.as_os_str() == "-" => {
            std::io::stdout().write_all(&png)?;
            return Ok(0);
        }
        Some(path) => path,
        None => {
            let stamp = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |time| time.as_secs());
            let host = session.info.hostname.replace(['/', '\\'], "_");
            PathBuf::from(format!("{host}-{stamp}.png"))
        }
    };
    fs::write(&path, &png).with_context(|| format!("cannot write {}", path.display()))?;
    println!("{}", path.display());
    Ok(0)
}

fn reboot(session: &Session, target: RebootTarget) -> Result<i32> {
    let (channel, ..) = session.open(Request::Reboot(target))?;
    // Success usually shows as the connection dropping.
    loop {
        match channel.recv_timeout(Duration::from_secs(20)) {
            Ok(Some(Msg::Error(error))) => bail!("{error}"),
            Ok(Some(Msg::Exit(_) | Msg::Close)) | Err(()) => break,
            Ok(Some(_)) => {}
            Ok(None) => bail!("the phone did not restart within 20 s"),
        }
    }
    eprintln!("leap: restarting ({target:?})");
    Ok(0)
}

fn install(session: &Session, packages: &[PathBuf]) -> Result<i32> {
    let stage = "/tmp/leap-install";
    let status = exec(
        session,
        vec!["mkdir".into(), "-p".into(), stage.into()],
        None,
        Vec::new(),
        false,
    )?;
    if status != 0 {
        bail!("could not create {stage} on the phone");
    }
    let mut remote = Vec::new();
    for package in packages {
        push(session, package, &format!("{stage}/"))?;
        let name = package.file_name().context("no file name")?.to_string_lossy();
        remote.push(format!("{stage}/{name}"));
    }
    // As root directly; otherwise through sudo, on a terminal so it can ask
    // for a password.
    let mut argv: Vec<String> = vec![
        "/bin/sh".into(),
        "-c".into(),
        "if [ \"$(id -u)\" = 0 ]; then pacman -U --noconfirm \"$@\"; else sudo pacman -U --noconfirm \"$@\"; fi; status=$?; rm -f \"$@\"; exit $status".into(),
        "leap-install".into(),
    ];
    argv.extend(remote);
    let tty = std::io::stdin().is_terminal();
    let pty = tty.then(term::size);
    exec(session, argv, pty, Vec::new(), false)
}

fn mirror(args: Vec<OsString>) -> Result<i32> {
    let name = if cfg!(windows) {
        "leap-viewer.exe"
    } else {
        "leap-viewer"
    };
    // LEAP_VIEWER: ChromeOS's wrapper picks the Wayland-only build.
    let chosen = std::env::var_os("LEAP_VIEWER")
        .filter(|path| !path.is_empty())
        .map(PathBuf::from);
    let beside = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(|dir| dir.join(name)))
        .filter(|path| path.exists());
    let program = chosen.or(beside).unwrap_or_else(|| PathBuf::from(name));
    let status = std::process::Command::new(&program)
        .args(args)
        .status()
        .with_context(|| format!("could not run {}; is leap-viewer installed?", program.display()))?;
    Ok(status.code().unwrap_or(1))
}

fn record(
    session: &Session,
    output: &Path,
    seconds: Option<f64>,
    options: leap_proto::MirrorOptions,
) -> Result<i32> {
    use leap_proto::Video;
    let (channel, ..) = session.open(Request::Mirror(options))?;
    let mut file = std::io::BufWriter::new(
        File::create(output).with_context(|| format!("cannot write {}", output.display()))?,
    );
    let start = Instant::now();
    let limit = seconds.map(Duration::from_secs_f64);
    let (mut frames, mut bytes, mut keys) = (0u64, 0u64, 0u64);
    let mut started = false;
    loop {
        if limit.is_some_and(|limit| start.elapsed() >= limit) {
            break;
        }
        match channel.recv_timeout(Duration::from_millis(100)) {
            Ok(Some(Msg::Video(Video::Config {
                width,
                height,
                encoder,
                ..
            }))) => {
                eprintln!("leap: recording {width}x{height} from {encoder}");
                // A new stream starts with its own SPS/PPS; a raw H.264 file
                // can carry several (players follow the size change).
                started = true;
            }
            Ok(Some(Msg::Video(Video::Frame { key, data, .. }))) => {
                if !started {
                    continue;
                }
                frames += 1;
                keys += u64::from(key);
                bytes += data.len() as u64;
                file.write_all(&data)?;
            }
            Ok(Some(Msg::Video(Video::ScreenOff))) => eprintln!("leap: the screen is off"),
            Ok(Some(Msg::Error(error))) => bail!("{error}"),
            Ok(Some(Msg::Close)) | Err(()) => break,
            Ok(_) => {}
        }
    }
    channel.send(Msg::Close);
    file.flush()?;
    eprintln!(
        "leap: {frames} frames ({keys} key), {} in {:.1}s -> {}",
        human(bytes as f64),
        start.elapsed().as_secs_f64(),
        output.display()
    );
    Ok(0)
}

fn clip(session: &Session, action: ClipAction) -> Result<i32> {
    let (channel, ..) = session.open(Request::Clipboard)?;
    match action {
        ClipAction::Get => {
            // leapd sends the current clipboard first.
            match channel.recv_timeout(Duration::from_secs(5)) {
                Ok(Some(Msg::Clipboard(text))) => {
                    print!("{text}");
                    if std::io::stdout().is_terminal() && !text.ends_with('\n') {
                        println!();
                    }
                    Ok(0)
                }
                Ok(Some(Msg::Error(error))) => bail!("{error}"),
                Ok(Some(other)) => bail!("unexpected answer: {other:?}"),
                Ok(None) => bail!("the phone did not send its clipboard"),
                Err(()) => bail!("the connection to the phone was lost"),
            }
        }
        ClipAction::Set { text } => {
            let text = match text {
                Some(text) => text,
                None => {
                    let mut text = String::new();
                    std::io::stdin().read_to_string(&mut text)?;
                    text
                }
            };
            channel.send(Msg::Clipboard(text));
            channel.send(Msg::Eof);
            // leapd answers Exit once it owns the selection.
            loop {
                match channel.recv_timeout(Duration::from_secs(5)) {
                    Ok(Some(Msg::Exit(_))) => return Ok(0),
                    Ok(Some(Msg::Error(error))) => bail!("{error}"),
                    Ok(Some(_)) => {}
                    Ok(None) => bail!("the phone did not take the clipboard"),
                    Err(()) => bail!("the connection to the phone was lost"),
                }
            }
        }
    }
}

fn hotspot(
    session: &Session,
    action: HotspotAction,
    ssid: Option<String>,
    password: Option<String>,
) -> Result<i32> {
    let mut args = vec!["hotspot".to_string()];
    match action {
        HotspotAction::Status => args.push("status".into()),
        HotspotAction::Off => args.push("off".into()),
        HotspotAction::On => {
            let ssid = ssid.unwrap_or_else(|| format!("leap-{}", pair::random(4)));
            let password = password.unwrap_or_else(|| pair::random(10));
            if password.len() < 8 || password.len() > 63 {
                bail!("a Wi-Fi password has 8 to 63 characters");
            }
            if ssid.is_empty() || ssid.len() > 32 {
                bail!("a Wi-Fi name has 1 to 32 bytes");
            }
            args.extend(["on".into(), ssid, password]);
        }
    }
    let root = action != HotspotAction::Status;
    let code = tether::leapd(session, &args, root)?;
    if code == 0 && action == HotspotAction::On {
        eprintln!(
            "leap: once this computer is on that network, `leap pair` finds the phone (it's the gateway there)."
        );
    }
    Ok(code)
}

/// The phone's leapd as shipped next to leap: in the same directory, one
/// up (the binaries branch), or in share/leap or lib/leap beside bin.
fn bundled_leapd() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?.canonicalize().ok()?;
    let dir = exe.parent()?;
    let mut candidates = vec![
        dir.join("leapd-aarch64"),
        // The binaries branch: linux-x86_64/leap next to ../leapd-aarch64.
        dir.join("../leapd-aarch64"),
        dir.join("../share/leap/leapd-aarch64"),
        dir.join("../lib/leap/leapd-aarch64"),
    ];
    if cfg!(all(target_os = "linux", target_arch = "aarch64")) {
        candidates.push(dir.join("leapd"));
    }
    candidates.into_iter().find(|path| path.is_file())
}

fn setup(connection: &Connection, leapd: Option<PathBuf>, no_root: bool) -> Result<i32> {
    let leapd = match leapd.or_else(bundled_leapd) {
        Some(path) => path,
        None => bail!(
            "no leapd-aarch64 next to leap; pass --leapd PATH (install.sh puts one there)"
        ),
    };
    eprintln!("leap: copying {} to the phone", leapd.display());
    if bootstrap_quiet(connection, &leapd)? != 0 {
        return Ok(1);
    }
    if no_root {
        eprintln!("leap: skipped the sudo part; mirroring stays view-only unless /dev/uinput is yours");
        return Ok(0);
    }
    eprintln!("leap: giving the input group /dev/uinput on the phone (sudo may ask for your phone password)");
    let session = connection.connect()?;
    let script = "l=\"$HOME/.local/bin/leapd\"; \
        if [ \"$(id -u)\" = 0 ]; then exec \"$l\" setup; else exec sudo \"$l\" setup; fi";
    let pty = std::io::stdin().is_terminal().then(term::size);
    let code = exec(
        &session,
        vec!["/bin/sh".into(), "-c".into(), script.into()],
        pty,
        Vec::new(),
        false,
    )?;
    if code != 0 {
        bail!("the sudo part failed; run `leap setup` again, or `leap setup --no-root` for view-only mirroring");
    }
    drop(session);
    let session = connection.connect()?;
    if session.info.input {
        eprintln!("leap: all set. Try `leap mirror`, `leap shell` or `leap tether on`.");
    } else {
        eprintln!(
            "leap: leapd is in, but {} can't write /dev/uinput yet: is it in the input group? (`id` on the phone)",
            session.info.user
        );
    }
    Ok(0)
}

/// Copies leapd with plain ssh, before leapd exists on the phone.
fn bootstrap(connection: &Connection, leapd: &Path) -> Result<i32> {
    let code = bootstrap_quiet(connection, leapd)?;
    eprintln!("leap: leapd is in ~/.local/bin on the phone. Mirroring input needs /dev/uinput access: run `leap setup --leapd {}`, install the leapd package, or connect as root.", leapd.display());
    Ok(code)
}

fn bootstrap_quiet(connection: &Connection, leapd: &Path) -> Result<i32> {
    let Target::Ssh(ssh) = connection.target() else {
        bail!("bootstrap needs SSH");
    };
    let binary = File::open(leapd).with_context(|| format!("cannot read {}", leapd.display()))?;
    let script = "set -e; arch=$(uname -m); \
        mkdir -p \"$HOME/.local/bin\"; \
        cat > \"$HOME/.local/bin/.leapd.new\"; \
        chmod 755 \"$HOME/.local/bin/.leapd.new\"; \
        if ! \"$HOME/.local/bin/.leapd.new\" version >/dev/null 2>&1; then \
          rm -f \"$HOME/.local/bin/.leapd.new\"; \
          echo \"this leapd does not run on the phone ($arch)\" >&2; exit 1; fi; \
        mv \"$HOME/.local/bin/.leapd.new\" \"$HOME/.local/bin/leapd\"; \
        \"$HOME/.local/bin/leapd\" version";
    let status = ssh
        .command(script)
        .stdin(binary)
        .status()
        .context("could not run ssh")?;
    if !status.success() {
        bail!("copying leapd failed");
    }
    Ok(0)
}
