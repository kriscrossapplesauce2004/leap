//! `leap tether`: sharing a connection over the USB cable.
//!
//! The phone's half is `leapd tether` (run through sudo on the phone). For
//! `reverse` the computer has to share its connection too: IP forwarding and
//! a masquerade rule for the phone's /30, kept across reboots with a small
//! systemd unit. That half is `leap tether-host`, run through sudo here.

use std::fs;
use std::io::IsTerminal;
use std::path::Path;
use std::process::{Command, Stdio};

use anyhow::{Context, Result, bail};
use clap::ValueEnum;
use leap_client::Session;

use crate::term;

/// The phone's USB subnet (phone .2, computer .1).
const SUBNET: &str = "10.77.71.0/30";
const UNIT: &str = "/etc/systemd/system/leap-tether.service";
const SYSCTL: &str = "/etc/sysctl.d/90-leap-tether.conf";
const COMMENT: &str = "leap-tether";

#[derive(Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum Mode {
    /// The phone shares its Wi-Fi or mobile data with this computer.
    On,
    /// This computer shares its connection with the phone.
    Reverse,
    /// Neither.
    Off,
    /// Show what is shared.
    Status,
}

#[derive(Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum HostAction {
    Enable,
    Disable,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Host {
    Linux,
    /// ChromeOS's own shell: Chrome manages its network and firewall.
    ChromeOs,
    /// The Linux container on ChromeOS: it rides ChromeOS's network.
    Crostini,
    Other,
}

pub(crate) fn host() -> Host {
    if !cfg!(target_os = "linux") {
        return Host::Other;
    }
    if Path::new("/dev/.cros_milestone").exists() || Path::new("/opt/google/cros-containers").exists()
    {
        return Host::Crostini;
    }
    if fs::read_to_string("/etc/lsb-release").is_ok_and(|text| text.contains("CHROMEOS_RELEASE")) {
        return Host::ChromeOs;
    }
    Host::Linux
}

pub fn run(session: &Session, mode: Mode) -> Result<i32> {
    let host = host();
    if mode == Mode::Status {
        let code = phone(session, "status", false)?;
        host_status(host);
        return Ok(code);
    }
    if mode == Mode::Reverse && host != Host::Linux {
        bail!(match host {
            Host::Crostini | Host::ChromeOs => {
                "reverse tethering needs a Linux computer: ChromeOS owns its network and firewall, \
                 and Crostini sits behind them. `leap tether on` (the phone sharing with ChromeOS) works."
            }
            _ => "reverse tethering needs a Linux computer on the USB cable (Windows reaches the phone over Wi-Fi only)",
        });
    }
    let word = match mode {
        Mode::On => "on",
        Mode::Reverse => "reverse",
        _ => "off",
    };
    // The phone first: if it refuses, this computer stays as it was. Its
    // new route only needs the computer's half a moment later.
    let code = phone(session, word, true)?;
    if code != 0 {
        return Ok(code);
    }
    if mode == Mode::Reverse {
        host_change(HostAction::Enable)?;
    } else if host == Host::Linux && Path::new(UNIT).exists() {
        host_change(HostAction::Disable)?;
    }
    if mode == Mode::On {
        match host {
            Host::Crostini | Host::ChromeOs => eprintln!(
                "leap: ChromeOS should switch to the phone's connection in a moment (Settings shows it as Ethernet); Crostini follows."
            ),
            _ => eprintln!(
                "leap: the computer picks up the phone's connection when the link comes back in a moment."
            ),
        }
    }
    Ok(0)
}

/// Runs `leapd tether ARG` on the phone, through sudo when needed.
fn phone(session: &Session, argument: &str, root: bool) -> Result<i32> {
    leapd(session, &["tether".to_string(), argument.to_string()], root)
}

/// Runs `leapd ARGS…` on the phone; through sudo when `root` and not
/// already root, on a terminal so sudo can ask for the password.
pub fn leapd(session: &Session, args: &[String], root: bool) -> Result<i32> {
    let script = if root {
        "l=$(command -v leapd || echo \"$HOME/.local/bin/leapd\"); \
         if [ \"$(id -u)\" = 0 ]; then exec \"$l\" \"$@\"; else exec sudo \"$l\" \"$@\"; fi"
    } else {
        "l=$(command -v leapd || echo \"$HOME/.local/bin/leapd\"); exec \"$l\" \"$@\""
    };
    let mut argv = vec![
        "/bin/sh".to_string(),
        "-c".into(),
        script.into(),
        "leapd".into(),
    ];
    argv.extend(args.iter().cloned());
    let pty = (root && std::io::stdin().is_terminal()).then(term::size);
    crate::exec(session, argv, pty, Vec::new(), false)
}

