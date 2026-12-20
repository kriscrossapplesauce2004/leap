//! Running commands and shells, with or without a terminal.

use std::fs::File;
use std::io::{Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::thread;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use leap_proto::mux::{Channel, ChannelReceiver, ChannelSender};
use leap_proto::{CHUNK, ExitStatus, Msg, Pty};

use crate::session;

pub fn run(
    channel: Channel,
    argv: Vec<String>,
    pty: Option<Pty>,
    env: Vec<(String, String)>,
    in_session: bool,
) -> Result<()> {
    let user = session::current_user();
    let mut command = if argv.is_empty() {
        // The login shell, like ssh: "-zsh" as argv[0] makes it a login one.
        let mut command = Command::new(&user.shell);
        let name = user
            .shell
            .file_name()
            .map_or("sh".into(), |name| name.to_string_lossy().into_owned());
        command.arg0(format!("-{name}"));
        command
    } else {
        let mut command = Command::new(&argv[0]);
        command.args(&argv[1..]);
        command
    };
    command.current_dir(&user.home);
    for (key, value) in env {
        command.env(key, value);
    }
    if in_session {
        let session = session::find().context("no graphical session is running")?;
        session::enter(&mut command, &session);
    }

    match pty {
        Some(size) => run_pty(channel, command, size),
        None => run_pipes(channel, command),
    }
}

fn open_pty(size: Pty) -> Result<(OwnedFd, OwnedFd)> {
    let (mut master, mut slave) = (-1, -1);
    let winsize = libc::winsize {
        ws_row: size.rows,
        ws_col: size.cols,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    // SAFETY: openpty writes two new descriptors.
    let result = unsafe {
        libc::openpty(
            &mut master,
            &mut slave,
            std::ptr::null_mut(),
            std::ptr::null(),
            &winsize,
        )
    };
    if result != 0 {
        bail!("openpty: {}", std::io::Error::last_os_error());
    }
    // SAFETY: both are fresh descriptors this function owns.
    unsafe {
        libc::fcntl(master, libc::F_SETFD, libc::FD_CLOEXEC);
        Ok((OwnedFd::from_raw_fd(master), OwnedFd::from_raw_fd(slave)))
    }
}

fn run_pty(channel: Channel, mut command: Command, size: Pty) -> Result<()> {
    let (master, slave) = open_pty(size)?;
    command
        .stdin(Stdio::from(slave.try_clone()?))
        .stdout(Stdio::from(slave.try_clone()?))
        .stderr(Stdio::from(slave));
    if std::env::var_os("TERM").is_none() {
        command.env("TERM", "xterm-256color");
    }
    // SAFETY: setsid and TIOCSCTTY are async-signal-safe.
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() < 0 || libc::ioctl(0, libc::TIOCSCTTY, 0) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut child = command.spawn().context("could not start the shell")?;
    // The Command still holds slave copies; drop it so EOF/EIO can arrive.
    drop(command);
    channel.send(Msg::Accepted {
        size: None,
        mode: None,
    });

    let master = File::from(master);
    let output = pump_output(master.try_clone()?, channel.sender(), false);
    let pid = child.id() as libc::pid_t;
    let exited = Arc::new(AtomicBool::new(false));
    let running = exited.clone();
    let channel = {
        let master_fd = master.as_raw_fd();
        let mut writer = master;
        forward_input(channel, move |msg| match msg {
            Input::Data(data) => writer.write_all(&data).is_ok(),
            // ^D, which a shell at its prompt takes as end of input.
            Input::Eof => writer.write_all(&[4]).is_ok(),
            Input::Resize(cols, rows) => {
                let size = libc::winsize {
                    ws_row: rows,
                    ws_col: cols,
                    ws_xpixel: 0,
                    ws_ypixel: 0,
                };
                // SAFETY: TIOCSWINSZ reads one winsize.
                unsafe { libc::ioctl(master_fd, libc::TIOCSWINSZ, &size) };
                true
            }
            Input::Gone => {
                if !running.load(Ordering::Relaxed) {
                    // SAFETY: signalling the child this channel started.
                    unsafe { libc::kill(pid, libc::SIGHUP) };
                }
                false
            }
        })
    };
    let status = child.wait()?;
    exited.store(true, Ordering::Relaxed);
    // Background jobs may keep the terminal open; give output a moment.
    let _ = output.recv_timeout(Duration::from_millis(500));
    channel.send(Msg::Exit(convert(status)));
    Ok(())
}

fn run_pipes(channel: Channel, mut command: Command) -> Result<()> {
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    // Its own process group, so closing the channel can end the whole job.
    command.process_group(0);
    let mut child = command
        .spawn()
        .with_context(|| format!("could not run {:?}", command.get_program()))?;
    channel.send(Msg::Accepted {
        size: None,
        mode: None,
    });
    let stdout = pump_output(child.stdout.take().expect("stdout"), channel.sender(), false);
    let stderr = pump_output(child.stderr.take().expect("stderr"), channel.sender(), true);
    let pid = child.id() as libc::pid_t;
    let exited = Arc::new(AtomicBool::new(false));
    let running = exited.clone();
    let mut stdin = child.stdin.take();
    let channel = forward_input(channel, move |msg| match msg {
        Input::Data(data) => match stdin.as_mut() {
            Some(pipe) => {
                // A process that stopped reading is not an error of ours.
                if pipe.write_all(&data).is_err() {
                    stdin = None;
                }
                true
            }
            None => true,
        },
        Input::Eof => {
            stdin = None;
            true
        }
        Input::Resize(..) => true,
        Input::Gone => {
            if !running.load(Ordering::Relaxed) {
                // SAFETY: signalling the process group this channel started.
                unsafe { libc::kill(-pid, libc::SIGTERM) };
            }
            false
        }
    });
    let status = child.wait()?;
    exited.store(true, Ordering::Relaxed);
    let _ = stdout.recv_timeout(Duration::from_secs(2));
    let _ = stderr.recv_timeout(Duration::from_secs(2));
    channel.send(Msg::Exit(convert(status)));
    Ok(())
}

fn convert(status: std::process::ExitStatus) -> ExitStatus {
    match (status.code(), status.signal()) {
        (Some(code), _) => ExitStatus::Code(code),
        (None, Some(signal)) => ExitStatus::Signal(signal),
        (None, None) => ExitStatus::Code(255),
    }
}

/// Copies `source` to the channel until it ends; the receiver yields once
/// everything has been sent.
pub fn pump_output(
    mut source: impl Read + Send + 'static,
    sender: ChannelSender,
    stderr: bool,
) -> mpsc::Receiver<()> {
    let (done, finished) = mpsc::channel();
    thread::spawn(move || {
        let mut buffer = vec![0u8; CHUNK];
        loop {
            match source.read(&mut buffer) {
                Ok(0) => break,
                Ok(read) => {
                    let data = buffer[..read].to_vec();
                    let msg = if stderr {
                        Msg::Stderr(data)
                    } else {
                        Msg::Data(data)
                    };
                    if !sender.send(msg) {
                        break;
                    }
                }
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
                // EIO: the terminal's last holder closed it.
                Err(_) => break,
            }
        }
        let _ = done.send(());
    });
    finished
}

pub enum Input {
    Data(Vec<u8>),
    Eof,
    Resize(u16, u16),
    /// The client closed the channel or went away.
    Gone,
}

/// Feeds the channel's incoming messages to `handle` on its own thread until
/// it returns false or the channel ends, which delivers `Gone`. Returns the
/// channel's sending half.
fn forward_input(
    channel: Channel,
    mut handle: impl FnMut(Input) -> bool + Send + 'static,
) -> ChannelSender {
    let (sender, receiver): (ChannelSender, ChannelReceiver) = channel.split();
    thread::spawn(move || {
        loop {
            let keep = match receiver.recv() {
                Some(Msg::Data(data)) => handle(Input::Data(data)),
                Some(Msg::Eof) => handle(Input::Eof),
                Some(Msg::Resize { cols, rows }) => handle(Input::Resize(cols, rows)),
                Some(Msg::Close) | None => {
                    handle(Input::Gone);
                    false
                }
                Some(_) => true,
            };
            if !keep {
                break;
            }
        }
    });
    sender
}
