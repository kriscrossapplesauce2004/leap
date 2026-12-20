//! leapd: the phone side of leap.
//!
//! `leapd serve` speaks the leap protocol on stdin/stdout and is normally
//! started by the host's `leap` through SSH, as the user SSH logged in as.
//! Each request gets its own channel and thread; the daemon ends when the
//! stream does.

mod audio;
mod clipboard;
mod exec;
mod files;
mod hotspot;
mod mirror;
mod session;
mod setup;
mod system;
mod tether;
mod uinput;

use std::io::Write;
use std::thread;

use leap_proto::mux::{Channel, Mux};
use leap_proto::{BANNER, Msg, Request, VERSION};

fn main() {
    let mut args = std::env::args().skip(1);
    match args.next().as_deref() {
        Some("serve") => serve(),
        Some("info") => println!("{:#?}", system::device_info()),
        Some("hold-clipboard") => {
            if let Err(error) = clipboard::hold() {
                eprintln!("leapd: {error:#}");
                std::process::exit(1);
            }
        }
        Some("tether") => {
            if let Err(error) = tether::main(args.next().as_deref()) {
                eprintln!("leapd: {error:#}");
                std::process::exit(1);
            }
        }
        Some("hotspot") => {
            let rest: Vec<String> = args.collect();
            if let Err(error) = hotspot::main(&rest) {
                eprintln!("leapd: {error:#}");
                std::process::exit(1);
            }
        }
        Some("setup") => {
            if let Err(error) = setup::main() {
                eprintln!("leapd: {error:#}");
                std::process::exit(1);
            }
        }
        Some("version" | "--version" | "-V") => println!("leapd {}", env!("CARGO_PKG_VERSION")),
        _ => {
            eprintln!(
                "usage: leapd serve | info | tether MODE | hotspot on|off|status | setup | version\n\n\
                 leapd is started by `leap` on your computer over SSH; you do not run it yourself."
            );
            std::process::exit(2);
        }
    }
}

fn serve() {
    // A child we spawn must not inherit a SIGPIPE-ignoring disposition
    // surprise, but leapd itself wants EPIPE errors, not death, when the
    // client goes away mid-write.
    // SAFETY: setting a signal disposition.
    unsafe { libc::signal(libc::SIGPIPE, libc::SIG_IGN) };

    let mut stdout = std::io::stdout();
    if writeln!(stdout, "{BANNER}").and_then(|()| stdout.flush()).is_err() {
        return;
    }
    // From here on stdout belongs to the mux; take the raw descriptors so
    // nothing else writes into the binary stream.
    let (input, output) = session::take_stdio();
    let (mux, unrouted) = Mux::start(input, output, 1);

    while let Ok((channel, msg)) = unrouted.recv() {
        match (channel, msg) {
            (0, Msg::Hello { version, client }) => {
                log(&format!("{client} connected (protocol {version})"));
                mux.send(
                    0,
                    Msg::Welcome {
                        version: VERSION,
                        info: system::device_info(),
                    },
                );
            }
            (id, Msg::Open(request)) => {
                let channel = mux.accept_channel(id);
                thread::Builder::new()
                    .name(format!("leapd-ch{id}"))
                    .spawn(move || handle(channel, request))
                    .expect("spawn channel thread");
            }
            // Leftovers of a channel that already ended.
            (_, Msg::Close) => {}
            (id, other) => log(&format!("ignored {other:?} on channel {id}")),
        }
    }
}

fn handle(channel: Channel, request: Request) {
    let sender = channel.sender();
    let result = match request {
        Request::Exec {
            argv,
            pty,
            env,
            in_session,
        } => exec::run(channel, argv, pty, env, in_session),
        Request::Push {
            path,
            name,
            mode,
            size,
        } => files::push(channel, &path, &name, mode, size),
        Request::Pull { path } => files::pull(channel, &path),
        Request::Screenshot { scale } => system::screenshot(channel, scale),
        Request::Reboot(target) => system::reboot(channel, target),
        Request::Mirror(options) => mirror::run(channel, options),
        Request::Audio => audio::run(channel),
        Request::Clipboard => clipboard::run(channel),
    };
    if let Err(error) = result {
        sender.send(Msg::Error(format!("{error:#}")));
    }
    sender.send(Msg::Close);
}

/// Diagnostics go to stderr, which SSH relays to the client's terminal only
/// when it asked for verbose output; keep them short.
pub fn log(message: &str) {
    if std::env::var_os("LEAPD_DEBUG").is_some() {
        eprintln!("leapd: {message}");
    }
}
