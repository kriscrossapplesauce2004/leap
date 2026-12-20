//! `leapd hotspot on SSID PASSWORD | off | status`: the phone as a Wi-Fi
//! hotspot, through NetworkManager (which phonewave's image runs).
//!
//! NetworkManager's shared mode gives the phone 10.42.0.1 on its Wi-Fi and
//! NATs the clients out through mobile data. Phonewave's 90-phone-wifi-ssh
//! dispatcher then moves sshd's Wi-Fi listener to that address, so a computer
//! that joins the hotspot reaches the phone at its gateway. `off` deletes
//! the connection and NetworkManager goes back to the saved Wi-Fi.

use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};

const CONNECTION: &str = "leap-hotspot";

fn nmcli(args: &[&str]) -> Result<String> {
    let output = Command::new("nmcli")
        .args(args)
        .stdin(Stdio::null())
        .output()
        .context("nmcli isn't here: the hotspot needs NetworkManager")?;
    if !output.status.success() {
        bail!(
            "nmcli {}: {}",
            args.join(" "),
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// The first Wi-Fi interface NetworkManager knows.
fn wifi_device() -> Result<String> {
    for line in nmcli(&["-t", "-f", "DEVICE,TYPE", "device"])?.lines() {
        if let Some((device, kind)) = line.rsplit_once(':') {
            if kind == "wifi" {
                return Ok(device.replace("\\:", ":"));
            }
        }
    }
    bail!("NetworkManager sees no Wi-Fi interface")
}

fn address(device: &str) -> Option<String> {
    let output = Command::new("ip")
        .args(["-4", "-o", "address", "show", "dev", device, "scope", "global"])
        .output()
        .ok()?;
    let text = String::from_utf8_lossy(&output.stdout);
    let field = text.split_whitespace().skip_while(|field| *field != "inet").nth(1)?;
    Some(field.split('/').next()?.to_string())
}

fn active() -> bool {
    nmcli(&["-t", "-f", "NAME", "connection", "show", "--active"])
        .is_ok_and(|text| text.lines().any(|line| line == CONNECTION))
}

pub fn main(args: &[String]) -> Result<()> {
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    match args.as_slice() {
        ["status"] | [] => {
            if active() {
                let device = wifi_device()?;
                println!(
                    "hotspot: on ({}), the phone is {} there",
                    nmcli(&["-t", "-g", "802-11-wireless.ssid", "connection", "show", CONNECTION])
                        .unwrap_or_default()
                        .trim(),
                    address(&device).as_deref().unwrap_or("not up yet")
                );
            } else {
                println!("hotspot: off");
            }
            Ok(())
        }
        ["on", ssid, password] => on(ssid, password),
        ["off"] => {
            root()?;
            let _ = nmcli(&["connection", "down", CONNECTION]);
            let _ = nmcli(&["connection", "delete", CONNECTION]);
            println!("hotspot: off; the phone's Wi-Fi rejoins its usual network");
            Ok(())
        }
        _ => bail!("usage: leapd hotspot on SSID PASSWORD | off | status"),
    }
}

fn root() -> Result<()> {
    // SAFETY: geteuid cannot fail.
    if unsafe { libc::geteuid() } != 0 {
        bail!("the hotspot changes the phone's network: run as root (leap uses sudo)");
    }
    Ok(())
}

fn on(ssid: &str, password: &str) -> Result<()> {
    root()?;
    if !(8..=63).contains(&password.len()) {
        bail!("a Wi-Fi password has 8 to 63 characters");
    }
    let device = wifi_device()?;
    let _ = nmcli(&["connection", "delete", CONNECTION]);
    nmcli(&[
        "device", "wifi", "hotspot", "ifname", &device, "con-name", CONNECTION, "ssid", ssid,
        "password", password,
    ])?;
    // Only on request: never come back by itself after a reboot.
    let _ = nmcli(&["connection", "modify", CONNECTION, "connection.autoconnect", "no"]);
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut ip = address(&device);
    while ip.is_none() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(300));
        ip = address(&device);
    }
    let ip = ip.unwrap_or_else(|| "10.42.0.1".into());
    let user = std::env::var("SUDO_USER")
        .or_else(|_| std::env::var("USER"))
        .unwrap_or_else(|_| "YOU".into());
    println!("hotspot: on, sharing the phone's mobile data");
    println!();
    println!("    Wi-Fi:     {ssid}");
    println!("    password:  {password}");
    println!();
    println!("Join it from the computer; the phone is {ip} there (ssh {user}@{ip}).");
    println!("The phone's own Wi-Fi connection is paused meanwhile: `leap hotspot off` brings it back.");
    Ok(())
}
