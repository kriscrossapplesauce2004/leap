//! Host side of leap: starts `leapd serve` on the phone through the system's
//! `ssh` client and multiplexes requests over that one session.
//!
//! The OpenSSH client ships with Linux distributions and with Windows 10 and
//! later, so leap needs no SSH implementation of its own and uses whatever
//! keys, agent and `~/.ssh/config` the user already has.

use std::ffi::OsString;
use std::process::{Child, Command, Stdio};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use leap_proto::mux::{Channel, Mux, Unrouted};
use leap_proto::{DeviceInfo, Msg, Request, VERSION, read_banner};

/// Every Denial phone's address on its USB cable.
pub const DEFAULT_HOST: &str = "10.77.71.2";

/// Where and how to reach leapd.
#[derive(Debug, Clone)]
pub enum Target {
    Ssh(SshTarget),
    /// Runs this command locally and speaks to its stdio. For tests, and for
    /// running leap on the phone itself.
    Local(Vec<OsString>),
}

#[derive(Debug, Clone)]
pub struct SshTarget {
    /// `host`, `user@host`, or an alias from ~/.ssh/config.
    pub host: String,
    pub port: Option<u16>,
    pub ssh: OsString,
    pub ssh_args: Vec<OsString>,
    /// The remote command. The default finds leapd on PATH or in
    /// ~/.local/bin, where `leap setup` puts it.
    pub remote_command: String,
}

pub const DEFAULT_REMOTE_COMMAND: &str =
    "PATH=\"$PATH:$HOME/.local/bin:/usr/local/bin\" exec leapd serve";

impl SshTarget {
    pub fn new(host: impl Into<String>) -> Self {
        Self {
            host: host.into(),
            port: None,
            ssh: "ssh".into(),
            ssh_args: Vec::new(),
            remote_command: DEFAULT_REMOTE_COMMAND.into(),
        }
    }

    /// An `ssh` command for this target running `remote`, a POSIX sh script
    /// whatever the account's login shell is.
    pub fn command(&self, remote: &str) -> Command {
        let mut ssh = Command::new(&self.ssh);
        // No terminal: the stream is binary. BatchMode fails fast instead of
        // prompting on a pipe; keepalives notice a pulled cable.
        ssh.args(["-T", "-o", "BatchMode=yes", "-o", "ConnectTimeout=6"])
            .args(["-o", "ServerAliveInterval=5", "-o", "ServerAliveCountMax=3"])
            // H.264 and PNG do not compress; skip the CPU cost.
            .args(["-o", "Compression=no"]);
        if let Some(port) = self.port {
            ssh.arg("-p").arg(port.to_string());
        }
        ssh.args(&self.ssh_args)
            .arg("--")
            .arg(&self.host)
            .arg(in_sh(remote));
        ssh
    }
}

/// `script` as a remote command line that runs it with /bin/sh under any
/// login shell. sshd hands the command to the account's shell, and fish
/// (Denial's default) reads sh differently: `set -e` erases a variable, and
/// "$PATH" joins a list with spaces. Fish also treats a backslash before a
/// backslash or quote as an escape inside single quotes, so both go outside
/// the quotes, where sh and fish read `\\` and `\'` the same way.
pub fn in_sh(script: &str) -> String {
    let mut line = String::from("exec /bin/sh -c '");
    for c in script.chars() {
        match c {
            '\'' => line.push_str(r"'\''"),
            '\\' => line.push_str(r"'\\'"),
            c => line.push(c),
        }
    }
    line.push('\'');
    line
}

/// A connected leapd.
pub struct Session {
    mux: Option<Mux>,
    // Mutex only so a Session can be shared between threads.
    _unrouted: std::sync::Mutex<Unrouted>,
    pub info: DeviceInfo,
    child: Child,
}

impl Session {
    pub fn connect(target: &Target) -> Result<Session> {
        let mut command = match target {
            Target::Ssh(ssh) => ssh.command(&ssh.remote_command),
            Target::Local(argv) => {
                let (program, args) = argv.split_first().context("empty local command")?;
                let mut command = Command::new(program);
                command.args(args);
                command
            }
        };
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit());
        let mut child = command.spawn().with_context(|| match target {
            Target::Ssh(ssh) => format!("could not run {:?}; is OpenSSH installed?", ssh.ssh),
            Target::Local(argv) => format!("could not run {argv:?}"),
        })?;
        let stdin = child.stdin.take().context("no stdin")?;
        let mut stdout = child.stdout.take().context("no stdout")?;

        if let Err(error) = read_banner(&mut stdout) {
            let status = child.wait().ok();
            return Err(match (target, status.and_then(|status| status.code())) {
                (Target::Ssh(ssh), Some(255)) => anyhow!(
                    "ssh could not connect to {}. Is the phone plugged in (USB: {DEFAULT_HOST}) or on Wi-Fi, and is your key on it? `leap pair` sorts out both.",
                    ssh.host
                ),
                (Target::Ssh(_), Some(127)) => anyhow!(
                    "leapd is not installed on the phone; run `leap setup` (or install the leapd package)"
                ),
                _ => anyhow!(error).context("leapd did not start"),
            });
        }

        let (mux, unrouted) = Mux::start(stdout, stdin, 1);
        let control = mux.accept_channel(0);
        mux.send(
            0,
            Msg::Hello {
                version: VERSION,
                client: format!("leap {}", env!("CARGO_PKG_VERSION")),
            },
        );
        let info = match control.recv_timeout(Duration::from_secs(10)) {
            Ok(Some(Msg::Welcome { version, info })) => {
                if version != VERSION {
                    bail!("leapd speaks protocol {version}, this leap speaks {VERSION}; update one of them");
                }
                info
            }
            Ok(Some(Msg::Error(error))) => bail!("leapd refused: {error}"),
            Ok(Some(other)) => bail!("unexpected greeting from leapd: {other:?}"),
            Ok(None) => bail!("leapd did not answer"),
            Err(()) => bail!("the connection closed during the handshake"),
        };
        Ok(Session {
            mux: Some(mux),
            _unrouted: std::sync::Mutex::new(unrouted),
            info,
            child,
        })
    }

    /// Opens a channel for `request` and waits for leapd to accept it.
    pub fn open(&self, request: Request) -> Result<(Channel, Option<u64>, Option<u32>)> {
        let channel = self.mux().open_channel();
        channel.send(Msg::Open(request));
        match channel.recv() {
            Some(Msg::Accepted { size, mode }) => Ok((channel, size, mode)),
            Some(Msg::Error(error)) => Err(anyhow!(error)),
            Some(other) => Err(anyhow!("unexpected answer from leapd: {other:?}")),
            None => Err(anyhow!("the connection to the phone closed")),
        }
    }

    pub fn mux(&self) -> &Mux {
        self.mux.as_ref().expect("session is open")
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        // Closing our end of the pipe ends leapd (once every channel is
        // gone too); give ssh a moment to go.
        self.mux.take();
        for _ in 0..20 {
            if let Ok(Some(_)) = self.child.try_wait() {
                return;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[cfg(test)]
mod quoting_tests {
    use super::in_sh;

    #[test]
    fn wraps_scripts_for_any_shell() {
        assert_eq!(in_sh("true"), "exec /bin/sh -c 'true'");
        assert_eq!(in_sh("echo 'a'"), r"exec /bin/sh -c 'echo '\''a'\'''");
        assert_eq!(in_sh(r"printf '%s\n'"), r"exec /bin/sh -c 'printf '\''%s'\\'n'\'''");
    }
}