/// Runs `leap tether-host ACTION` as root: directly, or through sudo.
fn host_change(action: HostAction) -> Result<()> {
    if is_root() {
        return host_main(action, true);
    }
    let exe = std::env::current_exe().context("cannot find leap's own path")?;
    let word = match action {
        HostAction::Enable => "enable",
        HostAction::Disable => "disable",
    };
    eprintln!("leap: sharing needs root on this computer; asking sudo");
    let status = Command::new("sudo")
        .arg(&exe)
        .args(["tether-host", word])
        .status()
        .context("could not run sudo")?;
    if !status.success() {
        bail!("setting up this computer's side failed");
    }
    Ok(())
}

pub(crate) fn is_root() -> bool {
    #[cfg(unix)]
    {
        // SAFETY: geteuid cannot fail.
        unsafe { libc::geteuid() == 0 }
    }
    #[cfg(not(unix))]
    {
        false
    }
}

fn quiet(program: &str, args: &[&str]) -> bool {
    Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

fn output(program: &str, args: &[&str]) -> Option<String> {
    let output = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).into_owned())
}

fn has(program: &str) -> bool {
    quiet(program, &["--version"])
}

const NFT_TABLE: &str = "\
table ip leap_tether {}
delete table ip leap_tether
table ip leap_tether {
\tchain postrouting {
\t\ttype nat hook postrouting priority srcnat; policy accept;
\t\tip saddr 10.77.71.0/30 ip daddr != 10.77.71.0/30 masquerade
\t}
}
";

/// The NAT rule as iptables arguments, after `-t nat -X POSTROUTING`.
const IPT_NAT: [&str; 10] = [
    "-s",
    SUBNET,
    "!",
    "-d",
    SUBNET,
    "-m",
    "comment",
    "--comment",
    COMMENT,
    "-j",
];

fn iptables_nat(op: &str) -> bool {
    let mut args = vec!["-t", "nat", op, "POSTROUTING"];
    args.extend(IPT_NAT);
    args.push("MASQUERADE");
    quiet("iptables", &args)
}

/// FORWARD accept rules, for firewalls (Docker's among them) that drop
/// forwarded packets by default.
fn iptables_forward(op: &str) -> bool {
    let out = ["-s", SUBNET];
    let back = ["-d", SUBNET];
    let mut ok = true;
    for side in [out, back] {
        let mut args = vec![op, "FORWARD"];
        if op == "-I" {
            args.push("1");
        }
        args.extend(side);
        args.extend(["-m", "comment", "--comment", COMMENT, "-j", "ACCEPT"]);
        ok &= quiet("iptables", &args);
    }
    ok
}

/// `leap tether-host`: the computer's side of reverse tethering. Root.
pub fn host_main(action: HostAction, persist: bool) -> Result<()> {
    if host() != Host::Linux {
        bail!("only a Linux computer can share its connection with the phone");
    }
    if !is_root() {
        bail!("run as root");
    }
    match action {
        HostAction::Enable => enable(persist),
        HostAction::Disable => disable(persist),
    }
}

