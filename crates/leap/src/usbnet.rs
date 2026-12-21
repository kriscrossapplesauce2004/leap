//! ChromeOS's own shell: keeps the phone's USB network up.
//!
//! The phone serves 10.77.71.2/30 on its cable and hands the computer .1 by
//! DHCP, but ChromeOS's network manager doesn't reliably keep that: the
//! link ends up down or without its address, and ChromeOS's firewall drops
//! the traffic either way. As root there, leap puts it right itself, only
//! what's missing: the link up, 10.77.71.1/30 on it, and the firewall open
//! for that one interface (a cable to your own phone). It checks again every
//! two seconds while it runs, so a mirror outlives ChromeOS taking the
//! address away again.
//!
//! The phone's interface is found by what it is, not its name: the USB
//! device phonewave's gadget presents (1d6b:0104), or phonewave's MAC
//! pattern (02:..:01) on a cdc_ether link. `LEAP_USB_LINK=name` (comma
//! separated) names it instead.

use std::collections::HashSet;
use std::ffi::CStr;
use std::fs;
use std::net::Ipv4Addr;
use std::path::Path;
use std::process::{Command, Stdio};
use std::thread;
use std::time::Duration;

const NET: &str = "/sys/class/net";
const GADGET: (&str, &str) = ("1d6b", "0104");
const HOST: Ipv4Addr = Ipv4Addr::new(10, 77, 71, 1);
const PREFIX: u8 = 30;

/// Whether leap looks after the USB link here: ChromeOS's own shell, as
/// root, talking to the phone over USB (`host` is what -H gave, if any).
pub fn applies(host: Option<&str>) -> bool {
    use crate::tether::{Host, host as where_am_i, is_root};
    if where_am_i() != Host::ChromeOs || !is_root() {
        return false;
    }
    match host {
        None => true,
        Some(host) => crate::pair::split(host).1 == leap_client::DEFAULT_HOST,
    }
}

/// Fixes the link now, then keeps checking in the background for as long
/// as leap runs. True when it had to change something just now.
pub fn look_after() -> bool {
    let mut done = HashSet::new();
    let changed = fix(&mut done);
    thread::spawn(move || {
        loop {
            thread::sleep(Duration::from_secs(2));
            fix(&mut done);
        }
    });
    changed
}

/// `done`: links whose firewall rules are in, so they aren't checked every
/// time (that takes two iptables runs).
fn fix(done: &mut HashSet<String>) -> bool {
    let mut changed = false;
    for link in phone_links(Path::new(NET)) {
        let mut fixed = Vec::new();
        if !is_up(&link) && run("ip", &["link", "set", &link, "up"]) {
            fixed.push("brought it up");
        }
        if !has_address(&link, HOST) {
            let address = format!("{HOST}/{PREFIX}");
            if run("ip", &["addr", "add", &address, "dev", &link]) {
                fixed.push("gave it 10.77.71.1");
            }
            // ChromeOS may have reset more than the address.
            done.remove(&link);
        }
        if !done.contains(&link) {
            let mut opened = false;
            for (chain, way) in [("INPUT", "-i"), ("OUTPUT", "-o")] {
                let rule = [chain, way, link.as_str(), "-j", "ACCEPT"];
                let check: Vec<&str> = ["-w", "-C"].iter().chain(&rule).copied().collect();
                if !run("iptables", &check) {
                    let insert: Vec<&str> = ["-w", "-I"].iter().chain(&rule).copied().collect();
                    opened |= run("iptables", &insert);
                }
            }
            if opened {
                fixed.push("opened ChromeOS's firewall to it");
            }
            done.insert(link.clone());
        }
        if !fixed.is_empty() {
            eprintln!("leap: the phone's USB link {link}: {}", fixed.join(", "));
            changed = true;
        }
    }
    changed
}

/// The phone's network interfaces under `net` (a /sys/class/net).
fn phone_links(net: &Path) -> Vec<String> {
    if let Ok(named) = std::env::var("LEAP_USB_LINK") {
        return named
            .split(',')
            .map(str::trim)
            .filter(|name| !name.is_empty() && net.join(name).exists())
            .map(String::from)
            .collect();
    }
    let Ok(entries) = fs::read_dir(net) else {
        return Vec::new();
    };
    let mut links: Vec<String> = entries
        .flatten()
        .filter(|entry| is_phone(&entry.path()))
        .filter_map(|entry| entry.file_name().into_string().ok())
        .collect();
    links.sort();
    links
}

