//! `leapd tether`: sharing a connection over the USB cable, run as root.
//!
//! Phonewave's `10-phone-usb.network` gives the phone 10.77.71.2 on usb0 and
//! hands the computer .1 by DHCP, with no router and no DNS, and keeps a
//! low-priority default route via the computer. The modes are drop-ins next
//! to that file, so they last across replugs and reboots until turned off:
//!
//! - `on`: the phone shares its Wi-Fi or mobile data. networkd masquerades
//!   what the computer sends, the DHCP lease names the phone as router and
//!   DNS server, and systemd-resolved answers on 10.77.71.2.
//! - `reverse`: the phone prefers the computer's connection (whose side,
//!   NAT, `leap tether reverse` sets up on the computer).
//! - `off`: phonewave's defaults again.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{Context, Result, bail};

const LINK: &str = "usb0";
const NETWORK: &str = "10-phone-usb.network";

const ON_NETWORK: &str = "\
# leap tether on: this phone shares its connection with the computer on
# the USB cable. `leap tether off` removes this file.
[Network]
IPMasquerade=ipv4
IPv4Forwarding=yes

[DHCPServer]
EmitRouter=yes
EmitDNS=yes
DNS=10.77.71.2
";

const ON_RESOLVED: &str = "\
# leap tether on: answer the computer's DNS queries on the cable.
[Resolve]
DNSStubListenerExtra=10.77.71.2
";

const REVERSE_NETWORK: &str = "\
# leap tether reverse: use the computer's connection on the USB cable ahead
# of Wi-Fi and mobile data. `leap tether off` removes this file.
[Route]
Gateway=10.77.71.1
Metric=50
";

/// Phonewave keeps usb0's static configuration when the cable goes
/// (KeepConfiguration=static), and the kernel still routes over a link that
/// is down unless told not to: without this, unplugging with reverse on
/// would leave the phone sending everything into the dead cable.
const REVERSE_SYSCTL: &str = "\
# leap tether reverse: ignore the cable's route while it is unplugged.
net.ipv4.conf.usb0.ignore_routes_with_linkdown = 1
";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Off,
    On,
    Reverse,
}

impl Mode {
    pub fn parse(text: &str) -> Option<Mode> {
        match text {
            "off" => Some(Mode::Off),
            "on" => Some(Mode::On),
            "reverse" => Some(Mode::Reverse),
            _ => None,
        }
    }

    fn name(self) -> &'static str {
        match self {
            Mode::Off => "off",
            Mode::On => "on (this phone shares its connection with the computer)",
            Mode::Reverse => "reverse (this phone uses the computer's connection)",
        }
    }
}

/// Where the files go; `/` except in tests.
pub struct Paths {
    root: PathBuf,
}

impl Paths {
    pub fn system() -> Paths {
        Paths { root: "/".into() }
    }

    fn at(&self, path: &str) -> PathBuf {
        self.root.join(path.trim_start_matches('/'))
    }

    fn network_dropin(&self) -> PathBuf {
        self.at(&format!("/etc/systemd/network/{NETWORK}.d/50-leap-tether.conf"))
    }

    fn sysctl_dropin(&self) -> PathBuf {
        self.at("/etc/sysctl.d/50-leap-tether.conf")
    }

    fn resolved_dropin(&self) -> PathBuf {
        self.at("/etc/systemd/resolved.conf.d/50-leap-tether.conf")
    }

    /// Phonewave's USB network, wherever it is installed.
    fn has_usb_network(&self) -> bool {
        ["/usr/lib/systemd/network", "/etc/systemd/network", "/run/systemd/network"]
            .iter()
            .any(|dir| self.at(dir).join(NETWORK).exists())
    }

    pub fn mode(&self) -> Mode {
        match fs::read_to_string(self.network_dropin()) {
            Ok(text) if text.contains("IPMasquerade") => Mode::On,
            Ok(text) if text.contains("[Route]") => Mode::Reverse,
            _ => Mode::Off,
        }
    }

    /// Writes (or removes) the drop-ins for `mode`. Returns whether the
    /// resolved one changed.
    pub fn write(&self, mode: Mode) -> Result<bool> {
        let network = match mode {
            Mode::Off => None,
            Mode::On => Some(ON_NETWORK),
            Mode::Reverse => Some(REVERSE_NETWORK),
        };
        let resolved = (mode == Mode::On).then_some(ON_RESOLVED);
        put(&self.network_dropin(), network)?;
        put(&self.sysctl_dropin(), (mode == Mode::Reverse).then_some(REVERSE_SYSCTL))?;
        put(&self.resolved_dropin(), resolved)
    }
}

