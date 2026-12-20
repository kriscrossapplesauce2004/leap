//! Device facts, screenshots and power.

use std::process::{Command, Stdio};

use anyhow::{Context, Result, bail};
use leap_proto::mux::Channel;
use leap_proto::{DeviceInfo, ExitStatus, Msg, RebootTarget};

use crate::{exec, mirror, session};

fn read_trimmed(path: &str) -> String {
    std::fs::read(path)
        .map(|bytes| {
            String::from_utf8_lossy(&bytes)
                .trim_matches(|c: char| c == '\0' || c.is_whitespace())
                .to_owned()
        })
        .unwrap_or_default()
}

pub fn device_info() -> DeviceInfo {
    let user = session::current_user();
    let compatible = read_trimmed("/proc/device-tree/compatible")
        .split('\0')
        .next()
        .unwrap_or_default()
        .to_owned();
    DeviceInfo {
        leapd: env!("CARGO_PKG_VERSION").into(),
        hostname: read_trimmed("/proc/sys/kernel/hostname"),
        model: read_trimmed("/proc/device-tree/model"),
        compatible,
        kernel: read_trimmed("/proc/sys/kernel/osrelease"),
        user: user.name,
        uid: user.uid,
        session: session::find(),
        encoder: mirror::hardware_encoder().map(|path| path.display().to_string()),
        // SAFETY: access only reads the path.
        input: crate::uinput::log_path().is_some()
            || unsafe { libc::access(c"/dev/uinput".as_ptr(), libc::W_OK) } == 0,
    }
}

/// A PNG of every output, by grim in the session (Denial supports both
/// capture protocols grim knows).
pub fn screenshot(channel: Channel, scale: f32) -> Result<()> {
    let session = session::find().context("no graphical session is running")?;
    let mut grim = Command::new("grim");
    grim.arg("-s").arg(format!("{}", scale.clamp(0.05, 4.0))).arg("-");
    session::enter(&mut grim, &session);
    let mut child = grim
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("could not run grim; install it on the phone (pacman -S grim)")?;
    channel.send(Msg::Accepted {
        size: None,
        mode: None,
    });
    let done = exec::pump_output(child.stdout.take().expect("stdout"), channel.sender(), false);
    let mut errors = String::new();
    std::io::Read::read_to_string(&mut child.stderr.take().expect("stderr"), &mut errors)?;
    let status = child.wait()?;
    let _ = done.recv();
    if !status.success() {
        bail!("grim failed: {}", errors.trim());
    }
    channel.send(Msg::Eof);
    Ok(())
}

pub fn reboot(channel: Channel, target: RebootTarget) -> Result<()> {
    if target == RebootTarget::Rescue {
        // Phonewave's init stops in its rescue (SSH and fastboot over USB)
        // once when the installed root holds this file.
        privileged(&["touch", "/etc/phone-rescue"])
            .context("could not ask for the rescue")?;
        let _ = privileged(&["sync"]);
    }
    let argv: &[&str] = match target {
        RebootTarget::System | RebootTarget::Rescue => &["systemctl", "reboot"],
        RebootTarget::Bootloader => &["systemctl", "reboot", "--reboot-argument=bootloader"],
        RebootTarget::PowerOff => &["systemctl", "poweroff"],
    };
    channel.send(Msg::Accepted {
        size: None,
        mode: None,
    });
    privileged(argv)?;
    // Usually the connection drops before this goes out.
    channel.send(Msg::Exit(ExitStatus::Code(0)));
    Ok(())
}

/// Runs `argv` directly, and if that fails as a non-root user, through
/// `sudo -n` (which never prompts).
fn privileged(argv: &[&str]) -> Result<()> {
    let run = |argv: &[&str]| -> Result<(bool, String)> {
        let output = Command::new(argv[0])
            .args(&argv[1..])
            .stdin(Stdio::null())
            .output()
            .with_context(|| format!("could not run {}", argv[0]))?;
        Ok((
            output.status.success(),
            String::from_utf8_lossy(&output.stderr).trim().to_owned(),
        ))
    };
    let (ok, error) = run(argv)?;
    if ok {
        return Ok(());
    }
    // SAFETY: getuid cannot fail.
    if unsafe { libc::getuid() } != 0 {
        let mut sudo = vec!["sudo", "-n"];
        sudo.extend_from_slice(argv);
        if let Ok((true, _)) = run(&sudo) {
            return Ok(());
        }
    }
    bail!("{} failed: {error}", argv.join(" "))
}