fn is_phone(link: &Path) -> bool {
    let read = |path: &Path| fs::read_to_string(path).map(|text| text.trim().to_lowercase());
    // device: the USB interface; its parent, the USB device.
    let Ok(interface) = fs::canonicalize(link.join("device")) else {
        return false;
    };
    if let Some(usb) = interface.parent()
        && read(&usb.join("idVendor")).is_ok_and(|id| id == GADGET.0)
        && read(&usb.join("idProduct")).is_ok_and(|id| id == GADGET.1)
    {
        return true;
    }
    let driver = fs::canonicalize(link.join("device/driver"))
        .ok()
        .and_then(|path| path.file_name().map(|name| name.to_string_lossy().into_owned()));
    driver.as_deref() == Some("cdc_ether")
        && read(&link.join("address")).is_ok_and(|mac| phonewave_mac(&mac))
}

/// phonewave gives the computer's end 02:xx:xx:xx:xx:01.
fn phonewave_mac(mac: &str) -> bool {
    let parts: Vec<&str> = mac.split(':').collect();
    parts.len() == 6
        && parts.iter().all(|part| part.len() == 2 && part.chars().all(|c| c.is_ascii_hexdigit()))
        && parts[0] == "02"
        && parts[5] == "01"
}

fn is_up(link: &str) -> bool {
    fs::read_to_string(Path::new(NET).join(link).join("flags"))
        .ok()
        .and_then(|flags| u32::from_str_radix(flags.trim().trim_start_matches("0x"), 16).ok())
        .is_some_and(|flags| flags & libc::IFF_UP as u32 != 0)
}

/// Whether `link` has `address` (without running `ip` every two seconds).
fn has_address(link: &str, address: Ipv4Addr) -> bool {
    let mut list: *mut libc::ifaddrs = std::ptr::null_mut();
    // SAFETY: getifaddrs fills `list`, walked read-only and freed below.
    unsafe {
        if libc::getifaddrs(&mut list) != 0 {
            return false;
        }
        let mut found = false;
        let mut current = list;
        while !current.is_null() {
            let entry = &*current;
            if !entry.ifa_addr.is_null()
                && i32::from((*entry.ifa_addr).sa_family) == libc::AF_INET
                && CStr::from_ptr(entry.ifa_name).to_bytes() == link.as_bytes()
            {
                let ipv4 = &*(entry.ifa_addr as *const libc::sockaddr_in);
                if Ipv4Addr::from(u32::from_be(ipv4.sin_addr.s_addr)) == address {
                    found = true;
                    break;
                }
            }
            current = entry.ifa_next;
        }
        libc::freeifaddrs(list);
        found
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    fn fake_link(net: &Path, name: &str, vendor: &str, product: &str, mac: &str) {
        let usb = net.join(format!("../devices/{name}-usb"));
        let interface = usb.join(format!("{name}:1.0"));
        fs::create_dir_all(&interface).unwrap();
        fs::write(usb.join("idVendor"), format!("{vendor}\n")).unwrap();
        fs::write(usb.join("idProduct"), format!("{product}\n")).unwrap();
        fs::create_dir_all(net.join(name)).unwrap();
        symlink(&interface, net.join(name).join("device")).unwrap();
        fs::write(net.join(name).join("address"), format!("{mac}\n")).unwrap();
    }

    #[test]
    fn finds_the_phone_by_its_usb_device() {
        let root = std::env::temp_dir().join(format!("leap-usbnet-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let net = root.join("net");
        fs::create_dir_all(&net).unwrap();
        fake_link(&net, "usb0", "1d6b", "0104", "02:5f:3a:9c:e1:01");
        fake_link(&net, "eth0", "0bda", "8153", "00:e0:4c:68:00:01");
        fs::create_dir_all(net.join("wlan0")).unwrap();
        assert_eq!(phone_links(&net), ["usb0"]);
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn knows_phonewaves_macs() {
        assert!(phonewave_mac("02:5f:3a:9c:e1:01"));
        assert!(!phonewave_mac("02:5f:3a:9c:e1:02"));
        assert!(!phonewave_mac("00:e0:4c:68:00:01"));
        assert!(!phonewave_mac("02:5f:3a:9c:e1"));
    }
}