/// Writes `content` to `path` (or removes it); true if anything changed.
fn put(path: &Path, content: Option<&str>) -> Result<bool> {
    let current = fs::read_to_string(path).ok();
    match content {
        Some(content) if current.as_deref() == Some(content) => Ok(false),
        Some(content) => {
            let dir = path.parent().context("no parent")?;
            fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
            let temp = path.with_extension("tmp");
            fs::write(&temp, content).with_context(|| format!("writing {}", temp.display()))?;
            fs::rename(&temp, path).with_context(|| format!("writing {}", path.display()))?;
            Ok(true)
        }
        None if current.is_some() => {
            fs::remove_file(path).with_context(|| format!("removing {}", path.display()))?;
            Ok(true)
        }
        None => Ok(false),
    }
}

fn run(program: &str, args: &[&str]) -> bool {
    Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

/// `leapd tether MODE|status`. Prints what it did for the person at `leap`.
pub fn main(argument: Option<&str>) -> Result<()> {
    let paths = Paths::system();
    let Some(argument) = argument else {
        bail!("usage: leapd tether on | reverse | off | status");
    };
    if argument == "status" {
        return status(&paths);
    }
    let Some(mode) = Mode::parse(argument) else {
        bail!("unknown tether mode {argument:?}: on, reverse, off or status");
    };
    // SAFETY: geteuid cannot fail.
    if unsafe { libc::geteuid() } != 0 {
        bail!("tethering changes the phone's network settings: run as root (leap uses sudo)");
    }
    if !paths.has_usb_network() {
        bail!("this phone has no {NETWORK}: its USB network is not phonewave's, so leap can't tether it");
    }
    let before = paths.mode();
    let resolved_changed = paths.write(mode)?;
    // The sysctl file covers the next boot; this covers now.
    let linkdown = format!("/proc/sys/net/ipv4/conf/{LINK}/ignore_routes_with_linkdown");
    if Path::new(&linkdown).exists() {
        let _ = fs::write(&linkdown, if mode == Mode::Reverse { "1" } else { "0" });
    }
    if !run("networkctl", &["reload"]) {
        bail!("networkctl reload failed; is systemd-networkd running?");
    }
    if resolved_changed {
        run("systemctl", &["try-reload-or-restart", "systemd-resolved.service"]);
    }
    if mode == Mode::On || before == Mode::On {
        // The computer only learns about (or forgets) the router and DNS
        // server with a new lease: drop the link for a moment so it asks at
        // once. Detached and delayed, so this command's own answer gets out
        // over the link first; SSH rides out the gap.
        let bounce = format!("sleep 1; ip link set {LINK} down; sleep 1; ip link set {LINK} up");
        let _ = Command::new("setsid")
            .args(["-f", "sh", "-c", &bounce])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    } else {
        run("networkctl", &["reconfigure", LINK]);
    }
    println!("tethering: {}", mode.name());
    match mode {
        Mode::On => println!(
            "The cable drops for a second; the computer then gets the phone's connection by itself."
        ),
        Mode::Reverse => println!(
            "The phone now prefers the cable. If the computer stops sharing, run `leap tether off`."
        ),
        Mode::Off => {}
    }
    Ok(())
}

fn status(paths: &Paths) -> Result<()> {
    println!("tethering: {}", paths.mode().name());
    let carrier = fs::read_to_string(format!("/sys/class/net/{LINK}/carrier"))
        .map(|text| text.trim() == "1")
        .unwrap_or(false);
    println!("cable: {}", if carrier { "connected" } else { "not connected" });
    if let Ok(output) = Command::new("ip").args(["-4", "route", "show", "default"]).output() {
        for line in String::from_utf8_lossy(&output.stdout).lines() {
            println!("route: {line}");
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn modes_round_trip_through_their_files() {
        let root = std::env::temp_dir().join(format!("leapd-tether-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let paths = Paths { root: root.clone() };
        assert!(!paths.has_usb_network());
        fs::create_dir_all(root.join("usr/lib/systemd/network")).unwrap();
        fs::write(root.join("usr/lib/systemd/network").join(NETWORK), "").unwrap();
        assert!(paths.has_usb_network());

        assert_eq!(paths.mode(), Mode::Off);
        assert!(paths.write(Mode::On).unwrap(), "resolved drop-in is new");
        assert_eq!(paths.mode(), Mode::On);
        assert!(!paths.write(Mode::On).unwrap(), "nothing changes twice");
        let network = fs::read_to_string(paths.network_dropin()).unwrap();
        assert!(network.contains("IPMasquerade=ipv4") && network.contains("EmitRouter=yes"));
        assert!(root.join("etc/systemd/network/10-phone-usb.network.d").is_dir());

        assert!(paths.write(Mode::Reverse).unwrap(), "resolved drop-in goes");
        assert_eq!(paths.mode(), Mode::Reverse);
        assert!(!paths.resolved_dropin().exists());
        let sysctl = fs::read_to_string(paths.sysctl_dropin()).unwrap();
        assert!(sysctl.contains("usb0.ignore_routes_with_linkdown = 1"));

        paths.write(Mode::Off).unwrap();
        assert_eq!(paths.mode(), Mode::Off);
        assert!(!paths.network_dropin().exists());
        assert!(!paths.sysctl_dropin().exists());
        fs::remove_dir_all(&root).unwrap();
    }
}