fn enable(persist: bool) -> Result<()> {
    fs::write("/proc/sys/net/ipv4/ip_forward", "1").context("enabling IP forwarding")?;
    if has("nft") {
        let mut child = Command::new("nft")
            .args(["-f", "-"])
            .stdin(Stdio::piped())
            .spawn()
            .context("running nft")?;
        use std::io::Write;
        child
            .stdin
            .take()
            .context("nft stdin")?
            .write_all(NFT_TABLE.as_bytes())?;
        if !child.wait()?.success() {
            bail!("nft could not add the masquerade rule (is nf_tables available?)");
        }
    } else if has("iptables") {
        if !iptables_nat("-C") && !iptables_nat("-A") {
            bail!("iptables could not add the masquerade rule");
        }
    } else {
        bail!("neither nft nor iptables is installed; install nftables");
    }
    // A firewall that drops forwarded packets would swallow the phone's
    // traffic: let the phone's subnet through where we can.
    if let Some(rules) = output("iptables", &["-S", "FORWARD"]) {
        if rules.contains("-P FORWARD DROP") && !rules.contains(COMMENT) {
            iptables_forward("-I");
        }
    }
    if let Some(ruleset) = output("nft", &["list", "ruleset"]) {
        if forward_drops(&ruleset) {
            eprintln!(
                "leap: warning: an nftables chain drops forwarded packets; let {SUBNET} through it \
                 (for example `ufw route allow from {SUBNET}`), or the phone gets nothing back"
            );
        }
    }
    if persist && Path::new("/run/systemd/system").exists() {
        let exe = std::env::current_exe().context("cannot find leap's own path")?;
        let unit = format!(
            "[Unit]\n\
             Description=leap: share this computer's connection with a Denial phone on USB\n\
             After=network-pre.target\n\n\
             [Service]\n\
             Type=oneshot\n\
             RemainAfterExit=yes\n\
             ExecStart={exe} tether-host enable --no-persist\n\n\
             [Install]\n\
             WantedBy=multi-user.target\n",
            exe = exe.display()
        );
        fs::write(UNIT, unit).with_context(|| format!("writing {UNIT}"))?;
        fs::write(SYSCTL, "# leap tether reverse\nnet.ipv4.ip_forward = 1\n")
            .with_context(|| format!("writing {SYSCTL}"))?;
        quiet("systemctl", &["daemon-reload"]);
        quiet("systemctl", &["enable", "leap-tether.service"]);
    }
    eprintln!("leap: this computer now shares its connection on the USB cable");
    Ok(())
}

fn disable(persist: bool) -> Result<()> {
    quiet("nft", &["delete", "table", "ip", "leap_tether"]);
    while iptables_nat("-D") {}
    while iptables_forward("-D") {}
    if persist {
        quiet("systemctl", &["disable", "leap-tether.service"]);
        let _ = fs::remove_file(UNIT);
        let _ = fs::remove_file(SYSCTL);
        quiet("systemctl", &["daemon-reload"]);
    }
    // IP forwarding stays as it is: something else may rely on it now.
    eprintln!("leap: this computer no longer shares its connection with the phone");
    Ok(())
}

/// Whether some nftables base chain on the forward hook drops by default.
fn forward_drops(ruleset: &str) -> bool {
    ruleset.lines().any(|line| {
        let line = line.trim();
        line.starts_with("type filter hook forward") && line.contains("policy drop")
    })
}

fn host_status(host: Host) {
    let shared = Path::new(UNIT).exists();
    let gateway = default_gateway_is_phone();
    let what = match host {
        Host::Linux => "this computer",
        Host::ChromeOs => "ChromeOS",
        Host::Crostini => "this Linux container (through ChromeOS)",
        Host::Other => "this computer",
    };
    if gateway {
        println!("computer: {what} uses the phone's connection");
    } else if host == Host::Crostini {
        println!("computer: Crostini can't see ChromeOS's routes; Settings › Network shows whether ChromeOS uses the phone");
    } else {
        println!("computer: {what} does not use the phone's connection");
    }
    if host == Host::Linux {
        println!(
            "computer: sharing with the phone {}",
            if shared { "is set up (leap-tether.service)" } else { "is not set up" }
        );
    }
}

/// Whether the kernel's default route goes via the phone (10.77.71.2).
fn default_gateway_is_phone() -> bool {
    let Ok(table) = fs::read_to_string("/proc/net/route") else {
        return false;
    };
    // Destination 00000000 with gateway 10.77.71.2, little-endian hex.
    table.lines().skip(1).any(|line| {
        let fields: Vec<&str> = line.split_whitespace().collect();
        fields.len() > 2 && fields[1] == "00000000" && fields[2] == "02474D0A"
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_dropping_forward_chains() {
        let accept = "table inet filter {\n\tchain forward {\n\t\ttype filter hook forward priority filter; policy accept;\n\t}\n}";
        let drop = "table inet filter {\n\tchain forward {\n\t\ttype filter hook forward priority filter; policy drop;\n\t}\n}";
        assert!(!forward_drops(accept));
        assert!(forward_drops(drop));
        assert!(!forward_drops(NFT_TABLE));
    }
}
