//! `leapd setup`: the root half of `leap setup`, for phones without the
//! leapd package. Gives the input group /dev/uinput (so mirroring can touch
//! and type) and loads uinput at boot, as the package would.

use std::fs;
use std::path::Path;
use std::process::{Command, Stdio};

use anyhow::{Context, Result, bail};

const RULE: &str = include_str!("../../../packaging/70-leapd-uinput.rules");
const MODULES: &str = include_str!("../../../packaging/leapd-uinput.conf");
const RULE_PATH: &str = "/etc/udev/rules.d/70-leapd-uinput.rules";
const PACKAGE_RULE: &str = "/usr/lib/udev/rules.d/70-leapd-uinput.rules";
const MODULES_PATH: &str = "/etc/modules-load.d/leapd.conf";

fn run(program: &str, args: &[&str]) -> bool {
    Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

pub fn main() -> Result<()> {
    // SAFETY: geteuid cannot fail.
    if unsafe { libc::geteuid() } != 0 {
        bail!("run as root: sudo leapd setup");
    }
    if Path::new(PACKAGE_RULE).exists() {
        println!("leapd: the leapd package's udev rule is installed; nothing to add");
    } else {
        for (path, text) in [(RULE_PATH, RULE), (MODULES_PATH, MODULES)] {
            if let Some(parent) = Path::new(path).parent() {
                fs::create_dir_all(parent)?;
            }
            fs::write(path, text).with_context(|| format!("writing {path}"))?;
        }
        println!("leapd: installed {RULE_PATH} and {MODULES_PATH}");
    }
    if !Path::new("/dev/uinput").exists() && !run("modprobe", &["uinput"]) {
        bail!("could not load the uinput module (is it in this kernel?)");
    }
    run("udevadm", &["control", "--reload"]);
    run(
        "udevadm",
        &["trigger", "--action=change", "--subsystem-match=misc", "--sysname-match=uinput"],
    );
    run("udevadm", &["settle", "--timeout=3"]);
    // The rule applies from now on; make sure it applies right now as well.
    run("chgrp", &["input", "/dev/uinput"]);
    run("chmod", &["0660", "/dev/uinput"]);
    println!(
        "leapd: /dev/uinput is the input group's: mirroring can touch and type for users in it"
    );
    Ok(())
}
